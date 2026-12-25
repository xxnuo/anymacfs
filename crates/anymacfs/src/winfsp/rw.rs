// SPDX-License-Identifier: Apache-2.0

//! Full read/write Windows WinFsp adapter backed by [`crate::net::AgentPool`] RPCs.
//!
//! Mirrors Linux `crates/anymacfs/src/fuse/fs.rs` and Windows read-only `winfsp/ro.rs`:
//! - Single-volume mounts map the volume root directly at `\`.
//! - Multi-volume mounts expose a synthetic read-only root `\` with one deduplicated
//!   subdirectory per mounted volume (`\<vol_name>`).
//! - Per-volume `read_only` and global `cfg.read_only` are strictly enforced: mutating
//!   operations on read-only targets return `STATUS_MEDIA_WRITE_PROTECTED`.
//! - WinFsp dispatcher callbacks execute on native OS threads and safely invoke async
//!   `AgentPool` RPCs via `tokio::runtime::Handle::block_on`.
//! - Windows-illegal filename characters (`<>:"/\|?*`, control chars, trailing dots/spaces)
//!   are losslessly round-tripped via [`sanitize_windows_name`] / [`unsanitize_windows_name`].

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::fs::{
    DirEntryPlus, FileKind, FlushReq, FsyncReq, GetattrReq, HandleTarget, MkdirReq, NodeTarget,
    OpenReq, OpenResp, OpendirResp, PathTarget, ReadReq, ReaddirPlusReq, ReaddirPlusResp,
    ReadlinkResp, ReleaseReq, ReleasedirReq, RenameReq, SetattrReq, StatAttr, StatFsInfo,
    StatfsReq, WriteHeader, WriteResp, PROTO_O_CREAT, PROTO_O_EXCL, PROTO_O_RDONLY, PROTO_O_RDWR,
    PROTO_RENAME_NOREPLACE, SETATTR_ATIME, SETATTR_CRTIME, SETATTR_MODE, SETATTR_MTIME,
    SETATTR_SIZE, STATELESS_EOF_DH_FLAG,
};
use anymacfs_proto::Opcode;
use tokio::runtime::Handle as TokioHandle;
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation::{LocalFree, BOOL, HLOCAL};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
};

use crate::fuse::cache::{join_rel_path, InodeTable, FUSE_ROOT_ID};
use crate::fuse::{
    FuseCounters, FuseError, FuseMountConfig, FuseStatsSnapshot, MountedVolumeRoute,
};
use crate::net::pool::{AgentPool, RpcError};
use crate::winfsp::ffi::{
    pick_free_drive_letter, WinFspLibrary, FSP_CLEANUP_DELETE, FSP_FILE_SYSTEM,
    FSP_FILE_SYSTEM_INTERFACE, FSP_FSCTL_DIR_INFO, FSP_FSCTL_DISK_DEVICE_NAME, FSP_FSCTL_FILE_INFO,
    FSP_FSCTL_VOLUME_INFO, FSP_FSCTL_VOLUME_PARAMS, FSP_VOL_FLAG_CASE_PRESERVED_NAMES,
    FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME, FSP_VOL_FLAG_POST_CLEANUP_WHEN_MODIFIED_ONLY,
    FSP_VOL_FLAG_READ_ONLY_VOLUME, FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2,
    FSP_VOL_FLAG_UNICODE_ON_DISK,
};
use crate::winfsp::util::{
    filetime_to_unix, normalize_winfsp_path, nt_success, posix_errno_to_ntstatus,
    sanitize_windows_name, str_to_utf16_nul, unix_to_filetime, unsanitize_windows_name,
    utf16_to_string, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW, STATUS_CANNOT_DELETE,
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INTERNAL_ERROR, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR,
    STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    STATUS_SUCCESS, STATUS_UNSUCCESSFUL,
};

/// Alias matching [`crate::winfsp::ro::FuseStats`].
pub type FuseStats = FuseCounters;
/// Convenience alias matching [`crate::winfsp::ro::WinFspRoSession`].
pub type WinFspRwSession = WinFspRwFs;

/// Allocation unit size advertised to Windows (4 KiB).
const ALLOCATION_UNIT: u64 = 4096;
/// Maximum payload chunk per `OP_READ` / `OP_WRITE` RPC (4 MiB).
const MAX_IO_CHUNK: usize = 4 * 1024 * 1024;
/// Maximum byte budget per `OP_READDIRPLUS` pagination RPC (256 KiB).
const READDIRPLUS_MAX_BYTES: u32 = 256 * 1024;
/// Maximum UTF-16 code units copied into `FSP_FSCTL_DIR_INFO::FileNameBuf`.
const MAX_WIN_COMPONENT_WCHARS: usize = 255;

/// NTSTATUS `STATUS_NOT_SAME_DEVICE` (`0xC00000D4`), returned on cross-volume renames.
const STATUS_NOT_SAME_DEVICE: NTSTATUS = 0xC000_00D4u32 as i32;

// NT CreateOptions bits.
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;

// NT DesiredAccess / GrantedAccess masks.
const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_EXECUTE: u32 = 0x0000_0020;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_READ: u32 = 0x8000_0000;

const WRITE_DATA_ACCESS_MASK: u32 =
    FILE_WRITE_DATA | FILE_APPEND_DATA | GENERIC_WRITE | GENERIC_ALL;
const READ_DATA_ACCESS_MASK: u32 = FILE_READ_DATA | FILE_EXECUTE | GENERIC_READ | GENERIC_ALL;

// SDDL revision 1 (`SDDL_REVISION_1`).
const SDDL_REVISION_1: u32 = 1;
/// Permissive self-relative security descriptor string (`O:BAG:BAD:P(A;;FA;;;WD)`).
const DEFAULT_RW_SDDL: &str = "O:BAG:BAD:P(A;;FA;;;WD)";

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

