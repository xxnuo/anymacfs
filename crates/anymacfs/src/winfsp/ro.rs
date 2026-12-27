// SPDX-License-Identifier: Apache-2.0

//! Read-only Windows WinFsp adapter backed directly by `anymacfs_ro::RoVfs`.
//!
//! Mirrors `crates/anymacfs/src/fuse/ro.rs`:
//! - Single-volume mounts expose the volume root directly at `\`.
//! - Multi-volume mounts expose a synthetic read-only root `\` containing one subdirectory per volume.
//! - All mutating operations unconditionally return `STATUS_MEDIA_WRITE_PROTECTED`.
//! - Supports drive letters (explicit `M:` or automatic free drive letter selection) and empty
//!   directory mount points (removing the empty directory prior to mount and restoring it on failure).

#![cfg(target_os = "windows")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anymacfs_proto::control::MountedVolume;
use anymacfs_ro::{RoAttr, RoError, RoFileKind, RoStatFs, RoVfs, FUSE_ROOT_ID};
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation::{LocalFree, BOOL, HLOCAL};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
};

use crate::fuse::{
    FuseCounters, FuseError, FuseMountConfig, FuseStatsSnapshot, MountedVolumeRoute,
};
use crate::winfsp::ffi::{
    pick_free_drive_letter, WinFspLibrary, FSP_FILE_SYSTEM, FSP_FILE_SYSTEM_INTERFACE,
    FSP_FSCTL_DIR_INFO, FSP_FSCTL_DISK_DEVICE_NAME, FSP_FSCTL_FILE_INFO, FSP_FSCTL_VOLUME_INFO,
    FSP_FSCTL_VOLUME_PARAMS, FSP_VOL_ADD_FLAG_DIR_INFO_TIMEOUT_VALID,
    FSP_VOL_ADD_FLAG_SECURITY_TIMEOUT_VALID, FSP_VOL_ADD_FLAG_VOLUME_INFO_TIMEOUT_VALID,
    FSP_VOL_FLAG_ALLOW_OPEN_IN_KERNEL_MODE, FSP_VOL_FLAG_CASE_PRESERVED_NAMES,
    FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME, FSP_VOL_FLAG_POST_CLEANUP_WHEN_MODIFIED_ONLY,
    FSP_VOL_FLAG_POST_DISPOSITION_WHEN_NECESSARY_ONLY, FSP_VOL_FLAG_READ_ONLY_VOLUME,
    FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2, FSP_VOL_FLAG_UNICODE_ON_DISK,
};
use crate::winfsp::util::{
    normalize_winfsp_path, nt_success, ro_error_to_ntstatus, sanitize_windows_name,
    str_to_utf16_nul, unix_to_filetime, unsanitize_windows_name, utf16_to_string, NTSTATUS,
    STATUS_BUFFER_OVERFLOW, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY, STATUS_INTERNAL_ERROR,
    STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_MEDIA_WRITE_PROTECTED,
    STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    STATUS_SUCCESS,
};

/// Alias for telemetry counters matching Linux FUSE stats.
pub type FuseStats = FuseCounters;

/// Allocation unit size advertised to Windows (4 KiB).
const ALLOCATION_UNIT: u64 = 4096;
/// Max UTF-16 code units copied into `FSP_FSCTL_DIR_INFO::FileNameBuf`.
const MAX_WIN_COMPONENT_WCHARS: usize = 255;
/// Maximum number of cached directory indices retained in memory.
const MAX_DIR_INDEX_CACHE: usize = 2048;
/// Maximum number of cached path lookups (positive and negative) retained in memory.
const MAX_PATH_CACHE: usize = 32_768;

// NT CreateOptions bits relevant to directory/file validation.
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;

// Write-intent access bits rejected as defense-in-depth on read-only volumes.
const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_EXECUTE: u32 = 0x0000_0020;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const READ_DATA_ACCESS_MASK: u32 = FILE_READ_DATA | FILE_EXECUTE | GENERIC_READ | GENERIC_ALL;

// SDDL revision 1 (`SDDL_REVISION_1`).
const SDDL_REVISION_1: u32 = 1;
/// Permissive self-relative security descriptor string (`O:BAG:BAD:P(A;;FA;;;WD)`).
const DEFAULT_RO_SDDL: &str = "O:BAG:BAD:P(A;;FA;;;WD)";

/// Pre-encoded 80-byte self-relative Windows `SECURITY_DESCRIPTOR` equivalent to
/// `O:BAG:BAD:P(A;;FA;;;WD)` (Owner/Group = BUILTIN\Administrators `S-1-5-32-544`,
/// Protected DACL allowing `FILE_ALL_ACCESS` to Everyone `S-1-1-0`).
/// Used as a zero-failure fallback if `ConvertStringSecurityDescriptorToSecurityDescriptorW` fails.
const FALLBACK_SELF_RELATIVE_SD: [u8; 80] = [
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

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        StringSecurityDescriptor: *const u16,
        StringSDRevision: u32,
        SecurityDescriptor: *mut *mut c_void,
        SecurityDescriptorSize: *mut u32,
    ) -> BOOL;
}

/// Builds the permissive read-only self-relative security descriptor once at session creation.
fn build_default_security_descriptor() -> Vec<u8> {
    let sddl = str_to_utf16_nul(DEFAULT_RO_SDDL);
    let mut sd_ptr: *mut c_void = std::ptr::null_mut();
    let mut sd_len: u32 = 0;
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd_ptr,
            &mut sd_len,
        )
    };
    if ok != 0 && !sd_ptr.is_null() && sd_len > 0 {
        let bytes = unsafe { std::slice::from_raw_parts(sd_ptr as *const u8, sd_len as usize) }
            .to_vec();
        unsafe {
            LocalFree(sd_ptr as HLOCAL);
        }
        return bytes;
    }
    FALLBACK_SELF_RELATIVE_SD.to_vec()
}

#[inline]
fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Cached directory entry prepared for WinFsp `ReadDirectory` pagination.
struct CachedWinDirEntry {
    name_u16: Vec<u16>,
    file_info: FSP_FSCTL_FILE_INFO,
}

/// Complete cached directory listing plus `O(1)` case-insensitive lookup and marker resume tables.
struct RoDirIndex {
    entries: Vec<CachedWinDirEntry>,
    by_lower: HashMap<String, (u64, RoAttr, String)>,
    marker_index: HashMap<Vec<u16>, usize>,
}

