// SPDX-License-Identifier: Apache-2.0

//! Cross-platform WinFsp core logic shared by `winfsp::ro` and `winfsp::rw`.
//!
//! Keeping metadata caching, UTF-16 directory marker pagination, attribute/error
//! conversion, path normalization, drive-letter parsing, and security descriptor
//! serialization in an OS-independent module ensures the exact logic that runs on
//! Windows is continuously unit-tested on Linux as well.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anymacfs_proto::fs::{FileKind, StatAttr, StatFsInfo};
use anymacfs_ro::{RoAttr, RoFileKind};

use crate::net::pool::RpcError;
use crate::winfsp::ffi::FSP_FSCTL_FILE_INFO;
use crate::winfsp::util::{
    posix_errno_to_ntstatus, sanitize_windows_name, unix_to_filetime, NTSTATUS,
    STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW, STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SUCCESS,
    STATUS_UNSUCCESSFUL,
};

/// Allocation unit size advertised to Windows (4 KiB).
pub(crate) const ALLOCATION_UNIT: u64 = 4096;
/// Max UTF-16 code units copied into `FSP_FSCTL_DIR_INFO::FileNameBuf`.
pub(crate) const MAX_WIN_COMPONENT_WCHARS: usize = 255;

/// Windows `FILE_ATTRIBUTE_READONLY` (`0x0000_0001`).
pub(crate) const WIN_FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// Windows `FILE_ATTRIBUTE_DIRECTORY` (`0x0000_0010`).
pub(crate) const WIN_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// Windows `FILE_ATTRIBUTE_ARCHIVE` (`0x0000_0020`).
pub(crate) const WIN_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;

/// NTSTATUS `STATUS_NOT_SAME_DEVICE` (`0xC00000D4`), returned on cross-volume renames.
pub(crate) const STATUS_NOT_SAME_DEVICE: NTSTATUS = 0xC000_00D4u32 as i32;

/// Metadata cache TTLs and capacity bounds (exclusive mount guarantees host owns mutations).
pub(crate) const ATTR_CACHE_TTL: Duration = Duration::from_secs(30);
pub(crate) const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(15);
pub(crate) const DIR_CACHE_TTL: Duration = Duration::from_secs(30);
pub(crate) const STATFS_CACHE_TTL: Duration = Duration::from_secs(5);
pub(crate) const MAX_ATTR_CACHE_ENTRIES: usize = 65_536;
pub(crate) const MAX_NEG_CACHE_ENTRIES: usize = 32_768;
pub(crate) const MAX_DIR_CACHE_ENTRIES: usize = 1_024;

/// Pre-encoded 80-byte self-relative Windows `SECURITY_DESCRIPTOR` equivalent to
/// `O:BAG:BAD:P(A;;FA;;;WD)` (Owner/Group = BUILTIN\Administrators `S-1-5-32-544`,
/// Protected DACL allowing `FILE_ALL_ACCESS` to Everyone `S-1-1-0`).
/// Used as a zero-failure fallback if `ConvertStringSecurityDescriptorToSecurityDescriptorW` fails.
pub(crate) const FALLBACK_SELF_RELATIVE_SD: [u8; 80] = [
    // SECURITY_DESCRIPTOR_RELATIVE header (20 bytes)
    0x01, 0x00, // Revision=1, Sbz1=0
    0x04, 0x90, // Control = SE_DACL_PRESENT | SE_DACL_PROTECTED | SE_SELF_RELATIVE (0x9004)
    0x30, 0x00, 0x00, 0x00, // Owner offset = 48
    0x40, 0x00, 0x00, 0x00, // Group offset = 64
    0x00, 0x00, 0x00, 0x00, // Sacl offset = 0
    0x14, 0x00, 0x00, 0x00, // Dacl offset = 20
    // DACL header (8 bytes, offset 20..28)
    0x02, 0x00, // AclRevision=2, Sbz1=0
    0x1C, 0x00, // AclSize = 28
    0x01, 0x00, // AceCount = 1
    0x00, 0x00, // Sbz2 = 0
    // ACCESS_ALLOWED_ACE (20 bytes, offset 28..48)
    0x00, 0x00, // AceType = ACCESS_ALLOWED_ACE_TYPE, AceFlags = 0
    0x14, 0x00, // AceSize = 20
    0xFF, 0x01, 0x1F, 0x00, // Mask = FILE_ALL_ACCESS (0x001F01FF)
    // SID Everyone S-1-1-0 (12 bytes)
    0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
    // Owner SID BUILTIN\Administrators S-1-5-32-544 (16 bytes, offset 48..64)
    0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x20, 0x00, 0x00, 0x00, 0x20, 0x02, 0x00, 0x00,
    // Group SID BUILTIN\Administrators S-1-5-32-544 (16 bytes, offset 64..80)
    0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x20, 0x00, 0x00, 0x00, 0x20, 0x02, 0x00, 0x00,
];

/// Cached directory entry prepared for WinFsp `ReadDirectory` pagination.
#[derive(Clone)]
pub(crate) struct CachedWinDirEntry {
    pub name_u16: Vec<u16>,
    pub file_info: FSP_FSCTL_FILE_INFO,
}

/// Builds an O(1) UTF-16 entry-name -> index lookup table for WinFsp `ReadDirectory` markers.
pub(crate) fn build_marker_index(entries: &[CachedWinDirEntry]) -> HashMap<Vec<u16>, usize> {
    entries
        .iter()
        .enumerate()
        .map(|(idx, e)| (e.name_u16.clone(), idx))
        .collect()
}

/// Resolves the starting entry index for WinFsp `ReadDirectory` pagination from a standard
/// UTF-16 `Marker` string (`None` -> `0`, exact hit -> `idx + 1`, case-insensitive fallback ->
/// `idx + 1`, unknown marker -> `entries.len()`).
pub(crate) fn resolve_marker_start_idx(
    entries: &[CachedWinDirEntry],
    marker_index: &HashMap<Vec<u16>, usize>,
    marker_u16: Option<&[u16]>,
) -> usize {
    let Some(marker) = marker_u16 else {
        return 0;
    };
    if let Some(&idx) = marker_index.get(marker) {
        return idx + 1;
    }
    let marker_str = String::from_utf16_lossy(marker);
    let marker_lower = cache_path_key(&marker_str);
    entries
        .iter()
        .position(|e| {
            let entry_str = String::from_utf16_lossy(&e.name_u16);
            if marker_str.is_ascii() && entry_str.is_ascii() {
                entry_str.eq_ignore_ascii_case(&marker_str)
            } else {
                cache_path_key(&entry_str) == marker_lower
            }
        })
        .map(|idx| idx + 1)
        .unwrap_or(entries.len())
}

