// SPDX-License-Identifier: Apache-2.0

//! Cross-platform WinFsp core logic shared by `winfsp::ro` and `winfsp::rw`.
//!
//! Keeping metadata caching, UTF-16 directory marker pagination, attribute/error
//! conversion, path normalization, drive-letter parsing, and security descriptor
//! serialization in an OS-independent module ensures the exact logic that runs on
//! Windows is continuously unit-tested on Linux as well.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anymacfs_proto::fs::{FileKind, StatAttr, StatFsInfo};
use anymacfs_ro::{RoAttr, RoFileKind};

use crate::net::pool::RpcError;
use crate::winfsp::ffi::FSP_FSCTL_FILE_INFO;
use crate::winfsp::util::{
    posix_errno_to_ntstatus, sanitize_windows_name, unix_to_filetime, unsanitize_windows_name,
    NTSTATUS, STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW, STATUS_INVALID_PARAMETER,
    STATUS_IO_DEVICE_ERROR, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_SUCCESS, STATUS_UNSUCCESSFUL,
};

/// Allocation unit size advertised to Windows (4 KiB).
pub(crate) const ALLOCATION_UNIT: u64 = 4096;

static NEXT_ACTIVE_HANDLE_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MOUNT_HANDLES: OnceLock<Mutex<HashMap<String, HashMap<u64, u32>>>> = OnceLock::new();

fn active_mount_handles() -> &'static Mutex<HashMap<String, HashMap<u64, u32>>> {
    ACTIVE_MOUNT_HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Normalizes a Windows mount point (drive letter or directory path) into a canonical
/// case-insensitive registry key so `M:`, `M:\`, `\\?\M:\`, and `C:\Users\...\Disk\`
/// all resolve to the same entry.
pub(crate) fn normalize_mount_registry_key(mount_point: &Path) -> String {
    let raw = mount_point.to_string_lossy();
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .unwrap_or(trimmed)
        .replace('/', "\\");
    let mut s = stripped.to_ascii_lowercase();
    while s.len() > 2 && s.ends_with('\\') {
        s.pop();
    }
    if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        s.push('\\');
    }
    s
}

/// RAII handle guard tracking an open external-process file/directory handle on a mounted
/// WinFsp filesystem. Dropping the guard automatically unregisters the handle.
#[derive(Debug)]
pub(crate) struct ActiveMountHandleGuard {
    mount_key: String,
    handle_id: u64,
}

impl Drop for ActiveMountHandleGuard {
    fn drop(&mut self) {
        let mut map = active_mount_handles()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let remove_mount = if let Some(entries) = map.get_mut(&self.mount_key) {
            entries.remove(&self.handle_id);
            entries.is_empty()
        } else {
            false
        };
        if remove_mount {
            map.remove(&self.mount_key);
        }
    }
}

/// Registers an active open handle for `pid` on `mount_key`. Ignores PID 0 and the current
/// process's own PID so internal health/stat probes never trigger false busy reports.
pub(crate) fn register_active_mount_handle(
    mount_key: &str,
    pid: u32,
) -> Option<ActiveMountHandleGuard> {
    if mount_key.is_empty() || pid == 0 || pid == std::process::id() {
        return None;
    }
    let handle_id = NEXT_ACTIVE_HANDLE_ID.fetch_add(1, Ordering::Relaxed);
    let mut map = active_mount_handles()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.entry(mount_key.to_string())
        .or_default()
        .insert(handle_id, pid);
    Some(ActiveMountHandleGuard {
        mount_key: mount_key.to_string(),
        handle_id,
    })
}