/// Per-open-handle context (`UmFileContextIsUserContext2 = 1`).
struct RoFileContext {
    ino: u64,
    is_dir: bool,
    is_symlink: bool,
    /// Lazily opened `RoVfs` file handle (`0` = not yet opened; avoids APFS/HFS+ extent parsing
    /// on metadata-only `os.stat` / `GetFileAttributes` opens).
    fh: AtomicU64,
    open_lock: Mutex<()>,
    file_info: FSP_FSCTL_FILE_INFO,
}

impl RoFileContext {
    /// Returns the open `RoVfs` handle, opening lazily on first read if needed.
    #[inline]
    fn get_or_open_fh(&self, vfs: &RoVfs) -> Result<Option<u64>, RoError> {
        let fh = self.fh.load(Ordering::Acquire);
        if fh != 0 {
            return Ok(Some(fh));
        }
        let _guard = self.open_lock.lock().unwrap_or_else(|e| e.into_inner());
        let fh2 = self.fh.load(Ordering::Relaxed);
        if fh2 != 0 {
            return Ok(Some(fh2));
        }
        if self.is_symlink {
            match vfs.open(self.ino) {
                Ok(h) => {
                    self.fh.store(h, Ordering::Release);
                    Ok(Some(h))
                }
                Err(_) => Ok(None),
            }
        } else {
            let h = vfs.open(self.ino)?;
            self.fh.store(h, Ordering::Release);
            Ok(Some(h))
        }
    }
}

/// Shared state referenced via `FSP_FILE_SYSTEM::UserContext` by all WinFsp dispatcher callbacks.
pub struct WinFspRoSession {
    vfs: Arc<RoVfs>,
    lib: Arc<WinFspLibrary>,
    counters: Arc<FuseCounters>,
    last_activity_ms: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    sd_bytes: Vec<u8>,
    volume_label_u16: Vec<u16>,
    cached_statfs: OnceLock<RoStatFs>,
    dir_index_cache: RwLock<HashMap<u64, Arc<RoDirIndex>>>,
    path_cache: RwLock<HashMap<String, Option<(u64, RoAttr)>>>,
}

impl WinFspRoSession {
    pub fn new(
        vfs: Arc<RoVfs>,
        lib: Arc<WinFspLibrary>,
        counters: Arc<FuseCounters>,
        last_activity_ms: Arc<AtomicU64>,
        shutting_down: Arc<AtomicBool>,
    ) -> Self {
        let label = if !vfs.is_multi_volume() {
            vfs.volumes()
                .first()
                .map(|v| v.name.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("AnyMacFS")
        } else {
            "AnyMacFS"
        };
        let volume_label_u16: Vec<u16> = label.encode_utf16().take(32).collect();

        Self {
            vfs,
            lib,
            counters,
            last_activity_ms,
            shutting_down,
            sd_bytes: build_default_security_descriptor(),
            volume_label_u16,
            cached_statfs: OnceLock::new(),
            dir_index_cache: RwLock::new(HashMap::new()),
            path_cache: RwLock::new(HashMap::new()),
        }
    }

    #[inline]
    fn touch_activity(&self) {
        self.counters.inc_ops();
        self.last_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }

    fn get_or_load_dir_index(&self, dir_ino: u64) -> Result<Arc<RoDirIndex>, RoError> {
        {
            let guard = self
                .dir_index_cache
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&dir_ino) {
                self.counters.inc_cache_hits();
                return Ok(Arc::clone(existing));
            }
        }

        let index = Arc::new(load_dir_index(&self.vfs, dir_ino)?);
        {
            let mut guard = self
                .dir_index_cache
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if guard.len() >= MAX_DIR_INDEX_CACHE {
                guard.clear();
            }
            guard.insert(dir_ino, Arc::clone(&index));
        }
        Ok(index)
    }

    /// Looks up `component` inside `parent_ino` with `O(1)` cached directory-index acceleration.
    ///
    /// Returns `(child_ino, attr, sanitized_display_name)`.
    fn lookup_child_in_dir(
        &self,
        parent_ino: u64,
        component: &str,
    ) -> Result<(u64, RoAttr, String), RoError> {
        let unsanitized = unsanitize_windows_name(component);

        // Fast path: if `parent_ino` already has a loaded directory index, probe `by_lower` in O(1).
        let cached_dir = {
            let guard = self
                .dir_index_cache
                .read()
                .unwrap_or_else(|e| e.into_inner());
            guard.get(&parent_ino).cloned()
        };
        if let Some(dir_index) = cached_dir {
            self.counters.inc_cache_hits();
            let comp_lower = component.to_lowercase();
            if let Some(hit) = dir_index.by_lower.get(&comp_lower) {
                return Ok(hit.clone());
            }
            if unsanitized != component {
                let unsan_lower = unsanitized.to_lowercase();
                if let Some(hit) = dir_index.by_lower.get(&unsan_lower) {
                    return Ok(hit.clone());
                }
            }
            // For non-ASCII names, still allow NFC/NFD fallback via `vfs.lookup`.
            if !component.is_ascii() {
                if let Ok((ino, attr)) = self.vfs.lookup(parent_ino, component) {
                    return Ok((ino, attr, sanitize_windows_name(component)));
                }
                if unsanitized != component {
                    if let Ok((ino, attr)) = self.vfs.lookup(parent_ino, &unsanitized) {
                        return Ok((ino, attr, component.to_string()));
                    }
                }
            }
            return Err(RoError::NotFound(component.to_string()));
        }

        // Exact B-tree lookup first when the directory has not been indexed yet.
        if let Ok((ino, attr)) = self.vfs.lookup(parent_ino, component) {
            return Ok((ino, attr, sanitize_windows_name(component)));
        }
        if unsanitized != component {
            if let Ok((ino, attr)) = self.vfs.lookup(parent_ino, &unsanitized) {
                return Ok((ino, attr, component.to_string()));
            }
        }

        // Load and cache the directory index once, then resolve case-insensitively in O(1).
        let dir_index = self.get_or_load_dir_index(parent_ino)?;
        let unsan_lower = unsanitized.to_lowercase();
        if let Some(hit) = dir_index.by_lower.get(&unsan_lower) {
            return Ok(hit.clone());
        }
        let comp_lower = component.to_lowercase();
        if comp_lower != unsan_lower {
            if let Some(hit) = dir_index.by_lower.get(&comp_lower) {
                return Ok(hit.clone());
            }
        }

        Err(RoError::NotFound(component.to_string()))
    }