/// Splits `rel_path` (`"a/b/c"`) into `(parent, child)` (`("a/b", "c")`); top-level `"c"` -> `("", "c")`.
#[inline]
pub(crate) fn split_parent_child(rel_path: &str) -> (&str, &str) {
    match rel_path.rsplit_once('/') {
        Some((p, c)) => (p, c),
        None => ("", rel_path),
    }
}

/// Normalizes a volume-relative path for case-insensitive cache and pending-create keys.
///
/// WinFsp uppercases normalized path components (e.g. `\DIR\FILE.TXT`) in `Rename`,
/// `Cleanup`, and lookup callbacks on case-insensitive volumes. Keying internal maps by
/// lowercase prevents `on_rename` / `on_remove` / `sync_pending_path` from missing entries
/// inserted under original casing.
#[inline]
pub(crate) fn cache_path_key(rel_path: &str) -> String {
    if rel_path.is_ascii() {
        rel_path.to_ascii_lowercase()
    } else {
        rel_path.to_lowercase()
    }
}

/// Returns `true` when `old_rel` and `new_rel` differ only in letter casing (ASCII or Unicode).
#[inline]
pub(crate) fn is_case_only_rename(old_rel: &str, new_rel: &str) -> bool {
    cache_path_key(old_rel) == cache_path_key(new_rel)
}

/// Parses an explicit Windows drive-letter mount specification (`"M:"`, `"m:\\"`, `"M:/"`).
pub(crate) fn parse_drive_letter_spec(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()));
    }
    if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()));
    }
    None
}

/// Computes a deterministic non-zero 32-bit FNV-1a volume serial number from an optional UUID.
pub(crate) fn compute_volume_serial_from_uuid(uuid: Option<&str>) -> u32 {
    if let Some(u) = uuid {
        if !u.is_empty() {
            let mut hash: u32 = 0x811C_9DC5;
            for b in u.as_bytes() {
                hash ^= u32::from(*b);
                hash = hash.wrapping_mul(0x0100_0193);
            }
            if hash != 0 {
                return hash;
            }
        }
    }
    0x414D_4653 // "AMFS"
}

/// Copies a self-relative security descriptor into an optional caller buffer, updating `in_out_size`.
pub(crate) fn copy_sd_bytes(
    sd_bytes: &[u8],
    out_buf: Option<&mut [u8]>,
    in_out_size: &mut usize,
) -> NTSTATUS {
    let sd_len = sd_bytes.len();
    if sd_len > *in_out_size {
        *in_out_size = sd_len;
        return STATUS_BUFFER_OVERFLOW;
    }
    *in_out_size = sd_len;
    if let Some(dst) = out_buf {
        if dst.len() < sd_len {
            return STATUS_BUFFER_OVERFLOW;
        }
        dst[..sd_len].copy_from_slice(sd_bytes);
    }
    STATUS_SUCCESS
}

/// Maps an [`RpcError`] to a WinFsp `NTSTATUS`.
pub(crate) fn rpc_error_to_ntstatus(err: &RpcError) -> NTSTATUS {
    match err {
        RpcError::RemoteErrno { errno, .. } => {
            let code = errno.saturating_abs();
            match code {
                18 => STATUS_NOT_SAME_DEVICE,         // EXDEV
                116 => STATUS_OBJECT_NAME_NOT_FOUND,  // ESTALE
                _ => posix_errno_to_ntstatus(code),
            }
        }
        RpcError::Io(io_err) => match io_err.kind() {
            std::io::ErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => STATUS_ACCESS_DENIED,
            std::io::ErrorKind::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
                STATUS_INVALID_PARAMETER
            }
            _ => STATUS_IO_DEVICE_ERROR,
        },
        RpcError::AuthFailed { .. } => STATUS_ACCESS_DENIED,
        RpcError::Timeout(_)
        | RpcError::Proto(_)
        | RpcError::RequestIdMismatch { .. }
        | RpcError::OpcodeMismatch { .. } => STATUS_IO_DEVICE_ERROR,
        RpcError::Aborted(_) => STATUS_UNSUCCESSFUL,
    }
}

/// Converts a read-only [`RoAttr`] to Windows `FILE_ATTRIBUTE_*` flags.
pub(crate) fn ro_attr_to_win_attributes(attr: &RoAttr) -> u32 {
    match attr.kind {
        RoFileKind::Directory => WIN_FILE_ATTRIBUTE_DIRECTORY | WIN_FILE_ATTRIBUTE_READONLY,
        _ => WIN_FILE_ATTRIBUTE_READONLY,
    }
}

/// Converts a read-only [`RoAttr`] to [`FSP_FSCTL_FILE_INFO`].
pub(crate) fn ro_attr_to_file_info(attr: &RoAttr) -> FSP_FSCTL_FILE_INFO {
    let is_dir = attr.kind == RoFileKind::Directory;
    let file_size = if is_dir { 0 } else { attr.size };
    let allocation_size = if is_dir || file_size == 0 {
        0
    } else {
        file_size
            .saturating_add(ALLOCATION_UNIT - 1)
            / ALLOCATION_UNIT
            * ALLOCATION_UNIT
    };

    FSP_FSCTL_FILE_INFO {
        FileAttributes: ro_attr_to_win_attributes(attr),
        ReparseTag: 0,
        AllocationSize: allocation_size,
        FileSize: file_size,
        CreationTime: unix_to_filetime(attr.crtime, attr.crtime_nsec),
        LastAccessTime: unix_to_filetime(attr.atime, attr.atime_nsec),
        LastWriteTime: unix_to_filetime(attr.mtime, attr.mtime_nsec),
        ChangeTime: unix_to_filetime(attr.ctime, attr.ctime_nsec),
        IndexNumber: attr.ino,
        HardLinks: 0,
        EaSize: 0,
    }
}