/// Returns sorted unique external PIDs currently holding open WinFsp handles under `mount_point`.
pub(crate) fn list_active_mount_pids(mount_point: &Path) -> Vec<u32> {
    let key = normalize_mount_registry_key(mount_point);
    if key.is_empty() {
        return Vec::new();
    }
    let self_pid = std::process::id();
    let map = active_mount_handles()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(entries) = map.get(&key) else {
        return Vec::new();
    };
    let mut pids: Vec<u32> = entries
        .values()
        .copied()
        .filter(|&pid| pid != 0 && pid != self_pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Clears any remaining handle tracking entries for `mount_point` after unmount teardown.
pub(crate) fn clear_active_mount_handles(mount_point: &Path) {
    let key = normalize_mount_registry_key(mount_point);
    if !key.is_empty() {
        active_mount_handles()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
}
/// Max UTF-16 code units copied into `FSP_FSCTL_DIR_INFO::FileNameBuf`.
pub(crate) const MAX_WIN_COMPONENT_WCHARS: usize = 255;
/// Maximum symlink traversal depth before falling back to read-only link target text.
pub(crate) const MAX_SYMLINK_DEPTH: usize = 8;

/// Windows `FILE_ATTRIBUTE_READONLY` (`0x0000_0001`).
pub(crate) const WIN_FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// Windows `FILE_ATTRIBUTE_HIDDEN` (`0x0000_0002`).
pub(crate) const WIN_FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
/// Windows `FILE_ATTRIBUTE_DIRECTORY` (`0x0000_0010`).
pub(crate) const WIN_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// Windows `FILE_ATTRIBUTE_ARCHIVE` (`0x0000_0020`).
pub(crate) const WIN_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
/// Darwin/BSD `UF_HIDDEN` (`0x0000_8000`) in `st_flags`.
pub(crate) const DARWIN_UF_HIDDEN: u32 = 0x0000_8000;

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
    let mut win_attrs = if is_dir {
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
    };
    if (attr.flags & DARWIN_UF_HIDDEN) != 0 {
        win_attrs |= WIN_FILE_ATTRIBUTE_HIDDEN;
    }
    win_attrs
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

// ============================================================================
// Cross-platform deferred-create ownership, explicit mtime, and symlink helpers
// ============================================================================

/// Open guest file handle tracked inside an open WinFsp R/W handle context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenGuestHandle {
    pub vol_id: u32,
    pub fh: u64,
    pub writable: bool,
}

/// State of a deferred small-file create (`cb_create` -> `cb_write(<=64KiB)` -> `cb_cleanup`/`cb_close`).
pub(crate) enum PendingCreateState {
    Pending {
        vol_id: u32,
        rel_path: String,
        mode: u32,
        buf: Vec<u8>,
        mtime_sec: i64,
    },
    /// Materialized into a real open guest handle. `Option` guarantees single ownership transfer
    /// into the owning `RwFileContext::open_handle` (no guest FD leak on external materialization
    /// and no double-release).
    Materialized(Option<OpenGuestHandle>),
    Submitted,
    Discarded,
}

pub(crate) struct PendingCreateSlot {
    pub state: Mutex<PendingCreateState>,
}

impl PendingCreateSlot {
    pub(crate) fn new_pending(
        vol_id: u32,
        rel_path: String,
        mode: u32,
        mtime_sec: i64,
    ) -> Self {
        Self {
            state: Mutex::new(PendingCreateState::Pending {
                vol_id,
                rel_path,
                mode,
                buf: Vec::new(),
                mtime_sec,
            }),
        }
    }

    /// Takes ownership of a materialized guest handle out of this slot at most once.
    ///
    /// Returns `Some(handle)` on the first claim after external or internal materialization,
    /// and `None` if already claimed or not in `Materialized` state.
    pub(crate) fn take_materialized_handle(&self) -> Option<OpenGuestHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let PendingCreateState::Materialized(ref mut opt) = *st {
            opt.take()
        } else {
            None
        }
    }
}

/// Tracks an explicit `SetBasicInfo(LastWriteTime)` timestamp on an open handle so fused
/// `OP_WRITE_CLOSE` / `OP_BATCH_CREATE_WRITE_CLOSE` and Windows paging I/O (`ConstrainedIo`)
/// never clobber the caller-requested `mtime` with `now()`.
#[derive(Debug, Default)]
pub(crate) struct ExplicitMtimeTracker {
    explicit: Mutex<Option<(i64, u32)>>,
    dirty_since_set: AtomicBool,
}

impl ExplicitMtimeTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records an explicit `LastWriteTime` requested by `SetBasicInfo`.
    pub(crate) fn set(&self, sec: i64, nsec: u32) {
        *self.explicit.lock().unwrap_or_else(|e| e.into_inner()) = Some((sec, nsec));
        self.dirty_since_set.store(false, Ordering::Release);
    }

    /// Returns the currently active explicit `(mtime_sec, mtime_nsec)`, if any.
    pub(crate) fn get(&self) -> Option<(i64, u32)> {
        *self.explicit.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clears any explicit mtime (e.g. on `Overwrite` or normal non-paging writes).
    pub(crate) fn clear(&self) {
        *self.explicit.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.dirty_since_set.store(false, Ordering::Release);
    }

    /// Updates state when a `Write` callback runs on this handle:
    /// - Normal writes (`constrained_io == false`) supersede any earlier `SetBasicInfo(mtime)`.
    /// - Windows Cache Manager paging writes (`constrained_io == true`) preserve the explicit
    ///   `mtime` and flag that the guest FD's `mtime` must be re-applied on close.
    pub(crate) fn on_write(&self, constrained_io: bool) {
        if !constrained_io {
            self.clear();
        } else if self.get().is_some() {
            self.dirty_since_set.store(true, Ordering::Release);
        }
    }

    /// Resolves `(mtime_sec, mtime_nsec)` for fused `OP_WRITE_CLOSE` / `OP_BATCH_CREATE_WRITE_CLOSE`.
    pub(crate) fn resolve_close_mtime(&self, fallback_secs: i64) -> (i64, u32) {
        self.get().unwrap_or((fallback_secs, 0))
    }

    /// If a paging write dirtied the guest FD after `SetBasicInfo`, returns the explicit
    /// `(mtime_sec, mtime_nsec)` to re-apply at close time and clears the dirty flag.
    pub(crate) fn take_reapply_mtime(&self) -> Option<(i64, u32)> {
        if self.dirty_since_set.swap(false, Ordering::AcqRel) {
            self.get()
        } else {
            None
        }
    }
}

/// Resolves a POSIX symlink target `raw_target` relative to `link_rel_path` inside a volume.
///
/// Returns `Some(normalized_rel_path)` (`""` for the volume root) when the target stays inside
/// the volume, or `None` if `raw_target` is empty, escapes the volume root via `..`, or is an
/// absolute path when `allow_abs_from_vol_root` is `false`.
pub(crate) fn resolve_posix_symlink_target(
    link_rel_path: &str,
    raw_target: &str,
    allow_abs_from_vol_root: bool,
) -> Option<String> {
    if raw_target.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    if raw_target.starts_with('/') {
        if !allow_abs_from_vol_root {
            return None;
        }
    } else {
        let (parent, _) = split_parent_child(link_rel_path);
        if !parent.is_empty() {
            parts.extend(parent.split('/').filter(|s| !s.is_empty()));
        }
    }

    for seg in raw_target.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop()?;
            continue;
        }
        parts.push(seg);
    }
    Some(parts.join("/"))
}