/// Builds the permissive self-relative security descriptor once at session creation.
fn build_default_security_descriptor() -> Vec<u8> {
    let sddl = str_to_utf16_nul(DEFAULT_RW_SDDL);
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
        let bytes =
            unsafe { std::slice::from_raw_parts(sd_ptr as *const u8, sd_len as usize) }.to_vec();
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

// ============================================================================
// Routing, File Context, and Session State (`WinFspRwFs`)
// ============================================================================

#[derive(Debug, Clone)]
struct VolumeMeta {
    vol_id: u32,
    synth_ino: u64,
    dir_name: String,
    display_name: String,
    original_name: String,
    uuid: String,
    capacity_bytes: u64,
    free_bytes: u64,
    read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedTarget {
    /// Synthetic read-only root `\` in multi-volume mode.
    VirtualRoot,
    /// Path inside a mounted macOS volume (`rel_path == ""` is the volume root).
    VolumePath {
        vol_id: u32,
        rel_path: String,
        read_only: bool,
    },
}

/// Open guest file handle tracked inside [`RwFileContext`].
#[derive(Debug, Clone, Copy)]
struct OpenGuestHandle {
    vol_id: u32,
    fh: u64,
    writable: bool,
}

/// Cached directory entry prepared for WinFsp `ReadDirectory` pagination.
struct CachedWinDirEntry {
    display_name: String,
    name_u16: Vec<u16>,
    file_info: FSP_FSCTL_FILE_INFO,
}

/// Per-open-handle context (`UmFileContextIsUserContext2 = 1`).
struct RwFileContext {
    target: Mutex<ResolvedTarget>,
    is_dir: bool,
    is_symlink: bool,
    open_handle: Mutex<Option<OpenGuestHandle>>,
    dirty: AtomicBool,
    dir_cache: Mutex<Option<Vec<CachedWinDirEntry>>>,
}

impl RwFileContext {
    fn snapshot_target(&self) -> ResolvedTarget {
        self.target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_target(&self, new_target: ResolvedTarget) {
        *self.target.lock().unwrap_or_else(|e| e.into_inner()) = new_target;
    }

    fn current_handle(&self) -> Option<OpenGuestHandle> {
        *self.open_handle.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Shared read/write WinFsp filesystem engine referenced via `FSP_FILE_SYSTEM::UserContext`.
pub struct WinFspRwFs {
    pool: Arc<AgentPool>,
    rt: TokioHandle,
    lib: Arc<WinFspLibrary>,
    volumes: Vec<VolumeMeta>,
    multi_volume: bool,
    global_read_only: bool,
    ignore_permissions: bool,
    counters: Arc<FuseCounters>,
    last_activity_ms: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    sd_bytes: Vec<u8>,
    volume_label_u16: Vec<u16>,
    mount_filetime: u64,
}

impl WinFspRwFs {
    fn new(
        pool: Arc<AgentPool>,
        rt: TokioHandle,
        lib: Arc<WinFspLibrary>,
        inode_table: &InodeTable,
        cfg: &FuseMountConfig,
        counters: Arc<FuseCounters>,
        last_activity_ms: Arc<AtomicU64>,
        shutting_down: Arc<AtomicBool>,
    ) -> Self {
        let multi_volume = inode_table.is_multi_volume();
        let volumes: Vec<VolumeMeta> = inode_table
            .synthetic_volumes()
            .iter()
            .map(|sv| VolumeMeta {
                vol_id: sv.vol_id,
                synth_ino: sv.ino,
                dir_name: sv.dir_name.clone(),
                display_name: sanitize_windows_name(&sv.dir_name),
                original_name: sv.original_name.clone(),
                uuid: sv.uuid.clone(),
                capacity_bytes: sv.capacity_bytes,
                free_bytes: sv.free_bytes,
                read_only: cfg.read_only || sv.read_only,
            })
            .collect();

        let global_read_only = cfg.read_only || volumes.iter().all(|v| v.read_only);
        let label = if !multi_volume {
            volumes
                .first()
                .map(|v| v.original_name.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("AnyMacFS")
        } else {
            "AnyMacFS"
        };
        let volume_label_u16: Vec<u16> = label.encode_utf16().take(32).collect();

        Self {
            pool,
            rt,
            lib,
            volumes,
            multi_volume,
            global_read_only,
            ignore_permissions: cfg.ignore_permissions,
            counters,
            last_activity_ms,
            shutting_down,
            sd_bytes: build_default_security_descriptor(),
            volume_label_u16,
            mount_filetime: unix_to_filetime(now_epoch_secs(), 0),
        }
    }

    #[inline]
    fn touch_activity(&self) {
        self.counters.inc_ops();
        self.last_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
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

    fn find_volume_by_component(&self, comp: &str) -> Option<&VolumeMeta> {
        if let Some(v) = self
            .volumes
            .iter()
            .find(|v| v.dir_name == comp || v.display_name == comp)
        {
            return Some(v);
        }
        let unsanitized = unsanitize_windows_name(comp);
        if unsanitized != comp {
            if let Some(v) = self
                .volumes
                .iter()
                .find(|v| v.dir_name == unsanitized || v.display_name == unsanitized)
            {
                return Some(v);
            }
        }
        self.volumes.iter().find(|v| {
            v.dir_name.eq_ignore_ascii_case(&unsanitized)
                || v.display_name.eq_ignore_ascii_case(comp)
        })
    }

    /// Resolves a WinFsp path (e.g. `\`, `\dir\file.txt`) into a [`ResolvedTarget`].
    fn resolve_path(&self, raw_path: &str) -> Result<ResolvedTarget, NTSTATUS> {
        let components = normalize_winfsp_path(raw_path);
        if !self.multi_volume {
            let vol = self.volumes.first().ok_or(STATUS_INTERNAL_ERROR)?;
            let rel_path = if components.is_empty() {
                String::new()
            } else {
                components
                    .iter()
                    .map(|c| unsanitize_windows_name(c))
                    .collect::<Vec<_>>()
                    .join("/")
            };
            return Ok(ResolvedTarget::VolumePath {
                vol_id: vol.vol_id,
                rel_path,
                read_only: vol.read_only,
            });
        }

        if components.is_empty() {
            return Ok(ResolvedTarget::VirtualRoot);
        }

        let Some(vol) = self.find_volume_by_component(&components[0]) else {
            return Err(if components.len() > 1 {
                STATUS_OBJECT_PATH_NOT_FOUND
            } else {
                STATUS_OBJECT_NAME_NOT_FOUND
            });
        };

        let rel_path = if components.len() == 1 {
            String::new()
        } else {
            components[1..]
                .iter()
                .map(|c| unsanitize_windows_name(c))
                .collect::<Vec<_>>()
                .join("/")
        };

        Ok(ResolvedTarget::VolumePath {
            vol_id: vol.vol_id,
            rel_path,
            read_only: vol.read_only,
        })
    }

    fn virtual_root_file_info(&self) -> FSP_FSCTL_FILE_INFO {
        FSP_FSCTL_FILE_INFO {
            FileAttributes: FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_READONLY,
            ReparseTag: 0,
            AllocationSize: 0,
            FileSize: 0,
            CreationTime: self.mount_filetime,
            LastAccessTime: self.mount_filetime,
            LastWriteTime: self.mount_filetime,
            ChangeTime: self.mount_filetime,
            IndexNumber: FUSE_ROOT_ID,
            HardLinks: 0,
            EaSize: 0,
        }
    }

    fn fallback_volume_dir_info(&self, vol: &VolumeMeta) -> FSP_FSCTL_FILE_INFO {
        FSP_FSCTL_FILE_INFO {
            FileAttributes: FILE_ATTRIBUTE_DIRECTORY
                | if vol.read_only {
                    FILE_ATTRIBUTE_READONLY
                } else {
                    0
                },
            ReparseTag: 0,
            AllocationSize: 0,
            FileSize: 0,
            CreationTime: self.mount_filetime,
            LastAccessTime: self.mount_filetime,
            LastWriteTime: self.mount_filetime,
            ChangeTime: self.mount_filetime,
            IndexNumber: vol.synth_ino,
            HardLinks: 0,
            EaSize: 0,
        }
    }

    // ========================================================================
    // Synchronous AgentPool RPC wrappers (safe on WinFsp OS dispatcher threads)
    // ========================================================================

    fn rpc_lookup(&self, vol_id: u32, rel_path: &str) -> Result<StatAttr, NTSTATUS> {
        let req = PathTarget::new(vol_id, rel_path)
            .encode()
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Lookup, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        StatAttr::decode(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_getattr(&self, target: NodeTarget) -> Result<StatAttr, NTSTATUS> {
        let req = GetattrReq { target }
            .encode()
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Getattr, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        StatAttr::decode(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_setattr(&self, req: &SetattrReq) -> Result<StatAttr, NTSTATUS> {
        let encoded = req.encode().map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Setattr, 0, &encoded))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        StatAttr::decode(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_statfs(&self, vol_id: u32) -> Result<StatFsInfo, NTSTATUS> {
        let req = StatfsReq { vol_id }.encode();
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Statfs, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        StatFsInfo::decode(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_open(
        &self,
        vol_id: u32,
        rel_path: &str,
        flags: u32,
        mode: u32,
    ) -> Result<OpenResp, NTSTATUS> {
        let req = OpenReq {
            vol_id,
            rel_path: rel_path.to_string(),
            flags,
            mode,
        }
        .encode()
        .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Open, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        OpenResp::decode(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_read(
        &self,
        vol_id: u32,
        fh: u64,
        offset: u64,
        size: u32,
        out_buf: &mut Vec<u8>,
    ) -> Result<(), NTSTATUS> {
        let req = ReadReq {
            vol_id,
            fh,
            offset,
            size,
        }
        .encode();
        let conn = self.pool.read_conn_for_size(size as usize);
        self.rt
            .block_on(conn.call_into(Opcode::Read, 0, &req, out_buf))
            .map_err(|e| rpc_error_to_ntstatus(&e))
    }

    fn rpc_write(
        &self,
        vol_id: u32,
        fh: u64,
        offset: u64,
        data: &[u8],
        resp_buf: &mut Vec<u8>,
    ) -> Result<u32, NTSTATUS> {
        let hdr = WriteHeader {
            vol_id,
            fh,
            offset,
            write_flags: 0,
        }
        .encode();
        let conn = self.pool.write_conn_for_size(data.len());
        self.rt
            .block_on(conn.call_vectored_into(Opcode::Write, 0, &[&hdr, data], resp_buf))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        let resp = WriteResp::decode(resp_buf).map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        Ok(resp.written)
    }

    fn rpc_flush(&self, vol_id: u32, fh: u64) -> Result<(), NTSTATUS> {
        let req = FlushReq {
            vol_id,
            fh,
            lock_owner: 0,
        }
        .encode();
        let _ = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Flush, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
    }

    fn rpc_fsync(&self, vol_id: u32, fh: u64, datasync: bool) -> Result<(), NTSTATUS> {
        let req = FsyncReq {
            vol_id,
            fh,
            datasync,
        }
        .encode();
        let _ = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Fsync, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
    }

    fn rpc_release(&self, vol_id: u32, fh: u64) -> Result<(), NTSTATUS> {
        let req = ReleaseReq {
            vol_id,
            fh,
            flags: 0,
        }
        .encode();
        let _ = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Release, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
    }

    fn rpc_mkdir(&self, vol_id: u32, rel_path: &str, mode: u32) -> Result<StatAttr, NTSTATUS> {
        let req = MkdirReq {
            vol_id,
            rel_path: rel_path.to_string(),
            mode,
            umask: 0,
        }
        .encode()
        .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Mkdir, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        StatAttr::decode(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_unlink(&self, vol_id: u32, rel_path: &str) -> Result<(), NTSTATUS> {
        let req = PathTarget::new(vol_id, rel_path)
            .encode()
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let _ = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Unlink, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
    }

    fn rpc_rmdir(&self, vol_id: u32, rel_path: &str) -> Result<(), NTSTATUS> {
        let req = PathTarget::new(vol_id, rel_path)
            .encode()
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let _ = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Rmdir, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
    }

    fn rpc_rename(
        &self,
        vol_id: u32,
        old_path: &str,
        new_path: &str,
        flags: u32,
    ) -> Result<(), NTSTATUS> {
        let req = RenameReq {
            vol_id,
            old_path: old_path.to_string(),
            new_path: new_path.to_string(),
            flags,
        }
        .encode()
        .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let _ = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Rename, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
    }

    fn rpc_readlink(&self, vol_id: u32, rel_path: &str) -> Result<String, NTSTATUS> {
        let req = PathTarget::new(vol_id, rel_path)
            .encode()
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Readlink, 0, &req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        ReadlinkResp::decode(&payload)
            .map(|r| r.target)
            .map_err(|_| STATUS_IO_DEVICE_ERROR)
    }

    fn rpc_releasedir(&self, vol_id: u32, dh: u64) {
        if (dh & STATELESS_EOF_DH_FLAG) != 0 {
            return;
        }
        let req = ReleasedirReq { vol_id, dh }.encode();
        if let Err(e) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Releasedir, 0, &req))
        {
            debug!(vol_id, dh, error = %e, "OP_RELEASEDIR failed");
        }
    }

    /// Reads all directory entries in `(vol_id, rel_path)` via `OP_OPENDIR` + `OP_READDIRPLUS`
    /// + `OP_RELEASEDIR`. When `stop_on_first_real_entry` is `true`, stops as soon as any entry
    /// other than `.` or `..` is discovered (fast non-empty check for `CanDelete`).
    fn rpc_list_dir(
        &self,
        vol_id: u32,
        rel_path: &str,
        stop_on_first_real_entry: bool,
    ) -> Result<Vec<DirEntryPlus>, NTSTATUS> {
        let open_req = PathTarget::new(vol_id, rel_path)
            .encode()
            .map_err(|_| STATUS_INVALID_PARAMETER)?;
        let (_, payload) = self
            .rt
            .block_on(self.pool.meta_conn().call(Opcode::Opendir, 0, &open_req))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;

        let (dh, initial) = OpendirResp::decode_ext(&payload).map_err(|_| STATUS_IO_DEVICE_ERROR)?;

        let mut all = Vec::new();
        let mut offset = 0u64;
        let mut eof = false;

        if let Some(init) = initial {
            eof = init.eof;
            if let Some(last) = init.entries.last() {
                offset = last.off;
            }
            if stop_on_first_real_entry
                && init
                    .entries
                    .iter()
                    .any(|e| e.name != "." && e.name != "..")
            {
                self.rpc_releasedir(vol_id, dh);
                all.extend(init.entries);
                return Ok(all);
            }
            all.extend(init.entries);
        }

        let mut resp_buf = Vec::new();
        let result = (|| -> Result<(), NTSTATUS> {
            while !eof {
                let rd_req = ReaddirPlusReq {
                    vol_id,
                    dh,
                    offset,
                    max_bytes: READDIRPLUS_MAX_BYTES,
                }
                .encode();
                self.rt
                    .block_on(
                        self.pool
                            .meta_conn()
                            .call_into(Opcode::Readdirplus, 0, &rd_req, &mut resp_buf),
                    )
                    .map_err(|e| rpc_error_to_ntstatus(&e))?;
                let batch =
                    ReaddirPlusResp::decode(&resp_buf).map_err(|_| STATUS_IO_DEVICE_ERROR)?;
                eof = batch.eof;
                if batch.entries.is_empty() {
                    break;
                }
                if let Some(last) = batch.entries.last() {
                    offset = last.off;
                } else {
                    offset = offset.saturating_add(batch.entries.len() as u64);
                }
                let found_real = stop_on_first_real_entry
                    && batch
                        .entries
                        .iter()
                        .any(|e| e.name != "." && e.name != "..");
                all.extend(batch.entries);
                if found_real {
                    break;
                }
            }
            Ok(())
        })();

        self.rpc_releasedir(vol_id, dh);
        result?;
        Ok(all)
    }

    /// Ensures `ctx` has an open guest file handle with the required writability, lazily opening
    /// or upgrading a read-only handle when needed.
    fn ensure_open_fh(
        &self,
        ctx: &RwFileContext,
        need_writable: bool,
    ) -> Result<OpenGuestHandle, NTSTATUS> {
        let mut guard = ctx.open_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = *guard {
            if !need_writable || h.writable {
                return Ok(h);
            }
        }

        let target = ctx.snapshot_target();
        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = target
        else {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        };
        if need_writable && (self.global_read_only || read_only) {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }

        let flags = if need_writable {
            PROTO_O_RDWR
        } else {
            PROTO_O_RDONLY
        };
        let resp = self.rpc_open(vol_id, &rel_path, flags, 0)?;
        let new_handle = OpenGuestHandle {
            vol_id,
            fh: resp.fh,
            writable: need_writable,
        };

        // Release any previous read-only guest handle being upgraded to R/W.
        if let Some(old) = guard.replace(new_handle) {
            if let Err(st) = self.rpc_release(old.vol_id, old.fh) {
                debug!(
                    vol_id = old.vol_id,
                    fh = old.fh,
                    status = st,
                    "failed to release upgraded read-only guest handle"
                );
            }
        }
        Ok(new_handle)
    }

    fn load_dir_entries(&self, target: &ResolvedTarget) -> Result<Vec<CachedWinDirEntry>, NTSTATUS> {
        let mut out = Vec::new();

        match target {
            ResolvedTarget::VirtualRoot => {
                for vol in &self.volumes {
                    let file_info = match self.rpc_getattr(NodeTarget::Path(PathTarget::new(
                        vol.vol_id,
                        String::new(),
                    ))) {
                        Ok(attr) => {
                            let mut fi = stat_attr_to_file_info(
                                &attr,
                                vol.read_only,
                                self.ignore_permissions,
                            );
                            fi.IndexNumber = vol.synth_ino;
                            fi
                        }
                        Err(_) => self.fallback_volume_dir_info(vol),
                    };
                    let name_u16: Vec<u16> = vol
                        .display_name
                        .encode_utf16()
                        .take(MAX_WIN_COMPONENT_WCHARS)
                        .collect();
                    if !name_u16.is_empty() {
                        out.push(CachedWinDirEntry {
                            display_name: vol.display_name.clone(),
                            name_u16,
                            file_info,
                        });
                    }
                }
                Ok(out)
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                // Non-root directories must report "." and ".." on Windows.
                let is_mount_root = !self.multi_volume && rel_path.is_empty();
                if !is_mount_root {
                    let self_attr =
                        self.rpc_getattr(NodeTarget::Path(PathTarget::new(*vol_id, rel_path)))?;
                    let self_info =
                        stat_attr_to_file_info(&self_attr, *read_only, self.ignore_permissions);
                    out.push(CachedWinDirEntry {
                        display_name: ".".to_string(),
                        name_u16: vec![b'.' as u16],
                        file_info: self_info,
                    });
                    out.push(CachedWinDirEntry {
                        display_name: "..".to_string(),
                        name_u16: vec![b'.' as u16, b'.' as u16],
                        file_info: self_info,
                    });
                }

                let entries = self.rpc_list_dir(*vol_id, rel_path, false)?;
                for entry in entries {
                    if entry.name == "." || entry.name == ".." {
                        continue;
                    }
                    let display_name = sanitize_windows_name(&entry.name);
                    let name_u16: Vec<u16> = display_name
                        .encode_utf16()
                        .take(MAX_WIN_COMPONENT_WCHARS)
                        .collect();
                    if name_u16.is_empty() {
                        continue;
                    }
                    out.push(CachedWinDirEntry {
                        display_name,
                        name_u16,
                        file_info: stat_attr_to_file_info(
                            &entry.attr,
                            *read_only,
                            self.ignore_permissions,
                        ),
                    });
                }
                Ok(out)
            }
        }
    }
}

// ============================================================================
// Mount Handle (`WinFspRwHandle`) & Lifecycle
// ============================================================================

struct MountedWinFspRw {
    fs_ptr: *mut FSP_FILE_SYSTEM,
    session_ptr: *mut WinFspRwFs,
    lib: Arc<WinFspLibrary>,
}

// SAFETY: Access to `MountedWinFspRw` is serialized behind a `Mutex` inside `WinFspRwHandle`
// and teardown stops the WinFsp dispatcher before freeing `fs_ptr`, `session_ptr`, and `lib`.
unsafe impl Send for MountedWinFspRw {}

impl MountedWinFspRw {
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

/// Handle to a running read/write WinFsp mount session backed by [`AgentPool`].
///
/// Matches [`crate::winfsp::ro::WinFspSessionHandle`] and Linux [`crate::fuse::FuseSessionHandle`].
pub struct WinFspRwHandle {
    pub mount_point: PathBuf,
    pub routed_volumes: Vec<MountedVolumeRoute>,
    counters: Arc<FuseCounters>,
    last_activity_ms: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    mounted: Mutex<Option<MountedWinFspRw>>,
}

impl WinFspRwHandle {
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
                "WinFsp R/W volume unmounted"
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
                "WinFsp R/W volume unmounted"
            );
        }
        Ok(())
    }
}

impl Drop for WinFspRwHandle {
    fn drop(&mut self) {
        let _ = self.unmount_blocking();
    }
}

/// Mounts `volumes` via WinFsp (`winfsp-x64.dll`) backed by `pool` and starts the WinFsp
/// user-mode dispatcher.
///
/// Mirrors Linux [`crate::fuse::mount_and_serve`].
pub async fn mount_and_serve(
    cfg: FuseMountConfig,
    pool: Arc<AgentPool>,
    volumes: &[MountedVolume],
) -> Result<WinFspRwHandle, FuseError> {
    let rt = TokioHandle::current();
    let volumes_owned = volumes.to_vec();
    let mp_for_err = cfg.mount_point.clone();

    tokio::task::spawn_blocking(move || mount_and_serve_blocking(cfg, pool, &volumes_owned, rt))
        .await
        .map_err(|e| FuseError::MountFailed {
            path: mp_for_err,
            reason: format!("WinFsp R/W mount task panicked: {e}"),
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

fn compute_volume_serial(volumes: &[VolumeMeta]) -> u32 {
    if let Some(vol) = volumes.first() {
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

fn mount_and_serve_blocking(
    cfg: FuseMountConfig,
    pool: Arc<AgentPool>,
    volumes: &[MountedVolume],
    rt: TokioHandle,
) -> Result<WinFspRwHandle, FuseError> {
    let inode_table = InodeTable::new(volumes)?;
    let lib = Arc::new(WinFspLibrary::load().map_err(|reason| FuseError::MountFailed {
        path: cfg.mount_point.clone(),
        reason,
    })?);

    let prepared = prepare_mount_point(&cfg.mount_point)?;
    let mut device_name_w = str_to_utf16_nul(FSP_FSCTL_DISK_DEVICE_NAME);
    let mut mount_point_w = str_to_utf16_nul(&prepared.winfsp_target);

    let preflight_st = unsafe {
        (lib.fsp_file_system_preflight)(device_name_w.as_mut_ptr(), mount_point_w.as_mut_ptr())
    };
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

    let counters = Arc::new(FuseCounters::new());
    let last_activity_ms = Arc::new(AtomicU64::new(now_epoch_ms()));
    let shutting_down = Arc::new(AtomicBool::new(false));

    let session = Box::new(WinFspRwFs::new(
        pool,
        rt,
        Arc::clone(&lib),
        &inode_table,
        &cfg,
        Arc::clone(&counters),
        Arc::clone(&last_activity_ms),
        Arc::clone(&shutting_down),
    ));

    let global_read_only = session.global_read_only;
    let serial = compute_volume_serial(&session.volumes);

    let mut routed_volumes = inode_table.routed_volumes();
    if cfg.read_only {
        for rv in &mut routed_volumes {
            rv.read_only = true;
        }
    }

    let mut flags = FSP_VOL_FLAG_CASE_PRESERVED_NAMES
        | FSP_VOL_FLAG_UNICODE_ON_DISK
        | FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME
        | FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2;
    if global_read_only {
        flags |= FSP_VOL_FLAG_READ_ONLY_VOLUME | FSP_VOL_FLAG_POST_CLEANUP_WHEN_MODIFIED_ONLY;
    }

    let mut params = FSP_FSCTL_VOLUME_PARAMS::default();
    params.SectorSize = ALLOCATION_UNIT as u16;
    params.SectorsPerAllocationUnit = 1;
    params.MaxComponentLength = MAX_WIN_COMPONENT_WCHARS as u16;
    params.VolumeCreationTime = session.mount_filetime;
    params.VolumeSerialNumber = serial;
    params.FileInfoTimeout = 1000;
    params.Flags = flags;
    params.set_filesystem_name("AnyMacFS");

    let mut fs_ptr: *mut FSP_FILE_SYSTEM = std::ptr::null_mut();
    let create_st = unsafe {
        (lib.fsp_file_system_create)(
            device_name_w.as_mut_ptr(),
            &params,
            &RW_WINFSP_INTERFACE,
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

    let thread_count = cfg.worker_count.min(u32::MAX as usize) as u32;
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
        read_only = global_read_only,
        volumes = routed_volumes.len(),
        "WinFsp R/W filesystem mounted"
    );

    Ok(WinFspRwHandle {
        mount_point: actual_mount_point,
        routed_volumes,
        counters,
        last_activity_ms,
        shutting_down,
        mounted: Mutex::new(Some(MountedWinFspRw {
            fs_ptr,
            session_ptr,
            lib,
        })),
    })
}

// ============================================================================
// Attribute & Error Conversion Helpers
// ============================================================================

fn rpc_error_to_ntstatus(err: &RpcError) -> NTSTATUS {
    match err {
        RpcError::RemoteErrno { errno, .. } => {
            let code = errno.saturating_abs();
            match code {
                18 => STATUS_NOT_SAME_DEVICE, // EXDEV
                116 => STATUS_OBJECT_NAME_NOT_FOUND, // ESTALE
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

fn stat_attr_to_win_attributes(attr: &StatAttr, read_only: bool, ignore_permissions: bool) -> u32 {
    let is_dir = FileKind::from_mode(attr.mode) == Some(FileKind::Directory);
    if is_dir {
        if read_only {
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_READONLY
        } else {
            FILE_ATTRIBUTE_DIRECTORY
        }
    } else if read_only {
        FILE_ATTRIBUTE_READONLY
    } else if !ignore_permissions && (attr.mode & 0o222) == 0 {
        FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_READONLY
    } else {
        FILE_ATTRIBUTE_ARCHIVE
    }
}

fn stat_attr_to_file_info(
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

#[inline]
fn is_valid_set_filetime(ft: u64) -> bool {
    // 0, -1 (0xFFFF..FFFF), and -2 (0xFFFF..FFFE) are Windows sentinel "do not change" values.
    ft != 0 && (ft as i64) > 0
}

// ============================================================================
// WinFsp C ABI Callbacks
// ============================================================================

#[inline]
unsafe fn session_ref<'a>(fs: *mut FSP_FILE_SYSTEM) -> Option<&'a WinFspRwFs> {
    if fs.is_null() {
        return None;
    }
    let ptr = unsafe { (*fs).UserContext } as *const WinFspRwFs;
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
            warn!("panic caught across WinFsp R/W FFI callback boundary");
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

        let mut total_bytes = 0u64;
        let mut free_bytes = 0u64;
        for vol in &session.volumes {
            match session.rpc_statfs(vol.vol_id) {
                Ok(st) => {
                    let bs = u64::from(if st.frsize > 0 {
                        st.frsize
                    } else {
                        st.bsize.max(4096)
                    });
                    let vol_total = st.blocks.saturating_mul(bs);
                    let avail_blocks = if st.bavail > 0 { st.bavail } else { st.bfree };
                    let vol_free = avail_blocks.saturating_mul(bs);
                    total_bytes = total_bytes.saturating_add(vol_total);
                    free_bytes = free_bytes.saturating_add(vol_free);
                }
                Err(_) => {
                    total_bytes = total_bytes.saturating_add(vol.capacity_bytes);
                    free_bytes = free_bytes.saturating_add(vol.free_bytes);
                }
            }
        }

        let info = unsafe { &mut *volume_info };
        info.TotalSize = total_bytes;
        info.FreeSize = free_bytes.min(total_bytes);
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
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        session.touch_activity();
        if session.global_read_only {
            STATUS_MEDIA_WRITE_PROTECTED
        } else {
            STATUS_NOT_SUPPORTED
        }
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
        let target = match session.resolve_path(&path) {
            Ok(t) => t,
            Err(st) => return st,
        };

        let win_attrs = match target {
            ResolvedTarget::VirtualRoot => FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_READONLY,
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                let attr = match session.rpc_lookup(vol_id, &rel_path) {
                    Ok(a) => a,
                    Err(st) => return st,
                };
                stat_attr_to_win_attributes(&attr, read_only, session.ignore_permissions)
            }
        };

        if !p_file_attributes.is_null() {
            unsafe {
                *p_file_attributes = win_attrs;
            }
        }
        session.copy_security_descriptor(security_descriptor, p_security_descriptor_size)
    })
}

unsafe extern "C" fn cb_create(
    file_system: *mut FSP_FILE_SYSTEM,
    file_name: *mut u16,
    create_options: u32,
    _granted_access: u32,
    file_attributes: u32,
    _security_descriptor: *mut c_void,
    _allocation_size: u64,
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

        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let path = unsafe { utf16_to_string(file_name) };
        let target = match session.resolve_path(&path) {
            Ok(t) => t,
            Err(st) => return st,
        };

        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = target
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if rel_path.is_empty() {
            return STATUS_OBJECT_NAME_COLLISION;
        }

        if (create_options & FILE_DIRECTORY_FILE) != 0 {
            let attr = match session.rpc_mkdir(vol_id, &rel_path, 0o755) {
                Ok(a) => a,
                Err(st) => return st,
            };
            let ctx = Box::new(RwFileContext {
                target: Mutex::new(ResolvedTarget::VolumePath {
                    vol_id,
                    rel_path,
                    read_only: false,
                }),
                is_dir: true,
                is_symlink: false,
                open_handle: Mutex::new(None),
                dirty: AtomicBool::new(false),
                dir_cache: Mutex::new(None),
            });
            unsafe {
                *p_file_context = Box::into_raw(ctx) as *mut c_void;
                *file_info = stat_attr_to_file_info(&attr, false, session.ignore_permissions);
            }
            return STATUS_SUCCESS;
        }

        let mode = if !session.ignore_permissions && (file_attributes & FILE_ATTRIBUTE_READONLY) != 0
        {
            0o444
        } else {
            0o644
        };
        let open_resp = match session.rpc_open(
            vol_id,
            &rel_path,
            PROTO_O_RDWR | PROTO_O_CREAT | PROTO_O_EXCL,
            mode,
        ) {
            Ok(r) => r,
            Err(st) => return st,
        };

        let ctx = Box::new(RwFileContext {
            target: Mutex::new(ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only: false,
            }),
            is_dir: false,
            is_symlink: false,
            open_handle: Mutex::new(Some(OpenGuestHandle {
                vol_id,
                fh: open_resp.fh,
                writable: true,
            })),
            dirty: AtomicBool::new(false),
            dir_cache: Mutex::new(None),
        });
        unsafe {
            *p_file_context = Box::into_raw(ctx) as *mut c_void;
            *file_info = stat_attr_to_file_info(&open_resp.attr, false, session.ignore_permissions);
        }
        STATUS_SUCCESS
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

        let path = unsafe { utf16_to_string(file_name) };
        let target = match session.resolve_path(&path) {
            Ok(t) => t,
            Err(st) => return st,
        };

        let wants_write_data = (granted_access & WRITE_DATA_ACCESS_MASK) != 0;
        let wants_read_data = (granted_access & READ_DATA_ACCESS_MASK) != 0;
        let wants_delete_on_close = (create_options & FILE_DELETE_ON_CLOSE) != 0;

        match target {
            ResolvedTarget::VirtualRoot => {
                if wants_write_data || wants_delete_on_close {
                    return STATUS_MEDIA_WRITE_PROTECTED;
                }
                if (create_options & FILE_NON_DIRECTORY_FILE) != 0 {
                    return STATUS_FILE_IS_A_DIRECTORY;
                }
                let ctx = Box::new(RwFileContext {
                    target: Mutex::new(ResolvedTarget::VirtualRoot),
                    is_dir: true,
                    is_symlink: false,
                    open_handle: Mutex::new(None),
                    dirty: AtomicBool::new(false),
                    dir_cache: Mutex::new(None),
                });
                unsafe {
                    *p_file_context = Box::into_raw(ctx) as *mut c_void;
                    *file_info = session.virtual_root_file_info();
                }
                STATUS_SUCCESS
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                if (session.global_read_only || read_only)
                    && (wants_write_data || wants_delete_on_close)
                {
                    return STATUS_MEDIA_WRITE_PROTECTED;
                }

                let attr = match session.rpc_lookup(vol_id, &rel_path) {
                    Ok(a) => a,
                    Err(st) => return st,
                };

                let kind = FileKind::from_mode(attr.mode);
                let is_dir = kind == Some(FileKind::Directory);
                let is_symlink = kind == Some(FileKind::Symlink);

                if (create_options & FILE_DIRECTORY_FILE) != 0 && !is_dir {
                    return STATUS_NOT_A_DIRECTORY;
                }
                if (create_options & FILE_NON_DIRECTORY_FILE) != 0 && is_dir {
                    return STATUS_FILE_IS_A_DIRECTORY;
                }

                let mut final_attr = attr;
                let open_handle = if is_dir {
                    None
                } else if wants_write_data {
                    match session.rpc_open(vol_id, &rel_path, PROTO_O_RDWR, 0) {
                        Ok(resp) => {
                            final_attr = resp.attr;
                            Some(OpenGuestHandle {
                                vol_id,
                                fh: resp.fh,
                                writable: true,
                            })
                        }
                        Err(st) => return st,
                    }
                } else if wants_read_data {
                    match session.rpc_open(vol_id, &rel_path, PROTO_O_RDONLY, 0) {
                        Ok(resp) => {
                            final_attr = resp.attr;
                            Some(OpenGuestHandle {
                                vol_id,
                                fh: resp.fh,
                                writable: false,
                            })
                        }
                        Err(_) if is_symlink => None,
                        Err(st) => return st,
                    }
                } else {
                    // Metadata-only open (e.g. stat, rename, delete, attribute query): open lazily if I/O occurs.
                    None
                };

                let ctx = Box::new(RwFileContext {
                    target: Mutex::new(ResolvedTarget::VolumePath {
                        vol_id,
                        rel_path,
                        read_only,
                    }),
                    is_dir,
                    is_symlink,
                    open_handle: Mutex::new(open_handle),
                    dirty: AtomicBool::new(false),
                    dir_cache: Mutex::new(None),
                });
                unsafe {
                    *p_file_context = Box::into_raw(ctx) as *mut c_void;
                    *file_info = stat_attr_to_file_info(
                        &final_attr,
                        read_only,
                        session.ignore_permissions,
                    );
                }
                STATUS_SUCCESS
            }
        }
    })
}

unsafe extern "C" fn cb_overwrite(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    _file_attributes: u32,
    _replace_file_attributes: u8,
    _allocation_size: u64,
    file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        if ctx.is_dir {
            return STATUS_FILE_IS_A_DIRECTORY;
        }

        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = ctx.snapshot_target()
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let node_target = match ctx.current_handle() {
            Some(h) if h.writable => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
            _ => NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
        };

        let req = SetattrReq {
            target: node_target,
            valid: SETATTR_SIZE,
            mode: 0,
            uid: 0,
            gid: 0,
            size: 0,
            atime_sec: 0,
            atime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            crtime_sec: 0,
            crtime_nsec: 0,
            flags: 0,
        };
        let attr = match session.rpc_setattr(&req) {
            Ok(a) => a,
            Err(st) => return st,
        };
        ctx.dirty.store(true, Ordering::Release);

        if !file_info.is_null() {
            unsafe {
                *file_info = stat_attr_to_file_info(&attr, false, session.ignore_permissions);
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_cleanup(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_name: *mut u16,
    flags: u32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return;
        };
        if file_context.is_null() {
            return;
        }
        session.touch_activity();

        let ctx = unsafe { &*(file_context as *const RwFileContext) };

        // Flush dirty file handles via OP_FLUSH.
        if ctx.dirty.swap(false, Ordering::AcqRel) {
            if let Some(h) = ctx.current_handle() {
                if let Err(st) = session.rpc_flush(h.vol_id, h.fh) {
                    debug!(
                        vol_id = h.vol_id,
                        fh = h.fh,
                        status = st,
                        "OP_FLUSH during WinFsp Cleanup returned error"
                    );
                }
            }
        }

        // Perform delete-on-cleanup when FspCleanupDelete is set.
        if (flags & FSP_CLEANUP_DELETE) != 0 && !session.global_read_only {
            let delete_target = if !file_name.is_null() {
                let raw = unsafe { utf16_to_string(file_name) };
                if !raw.is_empty() {
                    session
                        .resolve_path(&raw)
                        .unwrap_or_else(|_| ctx.snapshot_target())
                } else {
                    ctx.snapshot_target()
                }
            } else {
                ctx.snapshot_target()
            };

            if let ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } = delete_target
            {
                if !read_only && !rel_path.is_empty() {
                    let res = if ctx.is_dir {
                        session.rpc_rmdir(vol_id, &rel_path)
                    } else {
                        session.rpc_unlink(vol_id, &rel_path)
                    };
                    if let Err(st) = res {
                        debug!(
                            vol_id,
                            rel_path = %rel_path,
                            is_dir = ctx.is_dir,
                            status = st,
                            "delete during WinFsp Cleanup failed"
                        );
                    }
                }
            }
        }
    }));
}

unsafe extern "C" fn cb_close(file_system: *mut FSP_FILE_SYSTEM, file_context: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if file_context.is_null() {
            return;
        }
        // Always reclaim the Box to prevent memory leaks even if session teardown raced.
        let ctx = unsafe { Box::from_raw(file_context as *mut RwFileContext) };
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.touch_activity();
            if let Some(h) = ctx.current_handle() {
                if let Err(st) = session.rpc_release(h.vol_id, h.fh) {
                    debug!(
                        vol_id = h.vol_id,
                        fh = h.fh,
                        status = st,
                        "OP_RELEASE during WinFsp Close returned error"
                    );
                }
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

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        if ctx.is_dir {
            return STATUS_FILE_IS_A_DIRECTORY;
        }

        let handle = match session.ensure_open_fh(ctx, false) {
            Ok(h) => h,
            Err(st) if ctx.is_symlink => {
                // Fallback for symlinks whose target cannot be opened directly: expose link target text.
                let ResolvedTarget::VolumePath {
                    vol_id, rel_path, ..
                } = ctx.snapshot_target()
                else {
                    return st;
                };
                let target_str = match session.rpc_readlink(vol_id, &rel_path) {
                    Ok(s) => s,
                    Err(e) => return e,
                };
                let bytes = target_str.as_bytes();
                if offset >= bytes.len() as u64 {
                    return STATUS_END_OF_FILE;
                }
                let start = offset as usize;
                let n = (bytes.len() - start).min(length as usize);
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr().add(start), buffer as *mut u8, n);
                    *p_bytes_transferred = n as u32;
                }
                session.counters.add_read_bytes(n as u64);
                return STATUS_SUCCESS;
            }
            Err(st) => return st,
        };

        let mut remaining = length as usize;
        let mut cur_offset = offset;
        let mut total_read = 0usize;
        let mut chunk_buf = Vec::new();

        while remaining > 0 {
            let chunk_len = remaining.min(MAX_IO_CHUNK) as u32;
            if let Err(st) =
                session.rpc_read(handle.vol_id, handle.fh, cur_offset, chunk_len, &mut chunk_buf)
            {
                if total_read > 0 {
                    break;
                }
                return st;
            }
            let got = chunk_buf.len().min(chunk_len as usize);
            if got == 0 {
                break;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    chunk_buf.as_ptr(),
                    (buffer as *mut u8).add(total_read),
                    got,
                );
            }
            total_read += got;
            cur_offset = cur_offset.saturating_add(got as u64);
            remaining -= got;
            if got < chunk_len as usize {
                break;
            }
        }

        if total_read == 0 {
            return STATUS_END_OF_FILE;
        }

        unsafe {
            *p_bytes_transferred = total_read as u32;
        }
        session.counters.add_read_bytes(total_read as u64);
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_write(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    buffer: *mut c_void,
    offset: u64,
    length: u32,
    write_to_end_of_file: u8,
    constrained_io: u8,
    p_bytes_transferred: *mut u32,
    file_info: *mut FSP_FSCTL_FILE_INFO,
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
        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        if ctx.is_dir {
            return STATUS_FILE_IS_A_DIRECTORY;
        }

        let handle = match session.ensure_open_fh(ctx, true) {
            Ok(h) => h,
            Err(st) => return st,
        };

        let (effective_offset, effective_len) =
            if write_to_end_of_file != 0 || constrained_io != 0 {
                let cur_attr = match session
                    .rpc_getattr(NodeTarget::Handle(HandleTarget::new(handle.vol_id, handle.fh)))
                {
                    Ok(a) => a,
                    Err(st) => return st,
                };
                if write_to_end_of_file != 0 {
                    (cur_attr.size, length as usize)
                } else {
                    // ConstrainedIo (paging write): never extend beyond current FileSize.
                    if offset >= cur_attr.size {
                        if !file_info.is_null() {
                            unsafe {
                                *file_info = stat_attr_to_file_info(
                                    &cur_attr,
                                    false,
                                    session.ignore_permissions,
                                );
                            }
                        }
                        return STATUS_SUCCESS;
                    }
                    let max_len = (cur_attr.size - offset).min(u64::from(length)) as usize;
                    (offset, max_len)
                }
            } else {
                (offset, length as usize)
            };

        if effective_len == 0 {
            if !file_info.is_null() {
                if let Ok(attr) = session
                    .rpc_getattr(NodeTarget::Handle(HandleTarget::new(handle.vol_id, handle.fh)))
                {
                    unsafe {
                        *file_info =
                            stat_attr_to_file_info(&attr, false, session.ignore_permissions);
                    }
                }
            }
            return STATUS_SUCCESS;
        }
        if buffer.is_null() {
            return STATUS_INVALID_PARAMETER;
        }

        let src = unsafe { std::slice::from_raw_parts(buffer as *const u8, effective_len) };
        let mut total_written = 0usize;
        let mut cur_offset = effective_offset;
        let mut resp_buf = Vec::new();

        while total_written < src.len() {
            let end = (total_written + MAX_IO_CHUNK).min(src.len());
            let chunk = &src[total_written..end];
            let written = match session.rpc_write(
                handle.vol_id,
                handle.fh,
                cur_offset,
                chunk,
                &mut resp_buf,
            ) {
                Ok(n) => n as usize,
                Err(st) => {
                    if total_written > 0 {
                        break;
                    }
                    return st;
                }
            };
            if written == 0 {
                break;
            }
            total_written += written;
            cur_offset = cur_offset.saturating_add(written as u64);
            if written < chunk.len() {
                break;
            }
        }

        if total_written > 0 {
            ctx.dirty.store(true, Ordering::Release);
            session.counters.add_write_bytes(total_written as u64);
        }
        unsafe {
            *p_bytes_transferred = total_written as u32;
        }

        if !file_info.is_null() {
            let attr = match session
                .rpc_getattr(NodeTarget::Handle(HandleTarget::new(handle.vol_id, handle.fh)))
            {
                Ok(a) => a,
                Err(st) => return st,
            };
            unsafe {
                *file_info = stat_attr_to_file_info(&attr, false, session.ignore_permissions);
            }
        }
        STATUS_SUCCESS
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

        // WinFsp passes NULL FileContext when flushing the entire volume.
        if file_context.is_null() {
            if !session.global_read_only {
                let vol_ids: Vec<u32> = session
                    .volumes
                    .iter()
                    .filter(|v| !v.read_only)
                    .map(|v| v.vol_id)
                    .collect();
                if !vol_ids.is_empty() {
                    if let Err(e) = session.rt.block_on(session.pool.sync_volumes(&vol_ids)) {
                        debug!(error = %e, "sync_volumes during volume Flush failed");
                        return rpc_error_to_ntstatus(&e);
                    }
                }
            }
            return STATUS_SUCCESS;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        let target = ctx.snapshot_target();

        match target {
            ResolvedTarget::VirtualRoot => {
                if !file_info.is_null() {
                    unsafe {
                        *file_info = session.virtual_root_file_info();
                    }
                }
                STATUS_SUCCESS
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                if ctx.is_dir {
                    if !file_info.is_null() {
                        if let Ok(attr) =
                            session.rpc_getattr(NodeTarget::Path(PathTarget::new(vol_id, rel_path)))
                        {
                            unsafe {
                                *file_info = stat_attr_to_file_info(
                                    &attr,
                                    read_only,
                                    session.ignore_permissions,
                                );
                            }
                        }
                    }
                    return STATUS_SUCCESS;
                }

                let handle = ctx.current_handle();
                if !session.global_read_only && !read_only {
                    if let Some(h) = handle {
                        if ctx.dirty.swap(false, Ordering::AcqRel) || h.writable {
                            if let Err(st) = session.rpc_fsync(h.vol_id, h.fh, false) {
                                if st == STATUS_NOT_SUPPORTED {
                                    let _ = session.rpc_flush(h.vol_id, h.fh);
                                } else {
                                    return st;
                                }
                            }
                        }
                    }
                }

                if !file_info.is_null() {
                    let node_target = match handle {
                        Some(h) => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
                        None => NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
                    };
                    if let Ok(attr) = session.rpc_getattr(node_target) {
                        unsafe {
                            *file_info = stat_attr_to_file_info(
                                &attr,
                                read_only,
                                session.ignore_permissions,
                            );
                        }
                    }
                }
                STATUS_SUCCESS
            }
        }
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

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        match ctx.snapshot_target() {
            ResolvedTarget::VirtualRoot => {
                unsafe {
                    *file_info = session.virtual_root_file_info();
                }
                STATUS_SUCCESS
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                let node_target = match ctx.current_handle() {
                    Some(h) => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
                    None => NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
                };
                let attr = match session.rpc_getattr(node_target) {
                    Ok(a) => a,
                    Err(st) => return st,
                };
                unsafe {
                    *file_info =
                        stat_attr_to_file_info(&attr, read_only, session.ignore_permissions);
                }
                STATUS_SUCCESS
            }
        }
    })
}

unsafe extern "C" fn cb_set_basic_info(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_attributes: u32,
    creation_time: u64,
    last_access_time: u64,
    last_write_time: u64,
    _change_time: u64,
    file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = ctx.snapshot_target()
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let node_target = match ctx.current_handle() {
            Some(h) if h.writable => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
            _ => NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
        };

        let mut valid = 0u32;
        let mut mode = 0u32;
        let mut atime_sec = 0i64;
        let mut atime_nsec = 0u32;
        let mut mtime_sec = 0i64;
        let mut mtime_nsec = 0u32;
        let mut crtime_sec = 0i64;
        let mut crtime_nsec = 0u32;

        if is_valid_set_filetime(last_access_time) {
            let (s, ns) = filetime_to_unix(last_access_time);
            atime_sec = s;
            atime_nsec = ns;
            valid |= SETATTR_ATIME;
        }
        if is_valid_set_filetime(last_write_time) {
            let (s, ns) = filetime_to_unix(last_write_time);
            mtime_sec = s;
            mtime_nsec = ns;
            valid |= SETATTR_MTIME;
        }
        if is_valid_set_filetime(creation_time) {
            let (s, ns) = filetime_to_unix(creation_time);
            crtime_sec = s;
            crtime_nsec = ns;
            valid |= SETATTR_CRTIME;
        }

        // Reflect Windows FILE_ATTRIBUTE_READONLY toggles onto POSIX mode write bits.
        if !ctx.is_dir
            && !session.ignore_permissions
            && file_attributes != 0
            && file_attributes != u32::MAX
        {
            if let Ok(cur) = session.rpc_getattr(node_target.clone()) {
                let want_ro = (file_attributes & FILE_ATTRIBUTE_READONLY) != 0;
                let cur_writable = (cur.mode & 0o222) != 0;
                if want_ro && cur_writable {
                    mode = (cur.mode & 0o7777) & !0o222;
                    valid |= SETATTR_MODE;
                } else if !want_ro && !cur_writable {
                    mode = (cur.mode & 0o7777) | 0o200;
                    valid |= SETATTR_MODE;
                }
            }
        }

        let attr = if valid != 0 {
            let req = SetattrReq {
                target: node_target.clone(),
                valid,
                mode,
                uid: 0,
                gid: 0,
                size: 0,
                atime_sec,
                atime_nsec,
                mtime_sec,
                mtime_nsec,
                crtime_sec,
                crtime_nsec,
                flags: 0,
            };
            match session.rpc_setattr(&req) {
                Ok(a) => a,
                Err(st) if (valid & SETATTR_CRTIME) != 0 => {
                    // Retry without SETATTR_CRTIME if target filesystem/agent rejects birth-time writes.
                    let reduced = valid & !SETATTR_CRTIME;
                    if reduced != 0 {
                        let retry_req = SetattrReq {
                            valid: reduced,
                            ..req
                        };
                        match session.rpc_setattr(&retry_req) {
                            Ok(a) => a,
                            Err(st2) => return st2,
                        }
                    } else {
                        match session.rpc_getattr(node_target) {
                            Ok(a) => a,
                            Err(_) => return st,
                        }
                    }
                }
                Err(st) => return st,
            }
        } else {
            match session.rpc_getattr(node_target) {
                Ok(a) => a,
                Err(st) => return st,
            }
        };

        if !file_info.is_null() {
            unsafe {
                *file_info = stat_attr_to_file_info(&attr, false, session.ignore_permissions);
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_set_file_size(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    new_size: u64,
    set_allocation_size: u8,
    file_info: *mut FSP_FSCTL_FILE_INFO,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        if ctx.is_dir {
            return STATUS_FILE_IS_A_DIRECTORY;
        }

        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = ctx.snapshot_target()
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let node_target = match ctx.current_handle() {
            Some(h) if h.writable => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
            _ => NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
        };

        // For SetAllocationSize, only truncate when shrinking below current FileSize;
        // growing AllocationSize does not change logical FileSize on Windows.
        if set_allocation_size != 0 {
            let cur_attr = match session.rpc_getattr(node_target.clone()) {
                Ok(a) => a,
                Err(st) => return st,
            };
            if new_size >= cur_attr.size {
                if !file_info.is_null() {
                    unsafe {
                        *file_info =
                            stat_attr_to_file_info(&cur_attr, false, session.ignore_permissions);
                    }
                }
                return STATUS_SUCCESS;
            }
        }

        let req = SetattrReq {
            target: node_target,
            valid: SETATTR_SIZE,
            mode: 0,
            uid: 0,
            gid: 0,
            size: new_size,
            atime_sec: 0,
            atime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            crtime_sec: 0,
            crtime_nsec: 0,
            flags: 0,
        };
        let attr = match session.rpc_setattr(&req) {
            Ok(a) => a,
            Err(st) => return st,
        };
        ctx.dirty.store(true, Ordering::Release);

        if !file_info.is_null() {
            unsafe {
                *file_info = stat_attr_to_file_info(&attr, false, session.ignore_permissions);
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_can_delete(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_name: *mut u16,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        let target = if !file_name.is_null() {
            let raw = unsafe { utf16_to_string(file_name) };
            if !raw.is_empty() {
                match session.resolve_path(&raw) {
                    Ok(t) => t,
                    Err(st) => return st,
                }
            } else {
                ctx.snapshot_target()
            }
        } else {
            ctx.snapshot_target()
        };

        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = target
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if rel_path.is_empty() {
            return STATUS_CANNOT_DELETE;
        }

        if ctx.is_dir {
            let entries = match session.rpc_list_dir(vol_id, &rel_path, true) {
                Ok(e) => e,
                Err(st) => return st,
            };
            if entries.iter().any(|e| e.name != "." && e.name != "..") {
                return STATUS_DIRECTORY_NOT_EMPTY;
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_rename(
    file_system: *mut FSP_FILE_SYSTEM,
    file_context: *mut c_void,
    file_name: *mut u16,
    new_file_name: *mut u16,
    replace_if_exists: u8,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        let old_raw = unsafe { utf16_to_string(file_name) };
        let new_raw = unsafe { utf16_to_string(new_file_name) };
        if old_raw.is_empty() || new_raw.is_empty() {
            return STATUS_INVALID_PARAMETER;
        }

        let old_target = match session.resolve_path(&old_raw) {
            Ok(t) => t,
            Err(st) => return st,
        };
        let new_target = match session.resolve_path(&new_raw) {
            Ok(t) => t,
            Err(st) => return st,
        };

        let (
            ResolvedTarget::VolumePath {
                vol_id: old_vol,
                rel_path: old_rel,
                read_only: old_ro,
            },
            ResolvedTarget::VolumePath {
                vol_id: new_vol,
                rel_path: new_rel,
                read_only: new_ro,
            },
        ) = (old_target, new_target)
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };

        if old_vol != new_vol {
            return STATUS_NOT_SAME_DEVICE;
        }
        if old_ro || new_ro {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if old_rel.is_empty() || new_rel.is_empty() {
            return STATUS_ACCESS_DENIED;
        }
        if old_rel == new_rel {
            return STATUS_SUCCESS;
        }

        // Allow case-only renames on case-insensitive APFS/HFS+ even when ReplaceIfExists == 0.
        let flags = if replace_if_exists == 0 && !old_rel.eq_ignore_ascii_case(&new_rel) {
            PROTO_RENAME_NOREPLACE
        } else {
            0
        };

        if let Err(st) = session.rpc_rename(old_vol, &old_rel, &new_rel, flags) {
            return st;
        }

        ctx.set_target(ResolvedTarget::VolumePath {
            vol_id: new_vol,
            rel_path: new_rel,
            read_only: new_ro,
        });
        STATUS_SUCCESS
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
    file_context: *mut c_void,
    _security_information: u32,
    _modification_descriptor: *mut c_void,
) -> NTSTATUS {
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();
        if session.global_read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        match ctx.snapshot_target() {
            ResolvedTarget::VirtualRoot => STATUS_MEDIA_WRITE_PROTECTED,
            ResolvedTarget::VolumePath { read_only: true, .. } => STATUS_MEDIA_WRITE_PROTECTED,
            // POSIX/APFS does not persist Windows NTFS ACLs; succeed as a no-op so Explorer/robocopy work.
            ResolvedTarget::VolumePath {
                read_only: false, ..
            } => STATUS_SUCCESS,
        }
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
    run_cb(|| {
        let Some(session) = (unsafe { session_ref(file_system) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if file_context.is_null() || p_bytes_transferred.is_null() {
            return STATUS_INVALID_HANDLE;
        }
        session.touch_activity();

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        if !ctx.is_dir {
            return STATUS_NOT_A_DIRECTORY;
        }

        let mut cache_guard = ctx.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
        if marker.is_null() || cache_guard.is_none() {
            let target = ctx.snapshot_target();
            let entries = match session.load_dir_entries(&target) {
                Ok(e) => e,
                Err(st) => return st,
            };
            *cache_guard = Some(entries);
        } else {
            session.counters.inc_cache_hits();
        }

        let entries = cache_guard.as_deref().unwrap_or(&[]);
        let start_idx = if marker.is_null() {
            0
        } else {
            let marker_str = unsafe { utf16_to_string(marker) };
            entries
                .iter()
                .position(|e| e.display_name == marker_str)
                .or_else(|| {
                    entries
                        .iter()
                        .position(|e| e.display_name.eq_ignore_ascii_case(&marker_str))
                })
                .map(|idx| idx + 1)
                .unwrap_or(entries.len())
        };

        // Scratch 8-byte aligned buffer for FSP_FSCTL_DIR_INFO + trailing FileNameBuf.
        let mut scratch: Vec<u64> = Vec::with_capacity(
            (size_of::<FSP_FSCTL_DIR_INFO>() + MAX_WIN_COMPONENT_WCHARS * size_of::<u16>())
                .div_ceil(size_of::<u64>()),
        );

        for entry in &entries[start_idx..] {
            let name_bytes = entry.name_u16.len() * size_of::<u16>();
            let total_bytes = size_of::<FSP_FSCTL_DIR_INFO>() + name_bytes;
            let words = total_bytes.div_ceil(size_of::<u64>());
            scratch.clear();
            scratch.resize(words, 0u64);

            let dir_info_ptr = scratch.as_mut_ptr() as *mut FSP_FSCTL_DIR_INFO;
            unsafe {
                (*dir_info_ptr).Size = total_bytes as u16;
                (*dir_info_ptr).FileInfo = entry.file_info;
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
                return STATUS_SUCCESS;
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

        let ctx = unsafe { &*(file_context as *const RwFileContext) };
        if !ctx.is_dir {
            return STATUS_NOT_A_DIRECTORY;
        }

        let child_name = unsafe { utf16_to_string(file_name) };
        if child_name.is_empty() {
            return STATUS_OBJECT_NAME_NOT_FOUND;
        }

        let (display_name, file_info) = match ctx.snapshot_target() {
            ResolvedTarget::VirtualRoot => {
                let Some(vol) = session.find_volume_by_component(&child_name) else {
                    return STATUS_OBJECT_NAME_NOT_FOUND;
                };
                let fi = match session.rpc_getattr(NodeTarget::Path(PathTarget::new(
                    vol.vol_id,
                    String::new(),
                ))) {
                    Ok(attr) => {
                        let mut info =
                            stat_attr_to_file_info(&attr, vol.read_only, session.ignore_permissions);
                        info.IndexNumber = vol.synth_ino;
                        info
                    }
                    Err(_) => session.fallback_volume_dir_info(vol),
                };
                (vol.display_name.clone(), fi)
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                let posix_child = unsanitize_windows_name(&child_name);
                let child_rel = match join_rel_path(&rel_path, &posix_child) {
                    Ok(p) => p,
                    Err(errno) => return posix_errno_to_ntstatus(errno),
                };
                let attr = match session.rpc_lookup(vol_id, &child_rel) {
                    Ok(a) => a,
                    Err(st) => return st,
                };
                let fi = stat_attr_to_file_info(&attr, read_only, session.ignore_permissions);
                (sanitize_windows_name(&posix_child), fi)
            }
        };

        let name_u16: Vec<u16> = display_name
            .encode_utf16()
            .take(MAX_WIN_COMPONENT_WCHARS)
            .collect();
        let total_bytes = size_of::<FSP_FSCTL_DIR_INFO>() + name_u16.len() * size_of::<u16>();

        unsafe {
            (*dir_info).Size = total_bytes as u16;
            (*dir_info).FileInfo = file_info;
            (*dir_info).Padding = Default::default();
            std::ptr::copy_nonoverlapping(
                name_u16.as_ptr(),
                (*dir_info).FileNameBuf.as_mut_ptr(),
                name_u16.len(),
            );
        }
        STATUS_SUCCESS
    })
}

unsafe extern "C" fn cb_dispatcher_stopped(file_system: *mut FSP_FILE_SYSTEM, normally: u8) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(session) = unsafe { session_ref(file_system) } {
            session.shutting_down.store(true, Ordering::Release);
            debug!(
                normally = normally != 0,
                "WinFsp R/W dispatcher stopped"
            );
        }
    }));
}

/// Static immutable WinFsp callback dispatch table (fixed address for lifetime of process).
static RW_WINFSP_INTERFACE: FSP_FILE_SYSTEM_INTERFACE = {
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
    iface.DispatcherStopped = Some(cb_dispatcher_stopped);
    iface
};