    fn resolve_winfsp_path(&self, raw_path: &str) -> Result<(u64, RoAttr), NTSTATUS> {
        {
            let guard = self.path_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(raw_path) {
                self.counters.inc_cache_hits();
                return match entry {
                    Some(hit) => Ok(*hit),
                    None => Err(STATUS_OBJECT_NAME_NOT_FOUND),
                };
            }
        }

        let resolved = self.resolve_winfsp_path_uncached(raw_path);
        match resolved {
            Ok(val) => {
                let mut guard = self.path_cache.write().unwrap_or_else(|e| e.into_inner());
                if guard.len() >= MAX_PATH_CACHE {
                    guard.clear();
                }
                guard.insert(raw_path.to_string(), Some(val));
                Ok(val)
            }
            Err(STATUS_OBJECT_NAME_NOT_FOUND) => {
                let mut guard = self.path_cache.write().unwrap_or_else(|e| e.into_inner());
                if guard.len() >= MAX_PATH_CACHE {
                    guard.clear();
                }
                guard.insert(raw_path.to_string(), None);
                Err(STATUS_OBJECT_NAME_NOT_FOUND)
            }
            Err(st) => Err(st),
        }
    }

    fn resolve_winfsp_path_uncached(&self, raw_path: &str) -> Result<(u64, RoAttr), NTSTATUS> {
        let components = normalize_winfsp_path(raw_path);
        if components.is_empty() {
            let attr = self
                .vfs
                .getattr(FUSE_ROOT_ID)
                .map_err(|e| ro_error_to_ntstatus(&e))?;
            return Ok((FUSE_ROOT_ID, attr));
        }

        let mut cur_ino = FUSE_ROOT_ID;
        let last_idx = components.len() - 1;
        for (idx, comp) in components.iter().enumerate() {
            match self.lookup_child_in_dir(cur_ino, comp) {
                Ok((child_ino, attr, _)) => {
                    if idx < last_idx && attr.kind != RoFileKind::Directory {
                        return Err(STATUS_NOT_A_DIRECTORY);
                    }
                    if idx == last_idx {
                        return Ok((child_ino, attr));
                    }
                    cur_ino = child_ino;
                }
                Err(RoError::NotFound(_)) => {
                    return Err(if idx < last_idx {
                        STATUS_OBJECT_PATH_NOT_FOUND
                    } else {
                        STATUS_OBJECT_NAME_NOT_FOUND
                    });
                }
                Err(err) => return Err(ro_error_to_ntstatus(&err)),
            }
        }

        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    }

    fn copy_security_descriptor(
        &self,
        security_descriptor: *mut c_void,
        p_size: *mut usize,
    ) -> NTSTATUS {
        if p_size.is_null() {
            return STATUS_SUCCESS;
        }
        let sd_len = self.sd_bytes.len();
        let in_len = unsafe { *p_size };
        if sd_len > in_len {
            unsafe {
                *p_size = sd_len;
            }
            return STATUS_BUFFER_OVERFLOW;
        }
        unsafe {
            *p_size = sd_len;
        }
        if !security_descriptor.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.sd_bytes.as_ptr(),
                    security_descriptor as *mut u8,
                    sd_len,
                );
            }
        }
        STATUS_SUCCESS
    }
}

struct MountedWinFsp {
    fs_ptr: *mut FSP_FILE_SYSTEM,
    session_ptr: *mut WinFspRoSession,
    lib: Arc<WinFspLibrary>,
}

// SAFETY: Access to `MountedWinFsp` is serialized behind a `Mutex` inside `WinFspSessionHandle`
// and teardown stops the WinFsp dispatcher before freeing `fs_ptr`, `session_ptr`, and `lib`.
unsafe impl Send for MountedWinFsp {}

impl MountedWinFsp {
    fn teardown(self) {
        unsafe {
            (self.lib.fsp_file_system_stop_dispatcher)(self.fs_ptr);
            (self.lib.fsp_file_system_remove_mount_point)(self.fs_ptr);
            (self.lib.fsp_file_system_delete)(self.fs_ptr);
            drop(Box::from_raw(self.session_ptr));
        }
        drop(self.lib);
    }
}

/// Handle to a running read-only WinFsp mount session.
///
/// Mirrors [`crate::fuse::FuseSessionHandle`] on Linux. Calling [`Self::unmount`] or dropping the
/// handle safely stops the WinFsp dispatcher, removes the mount point, deletes the WinFsp file
/// system object, and frees all session resources.
pub struct WinFspSessionHandle {
    pub mount_point: PathBuf,
    pub routed_volumes: Vec<MountedVolumeRoute>,
    counters: Arc<FuseCounters>,
    last_activity_ms: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    mounted: Mutex<Option<MountedWinFsp>>,
}

impl WinFspSessionHandle {
    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn routed_volumes(&self) -> &[MountedVolumeRoute] {
        &self.routed_volumes
    }

    pub fn counters(&self) -> &Arc<FuseCounters> {
        &self.counters
    }

    pub fn stats(&self) -> FuseStatsSnapshot {
        self.counters.snapshot()
    }

    pub fn last_activity_ms(&self) -> &Arc<AtomicU64> {
        &self.last_activity_ms
    }

    pub fn last_activity_epoch_ms(&self) -> u64 {
        self.last_activity_ms.load(Ordering::Relaxed)
    }