/// Outcome of bounded-depth symlink chain resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedSymlink<T> {
    /// Resolved cleanly to a non-symlink target `(target_rel, target)`.
    Target { target_rel: String, target: T },
    /// Dangling, cyclic, escaping, or deeper than `MAX_SYMLINK_DEPTH`.
    /// Callers expose raw `link_text` as a read-only file with `FileSize == link_text.len()`.
    Dangling { link_text: String },
}

/// Follows up to `MAX_SYMLINK_DEPTH` symlink hops inside a volume, breaking cycles and
/// returning `ResolvedSymlink::Dangling` if any hop fails, loops, escapes, or exceeds depth.
pub(crate) fn resolve_symlink_chain<T, ReadLink, Lookup, IsSymlink>(
    link_rel_path: &str,
    allow_abs_from_vol_root: bool,
    mut readlink: ReadLink,
    mut lookup: Lookup,
    is_symlink: IsSymlink,
) -> ResolvedSymlink<T>
where
    ReadLink: FnMut(&str) -> Option<String>,
    Lookup: FnMut(&str) -> Option<T>,
    IsSymlink: Fn(&T) -> bool,
{
    let Some(first_target_text) = readlink(link_rel_path) else {
        return ResolvedSymlink::Dangling {
            link_text: String::new(),
        };
    };

    let mut visited = HashSet::with_capacity(MAX_SYMLINK_DEPTH + 1);
    visited.insert(cache_path_key(link_rel_path));

    let mut cur_link = link_rel_path.to_string();
    let mut cur_raw_target = first_target_text.clone();

    for _ in 0..MAX_SYMLINK_DEPTH {
        let Some(next_rel) =
            resolve_posix_symlink_target(&cur_link, &cur_raw_target, allow_abs_from_vol_root)
        else {
            return ResolvedSymlink::Dangling {
                link_text: first_target_text,
            };
        };
        if !visited.insert(cache_path_key(&next_rel)) {
            return ResolvedSymlink::Dangling {
                link_text: first_target_text,
            };
        }
        let Some(meta) = lookup(&next_rel) else {
            return ResolvedSymlink::Dangling {
                link_text: first_target_text,
            };
        };
        if !is_symlink(&meta) {
            return ResolvedSymlink::Target {
                target_rel: next_rel,
                target: meta,
            };
        }
        let Some(next_target_text) = readlink(&next_rel) else {
            return ResolvedSymlink::Dangling {
                link_text: first_target_text,
            };
        };
        cur_link = next_rel;
        cur_raw_target = next_target_text;
    }

    ResolvedSymlink::Dangling {
        link_text: first_target_text,
    }
}