/// Converts a guest [`StatAttr`] to Windows `FILE_ATTRIBUTE_*` flags.
pub(crate) fn stat_attr_to_win_attributes(
    attr: &StatAttr,
    read_only: bool,
    ignore_permissions: bool,
) -> u32 {
    let is_dir = FileKind::from_mode(attr.mode) == Some(FileKind::Directory);
    if is_dir {
        if read_only {
            WIN_FILE_ATTRIBUTE_DIRECTORY | WIN_FILE_ATTRIBUTE_READONLY
        } else {
            WIN_FILE_ATTRIBUTE_DIRECTORY
        }
    } else if read_only {
        WIN_FILE_ATTRIBUTE_READONLY
    } else if !ignore_permissions && (attr.mode & 0o222) == 0 {
        WIN_FILE_ATTRIBUTE_ARCHIVE | WIN_FILE_ATTRIBUTE_READONLY
    } else {
        WIN_FILE_ATTRIBUTE_ARCHIVE
    }
}

/// Converts a guest [`StatAttr`] to [`FSP_FSCTL_FILE_INFO`].
pub(crate) fn stat_attr_to_file_info(
    attr: &StatAttr,
    read_only: bool,
    ignore_permissions: bool,
) -> FSP_FSCTL_FILE_INFO {
    let is_dir = FileKind::from_mode(attr.mode) == Some(FileKind::Directory);
    let file_size = if is_dir { 0 } else { attr.size };
    let allocation_size = if is_dir || file_size == 0 {
        0
    } else {
        file_size
            .saturating_add(ALLOCATION_UNIT - 1)
            / ALLOCATION_UNIT
            * ALLOCATION_UNIT
    };
    let crtime = if attr.crtime_sec != 0 || attr.crtime_nsec != 0 {
        unix_to_filetime(attr.crtime_sec, attr.crtime_nsec)
    } else {
        unix_to_filetime(attr.mtime_sec, attr.mtime_nsec)
    };

    FSP_FSCTL_FILE_INFO {
        FileAttributes: stat_attr_to_win_attributes(attr, read_only, ignore_permissions),
        ReparseTag: 0,
        AllocationSize: allocation_size,
        FileSize: file_size,
        CreationTime: crtime,
        LastAccessTime: unix_to_filetime(attr.atime_sec, attr.atime_nsec),
        LastWriteTime: unix_to_filetime(attr.mtime_sec, attr.mtime_nsec),
        ChangeTime: unix_to_filetime(attr.ctime_sec, attr.ctime_nsec),
        IndexNumber: attr.ino,
        HardLinks: 0,
        EaSize: 0,
    }
}

/// Returns `true` when `ft` is a real Windows FILETIME to apply in `SetBasicInfo`
/// (rejecting `0`, `-1`, and `-2` sentinel "do not change" values).
#[inline]
pub(crate) fn is_valid_set_filetime(ft: u64) -> bool {
    ft != 0 && (ft as i64) > 0
}