    pub fn set_shutting_down(&self, val: bool) {
        self.shutting_down.store(val, Ordering::Release);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Synchronously unmounts the WinFsp volume. Idempotent.
    pub fn unmount_blocking(&mut self) -> Result<(), FuseError> {
        self.set_shutting_down(true);
        let mounted = self
            .mounted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(m) = mounted {
            m.teardown();
            debug!(
                mount_point = %self.mount_point.display(),
                "WinFsp read-only volume unmounted"
            );
        }
        Ok(())
    }

    /// Asynchronously unmounts the WinFsp volume on a blocking thread. Idempotent.
    pub async fn unmount(&mut self) -> Result<(), FuseError> {
        self.set_shutting_down(true);
        let mounted = self
            .mounted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(m) = mounted {
            let mp = self.mount_point.clone();
            tokio::task::spawn_blocking(move || {
                m.teardown();
            })
            .await
            .map_err(|e| FuseError::UnmountFailed {
                path: mp.clone(),
                reason: format!("WinFsp unmount task panicked: {e}"),
            })?;
            debug!(
                mount_point = %mp.display(),
                "WinFsp read-only volume unmounted"
            );
        }
        Ok(())
    }
}

impl Drop for WinFspSessionHandle {
    fn drop(&mut self) {
        let _ = self.unmount_blocking();
    }
}

/// Mounts `vfs` read-only at `cfg.mount_point` via WinFsp (`winfsp-x64.dll`) and starts the
/// WinFsp user-mode dispatcher.
///
/// Matches the Linux [`crate::fuse::ro::mount_and_serve_ro`] entry point.
/// `cfg.read_only` is unconditionally forced to `true`.
pub async fn mount_and_serve_ro(
    mut cfg: FuseMountConfig,
    vfs: Arc<RoVfs>,
    volumes: &[MountedVolume],
) -> Result<WinFspSessionHandle, FuseError> {
    cfg.read_only = true;
    let volumes_owned = volumes.to_vec();
    let mp_for_err = cfg.mount_point.clone();

    tokio::task::spawn_blocking(move || mount_and_serve_ro_blocking(cfg, vfs, &volumes_owned))
        .await
        .map_err(|e| FuseError::MountFailed {
            path: mp_for_err,
            reason: format!("WinFsp mount task panicked: {e}"),
        })?
}

struct PreparedMountPoint {
    winfsp_target: String,
    display_path: PathBuf,
    removed_empty_dir: Option<PathBuf>,
}

impl PreparedMountPoint {
    fn restore_on_failure(&self) {
        if let Some(ref dir) = self.removed_empty_dir {
            if let Err(e) = fs::create_dir(dir) {
                warn!(
                    path = %dir.display(),
                    error = %e,
                    "failed to restore empty mount point directory after WinFsp mount error"
                );
            }
        }
    }
}

fn parse_drive_letter_spec(raw: &str) -> Option<String> {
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

fn prepare_mount_point(raw_path: &Path) -> Result<PreparedMountPoint, FuseError> {
    let raw_str = raw_path.to_string_lossy().trim().to_string();
    if raw_str.is_empty() || raw_str == "*" || raw_str == "*:" {
        let drive = pick_free_drive_letter().ok_or_else(|| FuseError::MountFailed {
            path: raw_path.to_path_buf(),
            reason: "no free Windows drive letter available (D:..Z:)".to_string(),
        })?;
        return Ok(PreparedMountPoint {
            display_path: PathBuf::from(&drive),
            winfsp_target: drive,
            removed_empty_dir: None,
        });
    }

    if let Some(drive) = parse_drive_letter_spec(&raw_str) {
        return Ok(PreparedMountPoint {
            display_path: PathBuf::from(&drive),
            winfsp_target: drive,
            removed_empty_dir: None,
        });
    }

    // Directory mount point: WinFsp requires that the target directory does NOT exist
    // while its parent directory exists. If an empty directory already exists, remove it
    // temporarily and restore it if mounting fails.
    let trimmed_dir = raw_str.trim_end_matches(['\\', '/']);
    let dir_path = PathBuf::from(trimmed_dir);
    let mut removed_empty_dir = None;

    if dir_path.exists() {
        let meta = fs::metadata(&dir_path).map_err(|source| FuseError::MountPointIo {
            path: dir_path.clone(),
            source,
        })?;
        if !meta.is_dir() {
            return Err(FuseError::MountFailed {
                path: dir_path,
                reason: "mount point exists and is not a directory".to_string(),
            });
        }
        let mut rd = fs::read_dir(&dir_path).map_err(|source| FuseError::MountPointIo {
            path: dir_path.clone(),
            source,
        })?;
        if rd.next().is_some() {
            return Err(FuseError::MountFailed {
                path: dir_path,
                reason: "directory mount point must be empty for WinFsp".to_string(),
            });
        }
        drop(rd);
        fs::remove_dir(&dir_path).map_err(|source| FuseError::MountPointIo {
            path: dir_path.clone(),
            source,
        })?;
        removed_empty_dir = Some(dir_path.clone());
    } else if let Some(parent) = dir_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent).map_err(|source| FuseError::MountPointIo {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }

    Ok(PreparedMountPoint {
        winfsp_target: dir_path.to_string_lossy().into_owned(),
        display_path: dir_path,
        removed_empty_dir,
    })
}

fn compute_volume_serial(vfs: &RoVfs) -> u32 {
    if let Some(vol) = vfs.volumes().first() {
        let mut hash: u32 = 0x811C_9DC5;
        for b in vol.uuid.as_bytes() {
            hash ^= u32::from(*b);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        if hash != 0 {
            return hash;
        }
    }
    0x414D_4653 // "AMFS"
}

fn mount_and_serve_ro_blocking(
    cfg: FuseMountConfig,
    vfs: Arc<RoVfs>,
    volumes: &[MountedVolume],
) -> Result<WinFspSessionHandle, FuseError> {
    let lib = Arc::new(WinFspLibrary::load().map_err(|reason| FuseError::MountFailed {
        path: cfg.mount_point.clone(),
        reason,
    })?);

    let prepared = prepare_mount_point(&cfg.mount_point)?;
    let mut device_name_w = str_to_utf16_nul(FSP_FSCTL_DISK_DEVICE_NAME);
    let mut mount_point_w = str_to_utf16_nul(&prepared.winfsp_target);

    let preflight_st =
        unsafe { (lib.fsp_file_system_preflight)(device_name_w.as_mut_ptr(), mount_point_w.as_mut_ptr()) };
    if !nt_success(preflight_st) {
        prepared.restore_on_failure();
        return Err(FuseError::MountFailed {
            path: prepared.display_path,
            reason: format!(
                "FspFileSystemPreflight failed (NTSTATUS=0x{:08X})",
                preflight_st as u32
            ),
        });
    }

    let mut params = FSP_FSCTL_VOLUME_PARAMS::default();
    params.SectorSize = ALLOCATION_UNIT as u16;
    params.SectorsPerAllocationUnit = 1;
    params.MaxComponentLength = MAX_WIN_COMPONENT_WCHARS as u16;
    params.VolumeCreationTime = unix_to_filetime(now_epoch_secs(), 0);
    params.VolumeSerialNumber = compute_volume_serial(&vfs);
    params.FileInfoTimeout = u32::MAX;
    params.AdditionalFlags = FSP_VOL_ADD_FLAG_VOLUME_INFO_TIMEOUT_VALID
        | FSP_VOL_ADD_FLAG_DIR_INFO_TIMEOUT_VALID
        | FSP_VOL_ADD_FLAG_SECURITY_TIMEOUT_VALID;
    params.VolumeInfoTimeout = u32::MAX;
    params.DirInfoTimeout = u32::MAX;
    params.SecurityTimeout = u32::MAX;
    params.Flags = FSP_VOL_FLAG_CASE_PRESERVED_NAMES
        | FSP_VOL_FLAG_UNICODE_ON_DISK
        | FSP_VOL_FLAG_READ_ONLY_VOLUME
        | FSP_VOL_FLAG_POST_CLEANUP_WHEN_MODIFIED_ONLY
        | FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME
        | FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2
        | FSP_VOL_FLAG_POST_DISPOSITION_WHEN_NECESSARY_ONLY
        | FSP_VOL_FLAG_ALLOW_OPEN_IN_KERNEL_MODE;
    params.set_filesystem_name("AnyMacFS");

    let mut fs_ptr: *mut FSP_FILE_SYSTEM = std::ptr::null_mut();
    let create_st = unsafe {
        (lib.fsp_file_system_create)(
            device_name_w.as_mut_ptr(),
            &params,
            &RO_WINFSP_INTERFACE,
            &mut fs_ptr,
        )
    };
    if !nt_success(create_st) || fs_ptr.is_null() {
        prepared.restore_on_failure();
        return Err(FuseError::MountFailed {
            path: prepared.display_path,
            reason: format!(
                "FspFileSystemCreate failed (NTSTATUS=0x{:08X})",
                create_st as u32
            ),
        });
    }

    let counters = Arc::new(FuseCounters::new());
    let last_activity_ms = Arc::new(AtomicU64::new(now_epoch_ms()));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let routed_volumes = build_routed_volumes(&vfs, volumes);

    let session = Box::new(WinFspRoSession::new(
        Arc::clone(&vfs),
        Arc::clone(&lib),
        Arc::clone(&counters),
        Arc::clone(&last_activity_ms),
        Arc::clone(&shutting_down),
    ));
    let session_ptr = Box::into_raw(session);
    unsafe {
        (*fs_ptr).UserContext = session_ptr as *mut c_void;
    }

    let mount_st =
        unsafe { (lib.fsp_file_system_set_mount_point)(fs_ptr, mount_point_w.as_mut_ptr()) };
    if !nt_success(mount_st) {
        unsafe {
            (lib.fsp_file_system_delete)(fs_ptr);
            drop(Box::from_raw(session_ptr));
        }
        prepared.restore_on_failure();
        return Err(FuseError::MountFailed {
            path: prepared.display_path,
            reason: format!(
                "FspFileSystemSetMountPoint failed (NTSTATUS=0x{:08X})",
                mount_st as u32
            ),
        });
    }

    let actual_mount_point = unsafe {
        let ptr = (lib.fsp_file_system_mount_point_f)(fs_ptr);
        let s = utf16_to_string(ptr);
        if s.is_empty() {
            prepared.display_path.clone()
        } else {
            PathBuf::from(s)
        }
    };

    let thread_count = if cfg.worker_count > 0 {
        cfg.worker_count
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get() * 2)
            .unwrap_or(16)
            .clamp(8, 32)
    }
    .min(u32::MAX as usize) as u32;
    let start_st = unsafe { (lib.fsp_file_system_start_dispatcher)(fs_ptr, thread_count) };
    if !nt_success(start_st) {
        unsafe {
            (lib.fsp_file_system_remove_mount_point)(fs_ptr);
            (lib.fsp_file_system_delete)(fs_ptr);
            drop(Box::from_raw(session_ptr));
        }
        prepared.restore_on_failure();
        return Err(FuseError::MountFailed {
            path: actual_mount_point,
            reason: format!(
                "FspFileSystemStartDispatcher failed (NTSTATUS=0x{:08X})",
                start_st as u32
            ),
        });
    }

    info!(
        mount_point = %actual_mount_point.display(),
        read_only = true,
        volumes = routed_volumes.len(),
        "read-only WinFsp filesystem mounted"
    );

    Ok(WinFspSessionHandle {
        mount_point: actual_mount_point,
        routed_volumes,
        counters,
        last_activity_ms,
        shutting_down,
        mounted: Mutex::new(Some(MountedWinFsp {
            fs_ptr,
            session_ptr,
            lib,
        })),
    })
}

fn build_routed_volumes(vfs: &RoVfs, volumes: &[MountedVolume]) -> Vec<MountedVolumeRoute> {
    let ro_vols = vfs.volumes();
    let multi = vfs.is_multi_volume();
    let root_names: Vec<String> = if multi {
        vfs.read_dir_all(FUSE_ROOT_ID, false)
            .map(|entries| entries.into_iter().map(|e| e.name).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let use_passed = !volumes.is_empty() && volumes.len() == ro_vols.len();
    ro_vols
        .iter()
        .enumerate()
        .map(|(idx, rv)| {
            let mount_subpath = if !multi {
                "/".to_string()
            } else if let Some(dir_name) = root_names.get(idx) {
                format!("/{dir_name}")
            } else {
                format!("/{}", rv.name)
            };

            if use_passed {
                let mv = &volumes[idx];
                MountedVolumeRoute {
                    vol_id: mv.vol_id,
                    name: mv.name.clone(),
                    uuid: mv.uuid.clone(),
                    dev_id: mv.dev_id.clone(),
                    mount_subpath,
                    capacity_bytes: mv.capacity_bytes,
                    free_bytes: mv.free_bytes,
                    read_only: true,
                }
            } else {
                MountedVolumeRoute {
                    vol_id: rv.vol_id,
                    name: rv.name.clone(),
                    uuid: rv.uuid.clone(),
                    dev_id: rv.dev_id.clone(),
                    mount_subpath,
                    capacity_bytes: rv.capacity_bytes,
                    free_bytes: rv.free_bytes,
                    read_only: true,
                }
            }
        })
        .collect()
}

// ============================================================================
// Attribute & path resolution helpers
// ============================================================================

fn attr_to_win_attributes(attr: &RoAttr) -> u32 {
    match attr.kind {
        RoFileKind::Directory => FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_READONLY,
        _ => FILE_ATTRIBUTE_READONLY,
    }
}

fn attr_to_file_info(attr: &RoAttr) -> FSP_FSCTL_FILE_INFO {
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
        FileAttributes: attr_to_win_attributes(attr),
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

fn load_dir_index(vfs: &RoVfs, dir_ino: u64) -> Result<RoDirIndex, RoError> {
    let raw_entries = vfs.read_dir_all(dir_ino, true)?;
    let extra = if dir_ino != FUSE_ROOT_ID { 2 } else { 0 };
    let mut entries = Vec::with_capacity(raw_entries.len() + extra);
    let mut by_lower = HashMap::with_capacity(raw_entries.len());

    // Non-root directories must report "." and ".." on Windows.
    if dir_ino != FUSE_ROOT_ID {
        let self_attr = vfs.getattr(dir_ino)?;
        let self_info = attr_to_file_info(&self_attr);
        entries.push(CachedWinDirEntry {
            name_u16: vec![b'.' as u16],
            file_info: self_info,
        });
        entries.push(CachedWinDirEntry {
            name_u16: vec![b'.' as u16, b'.' as u16],
            file_info: self_info,
        });
    }

    for entry in raw_entries {
        let attr = match entry.attr {
            Some(a) => a,
            None => match vfs.getattr(entry.ino) {
                Ok(a) => a,
                Err(_) => continue,
            },
        };
        let display_name = sanitize_windows_name(&entry.name);
        let name_u16: Vec<u16> = display_name
            .encode_utf16()
            .take(MAX_WIN_COMPONENT_WCHARS)
            .collect();
        if name_u16.is_empty() {
            continue;
        }
        let raw_lower = entry.name.to_lowercase();
        let disp_lower = display_name.to_lowercase();
        by_lower
            .entry(raw_lower.clone())
            .or_insert_with(|| (entry.ino, attr, display_name.clone()));
        if disp_lower != raw_lower {
            by_lower
                .entry(disp_lower)
                .or_insert_with(|| (entry.ino, attr, display_name));
        }
        entries.push(CachedWinDirEntry {
            name_u16,
            file_info: attr_to_file_info(&attr),
        });
    }

    let marker_index: HashMap<Vec<u16>, usize> = entries
        .iter()
        .enumerate()
        .map(|(idx, e)| (e.name_u16.clone(), idx))
        .collect();

    Ok(RoDirIndex {
        entries,
        by_lower,
        marker_index,
    })
}

// ============================================================================
// WinFsp C ABI callbacks
// ============================================================================

#[inline]
unsafe fn session_ref<'a>(fs: *mut FSP_FILE_SYSTEM) -> Option<&'a WinFspRoSession> {
    if fs.is_null() {
        return None;
    }
    let ptr = unsafe { (*fs).UserContext } as *const WinFspRoSession;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

#[inline]
fn run_cb<F>(f: F) -> NTSTATUS
where
    F: FnOnce() -> NTSTATUS,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(st) => st,
        Err(_) => {
            warn!("panic caught across WinFsp FFI callback boundary");
            STATUS_INTERNAL_ERROR
        }
    }
}

unsafe extern "C" fn cb_get_volume_info(
    file_system: *mut FSP_FILE_SYSTEM,
    volume_info: *mut FSP_FSCTL_VOLUME_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if volume_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        session.touch_activity();

        let stat = match session.cached_statfs.get() {
            Some(&s) => {
                session.counters.inc_cache_hits();
                s
            }
            None => match session.vfs.statfs(FUSE_ROOT_ID) {
                Ok(s) => {
                    let _ = session.cached_statfs.set(s);
                    s
                }
                Err(e) => return ro_error_to_ntstatus(&e),
            },
        };
        let bs = u64::from(stat.bsize.max(4096));
        let info = unsafe { &mut *volume_info };
        info.TotalSize = stat.blocks.saturating_mul(bs);
        info.FreeSize = stat.bfree.saturating_mul(bs);
        info.VolumeLabel.fill(0);
        let label_len = session.volume_label_u16.len().min(info.VolumeLabel.len());
        info.VolumeLabel[..label_len].copy_from_slice(&session.volume_label_u16[..label_len]);
        info.VolumeLabelLength = (label_len * size_of::<u16>()) as u16;
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_set_volume_label(
    file_system: *mut FSP_FILE_SYSTEM,
    _volume_label: *mut u16,
    _volume_info: *mut FSP_FSCTL_VOLUME_INFO,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_get_security_by_name(
    file_system: *mut FSP_FILE_SYSTEM,
    file_name: *mut u16,
    p_file_attributes: *mut u32,
    security_descriptor: *mut c_void,
    p_security_descriptor_size: *mut usize,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        session.touch_activity();

        let path = unsafe { utf16_to_string(file_name) };
        let (_ino, attr) = match session.resolve_winfsp_path(&path) {
            Ok(v) => v,
            Err(st) => return st,
        };

        if !p_file_attributes.is_null() {
            unsafe {
                *p_file_attributes = attr_to_win_attributes(&attr);
            }
        }
        session.copy_security_descriptor(security_descriptor, p_security_descriptor_size)
    })
}

unsafe extern "C" fn cb_create(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_name: *mut u16,
    _create_options: u32,
    _granted_access: u32,
    _file_attributes: u32,
    _security_descriptor: *mut c_void,
    _allocation_size: u64,
    _p_file_context: *mut *mut c_void,
    _file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_open(
    file_system: *mut FSP_FILE_SYSTEM,
    file_name: *mut u16,
    create_options: u32,
    granted_access: u32,
    p_file_context: *mut *mut c_void,
    file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if p_file_context.is_null() || file_info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        session.touch_activity();

        if (granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA | GENERIC_WRITE)) != 0 {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let path = unsafe { utf16_to_string(file_name) };
        let (ino, attr) = match session.resolve_winfsp_path(&path) {
            Ok(v) => v,
            Err(st) => return st,
        };

        let is_dir = attr.kind == RoFileKind::Directory;
        let is_symlink = attr.kind == RoFileKind::Symlink;

        if (create_options & FILE_DIRECTORY_FILE) != 0 && !is_dir {
            return STATUS_NOT_A_DIRECTORY;
        }
        if (create_options & FILE_NON_DIRECTORY_FILE) != 0 && is_dir {
            return STATUS_FILE_IS_A_DIRECTORY;
        }

        // Only open the underlying APFS/HFS+ data stream eagerly when the caller actually
        // requested read/execute data access; metadata-only opens (e.g. `os.stat`, Explorer
        // attribute queries) skip B-tree extent loading and handle table locking completely.
        let wants_read_data = (granted_access & READ_DATA_ACCESS_MASK) != 0;
        let fh = if is_dir || !wants_read_data {
            0
        } else if is_symlink {
            session.vfs.open(ino).unwrap_or(0)
        } else {
            match session.vfs.open(ino) {
                Ok(h) => h,
                Err(e) => return ro_error_to_ntstatus(&e),
            }
        };

        let cached_file_info = attr_to_file_info(&attr);
        let ctx = Box::new(RoFileContext {
            ino,
            is_dir,
            is_symlink,
            fh: AtomicU64::new(fh),
            open_lock: Mutex::new(()),
            file_info: cached_file_info,
        });
        unsafe {
            *p_file_context = Box::into_raw(ctx) as *mut c_void;
            *file_info = cached_file_info;
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_overwrite(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _file_attributes: u32,
    _replace_file_attributes: u8,
    _allocation_size: u64,
    _file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_cleanup(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _file_name: *mut u16,
    _flags: u32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
    }));
}

unsafe extern "C" fn cb_close(file_system: *mut FSP_FILE_SYSTEM, file_context: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if file_context.is_null() {
            return;
        }
        let ctx = unsafe { Box::from_raw(file_context as *mut RoFileContext) };
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
            let fh = ctx.fh.load(Ordering::Acquire);
            if fh != 0 {
                session.vfs.release(fh);
            }
        }
    }));
}

unsafe extern "C" fn cb_read(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    buffer: *mut c_void,
    offset: u64,
    length: u32,
    p_bytes_transferred: *mut u32,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() || p_bytes_transferred.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        unsafe {
            *p_bytes_transferred = 0;
        }
        if length == 0 {
            return STATUS_SUCCESS;
        }
        if buffer.is_null() {
            return STATUS_INVALID_PARAMETER;
        }

        let ctx = unsafe { &*(file_context as *const RoFileContext) };
        if ctx.is_dir {
            return STATUS_FILE_IS_A_DIRECTORY;
        }

        let fh_opt = match ctx.get_or_open_fh(&session.vfs) {
            Ok(v) => v,
            Err(e) => return ro_error_to_ntstatus(&e),
        };

        let bytes_read = if let Some(fh) = fh_opt {
            // SAFETY: WinFsp guarantees `buffer` points to at least `length` writable bytes
            // for the duration of this `Read` callback.
            let dst = unsafe { std::slice::from_raw_parts_mut(buffer as *mut u8, length as usize) };
            match session.vfs.read_into(fh, offset, dst) {
                Ok(n) => n,
                Err(e) => return ro_error_to_ntstatus(&e),
            }
        } else if ctx.is_symlink {
            match session.vfs.readlink(ctx.ino) {
                Ok(target) => {
                    let bytes = target.as_bytes();
                    if offset >= bytes.len() as u64 {
                        0
                    } else {
                        let start = offset as usize;
                        let end = start.saturating_add(length as usize).min(bytes.len());
                        let n = end - start;
                        // SAFETY: `start + n <= bytes.len()` and `n <= length`, so both ranges
                        // are valid and non-overlapping.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                bytes.as_ptr().add(start),
                                buffer as *mut u8,
                                n,
                            );
                        }
                        n
                    }
                }
                Err(e) => return ro_error_to_ntstatus(&e),
            }
        } else {
            return STATUS_INVALID_HANDLE;
        };

        if bytes_read == 0 {
            return STATUS_END_OF_FILE;
        }

        unsafe {
            *p_bytes_transferred = bytes_read as u32;
        }
        session.counters.add_read_bytes(bytes_read as u64);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_write(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _buffer: *mut c_void,
    _offset: u64,
    _length: u32,
    _write_to_end_of_file: u8,
    _constrained_io: u8,
    _p_bytes_transferred: *mut u32,
    _file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_flush(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        session.touch_activity();
        if !file_context.is_null() && !file_info.is_null() {
            let ctx = unsafe { &*(file_context as *const RoFileContext) };
            unsafe {
                *file_info = ctx.file_info;
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_get_file_info(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() || file_info.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        let ctx = unsafe { &*(file_context as *const RoFileContext) };
        unsafe {
            *file_info = ctx.file_info;
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_set_basic_info(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _file_attributes: u32,
    _creation_time: u64,
    _last_access_time: u64,
    _last_write_time: u64,
    _change_time: u64,
    _file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_set_file_size(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _new_size: u64,
    _set_allocation_size: u8,
    _file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_can_delete(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _file_name: *mut u16,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_rename(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _file_name: *mut u16,
    _new_file_name: *mut u16,
    _replace_if_exists: u8,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_get_security(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    security_descriptor: *mut c_void,
    p_security_descriptor_size: *mut usize,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();
        session.copy_security_descriptor(security_descriptor, p_security_descriptor_size)
    })
}

unsafe extern "C" fn cb_set_security(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _security_information: u32,
    _modification_descriptor: *mut c_void,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_read_directory(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    _pattern: *mut u16,
    marker: *mut u16,
    buffer: *mut c_void,
    length: u32,
    p_bytes_transferred: *mut u32,
) -> NTSTATUS {
    // Compile-time check that the 640-byte stack scratch buffer holds any max-length entry.
    const _: () = assert!(
        size_of::<FSP_FSCTL_DIR_INFO>() + MAX_WIN_COMPONENT_WCHARS * size_of::<u16>()
            <= 80 * size_of::<u64>()
    );

    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() || p_bytes_transferred.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        let ctx = unsafe { &*(file_context as *const RoFileContext) };
        if !ctx.is_dir {
            return STATUS_NOT_A_DIRECTORY;
        }

        let dir_index = match session.get_or_load_dir_index(ctx.ino) {
            Ok(idx) => idx,
            Err(err) => return ro_error_to_ntstatus(&err),
        };
        let entries = &dir_index.entries;

        // O(1) pagination resume using WinFsp's standard NUL-terminated UTF-16 Marker string.
        let start_idx = if marker.is_null() {
            0
        } else {
            let mut mlen = 0usize;
            while unsafe { *marker.add(mlen) } != 0 {
                mlen += 1;
            }
            let marker_u16 = unsafe { std::slice::from_raw_parts(marker, mlen) };
            if let Some(&idx) = dir_index.marker_index.get(marker_u16) {
                idx + 1
            } else {
                let marker_str = String::from_utf16_lossy(marker_u16);
                entries
                    .iter()
                    .position(|e| {
                        String::from_utf16_lossy(&e.name_u16).eq_ignore_ascii_case(&marker_str)
                    })
                    .map(|idx| idx + 1)
                    .unwrap_or(entries.len())
            }
        };

        // 8-byte aligned stack buffer (640 bytes >= 104 + 255 * 2 = 614 bytes).
        let mut scratch = [0u64; 80];

        if start_idx < entries.len() {
            for entry in &entries[start_idx..] {
                let name_bytes = entry.name_u16.len() * size_of::<u16>();
                let total_bytes = size_of::<FSP_FSCTL_DIR_INFO>() + name_bytes;

                let dir_info_ptr = scratch.as_mut_ptr() as *mut FSP_FSCTL_DIR_INFO;
                // SAFETY: `scratch` is 8-byte aligned and at least `total_bytes` large
                // (guaranteed by the compile-time assertion above and `MAX_WIN_COMPONENT_WCHARS`).
                unsafe {
                    (*dir_info_ptr).Size = total_bytes as u16;
                    (*dir_info_ptr).FileInfo = entry.file_info;
                    (*dir_info_ptr).Padding = Default::default();
                    let dst_name = (*dir_info_ptr).FileNameBuf.as_mut_ptr();
                    std::ptr::copy_nonoverlapping(
                        entry.name_u16.as_ptr(),
                        dst_name,
                        entry.name_u16.len(),
                    );
                }

                let added = unsafe {
                    (session.lib.fsp_file_system_add_dir_info)(
                        dir_info_ptr,
                        buffer,
                        length,
                        p_bytes_transferred,
                    )
                };
                if added == 0 {
                    // Buffer full; WinFsp will resume with Marker set to the last added entry name.
                    return STATUS_SUCCESS;
                }
            }
        }

        // Signal end-of-directory marker.
        unsafe {
            (session.lib.fsp_file_system_add_dir_info)(
                std::ptr::null_mut(),
                buffer,
                length,
                p_bytes_transferred,
            );
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_get_dir_info_by_name(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_name: *mut u16,
    dir_info: *mut FSP_FSCTL_DIR_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() || dir_info.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        let ctx = unsafe { &*(file_context as *const RoFileContext) };
        if !ctx.is_dir {
            return STATUS_NOT_A_DIRECTORY;
        }

        let child_name = unsafe { utf16_to_string(file_name) };
        if child_name.is_empty() {
            return STATUS_OBJECT_NAME_NOT_FOUND;
        }

        let (_child_ino, attr, display_name) =
            match session.lookup_child_in_dir(ctx.ino, &child_name) {
                Ok(v) => v,
                Err(e) => return ro_error_to_ntstatus(&e),
            };

        let mut name_buf = [0u16; MAX_WIN_COMPONENT_WCHARS];
        let mut name_len = 0usize;
        for unit in display_name.encode_utf16().take(MAX_WIN_COMPONENT_WCHARS) {
            name_buf[name_len] = unit;
            name_len += 1;
        }
        let total_bytes = size_of::<FSP_FSCTL_DIR_INFO>() + name_len * size_of::<u16>();

        unsafe {
            (*dir_info).Size = total_bytes as u16;
            (*dir_info).FileInfo = attr_to_file_info(&attr);
            (*dir_info).Padding = Default::default();
            std::ptr::copy_nonoverlapping(
                name_buf.as_ptr(),
                (*dir_info).FileNameBuf.as_mut_ptr(),
                name_len,
            );
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_set_delete(
    file_system: *mut FSP_FILE_SYSTEM,
    _file_context: *mut c_void,
    _file_name: *mut u16,
    _delete_file: u8,
) -> NTSTATUS {
    run_cb(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
        }
        STATUS_MEDIA_WRITE_PROTECTED
    })
}

unsafe extern "C" fn cb_dispatcher_stopped(
    file_system: *mut FSP_FILE_SYSTEM,
    normally: u8,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.shutting_down.store(true, Ordering::Release);
            debug!(
                normally = normally != 0,
                "WinFsp read-only dispatcher stopped"
            );
        }
    }));
}

/// Static immutable WinFsp callback dispatch table (fixed address for lifetime of process).
static RO_WINFSP_INTERFACE: FSP_FILE_SYSTEM_INTERFACE = {
    let mut iface = FSP_FILE_SYSTEM_INTERFACE::empty();
    iface.GetVolumeInfo = Some(cb_get_volume_info);
    iface.SetVolumeLabel = Some(cb_set_volume_label);
    iface.GetSecurityByName = Some(cb_get_security_by_name);
    iface.Create = Some(cb_create);
    iface.Open = Some(cb_open);
    iface.Overwrite = Some(cb_overwrite);
    iface.Cleanup = Some(cb_cleanup);
    iface.Close = Some(cb_close);
    iface.Read = Some(cb_read);
    iface.Write = Some(cb_write);
    iface.Flush = Some(cb_flush);
    iface.GetFileInfo = Some(cb_get_file_info);
    iface.SetBasicInfo = Some(cb_set_basic_info);
    iface.SetFileSize = Some(cb_set_file_size);
    iface.CanDelete = Some(cb_can_delete);
    iface.Rename = Some(cb_rename);
    iface.GetSecurity = Some(cb_get_security);
    iface.SetSecurity = Some(cb_set_security);
    iface.ReadDirectory = Some(cb_read_directory);
    iface.GetDirInfoByName = Some(cb_get_dir_info_by_name);
    iface.SetDelete = Some(cb_set_delete);
    iface.DispatcherStopped = Some(cb_dispatcher_stopped);
    iface
};