/// Builds a safe read-only fallback [`StatAttr`] for a dangling/cyclic symlink whose exposed
/// `FileSize` exactly matches `link_text_len`.
pub(crate) fn dangling_symlink_stat_attr(orig: &StatAttr, link_text_len: u64) -> StatAttr {
    let mut out = *orig;
    out.size = link_text_len;
    out.blocks = link_text_len.div_ceil(512);
    out.mode = 0o100_000 | (orig.mode & 0o0555);
    out
}

/// Builds a safe read-only fallback [`RoAttr`] for a dangling/cyclic symlink whose exposed
/// `FileSize` exactly matches `link_text_len`.
pub(crate) fn dangling_symlink_ro_attr(orig: &RoAttr, link_text_len: u64) -> RoAttr {
    let mut out = *orig;
    out.size = link_text_len;
    out.blocks = link_text_len.div_ceil(512);
    out.kind = RoFileKind::Symlink;
    out
}

/// Result of looking up a single child name inside a cached directory snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirChildLookup {
    Hit(String, StatAttr),
    NotFound,
    Miss,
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

impl CachedDirSnapshot {
    /// Looks up `child_name` case-insensitively in this directory snapshot, returning the
    /// canonical Windows-sanitized on-disk display name and cached [`StatAttr`].
    pub(crate) fn lookup_child_case_insensitive(
        &self,
        child_name: &str,
    ) -> Option<(String, StatAttr)> {
        let unsanitized = unsanitize_windows_name(child_name);
        let unsan_lower = cache_path_key(&unsanitized);
        if let Some(hit) = self.children_by_lower.get(&unsan_lower) {
            return Some(hit.clone());
        }
        let comp_lower = cache_path_key(child_name);
        if comp_lower != unsan_lower {
            if let Some(hit) = self.children_by_lower.get(&comp_lower) {
                return Some(hit.clone());
            }
        }
        None
    }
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
    /// Directories that experienced a case-only rename while uncached, so the next
    /// `GetDirInfoByName` refreshes the directory snapshot to return true on-disk casing.
    case_renamed_dirs: HashSet<(u32, String)>,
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