/// Cached complete directory snapshot shared across handles and used for O(1) lookups & negative hits.
#[derive(Clone)]
pub(crate) struct CachedDirSnapshot {
    pub entries: Vec<CachedWinDirEntry>,
    /// O(1) UTF-16 name -> entry index for WinFsp `ReadDirectory` pagination markers.
    pub marker_index: HashMap<Vec<u16>, usize>,
    /// When `false`, `children_by_lower` is still authoritative for membership/negative-lookup checks,
    /// while `ReadDirectory` should refresh `entries` from the guest to obtain canonical inodes/sizes.
    pub entries_valid: bool,
    /// Lowercase name (both raw POSIX and Windows-sanitized) -> (display_name, StatAttr).
    pub children_by_lower: HashMap<String, (String, StatAttr)>,
    pub known_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetaLookup {
    Hit(StatAttr),
    NotFound,
    Miss,
}

#[derive(Default)]
struct RwMetaCacheInner {
    attrs: HashMap<(u32, String), (StatAttr, Instant)>,
    negatives: HashMap<(u32, String), Instant>,
    dirs: HashMap<(u32, String), (Arc<CachedDirSnapshot>, Instant)>,
    statfs: HashMap<u32, (StatFsInfo, Instant)>,
}

/// Thread-safe, exclusive-mount metadata, negative-lookup, directory-snapshot, and statfs cache.
pub(crate) struct RwMetaCache {
    inner: RwLock<RwMetaCacheInner>,
}

impl RwMetaCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: RwLock::new(RwMetaCacheInner::default()),
        }
    }

    pub(crate) fn lookup(&self, vol_id: u32, rel_path: &str, now: Instant) -> MetaLookup {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let norm = cache_path_key(rel_path);
        let key = (vol_id, norm.clone());
        if let Some((attr, exp)) = g.attrs.get(&key) {
            if now < *exp {
                return MetaLookup::Hit(*attr);
            }
        }
        if let Some(exp) = g.negatives.get(&key) {
            if now < *exp {
                return MetaLookup::NotFound;
            }
        }
        // Check known-complete parent directory snapshot for instant O(1) positive/negative answers.
        if !norm.is_empty() {
            let (parent, child) = split_parent_child(&norm);
            if let Some((snap, exp)) = g.dirs.get(&(vol_id, parent.to_string())) {
                if now < *exp {
                    if let Some((_, attr)) = snap.children_by_lower.get(child) {
                        return MetaLookup::Hit(*attr);
                    }
                    if snap.known_complete && child.is_ascii() {
                        return MetaLookup::NotFound;
                    }
                }
            }
        }
        MetaLookup::Miss
    }

    pub(crate) fn get_dir(
        &self,
        vol_id: u32,
        dir_rel: &str,
        now: Instant,
    ) -> Option<Arc<CachedDirSnapshot>> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let (snap, exp) = g.dirs.get(&(vol_id, cache_path_key(dir_rel)))?;
        if now < *exp && snap.entries_valid {
            Some(Arc::clone(snap))
        } else {
            None
        }
    }

    pub(crate) fn get_dir_membership(
        &self,
        vol_id: u32,
        dir_rel: &str,
        now: Instant,
    ) -> Option<Arc<CachedDirSnapshot>> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let (snap, exp) = g.dirs.get(&(vol_id, cache_path_key(dir_rel)))?;
        if now < *exp {
            Some(Arc::clone(snap))
        } else {
            None
        }
    }

    pub(crate) fn get_statfs(&self, vol_id: u32, now: Instant) -> Option<StatFsInfo> {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let (info, exp) = g.statfs.get(&vol_id)?;
        if now < *exp {
            Some(*info)
        } else {
            None
        }
    }

    pub(crate) fn insert_statfs(&self, vol_id: u32, info: StatFsInfo, now: Instant) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        g.statfs.insert(vol_id, (info, now + STATFS_CACHE_TTL));
    }

    /// Returns `true` when the parent directory of `rel_path` is known to exist and be a directory,
    /// AND `rel_path` itself is known not to exist (via negative cache or complete parent listing).
    pub(crate) fn can_defer_create(&self, vol_id: u32, rel_path: &str, now: Instant) -> bool {
        if rel_path.is_empty() {
            return false;
        }
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let norm = cache_path_key(rel_path);
        let key = (vol_id, norm.clone());
        if let Some((_, exp)) = g.attrs.get(&key) {
            if now < *exp {
                return false;
            }
        }
        let (parent, child) = split_parent_child(&norm);
        let parent_exists = parent.is_empty()
            || g.attrs
                .get(&(vol_id, parent.to_string()))
                .is_some_and(|(a, exp)| {
                    now < *exp && FileKind::from_mode(a.mode) == Some(FileKind::Directory)
                })
            || g.dirs
                .get(&(vol_id, parent.to_string()))
                .is_some_and(|(_, exp)| now < *exp);
        if !parent_exists {
            return false;
        }
        if g.negatives.get(&key).is_some_and(|exp| now < *exp) {
            return true;
        }
        if child.is_ascii() {
            if let Some((snap, exp)) = g.dirs.get(&(vol_id, parent.to_string())) {
                if now < *exp
                    && snap.known_complete
                    && !snap.children_by_lower.contains_key(child)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Marks the parent directory snapshot's `entries` as needing refresh (while preserving
    /// membership/negative-lookup completeness) and updates `children_by_lower` if present.
    fn sync_parent_dir_child_attr(
        g: &mut RwMetaCacheInner,
        vol_id: u32,
        norm_rel: &str,
        attr: StatAttr,
        now: Instant,
    ) {
        if norm_rel.is_empty() {
            return;
        }
        let (parent, child) = split_parent_child(norm_rel);
        if let Some((snap_arc, exp)) = g.dirs.get_mut(&(vol_id, parent.to_string())) {
            if now < *exp {
                let snap = Arc::make_mut(snap_arc);
                snap.entries_valid = false;
                if let Some((disp, existing_attr)) = snap.children_by_lower.get_mut(child) {
                    *existing_attr = attr;
                    let disp_lower = cache_path_key(disp);
                    if disp_lower != child {
                        if let Some((_, disp_attr)) = snap.children_by_lower.get_mut(&disp_lower) {
                            *disp_attr = attr;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn insert_attr(&self, vol_id: u32, rel_path: &str, attr: StatAttr, now: Instant) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.attrs.len() >= MAX_ATTR_CACHE_ENTRIES {
            g.attrs.retain(|_, (_, exp)| now < *exp);
            if g.attrs.len() >= MAX_ATTR_CACHE_ENTRIES {
                g.attrs.clear();
            }
        }
        let norm = cache_path_key(rel_path);
        let key = (vol_id, norm.clone());
        let changed = g
            .attrs
            .get(&key)
            .map(|(old, _)| {
                old.size != attr.size
                    || old.mtime_sec != attr.mtime_sec
                    || old.mtime_nsec != attr.mtime_nsec
                    || old.mode != attr.mode
                    || old.ino != attr.ino
            })
            .unwrap_or(false);
        g.negatives.remove(&key);
        g.attrs.insert(key, (attr, now + ATTR_CACHE_TTL));
        if changed {
            Self::sync_parent_dir_child_attr(&mut g, vol_id, &norm, attr, now);
        }
    }

    pub(crate) fn insert_negative(&self, vol_id: u32, rel_path: &str, now: Instant) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = (vol_id, cache_path_key(rel_path));
        g.attrs.remove(&key);
        // Guard against NFC/NFD normalization mismatches on macOS APFS/HFS+: never store
        // non-ASCII negative entries so decomposed/precomposed lookups always consult the guest.
        if !rel_path.is_ascii() {
            return;
        }
        if g.negatives.len() >= MAX_NEG_CACHE_ENTRIES {
            g.negatives.retain(|_, exp| now < *exp);
            if g.negatives.len() >= MAX_NEG_CACHE_ENTRIES {
                g.negatives.clear();
            }
        }
        g.negatives.insert(key, now + NEGATIVE_CACHE_TTL);
    }

    pub(crate) fn insert_dir_snapshot(
        &self,
        vol_id: u32,
        dir_rel: &str,
        snap: Arc<CachedDirSnapshot>,
        raw_children: &[(String, StatAttr)],
        now: Instant,
    ) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.dirs.len() >= MAX_DIR_CACHE_ENTRIES {
            g.dirs.retain(|_, (_, exp)| now < *exp);
            if g.dirs.len() >= MAX_DIR_CACHE_ENTRIES {
                g.dirs.clear();
            }
        }
        let norm_dir = cache_path_key(dir_rel);
        let attr_exp = now + ATTR_CACHE_TTL;
        if g.attrs.len() + raw_children.len() < MAX_ATTR_CACHE_ENTRIES {
            for (child_name, attr) in raw_children {
                let child_norm = cache_path_key(child_name);
                let child_rel = if norm_dir.is_empty() {
                    child_norm
                } else {
                    format!("{norm_dir}/{child_norm}")
                };
                let key = (vol_id, child_rel);
                g.negatives.remove(&key);
                g.attrs.insert(key, (*attr, attr_exp));
            }
        }
        g.dirs.insert((vol_id, norm_dir), (snap, now + DIR_CACHE_TTL));
    }

    pub(crate) fn on_create(&self, vol_id: u32, rel_path: &str, attr: StatAttr, now: Instant) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.attrs.len() >= MAX_ATTR_CACHE_ENTRIES {
            g.attrs.retain(|_, (_, exp)| now < *exp);
            if g.attrs.len() >= MAX_ATTR_CACHE_ENTRIES {
                g.attrs.clear();
            }
        }
        let norm = cache_path_key(rel_path);
        let key = (vol_id, norm);
        g.negatives.remove(&key);
        g.attrs.insert(key, (attr, now + ATTR_CACHE_TTL));
        let (parent, child) = split_parent_child(rel_path);
        let norm_parent = cache_path_key(parent);
        // Preserve known-complete parent directory membership across file creation loops so
        // subsequent `GetSecurityByName` probes for new sibling files resolve negative in 0 RTT!
        if let Some((snap_arc, exp)) = g.dirs.get_mut(&(vol_id, norm_parent.clone())) {
            if now < *exp && snap_arc.known_complete {
                let snap = Arc::make_mut(snap_arc);
                snap.entries_valid = false;
                let disp = sanitize_windows_name(child);
                snap.children_by_lower
                    .insert(cache_path_key(child), (disp.clone(), attr));
                let disp_lower = cache_path_key(&disp);
                snap.children_by_lower
                    .entry(disp_lower)
                    .or_insert((disp, attr));
                *exp = now + DIR_CACHE_TTL;
            } else {
                g.dirs.remove(&(vol_id, norm_parent));
            }
        }
    }

    /// Registers a newly created empty directory as `known_complete: true` so immediate
    /// small-file creation bursts inside it hit 0-RTT negative lookups and deferred batch creation.
    pub(crate) fn on_mkdir(&self, vol_id: u32, rel_path: &str, attr: StatAttr, now: Instant) {
        self.on_create(vol_id, rel_path, attr, now);
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if g.dirs.len() >= MAX_DIR_CACHE_ENTRIES {
            g.dirs.retain(|_, (_, exp)| now < *exp);
            if g.dirs.len() >= MAX_DIR_CACHE_ENTRIES {
                g.dirs.clear();
            }
        }
        let snap = Arc::new(CachedDirSnapshot {
            entries: Vec::new(),
            marker_index: HashMap::new(),
            entries_valid: false,
            children_by_lower: HashMap::new(),
            known_complete: true,
        });
        g.dirs
            .insert((vol_id, cache_path_key(rel_path)), (snap, now + DIR_CACHE_TTL));
    }

    pub(crate) fn on_remove(&self, vol_id: u32, rel_path: &str, is_dir: bool, now: Instant) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let norm = cache_path_key(rel_path);
        let key = (vol_id, norm.clone());
        g.attrs.remove(&key);
        if rel_path.is_ascii() {
            g.negatives.insert(key, now + NEGATIVE_CACHE_TTL);
        } else {
            g.negatives.remove(&key);
        }
        let (parent, _) = split_parent_child(&norm);
        g.dirs.remove(&(vol_id, parent.to_string()));
        if is_dir {
            let prefix = format!("{norm}/");
            g.dirs.remove(&(vol_id, norm));
            g.dirs
                .retain(|(v, p), _| *v != vol_id || !p.starts_with(&prefix));
            g.attrs
                .retain(|(v, p), _| *v != vol_id || !p.starts_with(&prefix));
        }
    }

    pub(crate) fn on_rename(
        &self,
        vol_id: u32,
        old_rel: &str,
        new_rel: &str,
        is_dir: bool,
        now: Instant,
    ) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let old_norm = cache_path_key(old_rel);
        let new_norm = cache_path_key(new_rel);
        let (old_parent, _) = split_parent_child(&old_norm);
        let (new_parent, _) = split_parent_child(&new_norm);
        g.dirs.remove(&(vol_id, old_parent.to_string()));
        g.dirs.remove(&(vol_id, new_parent.to_string()));
        if is_dir {
            g.dirs.retain(|(v, _), _| *v != vol_id);
            g.attrs.retain(|(v, _), _| *v != vol_id);
            g.negatives.retain(|(v, _), _| *v != vol_id);
        } else {
            let old_key = (vol_id, old_norm);
            let new_key = (vol_id, new_norm);
            if old_key == new_key {
                // Case-only rename on case-insensitive volume: keep attr and clear any negative entry.
                g.negatives.remove(&new_key);
            } else {
                let moved = g.attrs.remove(&old_key);
                if old_rel.is_ascii() {
                    g.negatives.insert(old_key, now + NEGATIVE_CACHE_TTL);
                } else {
                    g.negatives.remove(&old_key);
                }
                g.negatives.remove(&new_key);
                if let Some((attr, _)) = moved {
                    g.attrs.insert(new_key, (attr, now + ATTR_CACHE_TTL));
                } else {
                    g.attrs.remove(&new_key);
                }
            }
        }
    }

    pub(crate) fn on_write_update(
        &self,
        vol_id: u32,
        rel_path: &str,
        new_size: u64,
        mtime_sec: i64,
        now: Instant,
    ) {
        let mut g = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let norm = cache_path_key(rel_path);
        let updated = if let Some((attr, exp)) = g.attrs.get_mut(&(vol_id, norm.clone())) {
            if new_size > attr.size {
                attr.size = new_size;
                attr.blocks = new_size.div_ceil(512);
            }
            attr.mtime_sec = mtime_sec;
            attr.mtime_nsec = 0;
            attr.ctime_sec = mtime_sec;
            attr.ctime_nsec = 0;
            *exp = now + ATTR_CACHE_TTL;
            Some(*attr)
        } else {
            None
        };
        if let Some(attr) = updated {
            Self::sync_parent_dir_child_attr(&mut g, vol_id, &norm, attr, now);
        } else if !norm.is_empty() {
            let (parent, _) = split_parent_child(&norm);
            if let Some((snap_arc, exp)) = g.dirs.get_mut(&(vol_id, parent.to_string())) {
                if now < *exp {
                    Arc::make_mut(snap_arc).entries_valid = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymacfs_proto::ProtoError;
    use std::io;

    fn sample_stat_attr(ino: u64, mode: u32, size: u64) -> StatAttr {
        StatAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime_sec: 1_700_000_001,
            atime_nsec: 100,
            mtime_sec: 1_700_000_002,
            mtime_nsec: 200,
            ctime_sec: 1_700_000_003,
            ctime_nsec: 300,
            crtime_sec: 1_700_000_000,
            crtime_nsec: 0,
            mode,
            nlink: 1,
            uid: 501,
            gid: 20,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn sample_ro_attr(ino: u64, kind: RoFileKind, size: u64) -> RoAttr {
        RoAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: 1_700_000_001,
            atime_nsec: 0,
            mtime: 1_700_000_002,
            mtime_nsec: 0,
            ctime: 1_700_000_003,
            ctime_nsec: 0,
            crtime: 1_700_000_000,
            crtime_nsec: 0,
            mode: if kind == RoFileKind::Directory {
                0o040_755
            } else {
                0o100_644
            },
            nlink: 1,
            uid: 501,
            gid: 20,
            blksize: 4096,
            kind,
        }
    }

    fn make_dir_snapshot(names: &[&str], attrs: &[StatAttr]) -> Arc<CachedDirSnapshot> {
        let mut entries = Vec::with_capacity(names.len());
        let mut children_by_lower = HashMap::with_capacity(names.len());
        for (name, attr) in names.iter().zip(attrs.iter()) {
            let disp = sanitize_windows_name(name);
            let name_u16: Vec<u16> = disp.encode_utf16().collect();
            entries.push(CachedWinDirEntry {
                name_u16,
                file_info: stat_attr_to_file_info(attr, false, true),
            });
            children_by_lower.insert(cache_path_key(name), (disp.clone(), *attr));
            let disp_lower = cache_path_key(&disp);
            children_by_lower.entry(disp_lower).or_insert((disp, *attr));
        }
        let marker_index = build_marker_index(&entries);
        Arc::new(CachedDirSnapshot {
            entries,
            marker_index,
            entries_valid: true,
            children_by_lower,
            known_complete: true,
        })
    }

    #[test]
    fn meta_cache_rename_and_remove_are_case_insensitive() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let dir_attr = sample_stat_attr(10, 0o040_755, 0);
        let file_attr = sample_stat_attr(11, 0o100_644, 16);

        cache.on_mkdir(1, "ren_diag", dir_attr, now);
        cache.on_create(1, "ren_diag/before.txt", file_attr, now);
        cache.insert_negative(1, "ren_diag/after.txt", now);

        // WinFsp uppercases normalized path components in Rename callbacks.
        cache.on_rename(1, "REN_DIAG/BEFORE.TXT", "REN_DIAG/after.txt", false, now);

        assert_eq!(cache.lookup(1, "ren_diag/before.txt", now), MetaLookup::NotFound);
        assert!(matches!(
            cache.lookup(1, "ren_diag/after.txt", now),
            MetaLookup::Hit(a) if a.ino == 11
        ));

        // Case-only rename must keep the entry visible rather than marking it negative.
        cache.on_rename(1, "REN_DIAG/AFTER.TXT", "REN_DIAG/After.txt", false, now);
        assert!(matches!(
            cache.lookup(1, "ren_diag/after.txt", now),
            MetaLookup::Hit(a) if a.ino == 11
        ));

        // Uppercase remove clears lowercase entry immediately.
        cache.on_remove(1, "REN_DIAG/AFTER.TXT", false, now);
        assert_eq!(cache.lookup(1, "ren_diag/after.txt", now), MetaLookup::NotFound);
    }

    #[test]
    fn meta_cache_write_update_and_attr_change_invalidate_dir_entries() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let a1 = sample_stat_attr(20, 0o100_644, 100);
        let a2 = sample_stat_attr(21, 0o100_644, 200);
        let snap = make_dir_snapshot(&["alpha.bin", "beta.bin"], &[a1, a2]);
        cache.insert_dir_snapshot(
            1,
            "work",
            snap,
            &[("alpha.bin".into(), a1), ("beta.bin".into(), a2)],
            now,
        );
        assert!(cache.get_dir(1, "work", now).is_some());

        // Writing past EOF must invalidate `entries_valid` so `ReadDirectory` refreshes
        // instead of serving stale `FileSize` / `LastWriteTime`, while keeping membership valid.
        cache.on_write_update(1, "WORK/ALPHA.BIN", 8192, 1_700_009_999, now);
        assert!(cache.get_dir(1, "work", now).is_none());
        let mem = cache.get_dir_membership(1, "work", now).expect("membership kept");
        assert!(mem.known_complete);
        assert_eq!(mem.children_by_lower["alpha.bin"].1.size, 8192);
        assert!(matches!(
            cache.lookup(1, "work/alpha.bin", now),
            MetaLookup::Hit(a) if a.size == 8192 && a.mtime_sec == 1_700_009_999
        ));

        // Re-populate snapshot, then test `insert_attr` (e.g. truncate via SetFileSize).
        let snap2 = make_dir_snapshot(&["alpha.bin", "beta.bin"], &[a1, a2]);
        cache.insert_dir_snapshot(
            1,
            "work",
            snap2,
            &[("alpha.bin".into(), a1), ("beta.bin".into(), a2)],
            now,
        );
        assert!(cache.get_dir(1, "work", now).is_some());

        let mut truncated = a2;
        truncated.size = 0;
        cache.insert_attr(1, "work/beta.bin", truncated, now);
        assert!(cache.get_dir(1, "work", now).is_none());
        assert!(matches!(
            cache.lookup(1, "work/beta.bin", now),
            MetaLookup::Hit(a) if a.size == 0
        ));
    }

    #[test]
    fn meta_cache_non_ascii_negative_guard_avoids_nfc_nfd_false_negatives() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let dir_attr = sample_stat_attr(30, 0o040_755, 0);
        cache.on_mkdir(1, "docs", dir_attr, now);

        // Non-ASCII negative insert must NOT populate `negatives` (must remain Miss).
        cache.insert_negative(1, "docs/café.txt", now);
        assert_eq!(cache.lookup(1, "docs/café.txt", now), MetaLookup::Miss);
        assert!(!cache.can_defer_create(1, "docs/café.txt", now));

        // ASCII negative lookup inside a known-complete empty dir resolves in 0 RTT.
        assert_eq!(cache.lookup(1, "docs/ascii.txt", now), MetaLookup::NotFound);
        assert!(cache.can_defer_create(1, "docs/ascii.txt", now));

        // Positive non-ASCII attr still caches cleanly and clears on remove.
        let unicode_attr = sample_stat_attr(31, 0o100_644, 42);
        cache.insert_attr(1, "docs/café.txt", unicode_attr, now);
        assert!(matches!(
            cache.lookup(1, "docs/CAFÉ.TXT", now),
            MetaLookup::Hit(a) if a.ino == 31
        ));
        cache.on_remove(1, "docs/café.txt", false, now);
        assert_eq!(cache.lookup(1, "docs/café.txt", now), MetaLookup::Miss);
    }

    #[test]
    fn meta_cache_dir_remove_and_rename_cascade_and_ttl_expiry() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let dir_attr = sample_stat_attr(40, 0o040_755, 0);
        let child_attr = sample_stat_attr(41, 0o100_644, 12);
        let other_vol_attr = sample_stat_attr(42, 0o100_644, 99);

        cache.on_mkdir(1, "tree", dir_attr, now);
        cache.on_create(1, "tree/leaf.txt", child_attr, now);
        cache.insert_attr(2, "tree/leaf.txt", other_vol_attr, now);

        // Removing dir cascades to descendants on vol 1, leaving vol 2 untouched.
        cache.on_remove(1, "TREE", true, now);
        assert_eq!(cache.lookup(1, "tree", now), MetaLookup::NotFound);
        assert_eq!(cache.lookup(1, "tree/leaf.txt", now), MetaLookup::Miss);
        assert!(matches!(
            cache.lookup(2, "tree/leaf.txt", now),
            MetaLookup::Hit(a) if a.ino == 42
        ));

        // TTL expiry makes hits expire cleanly.
        let expired = now + ATTR_CACHE_TTL + Duration::from_secs(1);
        assert_eq!(cache.lookup(2, "tree/leaf.txt", expired), MetaLookup::Miss);
        assert_eq!(cache.lookup(1, "tree", expired), MetaLookup::Miss);

        // Directory rename flushes vol 1 entries while preserving vol 2.
        cache.on_mkdir(1, "src", dir_attr, now);
        cache.on_create(1, "src/item.txt", child_attr, now);
        cache.on_rename(1, "src", "dst", true, now);
        assert_eq!(cache.lookup(1, "src/item.txt", now), MetaLookup::Miss);
        assert!(matches!(
            cache.lookup(2, "tree/leaf.txt", now),
            MetaLookup::Hit(a) if a.ino == 42
        ));
    }

    #[test]
    fn meta_cache_can_defer_create_rules() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let dir_attr = sample_stat_attr(50, 0o040_755, 0);
        let file_attr = sample_stat_attr(51, 0o100_644, 5);

        // Empty path cannot be deferred.
        assert!(!cache.can_defer_create(1, "", now));
        // Unknown parent cannot be deferred.
        assert!(!cache.can_defer_create(1, "unknown/a.txt", now));
        // Root parent exists implicitly; negative entry allows defer.
        cache.insert_negative(1, "top.txt", now);
        assert!(cache.can_defer_create(1, "top.txt", now));
        // Existing file blocks defer.
        cache.on_create(1, "top.txt", file_attr, now);
        assert!(!cache.can_defer_create(1, "top.txt", now));
        // Known-complete directory allows defer for absent ASCII siblings, rejects existing.
        cache.on_mkdir(1, "batch", dir_attr, now);
        assert!(cache.can_defer_create(1, "batch/f1.txt", now));
        cache.on_create(1, "batch/f1.txt", file_attr, now);
        assert!(!cache.can_defer_create(1, "batch/f1.txt", now));
        assert!(cache.can_defer_create(1, "batch/f2.txt", now));
    }

    #[test]
    fn directory_marker_pagination_covers_500_entries_without_duplicates_or_gaps() {
        // Simulate WinFsp multi-page ReadDirectory with small page size (e.g. 17 entries/page)
        // including ".", "..", PUA-sanitized names, and Unicode names.
        let mut names = vec![".".to_string(), "..".to_string()];
        names.push("a:b*c?.txt".to_string());
        names.push("café_文档.txt".to_string());
        for i in 0..500 {
            names.push(format!("file_{i:04}.dat"));
        }
        let entries: Vec<CachedWinDirEntry> = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let disp = if n == "." || n == ".." {
                    n.clone()
                } else {
                    sanitize_windows_name(n)
                };
                CachedWinDirEntry {
                    name_u16: disp.encode_utf16().collect(),
                    file_info: stat_attr_to_file_info(
                        &sample_stat_attr(100 + i as u64, 0o100_644, i as u64),
                        false,
                        true,
                    ),
                }
            })
            .collect();
        let marker_index = build_marker_index(&entries);

        // Exact marker pagination across entire directory.
        let page_size = 17usize;
        let mut collected: Vec<Vec<u16>> = Vec::new();
        let mut marker: Option<Vec<u16>> = None;
        loop {
            let start = resolve_marker_start_idx(&entries, &marker_index, marker.as_deref());
            if start >= entries.len() {
                break;
            }
            let end = (start + page_size).min(entries.len());
            for e in &entries[start..end] {
                collected.push(e.name_u16.clone());
            }
            marker = Some(entries[end - 1].name_u16.clone());
        }
        assert_eq!(collected.len(), entries.len());
        for (got, expected) in collected.iter().zip(entries.iter()) {
            assert_eq!(got, &expected.name_u16);
        }

        // Case-insensitive fallback when WinFsp uppercases marker string (ASCII & Unicode).
        let upper_ascii: Vec<u16> = "FILE_0042.DAT".encode_utf16().collect();
        let idx_after = resolve_marker_start_idx(&entries, &marker_index, Some(&upper_ascii));
        assert_eq!(
            String::from_utf16_lossy(&entries[idx_after].name_u16),
            "file_0043.dat"
        );

        let upper_unicode: Vec<u16> = "CAFÉ_文档.TXT".encode_utf16().collect();
        let idx_uni = resolve_marker_start_idx(&entries, &marker_index, Some(&upper_unicode));
        assert_eq!(
            String::from_utf16_lossy(&entries[idx_uni].name_u16),
            "file_0000.dat"
        );

        // Unknown marker terminates cleanly at EOF.
        let unknown: Vec<u16> = "does_not_exist.bin".encode_utf16().collect();
        assert_eq!(
            resolve_marker_start_idx(&entries, &marker_index, Some(&unknown)),
            entries.len()
        );
    }

    #[test]
    fn path_drive_serial_and_case_only_rename_helpers() {
        assert_eq!(split_parent_child("a/b/c.txt"), ("a/b", "c.txt"));
        assert_eq!(split_parent_child("top.txt"), ("", "top.txt"));
        assert_eq!(split_parent_child(""), ("", ""));

        assert!(is_case_only_rename("Dir/File.TXT", "dir/file.txt"));
        assert!(is_case_only_rename("Café/Über.txt", "café/über.txt"));
        assert!(!is_case_only_rename("dir/a.txt", "dir/b.txt"));

        assert_eq!(parse_drive_letter_spec("m:"), Some("M:".to_string()));
        assert_eq!(parse_drive_letter_spec(" Z:\\ "), Some("Z:".to_string()));
        assert_eq!(parse_drive_letter_spec("d:/"), Some("D:".to_string()));
        assert_eq!(parse_drive_letter_spec("1:"), None);
        assert_eq!(parse_drive_letter_spec("C:\\mnt\\mac"), None);
        assert_eq!(parse_drive_letter_spec("M"), None);
        assert_eq!(parse_drive_letter_spec(""), None);

        let s1 = compute_volume_serial_from_uuid(Some("12345678-1234-1234-1234-1234567890AB"));
        let s2 = compute_volume_serial_from_uuid(Some("12345678-1234-1234-1234-1234567890AB"));
        assert_ne!(s1, 0);
        assert_eq!(s1, s2);
        assert_eq!(compute_volume_serial_from_uuid(None), 0x414D_4653);
        assert_eq!(compute_volume_serial_from_uuid(Some("")), 0x414D_4653);
    }

    #[test]
    fn file_info_attributes_and_filetime_sentinels() {
        // RO directory and file
        let ro_dir = sample_ro_attr(1, RoFileKind::Directory, 4096);
        let ro_dir_info = ro_attr_to_file_info(&ro_dir);
        assert_eq!(
            ro_dir_info.FileAttributes,
            WIN_FILE_ATTRIBUTE_DIRECTORY | WIN_FILE_ATTRIBUTE_READONLY
        );
        assert_eq!(ro_dir_info.FileSize, 0);
        assert_eq!(ro_dir_info.AllocationSize, 0);

        let ro_file = sample_ro_attr(2, RoFileKind::RegularFile, 5000);
        let ro_file_info = ro_attr_to_file_info(&ro_file);
        assert_eq!(ro_file_info.FileAttributes, WIN_FILE_ATTRIBUTE_READONLY);
        assert_eq!(ro_file_info.FileSize, 5000);
        assert_eq!(ro_file_info.AllocationSize, 8192);

        // RW StatAttr: writable, chmod 0444 (respected vs ignored), RO volume, crtime fallback
        let mut rw_file = sample_stat_attr(3, 0o100_444, 1);
        rw_file.crtime_sec = 0;
        rw_file.crtime_nsec = 0;
        let fi_respect = stat_attr_to_file_info(&rw_file, false, false);
        assert_eq!(
            fi_respect.FileAttributes,
            WIN_FILE_ATTRIBUTE_ARCHIVE | WIN_FILE_ATTRIBUTE_READONLY
        );
        assert_eq!(fi_respect.AllocationSize, 4096);
        assert_eq!(fi_respect.CreationTime, fi_respect.LastWriteTime);

        let fi_ignore = stat_attr_to_file_info(&rw_file, false, true);
        assert_eq!(fi_ignore.FileAttributes, WIN_FILE_ATTRIBUTE_ARCHIVE);

        let fi_ro_vol = stat_attr_to_file_info(&rw_file, true, true);
        assert_eq!(fi_ro_vol.FileAttributes, WIN_FILE_ATTRIBUTE_READONLY);

        // SetBasicInfo FILETIME sentinels
        assert!(!is_valid_set_filetime(0));
        assert!(!is_valid_set_filetime(u64::MAX));
        assert!(!is_valid_set_filetime(u64::MAX - 1));
        assert!(is_valid_set_filetime(unix_to_filetime(1_700_000_000, 0)));
    }

    #[test]
    fn rpc_error_mapping_and_security_descriptor_copy() {
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::RemoteErrno {
                opcode: anymacfs_proto::Opcode::Rename,
                errno: 18,
                message: None,
            }),
            STATUS_NOT_SAME_DEVICE
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::RemoteErrno {
                opcode: anymacfs_proto::Opcode::Lookup,
                errno: 116,
                message: None,
            }),
            STATUS_OBJECT_NAME_NOT_FOUND
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "denied"
            ))),
            STATUS_ACCESS_DENIED
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exists"
            ))),
            STATUS_OBJECT_NAME_COLLISION
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bad"
            ))),
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::AuthFailed {
                role: anymacfs_proto::control::ChannelRole::Read,
                reason: "bad token".into(),
            }),
            STATUS_ACCESS_DENIED
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::Proto(ProtoError::InvalidMagic(0))),
            STATUS_IO_DEVICE_ERROR
        );
        assert_eq!(
            rpc_error_to_ntstatus(&RpcError::Aborted("closed".into())),
            STATUS_UNSUCCESSFUL
        );

        // Fallback SD header invariants (Revision=1, Control=0x9004 self-relative protected DACL).
        assert_eq!(FALLBACK_SELF_RELATIVE_SD.len(), 80);
        assert_eq!(FALLBACK_SELF_RELATIVE_SD[0], 0x01);
        assert_eq!(
            u16::from_le_bytes([FALLBACK_SELF_RELATIVE_SD[2], FALLBACK_SELF_RELATIVE_SD[3]]),
            0x9004
        );

        // Size probe -> STATUS_BUFFER_OVERFLOW + required size.
        let mut sz = 0usize;
        assert_eq!(
            copy_sd_bytes(&FALLBACK_SELF_RELATIVE_SD, None, &mut sz),
            STATUS_BUFFER_OVERFLOW
        );
        assert_eq!(sz, 80);

        // Exact buffer -> STATUS_SUCCESS + identical bytes.
        let mut buf = vec![0u8; 80];
        let mut out_sz = buf.len();
        assert_eq!(
            copy_sd_bytes(&FALLBACK_SELF_RELATIVE_SD, Some(&mut buf), &mut out_sz),
            STATUS_SUCCESS
        );
        assert_eq!(out_sz, 80);
        assert_eq!(&buf[..], &FALLBACK_SELF_RELATIVE_SD[..]);
    }
}