    /// Looks up `child_name` inside a cached parent directory snapshot, preserving the real
    /// on-disk casing stored in `children_by_lower` while preferring fresher `attrs` entries.
    pub(crate) fn lookup_child_in_cached_dir(
        &self,
        vol_id: u32,
        dir_rel: &str,
        child_name: &str,
        now: Instant,
    ) -> DirChildLookup {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let norm_dir = cache_path_key(dir_rel);
        let Some((snap, exp)) = g.dirs.get(&(vol_id, norm_dir.clone())) else {
            return DirChildLookup::Miss;
        };
        if now >= *exp {
            return DirChildLookup::Miss;
        }
        if let Some((display_name, mut attr)) = snap.lookup_child_case_insensitive(child_name) {
            let child_norm = cache_path_key(&unsanitize_windows_name(&display_name));
            let full_norm = if norm_dir.is_empty() {
                child_norm
            } else {
                format!("{norm_dir}/{child_norm}")
            };
            if let Some((fresh_attr, attr_exp)) = g.attrs.get(&(vol_id, full_norm)) {
                if now < *attr_exp {
                    attr = *fresh_attr;
                }
            }
            return DirChildLookup::Hit(display_name, attr);
        }
        if snap.known_complete && child_name.is_ascii() {
            return DirChildLookup::NotFound;
        }
        DirChildLookup::Miss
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
                    || old.crtime_sec != attr.crtime_sec
                    || old.crtime_nsec != attr.crtime_nsec
                    || old.mode != attr.mode
                    || old.flags != attr.flags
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

    /// Returns `true` if `(vol_id, dir_rel)` had a case-only rename while uncached and
    /// therefore needs a directory snapshot refresh to report exact on-disk casing.
    pub(crate) fn needs_dir_casing_refresh(&self, vol_id: u32, dir_rel: &str) -> bool {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        g.case_renamed_dirs
            .contains(&(vol_id, cache_path_key(dir_rel)))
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
        g.case_renamed_dirs.remove(&(vol_id, norm_dir.clone()));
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
        let (old_parent_raw, old_child_raw) = split_parent_child(old_rel);
        let (new_parent_raw, new_child_raw) = split_parent_child(new_rel);
        let old_parent_norm = cache_path_key(old_parent_raw);
        let new_parent_norm = cache_path_key(new_parent_raw);

        if is_dir {
            g.dirs.retain(|(v, _), _| *v != vol_id);
            g.attrs.retain(|(v, _), _| *v != vol_id);
            g.negatives.retain(|(v, _), _| *v != vol_id);
            g.case_renamed_dirs.retain(|(v, _)| *v != vol_id);
            if old_norm == new_norm {
                g.case_renamed_dirs.insert((vol_id, new_parent_norm));
            }
            return;
        }

        let old_key = (vol_id, old_norm);
        let new_key = (vol_id, new_norm);
        let moved_attr = if old_key == new_key {
            g.negatives.remove(&new_key);
            g.attrs.get(&new_key).map(|(a, _)| *a)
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
                Some(attr)
            } else {
                g.attrs.remove(&new_key);
                None
            }
        };

        // Update cached parent directory snapshot(s) in-place so exact on-disk casing and
        // `known_complete` membership are preserved without forcing an O(N) re-scan on lookup.
        let mut updated_new_parent_cache = false;
        let old_child_lower = cache_path_key(old_child_raw);
        let old_disp_lower = cache_path_key(&sanitize_windows_name(old_child_raw));
        let new_disp = sanitize_windows_name(new_child_raw);
        let new_child_lower = cache_path_key(new_child_raw);
        let new_disp_lower = cache_path_key(&new_disp);

        if old_parent_norm == new_parent_norm {
            if let Some((snap_arc, exp)) = g.dirs.get_mut(&(vol_id, old_parent_norm.clone())) {
                if now < *exp {
                    let snap = Arc::make_mut(snap_arc);
                    snap.entries_valid = false;
                    let removed = snap
                        .children_by_lower
                        .remove(&old_child_lower)
                        .or_else(|| snap.children_by_lower.remove(&old_disp_lower));
                    if old_disp_lower != old_child_lower {
                        snap.children_by_lower.remove(&old_disp_lower);
                    }
                    if let Some(attr) = moved_attr.or_else(|| removed.map(|(_, a)| a)) {
                        snap.children_by_lower
                            .insert(new_child_lower.clone(), (new_disp.clone(), attr));
                        if new_disp_lower != new_child_lower {
                            snap.children_by_lower
                                .insert(new_disp_lower.clone(), (new_disp.clone(), attr));
                        }
                        *exp = now + DIR_CACHE_TTL;
                        updated_new_parent_cache = true;
                    } else {
                        g.dirs.remove(&(vol_id, old_parent_norm.clone()));
                    }
                } else {
                    g.dirs.remove(&(vol_id, old_parent_norm.clone()));
                }
            }
        } else {
            g.dirs.remove(&(vol_id, old_parent_norm));
            g.dirs.remove(&(vol_id, new_parent_norm.clone()));
        }

        if old_rel.eq_ignore_ascii_case(new_rel) && !updated_new_parent_cache {
            g.case_renamed_dirs.insert((vol_id, new_parent_norm));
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

        // macOS UF_HIDDEN <-> Windows FILE_ATTRIBUTE_HIDDEN mapping + cache sync
        let mut hidden_file = sample_stat_attr(4, 0o100_644, 16);
        hidden_file.flags = DARWIN_UF_HIDDEN;
        assert_eq!(
            stat_attr_to_win_attributes(&hidden_file, false, true),
            WIN_FILE_ATTRIBUTE_ARCHIVE | WIN_FILE_ATTRIBUTE_HIDDEN
        );
        let mut hidden_dir = sample_stat_attr(5, 0o040_755, 0);
        hidden_dir.flags = DARWIN_UF_HIDDEN;
        assert_eq!(
            stat_attr_to_win_attributes(&hidden_dir, true, true),
            WIN_FILE_ATTRIBUTE_DIRECTORY | WIN_FILE_ATTRIBUTE_READONLY | WIN_FILE_ATTRIBUTE_HIDDEN
        );
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let visible_file = sample_stat_attr(4, 0o100_644, 16);
        cache.insert_dir_snapshot(
            1,
            "edges",
            make_dir_snapshot(&["win_attr_hidden.txt"], &[visible_file]),
            &[("win_attr_hidden.txt".to_string(), visible_file)],
            now,
        );
        cache.insert_attr(1, "edges/win_attr_hidden.txt", hidden_file, now);
        assert!(cache.get_dir(1, "edges", now).is_none());
        assert!(matches!(
            cache.lookup(1, "edges/win_attr_hidden.txt", now),
            MetaLookup::Hit(a) if (a.flags & DARWIN_UF_HIDDEN) != 0
        ));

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

    #[test]
    fn pending_create_slot_external_materialization_reclaimed_once_without_leak_or_double_release()
    {
        let slot = PendingCreateSlot::new_pending(1, "deferred.txt".into(), 0o644, 1_700_000_000);
        // Before materialization, nothing to reclaim.
        assert_eq!(slot.take_materialized_handle(), None);

        // Simulate external materialization (`sync_pending_path` / `sync_pending_dir` / `materialize_all_pending`).
        let handle = OpenGuestHandle {
            vol_id: 1,
            fh: 42,
            writable: true,
        };
        {
            let mut st = slot.state.lock().unwrap();
            *st = PendingCreateState::Materialized(Some(handle));
        }

        // First claim (e.g. from `cb_close` or `adopt_materialized_handle`) retrieves `handle`.
        assert_eq!(slot.take_materialized_handle(), Some(handle));
        // Second claim returns `None` so the guest FD is never double-released.
        assert_eq!(slot.take_materialized_handle(), None);

        // Submitted and Discarded slots never yield a handle.
        {
            let mut st = slot.state.lock().unwrap();
            *st = PendingCreateState::Submitted;
        }
        assert_eq!(slot.take_materialized_handle(), None);
        {
            let mut st = slot.state.lock().unwrap();
            *st = PendingCreateState::Discarded;
        }
        assert_eq!(slot.take_materialized_handle(), None);
    }

    #[test]
    fn explicit_mtime_tracker_preserves_set_basic_info_across_close_and_paging_io() {
        let tracker = ExplicitMtimeTracker::new();
        assert_eq!(tracker.resolve_close_mtime(1_700_000_100), (1_700_000_100, 0));
        assert_eq!(tracker.take_reapply_mtime(), None);

        // `SetBasicInfo` sets an explicit historical mtime.
        tracker.set(1_600_000_000, 123_456_700);
        assert_eq!(
            tracker.resolve_close_mtime(1_700_000_200),
            (1_600_000_000, 123_456_700)
        );
        assert_eq!(tracker.take_reapply_mtime(), None);

        // Windows Cache Manager paging write (`constrained_io == true`) keeps explicit mtime
        // and marks it for re-application on close.
        tracker.on_write(true);
        assert_eq!(
            tracker.resolve_close_mtime(1_700_000_300),
            (1_600_000_000, 123_456_700)
        );
        assert_eq!(
            tracker.take_reapply_mtime(),
            Some((1_600_000_000, 123_456_700))
        );
        assert_eq!(tracker.take_reapply_mtime(), None);

        // Subsequent normal user write (`constrained_io == false`) supersedes explicit mtime.
        tracker.on_write(false);
        assert_eq!(tracker.get(), None);
        assert_eq!(tracker.resolve_close_mtime(1_700_000_400), (1_700_000_400, 0));
    }

    #[test]
    fn cached_dir_snapshot_and_meta_cache_preserve_disk_case_on_lookup() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let a_readme = sample_stat_attr(101, 0o100_644, 512);
        let a_colon = sample_stat_attr(102, 0o100_644, 64);
        let a_con = sample_stat_attr(103, 0o100_644, 32);
        let snap = make_dir_snapshot(
            &["ReadMe.MD", "a:B.txt", "CON.txt"],
            &[a_readme, a_colon, a_con],
        );
        cache.insert_dir_snapshot(
            1,
            "docs",
            snap,
            &[
                ("ReadMe.MD".into(), a_readme),
                ("a:B.txt".into(), a_colon),
                ("CON.txt".into(), a_con),
            ],
            now,
        );

        // Case-insensitive query returns the exact on-disk casing.
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "DOCS", "readme.md", now),
            DirChildLookup::Hit("ReadMe.MD".to_string(), a_readme)
        );
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", "README.MD", now),
            DirChildLookup::Hit("ReadMe.MD".to_string(), a_readme)
        );

        // Sanitized PUA names (forbidden chars and reserved DOS device names) also resolve
        // case-insensitively and preserve canonical on-disk sanitized display names.
        let expected_colon_disp = sanitize_windows_name("a:B.txt");
        let query_colon = sanitize_windows_name("A:b.TXT");
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", &query_colon, now),
            DirChildLookup::Hit(expected_colon_disp, a_colon)
        );
        let expected_con_disp = sanitize_windows_name("CON.txt");
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", &expected_con_disp, now),
            DirChildLookup::Hit(expected_con_disp, a_con)
        );

        // Updated attr in `meta_cache.attrs` is reflected while preserving on-disk casing.
        cache.on_write_update(1, "docs/readme.md", 4096, 1_700_005_555, now);
        match cache.lookup_child_in_cached_dir(1, "docs", "README.md", now) {
            DirChildLookup::Hit(name, attr) => {
                assert_eq!(name, "ReadMe.MD");
                assert_eq!(attr.size, 4096);
                assert_eq!(attr.mtime_sec, 1_700_005_555);
            }
            other => panic!("expected Hit with updated attr, got {other:?}"),
        }

        // Absent ASCII entry returns NotFound; absent non-ASCII returns Miss.
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", "missing.txt", now),
            DirChildLookup::NotFound
        );
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", "café.txt", now),
            DirChildLookup::Miss
        );
    }

    #[test]
    fn resolve_posix_symlink_target_handles_relative_absolute_and_escape() {
        assert_eq!(
            resolve_posix_symlink_target("a/b/link", "file.txt", false),
            Some("a/b/file.txt".to_string())
        );
        assert_eq!(
            resolve_posix_symlink_target("a/b/link", "../c/./d.bin", false),
            Some("a/c/d.bin".to_string())
        );
        assert_eq!(
            resolve_posix_symlink_target("a/b/link", "../..", false),
            Some(String::new())
        );
        // Escaping above volume root must fail safely.
        assert_eq!(
            resolve_posix_symlink_target("a/b/link", "../../../etc/passwd", false),
            None
        );
        assert_eq!(resolve_posix_symlink_target("link", "", false), None);
        // Absolute targets depend on `allow_abs_from_vol_root`.
        assert_eq!(
            resolve_posix_symlink_target("dir/link", "/Users/alice/doc.txt", false),
            None
        );
        assert_eq!(
            resolve_posix_symlink_target("dir/link", "/Users/alice/doc.txt", true),
            Some("Users/alice/doc.txt".to_string())
        );
        assert_eq!(
            resolve_posix_symlink_target("dir/link", "/", true),
            Some(String::new())
        );
    }

    #[test]
    fn resolve_symlink_chain_follows_files_dirs_and_breaks_cycles_and_depth_limit() {
        let mut links: HashMap<String, String> = HashMap::new();
        let mut nodes: HashMap<String, StatAttr> = HashMap::new();

        let big_file = sample_stat_attr(200, 0o100_644, 10 * 1024 * 1024);
        let target_dir = sample_stat_attr(201, 0o040_755, 0);
        let sym_attr = sample_stat_attr(202, 0o120_777, 12);

        nodes.insert("data/big.bin".into(), big_file);
        nodes.insert("real_dir".into(), target_dir);

        // Symlink to large file.
        nodes.insert("links/to_big".into(), sym_attr);
        links.insert("links/to_big".into(), "../data/big.bin".into());

        // Symlink to directory.
        nodes.insert("links/to_dir".into(), sym_attr);
        links.insert("links/to_dir".into(), "../real_dir".into());

        // Dangling symlink.
        nodes.insert("links/dangling".into(), sym_attr);
        links.insert("links/dangling".into(), "../does_not_exist.txt".into());

        // Self cycle and mutual cycle.
        nodes.insert("links/self_loop".into(), sym_attr);
        links.insert("links/self_loop".into(), "self_loop".into());
        nodes.insert("links/loop_a".into(), sym_attr);
        nodes.insert("links/loop_b".into(), sym_attr);
        links.insert("links/loop_a".into(), "loop_b".into());
        links.insert("links/loop_b".into(), "loop_a".into());

        // Chain of exactly MAX_SYMLINK_DEPTH (8) hops -> succeeds.
        for i in 1..=MAX_SYMLINK_DEPTH {
            let name = format!("chain/h{i}");
            nodes.insert(name.clone(), sym_attr);
            let next = if i == MAX_SYMLINK_DEPTH {
                "../data/big.bin".to_string()
            } else {
                format!("h{}", i + 1)
            };
            links.insert(name, next);
        }
        // Chain of MAX_SYMLINK_DEPTH + 1 (9) hops -> falls back to Dangling.
        nodes.insert("chain/h0".into(), sym_attr);
        links.insert("chain/h0".into(), "h1".into());

        let resolve = |path: &str| {
            resolve_symlink_chain(
                path,
                false,
                |p| links.get(p).cloned(),
                |p| nodes.get(p).copied(),
                |a| FileKind::from_mode(a.mode) == Some(FileKind::Symlink),
            )
        };

        // File symlink exposes full 10 MiB size rather than lstat link-target length.
        match resolve("links/to_big") {
            ResolvedSymlink::Target { target_rel, target } => {
                assert_eq!(target_rel, "data/big.bin");
                let fi = stat_attr_to_file_info(&target, false, true);
                assert_eq!(fi.FileSize, 10 * 1024 * 1024);
                assert_eq!(fi.FileAttributes & WIN_FILE_ATTRIBUTE_DIRECTORY, 0);
            }
            other => panic!("expected Target for file symlink, got {other:?}"),
        }

        // Directory symlink exposes directory attribute and FileSize == 0.
        match resolve("links/to_dir") {
            ResolvedSymlink::Target { target_rel, target } => {
                assert_eq!(target_rel, "real_dir");
                let fi = stat_attr_to_file_info(&target, false, true);
                assert_ne!(fi.FileAttributes & WIN_FILE_ATTRIBUTE_DIRECTORY, 0);
                assert_eq!(fi.FileSize, 0);
            }
            other => panic!("expected Target for dir symlink, got {other:?}"),
        }

        // Dangling symlink falls back to read-only link text with exact length.
        match resolve("links/dangling") {
            ResolvedSymlink::Dangling { link_text } => {
                assert_eq!(link_text, "../does_not_exist.txt");
                let attr = dangling_symlink_stat_attr(&sym_attr, link_text.len() as u64);
                let fi = stat_attr_to_file_info(&attr, true, true);
                assert_eq!(fi.FileSize, link_text.len() as u64);
                assert_eq!(fi.FileAttributes, WIN_FILE_ATTRIBUTE_READONLY);
            }
            other => panic!("expected Dangling, got {other:?}"),
        }

        // Cycles break cleanly without infinite recursion.
        assert!(matches!(
            resolve("links/self_loop"),
            ResolvedSymlink::Dangling { ref link_text } if link_text == "self_loop"
        ));
        assert!(matches!(
            resolve("links/loop_a"),
            ResolvedSymlink::Dangling { ref link_text } if link_text == "loop_b"
        ));

        // Depth == 8 succeeds; Depth == 9 safely falls back to Dangling.
        assert!(matches!(
            resolve("chain/h1"),
            ResolvedSymlink::Target { ref target_rel, .. } if target_rel == "data/big.bin"
        ));
        assert!(matches!(
            resolve("chain/h0"),
            ResolvedSymlink::Dangling { ref link_text } if link_text == "h1"
        ));
    }

    #[test]
    fn active_mount_handle_registry_tracks_and_releases_external_pids() {
        let mp = Path::new(r"C:\Users\Test\MacDrives\UnitBusyVol");
        let key = normalize_mount_registry_key(mp);
        assert_eq!(
            key,
            normalize_mount_registry_key(Path::new(r"\\?\c:\users\test\macdrives\unitbusyvol\"))
        );
        assert_eq!(
            normalize_mount_registry_key(Path::new("M:")),
            normalize_mount_registry_key(Path::new(r"m:\"))
        );
        assert!(register_active_mount_handle(&key, 0).is_none());
        assert!(register_active_mount_handle(&key, std::process::id()).is_none());

        let ext_pid = std::process::id().wrapping_add(12345).max(100);
        let g1 = register_active_mount_handle(&key, ext_pid).expect("register ext pid");
        let g2 = register_active_mount_handle(&key, ext_pid).expect("register duplicate ext pid");
        assert_eq!(list_active_mount_pids(mp), vec![ext_pid]);

        drop(g1);
        assert_eq!(list_active_mount_pids(mp), vec![ext_pid]);
        drop(g2);
        assert!(list_active_mount_pids(mp).is_empty());
    }
}
