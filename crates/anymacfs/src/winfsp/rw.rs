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

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::fs::{
    BatchCreateWriteCloseItem, BatchCreateWriteCloseReq, BatchCreateWriteCloseResp,
    BatchReleaseReq, DirEntryPlus, FileKind, FlushReq, FsyncReq, GetattrReq, HandleTarget,
    MkdirReq, NodeTarget, OpenReq, OpenResp, OpendirResp, PathTarget, ReadReq, ReaddirPlusReq,
    ReaddirPlusResp, ReadlinkResp, ReleaseReq, ReleasedirReq, RenameReq, SetattrReq, StatAttr,
    StatFsInfo, StatfsReq, WriteCloseHeader, WriteHeader, WriteResp, PROTO_O_CREAT, PROTO_O_EXCL,
    PROTO_O_RDONLY, PROTO_O_RDWR, PROTO_RENAME_NOREPLACE, SETATTR_ATIME, SETATTR_CRTIME,
    SETATTR_FLAGS, SETATTR_MODE, SETATTR_MTIME, SETATTR_SIZE, STATELESS_EOF_DH_FLAG,
    WRITE_CLOSE_HAS_DATA, WRITE_CLOSE_SET_MTIME,
};
use anymacfs_proto::Opcode;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::Notify;
use tracing::{debug, info, warn};
use windows_sys::Win32::Foundation::{LocalFree, BOOL, HLOCAL};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY,
};

use crate::fuse::cache::{
    join_rel_path, HandleReadPrefetch, InodeTable, PrefetchBufPool, PrefetchLookup, FUSE_ROOT_ID,
    READ_PREFETCH_MIN_CHUNK, READ_PREFETCH_WINDOW,
};
use crate::fuse::{
    FuseCounters, FuseError, FuseMountConfig, FuseStatsSnapshot, MountedVolumeRoute,
    VolumeAccessTable,
};
use crate::net::pool::AgentPool;
use crate::winfsp::core::{
    build_marker_index, cache_path_key, clear_active_mount_handles,
    compute_volume_serial_from_uuid, copy_sd_bytes, dangling_symlink_stat_attr,
    is_case_only_rename, is_valid_set_filetime, normalize_mount_registry_key,
    parse_drive_letter_spec, register_active_mount_handle, resolve_marker_start_idx,
    resolve_symlink_chain, rpc_error_to_ntstatus, split_parent_child, stat_attr_to_file_info,
    stat_attr_to_win_attributes, ActiveMountHandleGuard, CachedDirSnapshot, CachedWinDirEntry,
    DirChildLookup, ExplicitMtimeTracker, MetaLookup, OpenGuestHandle, PendingCreateSlot,
    PendingCreateState, ResolvedSymlink, RwMetaCache, ALLOCATION_UNIT, DARWIN_UF_HIDDEN,
    FALLBACK_SELF_RELATIVE_SD, MAX_WIN_COMPONENT_WCHARS, STATUS_NOT_SAME_DEVICE,
};
use crate::winfsp::ffi::{
    pick_free_drive_letter, WinFspLibrary, FSP_CLEANUP_DELETE, FSP_FILE_SYSTEM,
    FSP_FILE_SYSTEM_INTERFACE, FSP_FSCTL_DIR_INFO, FSP_FSCTL_DISK_DEVICE_NAME, FSP_FSCTL_FILE_INFO,
    FSP_FSCTL_VOLUME_INFO, FSP_FSCTL_VOLUME_PARAMS, FSP_VOL_ADD_FLAG_DIR_INFO_TIMEOUT_VALID,
    FSP_VOL_ADD_FLAG_SECURITY_TIMEOUT_VALID, FSP_VOL_ADD_FLAG_VOLUME_INFO_TIMEOUT_VALID,
    FSP_VOL_FLAG_CASE_PRESERVED_NAMES, FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME,
    FSP_VOL_FLAG_READ_ONLY_VOLUME, FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2,
    FSP_VOL_FLAG_UM_NO_REPARSE_POINTS_DIR_CHECK, FSP_VOL_FLAG_UNICODE_ON_DISK,
};
use crate::winfsp::util::{
    filetime_to_unix, normalize_winfsp_path, nt_success, posix_errno_to_ntstatus,
    sanitize_windows_name, str_to_utf16_nul, unix_to_filetime, unsanitize_windows_name,
    utf16_to_string, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_CANNOT_DELETE,
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INTERNAL_ERROR, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR,
    STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    STATUS_SUCCESS,
};

/// Alias matching [`crate::winfsp::ro::FuseStats`].
pub type FuseStats = FuseCounters;
/// Convenience alias matching [`crate::winfsp::ro::WinFspRoSession`].
pub type WinFspRwSession = WinFspRwFs;

/// Maximum payload chunk per `OP_READ` / `OP_WRITE` RPC (4 MiB).
const MAX_IO_CHUNK: usize = 4 * 1024 * 1024;
/// Maximum byte budget per `OP_READDIRPLUS` pagination RPC (1 MiB, aligned with Linux FUSE).
const READDIRPLUS_MAX_BYTES: u32 = 1024 * 1024;

/// Coalesced sequential write chunk threshold per handle (2 MiB, recycled seamlessly through
/// `PrefetchBufPool` which retains buffers up to 2 MiB).
const WRITE_COALESCE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum concurrent in-flight async `OP_WRITE` RPCs per open handle.
const MAX_INFLIGHT_WRITES: usize = 8;
/// Maximum buffered payload size eligible for deferred `OP_BATCH_CREATE_WRITE_CLOSE` (64 KiB).
const PENDING_CREATE_MAX_BYTES: usize = 64 * 1024;
/// Maximum total payload bytes per `OP_BATCH_CREATE_WRITE_CLOSE` batch (2 MiB).
const CREATE_BATCH_MAX_BYTES: usize = 2 * 1024 * 1024;

const MAX_SMALL_DATA_CACHE_ENTRIES: usize = 2048;
const SMALL_DATA_CACHE_TTL: Duration = Duration::from_secs(15);

thread_local! {
    /// Reusable per-dispatcher-thread scratch buffer for non-prefetch reads and small RPC replies.
    static THREAD_IO_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

// NT CreateOptions bits.
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;

// NT DesiredAccess / GrantedAccess masks.
const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_WRITE_EA: u32 = 0x0000_0010;
const FILE_EXECUTE: u32 = 0x0000_0020;
const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_READ: u32 = 0x8000_0000;

const WRITE_DATA_ACCESS_MASK: u32 =
    FILE_WRITE_DATA | FILE_APPEND_DATA | GENERIC_WRITE | GENERIC_ALL;
const MUTATING_OPEN_ACCESS_MASK: u32 = WRITE_DATA_ACCESS_MASK
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER;
const READ_DATA_ACCESS_MASK: u32 = FILE_READ_DATA | FILE_EXECUTE | GENERIC_READ | GENERIC_ALL;

// SDDL revision 1 (`SDDL_REVISION_1`).
const SDDL_REVISION_1: u32 = 1;
/// Permissive self-relative security descriptor string (`O:BAG:BAD:P(A;;FA;;;WD)`).
const DEFAULT_RW_SDDL: &str = "O:BAG:BAD:P(A;;FA;;;WD)";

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
    forced_read_only: bool,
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

/// Coalesced sequential write buffer and bounded async in-flight write pipeline per handle.
struct WritePipeline {
    buf: Vec<u8>,
    buf_offset: u64,
    inflight: VecDeque<tokio::task::JoinHandle<Result<(), NTSTATUS>>>,
    first_err: Option<NTSTATUS>,
}

impl Default for WritePipeline {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            buf_offset: 0,
            inflight: VecDeque::new(),
            first_err: None,
        }
    }
}

impl WritePipeline {
    #[inline]
    fn has_pending(&self) -> bool {
        !self.buf.is_empty() || !self.inflight.is_empty() || self.first_err.is_some()
    }
}

/// Outcome of resolving a symlink inside a mounted R/W volume.
#[derive(Debug, Clone)]
enum RwSymlinkResolution {
    /// Symlink resolved cleanly to a non-symlink target inside the same volume.
    Target {
        target_rel: String,
        target_attr: StatAttr,
        is_dir: bool,
    },
    /// Dangling, cyclic, escaping, or depth-exceeded symlink exposed as a read-only regular file.
    Dangling {
        fallback_attr: StatAttr,
        link_text: String,
    },
}

struct QueuedCreateItem {
    vol_id: u32,
    item: BatchCreateWriteCloseItem,
}

/// Background batcher coalescing deferred small-file creates into `OP_BATCH_CREATE_WRITE_CLOSE`.
struct WinCreateBatcher {
    queue: Mutex<VecDeque<QueuedCreateItem>>,
    inflight_batches: AtomicUsize,
    flush_requested: AtomicBool,
    closed: AtomicBool,
    wake: Notify,
    drained: Notify,
}

impl WinCreateBatcher {
    fn spawn(pool: Arc<AgentPool>, rt: &TokioHandle) -> Arc<Self> {
        let batcher = Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            inflight_batches: AtomicUsize::new(0),
            flush_requested: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
            drained: Notify::new(),
        });
        let worker = Arc::clone(&batcher);
        rt.spawn(async move {
            worker.run(pool).await;
        });
        batcher
    }

    #[inline]
    fn has_work(&self) -> bool {
        if self.inflight_batches.load(Ordering::Acquire) > 0 {
            return true;
        }
        !self.queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    fn enqueue(&self, vol_id: u32, item: BatchCreateWriteCloseItem) {
        let should_wake_now = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(QueuedCreateItem { vol_id, item });
            q.len() == 1 || q.len() >= BatchCreateWriteCloseReq::MAX_ITEMS
        };
        if should_wake_now {
            self.wake.notify_one();
        }
    }

    async fn flush_async(&self) {
        if !self.has_work() {
            return;
        }
        self.flush_requested.store(true, Ordering::Release);
        self.wake.notify_one();
        loop {
            let notified = self.drained.notified();
            if !self.has_work() {
                break;
            }
            self.flush_requested.store(true, Ordering::Release);
            self.wake.notify_one();
            notified.await;
        }
        self.flush_requested.store(false, Ordering::Release);
    }

    fn flush_blocking(&self, rt: &TokioHandle) {
        if !self.has_work() {
            return;
        }
        rt.block_on(self.flush_async());
    }

    fn shutdown_blocking(&self, rt: &TokioHandle) {
        self.closed.store(true, Ordering::Release);
        self.flush_blocking(rt);
        self.wake.notify_one();
    }

    async fn run(self: Arc<Self>, pool: Arc<AgentPool>) {
        loop {
            let notified = self.wake.notified();
            let q_len = self.queue.lock().unwrap_or_else(|e| e.into_inner()).len();
            if q_len == 0 {
                if self.closed.load(Ordering::Acquire) {
                    self.drained.notify_waiters();
                    break;
                }
                notified.await;
                continue;
            }

            // Brief micro-coalesce window (1 ms) when not explicitly flushed so sequential
            // small-file creation loops pack up to 64 files into a single RPC.
            if q_len < BatchCreateWriteCloseReq::MAX_ITEMS
                && !self.flush_requested.load(Ordering::Acquire)
                && !self.closed.load(Ordering::Acquire)
            {
                let _ = tokio::time::timeout(Duration::from_millis(1), self.wake.notified()).await;
            }

            // Drain up to MAX_ITEMS for the front volume within CREATE_BATCH_MAX_BYTES.
            let batch_opt = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(first) = q.pop_front() {
                    let vol_id = first.vol_id;
                    let mut bytes = first.item.data.len() + first.item.rel_path.len() + 64;
                    let mut items = Vec::with_capacity(BatchCreateWriteCloseReq::MAX_ITEMS);
                    items.push(first.item);
                    while items.len() < BatchCreateWriteCloseReq::MAX_ITEMS {
                        let Some(front) = q.front() else {
                            break;
                        };
                        if front.vol_id != vol_id {
                            break;
                        }
                        let next_bytes = front.item.data.len() + front.item.rel_path.len() + 64;
                        if bytes + next_bytes > CREATE_BATCH_MAX_BYTES {
                            break;
                        }
                        if let Some(next) = q.pop_front() {
                            bytes += next_bytes;
                            items.push(next.item);
                        }
                    }
                    self.inflight_batches.fetch_add(1, Ordering::AcqRel);
                    Some((vol_id, items))
                } else {
                    None
                }
            };

            if let Some((vol_id, items)) = batch_opt {
                let paths: Vec<String> = items.iter().map(|it| it.rel_path.clone()).collect();
                let req = BatchCreateWriteCloseReq { vol_id, items };
                match req.encode() {
                    Ok(encoded) => {
                        match pool
                            .write_conn_for_size(encoded.len())
                            .call(Opcode::BatchCreateWriteClose, 0, &encoded)
                            .await
                        {
                            Ok((_, payload)) => match BatchCreateWriteCloseResp::decode(&payload) {
                                Ok(resp) => {
                                    for (idx, res) in resp.results.iter().enumerate() {
                                        if res.errno != 0 {
                                            warn!(
                                                vol_id,
                                                rel_path = paths.get(idx).map(|s| s.as_str()).unwrap_or("<unknown>"),
                                                errno = res.errno,
                                                "OP_BATCH_CREATE_WRITE_CLOSE item failed in WinFsp background batcher"
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        vol_id,
                                        error = %e,
                                        "failed to decode OP_BATCH_CREATE_WRITE_CLOSE response in WinFsp batcher"
                                    );
                                }
                            },
                            Err(e) => {
                                warn!(
                                    vol_id,
                                    error = %e,
                                    "OP_BATCH_CREATE_WRITE_CLOSE failed in WinFsp background batcher"
                                );
                            }
                        }
                    }
                    Err(e) => {
                        warn!(vol_id, error = %e, "failed to encode OP_BATCH_CREATE_WRITE_CLOSE");
                    }
                }
                let prev = self.inflight_batches.fetch_sub(1, Ordering::AcqRel);
                if prev == 1 && self.queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    self.drained.notify_waiters();
                }
            }
        }
    }
}

/// Background batcher coalescing `cb_close` handle releases into `OP_BATCH_RELEASE`.
struct WinReleaseBatcher {
    queue: Mutex<VecDeque<HandleTarget>>,
    inflight: AtomicUsize,
    closed: AtomicBool,
    wake: Notify,
    drained: Notify,
}

impl WinReleaseBatcher {
    fn spawn(pool: Arc<AgentPool>, rt: &TokioHandle) -> Arc<Self> {
        let batcher = Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            inflight: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
            drained: Notify::new(),
        });
        let worker = Arc::clone(&batcher);
        rt.spawn(async move {
            worker.run(pool).await;
        });
        batcher
    }

    fn enqueue(&self, vol_id: u32, fh: u64) {
        let should_wake = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(HandleTarget::new(vol_id, fh));
            q.len() == 1 || q.len() >= 64
        };
        if should_wake {
            self.wake.notify_one();
        }
    }

    fn shutdown_blocking(&self, rt: &TokioHandle) {
        self.closed.store(true, Ordering::Release);
        self.wake.notify_one();
        rt.block_on(async {
            loop {
                let notified = self.drained.notified();
                let empty = self.queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
                if empty && self.inflight.load(Ordering::Acquire) == 0 {
                    break;
                }
                self.wake.notify_one();
                notified.await;
            }
        });
    }

    async fn run(self: Arc<Self>, pool: Arc<AgentPool>) {
        loop {
            let notified = self.wake.notified();
            let q_len = self.queue.lock().unwrap_or_else(|e| e.into_inner()).len();
            if q_len == 0 {
                if self.closed.load(Ordering::Acquire) {
                    self.drained.notify_waiters();
                    break;
                }
                notified.await;
                continue;
            }

            if q_len < 64 && !self.closed.load(Ordering::Acquire) {
                let _ = tokio::time::timeout(Duration::from_millis(2), self.wake.notified()).await;
            }

            let handles: Vec<HandleTarget> = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                let take = q.len().min(BatchReleaseReq::MAX_HANDLES);
                if take == 0 {
                    continue;
                }
                self.inflight.fetch_add(1, Ordering::AcqRel);
                q.drain(..take).collect()
            };

            if handles.len() == 1 {
                let h = handles[0];
                let req = ReleaseReq {
                    vol_id: h.vol_id,
                    fh: h.fh,
                    flags: 0,
                }
                .encode();
                if let Err(e) = pool.meta_conn().call(Opcode::Release, 0, &req).await {
                    debug!(vol_id = h.vol_id, fh = h.fh, error = %e, "async OP_RELEASE failed");
                }
            } else if let Ok(encoded) = (BatchReleaseReq { handles }).encode() {
                if let Err(e) = pool.meta_conn().call(Opcode::BatchRelease, 0, &encoded).await {
                    debug!(error = %e, "async OP_BATCH_RELEASE failed");
                }
            }

            let prev = self.inflight.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 && self.queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                self.drained.notify_waiters();
            }
        }
    }
}

/// Per-open-handle context (`UmFileContextIsUserContext2 = 1`).
struct RwFileContext {
    target: RwLock<ResolvedTarget>,
    is_dir: bool,
    is_symlink: bool,
    /// `true` when this handle represents a dangling/cyclic/depth-exceeded symlink exposed as a
    /// read-only regular file whose payload is the raw link target string.
    dangling_symlink: bool,
    /// Resolved in-volume target relative path for a live symlink (used for data I/O while
    /// `target` retains the symlink's own path for delete/rename).
    symlink_target_rel: Option<String>,
    open_handle: Mutex<Option<OpenGuestHandle>>,
    cached_attr: RwLock<Option<StatAttr>>,
    dirty: AtomicBool,
    explicit_mtime: ExplicitMtimeTracker,
    dir_cache: Mutex<Option<Arc<CachedDirSnapshot>>>,
    prefetch: Option<Arc<HandleReadPrefetch>>,
    write_epoch: Arc<AtomicU64>,
    write_pipe: Mutex<WritePipeline>,
    pending_create: Option<Arc<PendingCreateSlot>>,
    /// Immutable inline payload for read-only opens that hit recently-created small files
    /// (prevents Windows Defender / AV post-close scans from stalling `OP_BATCH_CREATE_WRITE_CLOSE`)
    /// or dangling/cyclic symlinks exposing raw link target bytes.
    inline_read_data: Option<Arc<Vec<u8>>>,
    /// RAII handle tracker for `/api/v1/mount/busy`. Released immediately at `cb_cleanup`
    /// (when the user process closes its handle, even if Windows Cache Manager defers `cb_close`),
    /// with `Drop` as an additional safety net.
    active_handle: Mutex<Option<ActiveMountHandleGuard>>,
}

impl RwFileContext {
    fn new_dir(target: ResolvedTarget, attr: Option<StatAttr>) -> Self {
        Self {
            target: RwLock::new(target),
            is_dir: true,
            is_symlink: false,
            dangling_symlink: false,
            symlink_target_rel: None,
            open_handle: Mutex::new(None),
            cached_attr: RwLock::new(attr),
            dirty: AtomicBool::new(false),
            explicit_mtime: ExplicitMtimeTracker::new(),
            dir_cache: Mutex::new(None),
            prefetch: None,
            write_epoch: Arc::new(AtomicU64::new(0)),
            write_pipe: Mutex::new(WritePipeline::default()),
            pending_create: None,
            inline_read_data: None,
            active_handle: Mutex::new(None),
        }
    }

    fn new_dir_symlink(target: ResolvedTarget, target_attr: StatAttr, target_rel: String) -> Self {
        Self {
            target: RwLock::new(target),
            is_dir: true,
            is_symlink: true,
            dangling_symlink: false,
            symlink_target_rel: Some(target_rel),
            open_handle: Mutex::new(None),
            cached_attr: RwLock::new(Some(target_attr)),
            dirty: AtomicBool::new(false),
            explicit_mtime: ExplicitMtimeTracker::new(),
            dir_cache: Mutex::new(None),
            prefetch: None,
            write_epoch: Arc::new(AtomicU64::new(0)),
            write_pipe: Mutex::new(WritePipeline::default()),
            pending_create: None,
            inline_read_data: None,
            active_handle: Mutex::new(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn new_file(
        target: ResolvedTarget,
        is_symlink: bool,
        dangling_symlink: bool,
        symlink_target_rel: Option<String>,
        open_handle: Option<OpenGuestHandle>,
        attr: Option<StatAttr>,
        prefetch: Arc<HandleReadPrefetch>,
        pending_create: Option<Arc<PendingCreateSlot>>,
        inline_read_data: Option<Arc<Vec<u8>>>,
    ) -> Self {
        Self {
            target: RwLock::new(target),
            is_dir: false,
            is_symlink,
            dangling_symlink,
            symlink_target_rel,
            open_handle: Mutex::new(open_handle),
            cached_attr: RwLock::new(attr),
            dirty: AtomicBool::new(false),
            explicit_mtime: ExplicitMtimeTracker::new(),
            dir_cache: Mutex::new(None),
            prefetch: Some(prefetch),
            write_epoch: Arc::new(AtomicU64::new(0)),
            write_pipe: Mutex::new(WritePipeline::default()),
            pending_create,
            inline_read_data,
            active_handle: Mutex::new(None),
        }
    }

    #[inline]
    fn release_active_handle(&self) {
        let _ = self
            .active_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    /// Returns the path to use for data/metadata I/O (resolved symlink target when live,
    /// otherwise the handle's own relative path). Delete/rename always use `snapshot_target()`.
    #[inline]
    fn io_rel_path<'a>(&'a self, own_rel_path: &'a str) -> &'a str {
        self.symlink_target_rel.as_deref().unwrap_or(own_rel_path)
    }

    /// Returns `true` when deleting this handle should invoke `rmdir` rather than `unlink`.
    /// Symlinks pointing to directories MUST always be unlinked so the target directory is never removed.
    #[inline]
    fn should_remove_as_dir(&self) -> bool {
        self.is_dir && !self.is_symlink
    }

    fn snapshot_target(&self) -> ResolvedTarget {
        self.target
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_target(&self, new_target: ResolvedTarget) {
        *self.target.write().unwrap_or_else(|e| e.into_inner()) = new_target;
    }

    /// Adopts a guest handle materialized in `pending_create` (e.g. by external
    /// `sync_pending_path`/`sync_pending_dir`/`materialize_all_pending`) into `self.open_handle`
    /// at most once so it is never leaked or double-released.
    fn adopt_materialized_handle(&self) -> Option<OpenGuestHandle> {
        let mut guard = self.open_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = *guard {
            return Some(h);
        }
        if let Some(ref slot) = self.pending_create {
            if let Some(h) = slot.take_materialized_handle() {
                *guard = Some(h);
                return Some(h);
            }
        }
        None
    }

    fn current_handle(&self) -> Option<OpenGuestHandle> {
        self.adopt_materialized_handle()
    }

    /// Takes ownership of the open guest handle (including any externally materialized
    /// deferred-create handle) at most once for final `OP_WRITE_CLOSE` or `OP_RELEASE`.
    fn take_handle(&self) -> Option<OpenGuestHandle> {
        let mut guard = self.open_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = guard.take() {
            return Some(h);
        }
        if let Some(ref slot) = self.pending_create {
            return slot.take_materialized_handle();
        }
        None
    }

    fn get_cached_attr(&self) -> Option<StatAttr> {
        *self.cached_attr.read().unwrap_or_else(|e| e.into_inner())
    }

    fn set_cached_attr(&self, attr: StatAttr) {
        *self.cached_attr.write().unwrap_or_else(|e| e.into_inner()) = Some(attr);
    }

    fn update_cached_write(
        &self,
        new_end: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
    ) -> Option<StatAttr> {
        let mut g = self.cached_attr.write().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut attr) = *g {
            if new_end > attr.size {
                attr.size = new_end;
                attr.blocks = new_end.div_ceil(512);
            }
            attr.mtime_sec = mtime_sec;
            attr.mtime_nsec = mtime_nsec;
            attr.ctime_sec = mtime_sec;
            attr.ctime_nsec = mtime_nsec;
            Some(*attr)
        } else {
            None
        }
    }

    fn invalidate_read_prefetch(&self) {
        self.write_epoch.fetch_add(1, Ordering::AcqRel);
        if let Some(ref pf) = self.prefetch {
            pf.invalidate();
        }
    }
}

/// Shared read/write WinFsp filesystem engine referenced via `FSP_FILE_SYSTEM::UserContext`.
pub struct WinFspRwFs {
    pool: Arc<AgentPool>,
    rt: TokioHandle,
    lib: Arc<WinFspLibrary>,
    volumes: Vec<VolumeMeta>,
    vol_access: Arc<VolumeAccessTable>,
    multi_volume: bool,
    global_read_only: bool,
    ignore_permissions: bool,
    counters: Arc<FuseCounters>,
    last_activity_ms: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    sd_bytes: Vec<u8>,
    volume_label_u16: Vec<u16>,
    mount_filetime: u64,
    meta_caches: HashMap<u32, RwLock<Arc<RwMetaCache>>>,
    fallback_meta_cache: Arc<RwMetaCache>,
    prefetch_active: Arc<AtomicUsize>,
    prefetch_pool: Arc<PrefetchBufPool>,
    active_pending: RwLock<HashMap<(u32, String), Arc<PendingCreateSlot>>>,
    recent_small_data: RwLock<HashMap<(u32, String), (Arc<Vec<u8>>, Instant)>>,
    create_batcher: Arc<WinCreateBatcher>,
    release_batcher: Arc<WinReleaseBatcher>,
    next_synth_ino: AtomicU64,
    mount_key: OnceLock<String>,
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
                forced_read_only: cfg.read_only || sv.read_only,
            })
            .collect();

        let vol_access = VolumeAccessTable::new(
            cfg.read_only,
            inode_table.synthetic_volumes().iter().map(|sv| {
                (
                    sv.vol_id,
                    cfg.read_only || sv.read_only,
                    cfg.initial_ro_vol_ids.contains(&sv.vol_id),
                )
            }),
        );
        // Only lock WinFsp VolumeParams to read-only when the entire mount is configured read-only,
        // so RW mounts with all volumes initially read-only can still toggle back to RW at runtime.
        let global_read_only = cfg.read_only;
        let meta_caches: HashMap<u32, RwLock<Arc<RwMetaCache>>> = volumes
            .iter()
            .map(|v| (v.vol_id, RwLock::new(Arc::new(RwMetaCache::new()))))
            .collect();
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

        let create_batcher = WinCreateBatcher::spawn(Arc::clone(&pool), &rt);
        let release_batcher = WinReleaseBatcher::spawn(Arc::clone(&pool), &rt);

        Self {
            pool,
            rt,
            lib,
            volumes,
            vol_access,
            multi_volume,
            global_read_only,
            ignore_permissions: cfg.ignore_permissions,
            counters,
            last_activity_ms,
            shutting_down,
            sd_bytes: build_default_security_descriptor(),
            volume_label_u16,
            mount_filetime: unix_to_filetime(now_epoch_secs(), 0),
            meta_caches,
            fallback_meta_cache: Arc::new(RwMetaCache::new()),
            prefetch_active: Arc::new(AtomicUsize::new(0)),
            prefetch_pool: Arc::new(PrefetchBufPool::new()),
            active_pending: RwLock::new(HashMap::new()),
            recent_small_data: RwLock::new(HashMap::new()),
            create_batcher,
            release_batcher,
            next_synth_ino: AtomicU64::new(0x4000_0000_0000_0000),
            mount_key: OnceLock::new(),
        }
    }

    fn set_mount_point(&self, mount_point: &Path) {
        let _ = self
            .mount_key
            .set(normalize_mount_registry_key(mount_point));
    }

    fn box_context(&self, ctx: Box<RwFileContext>) -> *mut c_void {
        if let Some(key) = self.mount_key.get() {
            let pid = self.lib.current_operation_pid();
            *ctx.active_handle.lock().unwrap_or_else(|e| e.into_inner()) =
                register_active_mount_handle(key, pid);
        }
        Box::into_raw(ctx) as *mut c_void
    }

    fn shutdown_flush(&self) {
        self.materialize_all_pending();
        self.create_batcher.shutdown_blocking(&self.rt);
        self.release_batcher.shutdown_blocking(&self.rt);
    }

    fn cache_recent_small_data(&self, vol_id: u32, rel_path: &str, data: Vec<u8>) {
        if data.len() > PENDING_CREATE_MAX_BYTES {
            return;
        }
        let now = Instant::now();
        let mut g = self
            .recent_small_data
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if g.len() >= MAX_SMALL_DATA_CACHE_ENTRIES {
            g.retain(|_, (_, exp)| now < *exp);
            if g.len() >= MAX_SMALL_DATA_CACHE_ENTRIES {
                g.clear();
            }
        }
        g.insert(
            (vol_id, cache_path_key(rel_path)),
            (Arc::new(data), now + SMALL_DATA_CACHE_TTL),
        );
    }

    fn lookup_recent_small_data(&self, vol_id: u32, rel_path: &str) -> Option<Arc<Vec<u8>>> {
        let now = Instant::now();
        let g = self
            .recent_small_data
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let (data, exp) = g.get(&(vol_id, cache_path_key(rel_path)))?;
        if now < *exp {
            Some(Arc::clone(data))
        } else {
            None
        }
    }

    fn invalidate_recent_small_data(&self, vol_id: u32, rel_path: &str, is_dir: bool) {
        let mut g = self
            .recent_small_data
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if g.is_empty() {
            return;
        }
        let norm = cache_path_key(rel_path);
        g.remove(&(vol_id, norm.clone()));
        if is_dir {
            let prefix = format!("{norm}/");
            g.retain(|(v, p), _| *v != vol_id || !p.starts_with(&prefix));
        }
    }

    fn new_handle_prefetch(&self) -> Arc<HandleReadPrefetch> {
        Arc::new(HandleReadPrefetch::new(
            Arc::clone(&self.prefetch_active),
            Arc::clone(&self.prefetch_pool),
        ))
    }

    /// Ensures any deferred create for `(vol_id, rel_path)` is materialized on the guest and
    /// any queued `OP_BATCH_CREATE_WRITE_CLOSE` batch has landed.
    fn sync_pending_path(&self, vol_id: u32, rel_path: &str) {
        let slot = {
            let g = self.active_pending.read().unwrap_or_else(|e| e.into_inner());
            g.get(&(vol_id, cache_path_key(rel_path))).cloned()
        };
        if let Some(slot) = slot {
            let _ = self.materialize_slot(&slot);
        }
        if self.create_batcher.has_work() {
            self.create_batcher.flush_blocking(&self.rt);
        }
    }

    /// Ensures all deferred creates inside `dir_rel` (or globally) are materialized and flushed.
    fn sync_pending_dir(&self, vol_id: u32, dir_rel: &str) {
        let norm_dir = cache_path_key(dir_rel);
        let slots: Vec<Arc<PendingCreateSlot>> = {
            let g = self.active_pending.read().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .filter(|((v, p), _)| *v == vol_id && split_parent_child(p).0 == norm_dir)
                .map(|(_, s)| Arc::clone(s))
                .collect()
        };
        for slot in slots {
            let _ = self.materialize_slot(&slot);
        }
        if self.create_batcher.has_work() {
            self.create_batcher.flush_blocking(&self.rt);
        }
    }

    #[inline]
    fn is_vol_read_only(&self, vol_id: u32) -> bool {
        self.global_read_only || self.vol_access.is_vol_read_only(vol_id)
    }

    /// Structural/permanent read-only status for Win32 `FILE_ATTRIBUTE_READONLY` synthesis.
    /// Excludes live toggleable `dynamic_read_only` so WinFsp's kernel `FileInfoTimeout` cache
    /// never pins `FILE_ATTRIBUTE_READONLY` on writable files across fast `RO -> RW` switches.
    #[inline]
    fn is_vol_attr_read_only(&self, vol_id: u32) -> bool {
        self.global_read_only
            || self
                .volumes
                .iter()
                .find(|v| v.vol_id == vol_id)
                .is_some_and(|v| v.forced_read_only)
    }

    #[inline]
    fn meta_cache_for(&self, vol_id: u32) -> Arc<RwMetaCache> {
        self.meta_caches
            .get(&vol_id)
            .map(|slot| Arc::clone(&*slot.read().unwrap_or_else(|e| e.into_inner())))
            .unwrap_or_else(|| Arc::clone(&self.fallback_meta_cache))
    }

    fn clear_volume_meta_cache(&self, vol_id: u32) {
        if let Some(slot) = self.meta_caches.get(&vol_id) {
            *slot.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(RwMetaCache::new());
        }
    }

    fn materialize_pending_for_volume(&self, vol_id: u32) {
        let slots: Vec<Arc<PendingCreateSlot>> = {
            let g = self.active_pending.read().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .filter(|((v, _), _)| *v == vol_id)
                .map(|(_, s)| Arc::clone(s))
                .collect()
        };
        for slot in slots {
            let _ = self.materialize_slot(&slot);
        }
    }

    fn materialize_all_pending(&self) {
        let slots: Vec<Arc<PendingCreateSlot>> = {
            let g = self.active_pending.read().unwrap_or_else(|e| e.into_inner());
            g.values().cloned().collect()
        };
        for slot in slots {
            let _ = self.materialize_slot(&slot);
        }
    }

    /// Materializes a deferred `PendingCreateSlot` into a real open guest handle and flushes
    /// any buffered initial bytes synchronously. Ownership of the resulting `OpenGuestHandle`
    /// remains inside `PendingCreateState::Materialized(Some(handle))` until claimed once by
    /// the owning `RwFileContext` (via `adopt_materialized_handle` / `take_handle`).
    fn materialize_slot(&self, slot: &PendingCreateSlot) -> Result<(), NTSTATUS> {
        let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *st {
            PendingCreateState::Materialized(_)
            | PendingCreateState::Submitted
            | PendingCreateState::Discarded => Ok(()),
            PendingCreateState::Pending {
                vol_id,
                rel_path,
                mode,
                buf,
                ..
            } => {
                let v = *vol_id;
                let path = rel_path.clone();
                let m = *mode;
                let data = std::mem::take(buf);
                let resp = self.rpc_open(v, &path, PROTO_O_RDWR | PROTO_O_CREAT | PROTO_O_EXCL, m)?;
                let handle = OpenGuestHandle {
                    vol_id: v,
                    fh: resp.fh,
                    writable: true,
                };
                let mut write_err = None;
                if !data.is_empty() {
                    let mut resp_buf = Vec::new();
                    let mut off = 0usize;
                    while off < data.len() {
                        let end = (off + MAX_IO_CHUNK).min(data.len());
                        match self.rpc_write(v, resp.fh, off as u64, &data[off..end], &mut resp_buf)
                        {
                            Ok(written) => {
                                let w = written as usize;
                                if w == 0 {
                                    break;
                                }
                                off += w;
                            }
                            Err(e) => {
                                write_err = Some(e);
                                break;
                            }
                        }
                    }
                }
                // Always store `Some(handle)` even if initial write failed so the owning
                // `RwFileContext` releases the guest FD on close without leaking it.
                *st = PendingCreateState::Materialized(Some(handle));
                drop(st);
                self.active_pending
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(v, cache_path_key(&path)));
                match write_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
        }
    }

    /// Spawns background read-ahead RPCs for stripes `N+1 ..= N+6` into `ctx.prefetch`.
    fn spawn_ahead_prefetch(
        &self,
        handle: OpenGuestHandle,
        prefetch: &Arc<HandleReadPrefetch>,
        write_epoch: &Arc<AtomicU64>,
        current_stripe: u64,
        known_size: Option<u64>,
    ) {
        let planned = prefetch.reserve_ahead_stripes(current_stripe, true, known_size);
        if planned.is_empty() {
            return;
        }
        let expected_epoch = write_epoch.load(Ordering::Acquire);
        for (fetch_off, fetch_len) in planned {
            let pool = Arc::clone(&self.pool);
            let pf = Arc::clone(prefetch);
            let buf_pool = Arc::clone(&self.prefetch_pool);
            let epoch_ref = Arc::clone(write_epoch);
            self.rt.spawn(async move {
                let req = ReadReq {
                    vol_id: handle.vol_id,
                    fh: handle.fh,
                    offset: fetch_off,
                    size: fetch_len as u32,
                }
                .encode();
                let mut buf = buf_pool.take();
                let conn = pool.read_conn_for_size(fetch_len);
                match conn.call_into(Opcode::Read, 0, &req, &mut buf).await {
                    Ok(()) => {
                        let matched = epoch_ref.load(Ordering::Acquire) == expected_epoch;
                        pf.complete_prefetch(fetch_off, fetch_len, buf, matched);
                    }
                    Err(_) => {
                        buf_pool.put(buf);
                        pf.abort_prefetch(fetch_off);
                    }
                }
            });
        }
    }

    /// Enqueues an async `OP_WRITE` task onto `ctx.write_pipe`, waiting for the oldest in-flight
    /// write if `MAX_INFLIGHT_WRITES` is reached.
    fn submit_async_write(
        &self,
        pipe: &mut WritePipeline,
        handle: OpenGuestHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<(), NTSTATUS> {
        if let Some(err) = pipe.first_err {
            return Err(err);
        }
        if data.is_empty() {
            return Ok(());
        }
        while pipe.inflight.len() >= MAX_INFLIGHT_WRITES {
            if let Some(jh) = pipe.inflight.pop_front() {
                match self.rt.block_on(jh) {
                    Ok(Ok(())) => {}
                    Ok(Err(st)) => {
                        pipe.first_err = Some(st);
                        return Err(st);
                    }
                    Err(_) => {
                        pipe.first_err = Some(STATUS_IO_DEVICE_ERROR);
                        return Err(STATUS_IO_DEVICE_ERROR);
                    }
                }
            }
        }
        let pool = Arc::clone(&self.pool);
        let buf_pool = Arc::clone(&self.prefetch_pool);
        let jh = self.rt.spawn(async move {
            let mut off = 0usize;
            let mut cur_offset = offset;
            let mut resp_buf = Vec::with_capacity(8);
            let res = (async {
                while off < data.len() {
                    let end = (off + MAX_IO_CHUNK).min(data.len());
                    let chunk = &data[off..end];
                    let hdr = WriteHeader {
                        vol_id: handle.vol_id,
                        fh: handle.fh,
                        offset: cur_offset,
                        write_flags: 0,
                    }
                    .encode();
                    let conn = pool.write_conn_for_size(chunk.len());
                    conn.call_vectored_into(Opcode::Write, 0, &[&hdr, chunk], &mut resp_buf)
                        .await
                        .map_err(|e| rpc_error_to_ntstatus(&e))?;
                    let resp = WriteResp::decode(&resp_buf).map_err(|_| STATUS_IO_DEVICE_ERROR)?;
                    let written = resp.written as usize;
                    if written == 0 {
                        return Err(STATUS_IO_DEVICE_ERROR);
                    }
                    off += written;
                    cur_offset = cur_offset.saturating_add(written as u64);
                }
                Ok(())
            })
            .await;
            buf_pool.put(data);
            res
        });
        pipe.inflight.push_back(jh);
        Ok(())
    }

    /// Flushes any coalesced write buffer and awaits all in-flight async writes on `ctx`.
    fn drain_writes(&self, ctx: &RwFileContext) -> Result<(), NTSTATUS> {
        let mut pipe = ctx.write_pipe.lock().unwrap_or_else(|e| e.into_inner());
        if !pipe.has_pending() {
            return Ok(());
        }
        if !pipe.buf.is_empty() {
            let handle = match ctx.current_handle() {
                Some(h) => h,
                None => {
                    drop(pipe);
                    let h = self.ensure_open_fh(ctx, true)?;
                    pipe = ctx.write_pipe.lock().unwrap_or_else(|e| e.into_inner());
                    h
                }
            };
            let data = std::mem::take(&mut pipe.buf);
            let off = pipe.buf_offset;
            if let Err(st) = self.submit_async_write(&mut pipe, handle, off, data) {
                // Drain remaining tasks before returning error.
                while let Some(jh) = pipe.inflight.pop_front() {
                    let _ = self.rt.block_on(jh);
                }
                pipe.first_err = None;
                return Err(st);
            }
        }
        let mut err = pipe.first_err.take();
        while let Some(jh) = pipe.inflight.pop_front() {
            match self.rt.block_on(jh) {
                Ok(Ok(())) => {}
                Ok(Err(st)) => {
                    if err.is_none() {
                        err = Some(st);
                    }
                }
                Err(_) => {
                    if err.is_none() {
                        err = Some(STATUS_IO_DEVICE_ERROR);
                    }
                }
            }
        }
        match err {
            Some(st) => Err(st),
            None => Ok(()),
        }
    }

    /// Cached lookup over `(vol_id, rel_path)` using `RwMetaCache` (positive + negative + complete dir).
    fn lookup_cached(&self, vol_id: u32, rel_path: &str) -> Result<StatAttr, NTSTATUS> {
        let now = Instant::now();
        let cache = self.meta_cache_for(vol_id);
        match cache.lookup(vol_id, rel_path, now) {
            MetaLookup::Hit(attr) => {
                self.counters.inc_cache_hits();
                return Ok(attr);
            }
            MetaLookup::NotFound => {
                self.counters.inc_cache_hits();
                return Err(STATUS_OBJECT_NAME_NOT_FOUND);
            }
            MetaLookup::Miss => {}
        }
        self.sync_pending_path(vol_id, rel_path);
        match self.rpc_lookup(vol_id, rel_path) {
            Ok(attr) => {
                cache.insert_attr(vol_id, rel_path, attr, now);
                Ok(attr)
            }
            Err(STATUS_OBJECT_NAME_NOT_FOUND) => {
                cache.insert_negative(vol_id, rel_path, now);
                Err(STATUS_OBJECT_NAME_NOT_FOUND)
            }
            Err(st) => Err(st),
        }
    }

    fn statfs_cached(&self, vol_id: u32) -> Result<StatFsInfo, NTSTATUS> {
        let now = Instant::now();
        let cache = self.meta_cache_for(vol_id);
        if let Some(info) = cache.get_statfs(vol_id, now) {
            self.counters.inc_cache_hits();
            return Ok(info);
        }
        let info = self.rpc_statfs(vol_id)?;
        cache.insert_statfs(vol_id, info, now);
        Ok(info)
    }

    /// Resolves a symlink inside `(vol_id, link_rel_path)` up to `MAX_SYMLINK_DEPTH` hops.
    /// Returns either the resolved in-volume target or a safe read-only dangling fallback.
    fn resolve_symlink(
        &self,
        vol_id: u32,
        link_rel_path: &str,
        link_attr: &StatAttr,
    ) -> RwSymlinkResolution {
        match resolve_symlink_chain(
            link_rel_path,
            false,
            |p| self.rpc_readlink(vol_id, p).ok(),
            |p| self.lookup_cached(vol_id, p).ok(),
            |a| FileKind::from_mode(a.mode) == Some(FileKind::Symlink),
        ) {
            ResolvedSymlink::Target { target_rel, target } => {
                let is_dir = FileKind::from_mode(target.mode) == Some(FileKind::Directory);
                RwSymlinkResolution::Target {
                    target_rel,
                    target_attr: target,
                    is_dir,
                }
            }
            ResolvedSymlink::Dangling { link_text } => {
                let fallback_attr = dangling_symlink_stat_attr(link_attr, link_text.len() as u64);
                RwSymlinkResolution::Dangling {
                    fallback_attr,
                    link_text,
                }
            }
        }
    }

    /// Resolves effective exposed `(StatAttr, effective_read_only)` for a looked-up entry.
    /// Non-symlinks pass through immediately with zero extra RPCs.
    fn effective_entry_attr(
        &self,
        vol_id: u32,
        rel_path: &str,
        attr: StatAttr,
        read_only: bool,
    ) -> (StatAttr, bool) {
        let eff_ro = read_only || self.is_vol_attr_read_only(vol_id);
        if FileKind::from_mode(attr.mode) != Some(FileKind::Symlink) {
            return (attr, eff_ro);
        }
        match self.resolve_symlink(vol_id, rel_path, &attr) {
            RwSymlinkResolution::Target { target_attr, .. } => (target_attr, eff_ro),
            RwSymlinkResolution::Dangling { fallback_attr, .. } => (fallback_attr, true),
        }
    }

    /// Looks up `child_name` inside `(vol_id, dir_rel)`, preserving exact on-disk casing
    /// (Windows-sanitized) from cached directory snapshots and falling back to a case-insensitive
    /// directory scan on case-sensitive macOS volumes when direct `OP_LOOKUP` returns `ENOENT`.
    ///
    /// Returns `(sanitized_display_name, disk_child_rel_path, raw_lstat_attr)`.
    fn lookup_child_in_dir(
        &self,
        vol_id: u32,
        dir_rel: &str,
        read_only: bool,
        child_name: &str,
    ) -> Result<(String, String, StatAttr), NTSTATUS> {
        let now = Instant::now();
        let cache = self.meta_cache_for(vol_id);
        match cache.lookup_child_in_cached_dir(vol_id, dir_rel, child_name, now) {
            DirChildLookup::Hit(display_name, attr) => {
                self.counters.inc_cache_hits();
                let disk_posix = unsanitize_windows_name(&display_name);
                let child_rel =
                    join_rel_path(dir_rel, &disk_posix).map_err(posix_errno_to_ntstatus)?;
                return Ok((display_name, child_rel, attr));
            }
            DirChildLookup::NotFound => {
                self.counters.inc_cache_hits();
                return Err(STATUS_OBJECT_NAME_NOT_FOUND);
            }
            DirChildLookup::Miss => {}
        }

        // On cold cache miss: try O(1) `lookup_cached` first unless this directory experienced a
        // case-only rename while uncached; fall back to `load_dir_snapshot` when case-insensitive
        // resolution or exact post-rename disk casing is required.
        let posix_child = unsanitize_windows_name(child_name);
        let direct_rel = join_rel_path(dir_rel, &posix_child).map_err(posix_errno_to_ntstatus)?;
        if !cache.needs_dir_casing_refresh(vol_id, dir_rel) {
            match self.lookup_cached(vol_id, &direct_rel) {
                Ok(attr) => {
                    return Ok((sanitize_windows_name(&posix_child), direct_rel, attr));
                }
                Err(STATUS_OBJECT_NAME_NOT_FOUND) => {}
                Err(st) => return Err(st),
            }
        }

        let dir_target = ResolvedTarget::VolumePath {
            vol_id,
            rel_path: dir_rel.to_string(),
            read_only,
        };
        if let Ok(snap) = self.load_dir_snapshot(&dir_target, None) {
            if let Some((display_name, attr)) = snap.lookup_child_case_insensitive(child_name) {
                let disk_posix = unsanitize_windows_name(&display_name);
                let disk_rel =
                    join_rel_path(dir_rel, &disk_posix).map_err(posix_errno_to_ntstatus)?;
                return Ok((display_name, disk_rel, attr));
            }
            return Err(STATUS_OBJECT_NAME_NOT_FOUND);
        }

        self.lookup_cached(vol_id, &direct_rel)
            .map(|attr| (sanitize_windows_name(&posix_child), direct_rel, attr))
    }

    fn rpc_write_close(
        &self,
        vol_id: u32,
        fh: u64,
        offset: u64,
        data: &[u8],
        mtime_sec: i64,
        mtime_nsec: u32,
    ) -> Result<(), NTSTATUS> {
        let mut flags = WRITE_CLOSE_SET_MTIME;
        if !data.is_empty() {
            flags |= WRITE_CLOSE_HAS_DATA;
        }
        let hdr = WriteCloseHeader {
            vol_id,
            fh,
            offset,
            flags,
            mtime_sec,
            mtime_nsec,
        }
        .encode();
        let conn = self.pool.write_conn_for_size(data.len());
        let mut resp_buf = Vec::new();
        self.rt
            .block_on(conn.call_vectored_into(Opcode::WriteClose, 0, &[&hdr, data], &mut resp_buf))
            .map_err(|e| rpc_error_to_ntstatus(&e))?;
        Ok(())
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
        let in_len = unsafe { *p_size };
        let out_slice = if !security_descriptor.is_null() && self.sd_bytes.len() <= in_len {
            Some(unsafe {
                std::slice::from_raw_parts_mut(security_descriptor as *mut u8, in_len)
            })
        } else {
            None
        };
        let mut size = in_len;
        let st = copy_sd_bytes(&self.sd_bytes, out_slice, &mut size);
        unsafe {
            *p_size = size;
        }
        st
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
                read_only: self.is_vol_attr_read_only(vol.vol_id),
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
            read_only: self.is_vol_attr_read_only(vol.vol_id),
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
                | if self.is_vol_attr_read_only(vol.vol_id) {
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

    #[allow(dead_code)]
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
    /// or upgrading a read-only handle (or materializing a deferred create) when needed.
    fn ensure_open_fh(
        &self,
        ctx: &RwFileContext,
        need_writable: bool,
    ) -> Result<OpenGuestHandle, NTSTATUS> {
        if ctx.dangling_symlink {
            return Err(if need_writable {
                STATUS_MEDIA_WRITE_PROTECTED
            } else {
                STATUS_OBJECT_NAME_NOT_FOUND
            });
        }

        // Materialize deferred small-file create first if present, then adopt handle once.
        if let Some(ref slot) = ctx.pending_create {
            self.materialize_slot(slot)?;
            ctx.adopt_materialized_handle();
        }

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
        if need_writable && (self.global_read_only || read_only || self.is_vol_read_only(vol_id)) {
            return Err(STATUS_MEDIA_WRITE_PROTECTED);
        }

        let io_rel = ctx.io_rel_path(&rel_path);
        self.sync_pending_path(vol_id, io_rel);

        let flags = if need_writable {
            PROTO_O_RDWR
        } else {
            PROTO_O_RDONLY
        };
        let resp = self.rpc_open(vol_id, io_rel, flags, 0)?;
        ctx.set_cached_attr(resp.attr);
        self.meta_cache_for(vol_id)
            .insert_attr(vol_id, io_rel, resp.attr, Instant::now());
        let new_handle = OpenGuestHandle {
            vol_id,
            fh: resp.fh,
            writable: need_writable,
        };

        // Release any previous read-only guest handle being upgraded to R/W asynchronously.
        if let Some(old) = guard.replace(new_handle) {
            self.release_batcher.enqueue(old.vol_id, old.fh);
        }
        Ok(new_handle)
    }

    fn load_dir_snapshot(
        &self,
        target: &ResolvedTarget,
        self_cached_attr: Option<StatAttr>,
    ) -> Result<Arc<CachedDirSnapshot>, NTSTATUS> {
        let now = Instant::now();
        match target {
            ResolvedTarget::VirtualRoot => {
                let mut entries = Vec::with_capacity(self.volumes.len());
                let mut children_by_lower = HashMap::with_capacity(self.volumes.len() * 2);
                for vol in &self.volumes {
                    let attr_opt = self.lookup_cached(vol.vol_id, "").ok();
                    let file_info = match attr_opt {
                        Some(attr) => {
                            let mut fi = stat_attr_to_file_info(
                                &attr,
                                self.is_vol_attr_read_only(vol.vol_id),
                                self.ignore_permissions,
                            );
                            fi.IndexNumber = vol.synth_ino;
                            children_by_lower.insert(
                                cache_path_key(&vol.display_name),
                                (vol.display_name.clone(), attr),
                            );
                            fi
                        }
                        None => self.fallback_volume_dir_info(vol),
                    };
                    let name_u16: Vec<u16> = vol
                        .display_name
                        .encode_utf16()
                        .take(MAX_WIN_COMPONENT_WCHARS)
                        .collect();
                    if !name_u16.is_empty() {
                        entries.push(CachedWinDirEntry {
                            name_u16,
                            file_info,
                        });
                    }
                }
                let marker_index: HashMap<Vec<u16>, usize> = entries
                    .iter()
                    .enumerate()
                    .map(|(idx, e)| (e.name_u16.clone(), idx))
                    .collect();
                Ok(Arc::new(CachedDirSnapshot {
                    entries,
                    marker_index,
                    entries_valid: true,
                    children_by_lower,
                    known_complete: true,
                }))
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                // Ensure any deferred small-file creates in this directory have landed on the guest.
                self.sync_pending_dir(*vol_id, rel_path);

                let eff_vol_ro = *read_only || self.is_vol_attr_read_only(*vol_id);
                let cache = self.meta_cache_for(*vol_id);
                if let Some(cached) = cache.get_dir(*vol_id, rel_path, now) {
                    self.counters.inc_cache_hits();
                    return Ok(cached);
                }

                let mut entries = Vec::new();
                let mut children_by_lower = HashMap::new();

                // Non-root directories must report "." and ".." on Windows.
                let is_mount_root = !self.multi_volume && rel_path.is_empty();
                if !is_mount_root {
                    let (self_attr, self_ro) = match self_cached_attr {
                        Some(a) => (a, eff_vol_ro),
                        None => {
                            let raw = self.lookup_cached(*vol_id, rel_path)?;
                            self.effective_entry_attr(*vol_id, rel_path, raw, eff_vol_ro)
                        }
                    };
                    let self_info =
                        stat_attr_to_file_info(&self_attr, self_ro, self.ignore_permissions);
                    entries.push(CachedWinDirEntry {
                        name_u16: vec![b'.' as u16],
                        file_info: self_info,
                    });
                    entries.push(CachedWinDirEntry {
                        name_u16: vec![b'.' as u16, b'.' as u16],
                        file_info: self_info,
                    });
                }

                let raw_entries = self.rpc_list_dir(*vol_id, rel_path, false)?;
                let mut raw_children = Vec::with_capacity(raw_entries.len());
                entries.reserve(raw_entries.len());
                children_by_lower.reserve(raw_entries.len() * 2);

                for entry in raw_entries {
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
                    let child_rel = if rel_path.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{rel_path}/{}", entry.name)
                    };
                    let (eff_attr, eff_ro) =
                        self.effective_entry_attr(*vol_id, &child_rel, entry.attr, eff_vol_ro);
                    let fi = stat_attr_to_file_info(&eff_attr, eff_ro, self.ignore_permissions);
                    children_by_lower.insert(
                        cache_path_key(&entry.name),
                        (display_name.clone(), entry.attr),
                    );
                    let disp_lower = cache_path_key(&display_name);
                    children_by_lower
                        .entry(disp_lower)
                        .or_insert_with(|| (display_name.clone(), entry.attr));
                    raw_children.push((entry.name, entry.attr));
                    entries.push(CachedWinDirEntry {
                        name_u16,
                        file_info: fi,
                    });
                }

                let marker_index = build_marker_index(&entries);
                let snap = Arc::new(CachedDirSnapshot {
                    entries,
                    marker_index,
                    entries_valid: true,
                    children_by_lower,
                    known_complete: true,
                });
                cache.insert_dir_snapshot(
                    *vol_id,
                    rel_path,
                    Arc::clone(&snap),
                    &raw_children,
                    Instant::now(),
                );
                Ok(snap)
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
            (*self.session_ptr).shutdown_flush();
            (self.lib.fsp_file_system_remove_mount_point)(self.fs_ptr);
            (self.lib.fsp_file_system_delete)(self.fs_ptr);
            drop(Arc::from_raw(self.session_ptr));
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
    vol_access: Arc<VolumeAccessTable>,
    session: Arc<WinFspRwFs>,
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

    pub fn is_volume_read_only(&self, vol_id: u32) -> bool {
        self.vol_access.is_vol_read_only(vol_id)
    }

    pub fn can_toggle_volume_read_only(&self, vol_id: u32) -> bool {
        self.vol_access.can_toggle_vol(vol_id)
    }

    pub async fn set_volume_read_only(
        &self,
        vol_id: u32,
        read_only: bool,
    ) -> Result<bool, FuseError> {
        if !self.vol_access.can_toggle_vol(vol_id) {
            return self.vol_access.set_vol_read_only(vol_id, read_only);
        }
        if read_only {
            let session_flush = Arc::clone(&self.session);
            tokio::task::spawn_blocking(move || {
                session_flush.materialize_pending_for_volume(vol_id);
            })
            .await
            .map_err(|e| {
                FuseError::Io(std::io::Error::other(format!(
                    "WinFsp flush pending task panicked: {e}"
                )))
            })?;
            self.session.create_batcher.flush_async().await;
        }
        let new_ro = self.vol_access.set_vol_read_only(vol_id, read_only)?;
        self.session.clear_volume_meta_cache(vol_id);
        Ok(new_ro)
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
            clear_active_mount_handles(&self.mount_point);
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
            clear_active_mount_handles(&mp);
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
    compute_volume_serial_from_uuid(volumes.first().map(|v| v.uuid.as_str()))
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

    let session = Arc::new(WinFspRwFs::new(
        pool,
        rt,
        Arc::clone(&lib),
        &inode_table,
        &cfg,
        Arc::clone(&counters),
        Arc::clone(&last_activity_ms),
        Arc::clone(&shutting_down),
    ));

    let vol_access = Arc::clone(&session.vol_access);
    let global_read_only = session.global_read_only;
    let serial = compute_volume_serial(&session.volumes);

    let mut routed_volumes = inode_table.routed_volumes();
    for rv in &mut routed_volumes {
        rv.read_only = vol_access.is_vol_read_only(rv.vol_id);
    }

    let mut flags = FSP_VOL_FLAG_CASE_PRESERVED_NAMES
        | FSP_VOL_FLAG_UNICODE_ON_DISK
        | FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME
        | FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2
        | FSP_VOL_FLAG_UM_NO_REPARSE_POINTS_DIR_CHECK;
    if global_read_only {
        flags |= FSP_VOL_FLAG_READ_ONLY_VOLUME;
    }

    let mut params = FSP_FSCTL_VOLUME_PARAMS::default();
    params.SectorSize = ALLOCATION_UNIT as u16;
    params.SectorsPerAllocationUnit = 1;
    params.MaxComponentLength = MAX_WIN_COMPONENT_WCHARS as u16;
    params.VolumeCreationTime = session.mount_filetime;
    params.VolumeSerialNumber = serial;
    // Keep kernel DirInfo cache disabled in R/W so rename/unlink visibility is strictly immediate,
    // while enabling SecurityTimeout = INFINITE (our self-relative SD is an immutable constant)
    // and a 5s FileInfoTimeout (WinFsp invalidates per-FCB FileInfo on mutating IRPs).
    params.FileInfoTimeout = if global_read_only { u32::MAX } else { 5_000 };
    params.Flags = flags;
    params.AdditionalFlags = FSP_VOL_ADD_FLAG_VOLUME_INFO_TIMEOUT_VALID
        | FSP_VOL_ADD_FLAG_DIR_INFO_TIMEOUT_VALID
        | FSP_VOL_ADD_FLAG_SECURITY_TIMEOUT_VALID;
    params.VolumeInfoTimeout = if global_read_only { u32::MAX } else { 5_000 };
    params.DirInfoTimeout = if global_read_only { u32::MAX } else { 0 };
    params.SecurityTimeout = u32::MAX;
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

    let session_for_handle = Arc::clone(&session);
    let session_ptr = Arc::into_raw(session) as *mut WinFspRwFs;
    unsafe {
        (*fs_ptr).UserContext = session_ptr as *mut c_void;
    }

    let mount_st = unsafe {
        lib.set_mount_point_with_sd(
            fs_ptr,
            mount_point_w.as_mut_ptr(),
            Some(&session_for_handle.sd_bytes),
        )
    };
    if !nt_success(mount_st) {
        unsafe {
            (lib.fsp_file_system_delete)(fs_ptr);
            drop(Arc::from_raw(session_ptr));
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
    unsafe {
        (*session_ptr).set_mount_point(&actual_mount_point);
    }

    let thread_count = if cfg.worker_count > 0 {
        cfg.worker_count.min(u32::MAX as usize) as u32
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get().saturating_mul(2))
            .unwrap_or(16)
            .clamp(16, 32) as u32
    };
    let start_st = unsafe { (lib.fsp_file_system_start_dispatcher)(fs_ptr, thread_count) };
    if !nt_success(start_st) {
        unsafe {
            (lib.fsp_file_system_remove_mount_point)(fs_ptr);
            (lib.fsp_file_system_delete)(fs_ptr);
            drop(Arc::from_raw(session_ptr));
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
        vol_access,
        session: session_for_handle,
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
            match session.statfs_cached(vol.vol_id) {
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
                let raw_attr = match session.lookup_cached(vol_id, &rel_path) {
                    Ok(a) => a,
                    Err(st) => return st,
                };
                let (eff_attr, eff_ro) =
                    session.effective_entry_attr(vol_id, &rel_path, raw_attr, read_only);
                stat_attr_to_win_attributes(&eff_attr, eff_ro, session.ignore_permissions)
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
        if read_only || session.is_vol_read_only(vol_id) {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if rel_path.is_empty() {
            return STATUS_OBJECT_NAME_COLLISION;
        }

        let want_hidden = (file_attributes & FILE_ATTRIBUTE_HIDDEN) != 0;

        if (create_options & FILE_DIRECTORY_FILE) != 0 {
            session.sync_pending_path(vol_id, &rel_path);
            let mut attr = match session.rpc_mkdir(vol_id, &rel_path, 0o755) {
                Ok(a) => a,
                Err(st) => return st,
            };
            if want_hidden {
                let req = SetattrReq {
                    target: NodeTarget::Path(PathTarget::new(vol_id, rel_path.clone())),
                    valid: SETATTR_FLAGS,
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
                    flags: attr.flags | DARWIN_UF_HIDDEN,
                };
                if let Ok(updated) = session.rpc_setattr(&req) {
                    attr = updated;
                }
            }
            session
                .meta_cache_for(vol_id)
                .on_mkdir(vol_id, &rel_path, attr, Instant::now());
            let ctx = Box::new(RwFileContext::new_dir(
                ResolvedTarget::VolumePath {
                    vol_id,
                    rel_path,
                    read_only: false,
                },
                Some(attr),
            ));
            unsafe {
                *p_file_context = session.box_context(ctx);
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

        let now = Instant::now();
        // Fast path: defer creation of new regular files whose parent is known to exist and
        // whose path is known absent so small `Create + Write(<=64KiB) + Close` collapses into
        // a single batched `OP_BATCH_CREATE_WRITE_CLOSE` RPC.
        let can_defer = !want_hidden
            && (create_options & FILE_DELETE_ON_CLOSE) == 0
            && session
                .meta_cache_for(vol_id)
                .can_defer_create(vol_id, &rel_path, now)
            && !session
                .active_pending
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&(vol_id, cache_path_key(&rel_path)));

        if can_defer {
            let now_secs = now_epoch_secs();
            let synth_ino = session.next_synth_ino.fetch_add(1, Ordering::Relaxed);
            let attr = StatAttr {
                ino: synth_ino,
                size: 0,
                blocks: 0,
                atime_sec: now_secs,
                atime_nsec: 0,
                mtime_sec: now_secs,
                mtime_nsec: 0,
                ctime_sec: now_secs,
                ctime_nsec: 0,
                crtime_sec: now_secs,
                crtime_nsec: 0,
                mode: 0o100_000 | mode,
                nlink: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            };
            let slot = Arc::new(PendingCreateSlot::new_pending(
                vol_id,
                rel_path.clone(),
                mode,
                now_secs,
            ));
            session
                .active_pending
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert((vol_id, cache_path_key(&rel_path)), Arc::clone(&slot));
            session
                .meta_cache_for(vol_id)
                .on_create(vol_id, &rel_path, attr, now);

            let ctx = Box::new(RwFileContext::new_file(
                ResolvedTarget::VolumePath {
                    vol_id,
                    rel_path,
                    read_only: false,
                },
                false,
                false,
                None,
                None,
                Some(attr),
                session.new_handle_prefetch(),
                Some(slot),
                None,
            ));
            unsafe {
                *p_file_context = session.box_context(ctx);
                *file_info = stat_attr_to_file_info(&attr, false, session.ignore_permissions);
            }
            return STATUS_SUCCESS;
        }

        session.invalidate_recent_small_data(vol_id, &rel_path, false);
        session.sync_pending_path(vol_id, &rel_path);
        let mut open_resp = match session.rpc_open(
            vol_id,
            &rel_path,
            PROTO_O_RDWR | PROTO_O_CREAT | PROTO_O_EXCL,
            mode,
        ) {
            Ok(r) => r,
            Err(st) => return st,
        };
        if want_hidden {
            let req = SetattrReq {
                target: NodeTarget::Handle(HandleTarget::new(vol_id, open_resp.fh)),
                valid: SETATTR_FLAGS,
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
                flags: open_resp.attr.flags | DARWIN_UF_HIDDEN,
            };
            if let Ok(updated) = session.rpc_setattr(&req) {
                open_resp.attr = updated;
            }
        }
        session
            .meta_cache_for(vol_id)
            .on_create(vol_id, &rel_path, open_resp.attr, Instant::now());

        let ctx = Box::new(RwFileContext::new_file(
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only: false,
            },
            false,
            false,
            None,
            Some(OpenGuestHandle {
                vol_id,
                fh: open_resp.fh,
                writable: true,
            }),
            Some(open_resp.attr),
            session.new_handle_prefetch(),
            None,
            None,
        ));
        unsafe {
            *p_file_context = session.box_context(ctx);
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
        let wants_mutation =
            (granted_access & MUTATING_OPEN_ACCESS_MASK) != 0 || wants_delete_on_close;

        match target {
            ResolvedTarget::VirtualRoot => {
                if wants_mutation {
                    return STATUS_MEDIA_WRITE_PROTECTED;
                }
                if (create_options & FILE_NON_DIRECTORY_FILE) != 0 {
                    return STATUS_FILE_IS_A_DIRECTORY;
                }
                let ctx = Box::new(RwFileContext::new_dir(ResolvedTarget::VirtualRoot, None));
                unsafe {
                    *p_file_context = session.box_context(ctx);
                    *file_info = session.virtual_root_file_info();
                }
                STATUS_SUCCESS
            }
            ResolvedTarget::VolumePath {
                vol_id,
                rel_path,
                read_only,
            } => {
                let is_ro_now = session.global_read_only || read_only || session.is_vol_read_only(vol_id);
                if is_ro_now && wants_mutation {
                    return STATUS_MEDIA_WRITE_PROTECTED;
                }
                let attr_vol_ro = read_only || session.is_vol_attr_read_only(vol_id);

                // Use cached attr populated by preceding GetSecurityByName / ReadDirectory to
                // eliminate the duplicate OP_LOOKUP RTT on every Open.
                let attr = match session.lookup_cached(vol_id, &rel_path) {
                    Ok(a) => a,
                    Err(st) => return st,
                };

                let kind = FileKind::from_mode(attr.mode);
                let is_symlink = kind == Some(FileKind::Symlink);

                if is_symlink {
                    match session.resolve_symlink(vol_id, &rel_path, &attr) {
                        RwSymlinkResolution::Target {
                            target_rel,
                            target_attr,
                            is_dir: true,
                        } => {
                            if (create_options & FILE_NON_DIRECTORY_FILE) != 0 {
                                return STATUS_FILE_IS_A_DIRECTORY;
                            }
                            let ctx = Box::new(RwFileContext::new_dir_symlink(
                                ResolvedTarget::VolumePath {
                                    vol_id,
                                    rel_path,
                                    read_only: attr_vol_ro,
                                },
                                target_attr,
                                target_rel,
                            ));
                            unsafe {
                                *p_file_context = session.box_context(ctx);
                                *file_info = stat_attr_to_file_info(
                                    &target_attr,
                                    attr_vol_ro,
                                    session.ignore_permissions,
                                );
                            }
                            return STATUS_SUCCESS;
                        }
                        RwSymlinkResolution::Target {
                            target_rel,
                            target_attr,
                            is_dir: false,
                        } => {
                            if (create_options & FILE_DIRECTORY_FILE) != 0 {
                                return STATUS_NOT_A_DIRECTORY;
                            }
                            let mut final_attr = target_attr;
                            let mut inline_read_data: Option<Arc<Vec<u8>>> = None;
                            let mut dangling_fallback = false;
                            let mut eff_ro = attr_vol_ro;
                            let open_handle = if wants_write_data {
                                session.invalidate_recent_small_data(vol_id, &target_rel, false);
                                session.sync_pending_path(vol_id, &target_rel);
                                match session.rpc_open(vol_id, &target_rel, PROTO_O_RDWR, 0) {
                                    Ok(resp) => {
                                        final_attr = resp.attr;
                                        session.meta_cache_for(vol_id).insert_attr(
                                            vol_id,
                                            &target_rel,
                                            resp.attr,
                                            Instant::now(),
                                        );
                                        Some(OpenGuestHandle {
                                            vol_id,
                                            fh: resp.fh,
                                            writable: true,
                                        })
                                    }
                                    Err(st) => return st,
                                }
                            } else if wants_read_data {
                                if !wants_delete_on_close {
                                    if let Some(cached) =
                                        session.lookup_recent_small_data(vol_id, &target_rel)
                                    {
                                        session.counters.inc_cache_hits();
                                        inline_read_data = Some(cached);
                                    }
                                }
                                if inline_read_data.is_some() {
                                    None
                                } else {
                                    session.sync_pending_path(vol_id, &target_rel);
                                    match session.rpc_open(vol_id, &target_rel, PROTO_O_RDONLY, 0) {
                                        Ok(resp) => {
                                            final_attr = resp.attr;
                                            session.meta_cache_for(vol_id).insert_attr(
                                                vol_id,
                                                &target_rel,
                                                resp.attr,
                                                Instant::now(),
                                            );
                                            Some(OpenGuestHandle {
                                                vol_id,
                                                fh: resp.fh,
                                                writable: false,
                                            })
                                        }
                                        Err(_) => {
                                            // Target disappeared or is non-openable concurrently:
                                            // fall back safely to read-only link target text.
                                            let link_text = session
                                                .rpc_readlink(vol_id, &rel_path)
                                                .unwrap_or_default();
                                            final_attr = dangling_symlink_stat_attr(
                                                &attr,
                                                link_text.len() as u64,
                                            );
                                            inline_read_data = Some(Arc::new(link_text.into_bytes()));
                                            dangling_fallback = true;
                                            eff_ro = true;
                                            None
                                        }
                                    }
                                }
                            } else {
                                None
                            };

                            let ctx = Box::new(RwFileContext::new_file(
                                ResolvedTarget::VolumePath {
                                    vol_id,
                                    rel_path,
                                    read_only: eff_ro,
                                },
                                true,
                                dangling_fallback,
                                if dangling_fallback {
                                    None
                                } else {
                                    Some(target_rel)
                                },
                                open_handle,
                                Some(final_attr),
                                session.new_handle_prefetch(),
                                None,
                                inline_read_data,
                            ));
                            unsafe {
                                *p_file_context = session.box_context(ctx);
                                *file_info = stat_attr_to_file_info(
                                    &final_attr,
                                    eff_ro,
                                    session.ignore_permissions,
                                );
                            }
                            return STATUS_SUCCESS;
                        }
                        RwSymlinkResolution::Dangling {
                            fallback_attr,
                            link_text,
                        } => {
                            if (create_options & FILE_DIRECTORY_FILE) != 0 {
                                return STATUS_NOT_A_DIRECTORY;
                            }
                            if wants_mutation {
                                return STATUS_MEDIA_WRITE_PROTECTED;
                            }
                            let inline_read_data = Some(Arc::new(link_text.into_bytes()));
                            let ctx = Box::new(RwFileContext::new_file(
                                ResolvedTarget::VolumePath {
                                    vol_id,
                                    rel_path,
                                    read_only: true,
                                },
                                true,
                                true,
                                None,
                                None,
                                Some(fallback_attr),
                                session.new_handle_prefetch(),
                                None,
                                inline_read_data,
                            ));
                            unsafe {
                                *p_file_context = session.box_context(ctx);
                                *file_info = stat_attr_to_file_info(
                                    &fallback_attr,
                                    true,
                                    session.ignore_permissions,
                                );
                            }
                            return STATUS_SUCCESS;
                        }
                    }
                }

                let is_dir = kind == Some(FileKind::Directory);

                if (create_options & FILE_DIRECTORY_FILE) != 0 && !is_dir {
                    return STATUS_NOT_A_DIRECTORY;
                }
                if (create_options & FILE_NON_DIRECTORY_FILE) != 0 && is_dir {
                    return STATUS_FILE_IS_A_DIRECTORY;
                }

                if is_dir {
                    let ctx = Box::new(RwFileContext::new_dir(
                        ResolvedTarget::VolumePath {
                            vol_id,
                            rel_path,
                            read_only: attr_vol_ro,
                        },
                        Some(attr),
                    ));
                    unsafe {
                        *p_file_context = session.box_context(ctx);
                        *file_info =
                            stat_attr_to_file_info(&attr, attr_vol_ro, session.ignore_permissions);
                    }
                    return STATUS_SUCCESS;
                }

                let mut final_attr = attr;
                let mut inline_read_data: Option<Arc<Vec<u8>>> = None;
                let open_handle = if wants_write_data {
                    session.invalidate_recent_small_data(vol_id, &rel_path, false);
                    session.sync_pending_path(vol_id, &rel_path);
                    match session.rpc_open(vol_id, &rel_path, PROTO_O_RDWR, 0) {
                        Ok(resp) => {
                            final_attr = resp.attr;
                            session
                                .meta_cache_for(vol_id)
                                .insert_attr(vol_id, &rel_path, resp.attr, Instant::now());
                            Some(OpenGuestHandle {
                                vol_id,
                                fh: resp.fh,
                                writable: true,
                            })
                        }
                        Err(st) => return st,
                    }
                } else if wants_read_data {
                    // Fast path: serve read-only opens (e.g. Windows Defender real-time AV scans)
                    // of recently-created small files straight from host RAM without flushing or
                    // stalling the `OP_BATCH_CREATE_WRITE_CLOSE` pipeline!
                    if !wants_delete_on_close {
                        if let Some(cached) = session.lookup_recent_small_data(vol_id, &rel_path) {
                            session.counters.inc_cache_hits();
                            inline_read_data = Some(cached);
                        }
                    }
                    if inline_read_data.is_some() {
                        None
                    } else {
                        session.sync_pending_path(vol_id, &rel_path);
                        match session.rpc_open(vol_id, &rel_path, PROTO_O_RDONLY, 0) {
                            Ok(resp) => {
                                final_attr = resp.attr;
                                session.meta_cache_for(vol_id).insert_attr(
                                    vol_id,
                                    &rel_path,
                                    resp.attr,
                                    Instant::now(),
                                );
                                Some(OpenGuestHandle {
                                    vol_id,
                                    fh: resp.fh,
                                    writable: false,
                                })
                            }
                            Err(st) => return st,
                        }
                    }
                } else {
                    // Metadata-only open (stat, rename, delete, attribute query): zero RPCs!
                    None
                };

                let ctx = Box::new(RwFileContext::new_file(
                    ResolvedTarget::VolumePath {
                        vol_id,
                        rel_path,
                        read_only: attr_vol_ro,
                    },
                    false,
                    false,
                    None,
                    open_handle,
                    Some(final_attr),
                    session.new_handle_prefetch(),
                    None,
                    inline_read_data,
                ));
                unsafe {
                    *p_file_context = session.box_context(ctx);
                    *file_info = stat_attr_to_file_info(
                        &final_attr,
                        attr_vol_ro,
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
    file_attributes: u32,
    replace_file_attributes: u8,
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
        if ctx.dangling_symlink {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = ctx.snapshot_target()
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only || session.is_vol_read_only(vol_id) {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let io_rel = ctx.io_rel_path(&rel_path).to_string();
        session.invalidate_recent_small_data(vol_id, &io_rel, false);
        ctx.invalidate_read_prefetch();
        ctx.explicit_mtime.clear();
        if let Err(st) = session.drain_writes(ctx) {
            return st;
        }

        let overwrite_wants_hidden = (file_attributes & FILE_ATTRIBUTE_HIDDEN) != 0;

        // Fast path if still a deferred create: simply clear its local buffer.
        if !overwrite_wants_hidden {
            if let Some(ref slot) = ctx.pending_create {
                let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if let PendingCreateState::Pending {
                    buf, mtime_sec, ..
                } = &mut *st
                {
                    buf.clear();
                    let now_s = now_epoch_secs();
                    *mtime_sec = now_s;
                    drop(st);
                    if let Some(mut a) = ctx.get_cached_attr() {
                        a.size = 0;
                        a.blocks = 0;
                        a.mtime_sec = now_s;
                        a.mtime_nsec = 0;
                        a.ctime_sec = now_s;
                        a.ctime_nsec = 0;
                        ctx.set_cached_attr(a);
                        session
                            .meta_cache_for(vol_id)
                            .insert_attr(vol_id, &io_rel, a, Instant::now());
                        if !file_info.is_null() {
                            unsafe {
                                *file_info =
                                    stat_attr_to_file_info(&a, false, session.ignore_permissions);
                            }
                        }
                    }
                    return STATUS_SUCCESS;
                }
            }
        } else if let Some(ref slot) = ctx.pending_create {
            if let Err(st) = session.materialize_slot(slot) {
                return st;
            }
            ctx.adopt_materialized_handle();
        }

        let node_target = match ctx.current_handle() {
            Some(h) if h.writable => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
            _ => {
                session.sync_pending_path(vol_id, &io_rel);
                NodeTarget::Path(PathTarget::new(vol_id, io_rel.clone()))
            }
        };

        let mut valid = SETATTR_SIZE;
        let mut flags = 0u32;
        if (replace_file_attributes != 0 || overwrite_wants_hidden)
            && file_attributes != u32::MAX
        {
            if let Some(cur) = ctx
                .get_cached_attr()
                .or_else(|| session.rpc_getattr(node_target.clone()).ok())
            {
                let cur_hidden = (cur.flags & DARWIN_UF_HIDDEN) != 0;
                let want_hidden = if replace_file_attributes != 0 {
                    overwrite_wants_hidden
                } else {
                    cur_hidden || overwrite_wants_hidden
                };
                if want_hidden != cur_hidden {
                    flags = if want_hidden {
                        cur.flags | DARWIN_UF_HIDDEN
                    } else {
                        cur.flags & !DARWIN_UF_HIDDEN
                    };
                    valid |= SETATTR_FLAGS;
                }
            }
        }

        let req = SetattrReq {
            target: node_target,
            valid,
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
            flags,
        };
        let attr = match session.rpc_setattr(&req) {
            Ok(a) => a,
            Err(st) => return st,
        };
        ctx.dirty.store(true, Ordering::Release);
        ctx.set_cached_attr(attr);
        session
            .meta_cache_for(vol_id)
            .insert_attr(vol_id, &io_rel, attr, Instant::now());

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
        ctx.release_active_handle();
        let is_delete = (flags & FSP_CLEANUP_DELETE) != 0 && !session.global_read_only;

        // Handle deferred small-file create at Cleanup time.
        if let Some(ref slot) = ctx.pending_create {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if let PendingCreateState::Pending {
                vol_id,
                rel_path,
                mode,
                buf,
                mtime_sec,
            } = &mut *st
            {
                let v = *vol_id;
                let p = rel_path.clone();
                let m = *mode;
                let data = std::mem::take(buf);
                let mt = *mtime_sec;
                if is_delete && !session.is_vol_read_only(v) {
                    *st = PendingCreateState::Discarded;
                    drop(st);
                    session
                        .active_pending
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&(v, cache_path_key(&p)));
                    session
                        .meta_cache_for(v)
                        .on_remove(v, &p, false, Instant::now());
                    return;
                }
                *st = PendingCreateState::Submitted;
                drop(st);
                session
                    .active_pending
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(v, cache_path_key(&p)));
                let (close_mtime_sec, close_mtime_nsec) =
                    ctx.explicit_mtime.resolve_close_mtime(mt);
                let mut wc_flags = WRITE_CLOSE_SET_MTIME;
                if !data.is_empty() {
                    wc_flags |= WRITE_CLOSE_HAS_DATA;
                }
                session.cache_recent_small_data(v, &p, data.clone());
                session.create_batcher.enqueue(
                    v,
                    BatchCreateWriteCloseItem {
                        rel_path: p,
                        mode: m,
                        flags: PROTO_O_RDWR | PROTO_O_CREAT | PROTO_O_EXCL,
                        write_close_flags: wc_flags,
                        mtime_sec: close_mtime_sec,
                        mtime_nsec: close_mtime_nsec,
                        data,
                    },
                );
                return;
            }
        }

        // Flush any buffered / in-flight async writes before Cleanup completes.
        // Note: Guest `OP_FLUSH` is a no-op FD check (writes already reside in macOS kernel page
        // cache via `pwrite`), so we avoid a wasted synchronous `OP_FLUSH` RTT here.
        if let Err(st) = session.drain_writes(ctx) {
            debug!(status = st, "drain_writes during WinFsp Cleanup returned error");
        }
        ctx.dirty.store(false, Ordering::Release);

        // Perform delete-on-cleanup when FspCleanupDelete is set.
        if is_delete {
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
                if !read_only && !session.is_vol_read_only(vol_id) && !rel_path.is_empty() {
                    // Symlinks (even those pointing to directories) must ALWAYS be unlinked at
                    // their own link path so we never remove the target directory.
                    let remove_as_dir = ctx.should_remove_as_dir();
                    session.invalidate_recent_small_data(vol_id, &rel_path, ctx.is_dir);
                    session.sync_pending_path(vol_id, &rel_path);
                    let res = if remove_as_dir {
                        session.rpc_rmdir(vol_id, &rel_path)
                    } else {
                        session.rpc_unlink(vol_id, &rel_path)
                    };
                    if let Err(st) = res {
                        debug!(
                            vol_id,
                            rel_path = %rel_path,
                            is_dir = remove_as_dir,
                            status = st,
                            "delete during WinFsp Cleanup failed"
                        );
                    } else {
                        session
                            .meta_cache_for(vol_id)
                            .on_remove(vol_id, &rel_path, ctx.is_dir, Instant::now());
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

            // Safety net if a deferred create reached Close without Cleanup.
            if let Some(ref slot) = ctx.pending_create {
                let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if let PendingCreateState::Pending {
                    vol_id,
                    rel_path,
                    mode,
                    buf,
                    mtime_sec,
                } = &mut *st
                {
                    let v = *vol_id;
                    let p = rel_path.clone();
                    let m = *mode;
                    let data = std::mem::take(buf);
                    let mt = *mtime_sec;
                    *st = PendingCreateState::Submitted;
                    drop(st);
                    session
                        .active_pending
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&(v, cache_path_key(&p)));
                    let (close_mtime_sec, close_mtime_nsec) =
                        ctx.explicit_mtime.resolve_close_mtime(mt);
                    let mut wc_flags = WRITE_CLOSE_SET_MTIME;
                    if !data.is_empty() {
                        wc_flags |= WRITE_CLOSE_HAS_DATA;
                    }
                    session.create_batcher.enqueue(
                        v,
                        BatchCreateWriteCloseItem {
                            rel_path: p,
                            mode: m,
                            flags: PROTO_O_RDWR | PROTO_O_CREAT | PROTO_O_EXCL,
                            write_close_flags: wc_flags,
                            mtime_sec: close_mtime_sec,
                            mtime_nsec: close_mtime_nsec,
                            data,
                        },
                    );
                    return;
                }
            }

            // Reclaim any guest handle materialized externally by `sync_pending_path` /
            // `sync_pending_dir` / `materialize_all_pending` so it is flushed and released
            // exactly once (never leaked, never double-released).
            ctx.adopt_materialized_handle();

            // Fast path: if only a single small buffered write remains and no inflight tasks,
            // combine Write + Release into a single `OP_WRITE_CLOSE` RPC while preserving any
            // explicit `SetBasicInfo(LastWriteTime)` timestamp.
            let combined_done = {
                let mut pipe = ctx.write_pipe.lock().unwrap_or_else(|e| e.into_inner());
                if !pipe.buf.is_empty()
                    && pipe.inflight.is_empty()
                    && pipe.first_err.is_none()
                    && pipe.buf.len() <= MAX_IO_CHUNK
                {
                    if let Some(h) = ctx.take_handle() {
                        let data = std::mem::take(&mut pipe.buf);
                        let off = pipe.buf_offset;
                        drop(pipe);
                        let (close_mtime_sec, close_mtime_nsec) =
                            ctx.explicit_mtime.resolve_close_mtime(now_epoch_secs());
                        let _ = ctx.explicit_mtime.take_reapply_mtime();
                        let _ = session.rpc_write_close(
                            h.vol_id,
                            h.fh,
                            off,
                            &data,
                            close_mtime_sec,
                            close_mtime_nsec,
                        );
                        session.prefetch_pool.put(data);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if !combined_done {
                let _ = session.drain_writes(&ctx);
                // Re-apply explicit `SetBasicInfo(LastWriteTime)` if Windows Cache Manager paging
                // writes (`ConstrainedIo`) updated the guest file's mtime after `SetBasicInfo`.
                if let Some((mtime_sec, mtime_nsec)) = ctx.explicit_mtime.take_reapply_mtime() {
                    if !session.global_read_only && !ctx.dangling_symlink {
                        if let ResolvedTarget::VolumePath {
                            vol_id,
                            rel_path,
                            read_only,
                        } = ctx.snapshot_target()
                        {
                            if !read_only && !session.is_vol_read_only(vol_id) {
                                let io_rel = ctx.io_rel_path(&rel_path).to_string();
                                let node_target = match ctx.current_handle() {
                                    Some(h) if h.writable => {
                                        NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh))
                                    }
                                    _ => NodeTarget::Path(PathTarget::new(vol_id, io_rel.clone())),
                                };
                                let req = SetattrReq {
                                    target: node_target,
                                    valid: SETATTR_MTIME,
                                    mode: 0,
                                    uid: 0,
                                    gid: 0,
                                    size: 0,
                                    atime_sec: 0,
                                    atime_nsec: 0,
                                    mtime_sec,
                                    mtime_nsec,
                                    crtime_sec: 0,
                                    crtime_nsec: 0,
                                    flags: 0,
                                };
                                if let Ok(attr) = session.rpc_setattr(&req) {
                                    session.meta_cache_for(vol_id).insert_attr(
                                        vol_id,
                                        &io_rel,
                                        attr,
                                        Instant::now(),
                                    );
                                }
                            }
                        }
                    }
                }
                if let Some(h) = ctx.take_handle() {
                    // Enqueue handle release onto background `OP_BATCH_RELEASE` worker (0ms return).
                    session.release_batcher.enqueue(h.vol_id, h.fh);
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

        // Zero-RPC memory read fast-path for recently-created small files (e.g. AV scanner reads).
        if let Some(ref inline_data) = ctx.inline_read_data {
            if offset >= inline_data.len() as u64 {
                return STATUS_END_OF_FILE;
            }
            let start = offset as usize;
            let n = (inline_data.len() - start).min(length as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    inline_data.as_ptr().add(start),
                    buffer as *mut u8,
                    n,
                );
                *p_bytes_transferred = n as u32;
            }
            session.counters.add_read_bytes(n as u64);
            return STATUS_SUCCESS;
        }

        // Ensure any buffered/in-flight writes on this handle are visible before reading.
        if let Err(st) = session.drain_writes(ctx) {
            return st;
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

        let known_size = ctx.get_cached_attr().map(|a| a.size);
        let mut remaining = length as usize;
        let mut cur_offset = offset;
        let mut total_read = 0usize;

        while remaining > 0 {
            let chunk_len = remaining.min(MAX_IO_CHUNK);

            // Sequential prefetch fast-path for >= 32 KiB reads (60 KiB direct / 256 KiB buffered / 1 MiB).
            // Split at the 1 MiB stripe boundary so non-power-of-two WinFsp chunks (e.g. 60 KiB)
            // never miss due to straddling a stripe boundary.
            if chunk_len >= READ_PREFETCH_MIN_CHUNK {
                if let Some(ref pf) = ctx.prefetch {
                    let stripe_rem =
                        (READ_PREFETCH_WINDOW as u64 - (cur_offset % READ_PREFETCH_WINDOW as u64))
                            as usize;
                    let stripe_chunk = chunk_len.min(stripe_rem);
                    let mut served_from_pf = false;
                    let mut hit_eof = false;

                    loop {
                        match pf.lookup_or_plan(cur_offset, stripe_chunk, known_size) {
                            PrefetchLookup::Hit(slice) => {
                                let got = slice.len.min(remaining);
                                if got > 0 {
                                    unsafe {
                                        std::ptr::copy_nonoverlapping(
                                            slice.as_slice().as_ptr(),
                                            (buffer as *mut u8).add(total_read),
                                            got,
                                        );
                                    }
                                    total_read += got;
                                    cur_offset = cur_offset.saturating_add(got as u64);
                                    remaining -= got;
                                    let stripe = (cur_offset.saturating_sub(1))
                                        / READ_PREFETCH_WINDOW as u64;
                                    session.spawn_ahead_prefetch(
                                        handle,
                                        pf,
                                        &ctx.write_epoch,
                                        stripe,
                                        known_size,
                                    );
                                } else {
                                    hit_eof = true;
                                }
                                if got < stripe_chunk {
                                    hit_eof = true;
                                }
                                served_from_pf = true;
                                break;
                            }
                            PrefetchLookup::WaitInflight => {
                                session.rt.block_on(pf.inflight_notify().notified());
                                continue;
                            }
                            PrefetchLookup::FetchPrefetch {
                                offset: fetch_off,
                                len: fetch_len,
                            } => {
                                let expected_epoch = ctx.write_epoch.load(Ordering::Acquire);
                                let mut buf = session.prefetch_pool.take();
                                match session.rpc_read(
                                    handle.vol_id,
                                    handle.fh,
                                    fetch_off,
                                    fetch_len as u32,
                                    &mut buf,
                                ) {
                                    Ok(()) => {
                                        let matched =
                                            ctx.write_epoch.load(Ordering::Acquire) == expected_epoch;
                                        let arc = Arc::new(buf);
                                        let rel = cur_offset.saturating_sub(fetch_off) as usize;
                                        let avail = arc.len().saturating_sub(rel);
                                        let got = avail.min(stripe_chunk).min(remaining);
                                        if got > 0 {
                                            unsafe {
                                                std::ptr::copy_nonoverlapping(
                                                    arc.as_ptr().add(rel),
                                                    (buffer as *mut u8).add(total_read),
                                                    got,
                                                );
                                            }
                                            total_read += got;
                                            cur_offset = cur_offset.saturating_add(got as u64);
                                            remaining -= got;
                                        } else {
                                            hit_eof = true;
                                        }
                                        if got < stripe_chunk {
                                            hit_eof = true;
                                        }
                                        pf.complete_prefetch_arc(
                                            fetch_off,
                                            fetch_len,
                                            arc,
                                            matched,
                                        );
                                        if !hit_eof {
                                            let stripe = fetch_off / READ_PREFETCH_WINDOW as u64;
                                            session.spawn_ahead_prefetch(
                                                handle,
                                                pf,
                                                &ctx.write_epoch,
                                                stripe,
                                                known_size,
                                            );
                                        }
                                        served_from_pf = true;
                                        break;
                                    }
                                    Err(st) => {
                                        session.prefetch_pool.put(buf);
                                        pf.abort_prefetch(fetch_off);
                                        if total_read > 0 {
                                            hit_eof = true;
                                            served_from_pf = true;
                                            break;
                                        }
                                        return st;
                                    }
                                }
                            }
                            PrefetchLookup::PassThrough => {
                                // For aligned 1 MiB sequential reads, `lookup_or_plan` arms
                                // read-ahead on the 2nd consecutive 1 MiB read; trigger ahead
                                // stripes immediately in parallel with this pass-through RPC!
                                if stripe_chunk == READ_PREFETCH_WINDOW
                                    && (cur_offset & (READ_PREFETCH_WINDOW as u64 - 1)) == 0
                                {
                                    let stripe = cur_offset / READ_PREFETCH_WINDOW as u64;
                                    session.spawn_ahead_prefetch(
                                        handle,
                                        pf,
                                        &ctx.write_epoch,
                                        stripe,
                                        known_size,
                                    );
                                }
                                break;
                            }
                        }
                    }

                    if served_from_pf {
                        if hit_eof {
                            break;
                        }
                        continue;
                    }
                }
            }

            // Direct pass-through read using thread-local reusable scratch buffer (zero alloc).
            let rpc_len = chunk_len.min(MAX_IO_CHUNK) as u32;
            let got_res = THREAD_IO_SCRATCH.with(|cell| {
                let mut scratch = cell.borrow_mut();
                match session.rpc_read(handle.vol_id, handle.fh, cur_offset, rpc_len, &mut scratch)
                {
                    Ok(()) => {
                        let got = scratch.len().min(rpc_len as usize);
                        if got > 0 {
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    scratch.as_ptr(),
                                    (buffer as *mut u8).add(total_read),
                                    got,
                                );
                            }
                        }
                        if scratch.capacity() > 4 * 1024 * 1024 {
                            scratch.clear();
                            scratch.shrink_to(READ_PREFETCH_WINDOW);
                        }
                        Ok(got)
                    }
                    Err(st) => Err(st),
                }
            });

            match got_res {
                Ok(0) => break,
                Ok(got) => {
                    total_read += got;
                    cur_offset = cur_offset.saturating_add(got as u64);
                    remaining -= got;
                    if got < rpc_len as usize {
                        break;
                    }
                }
                Err(st) => {
                    if total_read > 0 {
                        break;
                    }
                    return st;
                }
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
        if ctx.dangling_symlink {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let target = ctx.snapshot_target();
        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = target
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only || session.is_vol_read_only(vol_id) {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let io_rel = ctx.io_rel_path(&rel_path).to_string();

        // Fast path: buffer small sequential writes into deferred `PendingCreate` with 0 RPCs.
        if let Some(ref slot) = ctx.pending_create {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if let PendingCreateState::Pending {
                buf, mtime_sec, ..
            } = &mut *st
            {
                let cur_size = buf.len() as u64;
                let (eff_off, eff_len) = if write_to_end_of_file != 0 {
                    (cur_size, length as usize)
                } else if constrained_io != 0 {
                    if offset >= cur_size {
                        drop(st);
                        if !file_info.is_null() {
                            if let Some(attr) = ctx.get_cached_attr() {
                                unsafe {
                                    *file_info = stat_attr_to_file_info(
                                        &attr,
                                        false,
                                        session.ignore_permissions,
                                    );
                                }
                            }
                        }
                        return STATUS_SUCCESS;
                    }
                    (offset, (cur_size - offset).min(u64::from(length)) as usize)
                } else {
                    (offset, length as usize)
                };

                if eff_len == 0 {
                    drop(st);
                    if !file_info.is_null() {
                        if let Some(attr) = ctx.get_cached_attr() {
                            unsafe {
                                *file_info = stat_attr_to_file_info(
                                    &attr,
                                    false,
                                    session.ignore_permissions,
                                );
                            }
                        }
                    }
                    return STATUS_SUCCESS;
                }
                if buffer.is_null() {
                    return STATUS_INVALID_PARAMETER;
                }

                let new_end = eff_off.saturating_add(eff_len as u64);
                if eff_off == cur_size && new_end <= PENDING_CREATE_MAX_BYTES as u64 {
                    let src = unsafe { std::slice::from_raw_parts(buffer as *const u8, eff_len) };
                    buf.extend_from_slice(src);
                    let now_s = now_epoch_secs();
                    ctx.explicit_mtime.on_write(constrained_io != 0);
                    let (eff_mtime_sec, eff_mtime_nsec) =
                        ctx.explicit_mtime.resolve_close_mtime(now_s);
                    *mtime_sec = eff_mtime_sec;
                    drop(st);

                    ctx.dirty.store(true, Ordering::Release);
                    session.counters.add_write_bytes(eff_len as u64);
                    unsafe {
                        *p_bytes_transferred = eff_len as u32;
                    }
                    let updated = ctx.update_cached_write(new_end, eff_mtime_sec, eff_mtime_nsec);
                    session.meta_cache_for(vol_id).on_write_update(
                        vol_id,
                        &io_rel,
                        new_end,
                        eff_mtime_sec,
                        Instant::now(),
                    );
                    if !file_info.is_null() {
                        if let Some(attr) = updated {
                            unsafe {
                                *file_info = stat_attr_to_file_info(
                                    &attr,
                                    false,
                                    session.ignore_permissions,
                                );
                            }
                        }
                    }
                    return STATUS_SUCCESS;
                }
                // Oversized or non-sequential write: drop lock and materialize below.
            }
        }

        let handle = match session.ensure_open_fh(ctx, true) {
            Ok(h) => h,
            Err(st) => return st,
        };

        let (effective_offset, effective_len) =
            if write_to_end_of_file != 0 || constrained_io != 0 {
                let cur_attr = match ctx.get_cached_attr() {
                    Some(a) => a,
                    None => match session.rpc_getattr(NodeTarget::Handle(HandleTarget::new(
                        handle.vol_id,
                        handle.fh,
                    ))) {
                        Ok(a) => {
                            ctx.set_cached_attr(a);
                            a
                        }
                        Err(st) => return st,
                    },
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
                if let Some(attr) = ctx.get_cached_attr() {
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

        session.invalidate_recent_small_data(vol_id, &io_rel, false);
        ctx.invalidate_read_prefetch();
        let src = unsafe { std::slice::from_raw_parts(buffer as *const u8, effective_len) };

        // Coalesced + bounded async pipelined write path (up to 8 x 1 MiB pooled in-flight writes).
        {
            let mut pipe = ctx.write_pipe.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = pipe.first_err.take() {
                return err;
            }
            let contiguous =
                !pipe.buf.is_empty() && pipe.buf_offset.saturating_add(pipe.buf.len() as u64) == effective_offset;
            if !pipe.buf.is_empty() && !contiguous {
                let old_off = pipe.buf_offset;
                let old_data = std::mem::take(&mut pipe.buf);
                if let Err(st) = session.submit_async_write(&mut pipe, handle, old_off, old_data) {
                    return st;
                }
            }

            let mut src_off = 0usize;
            let mut cur_off = effective_offset;
            while src_off < src.len() {
                if pipe.buf.is_empty() && src.len() - src_off >= WRITE_COALESCE_BYTES {
                    let take = (src.len() - src_off).min(WRITE_COALESCE_BYTES);
                    let mut chunk = session.prefetch_pool.take();
                    chunk.extend_from_slice(&src[src_off..src_off + take]);
                    if let Err(st) = session.submit_async_write(&mut pipe, handle, cur_off, chunk) {
                        return st;
                    }
                    src_off += take;
                    cur_off = cur_off.saturating_add(take as u64);
                } else {
                    if pipe.buf.is_empty() {
                        pipe.buf = session.prefetch_pool.take();
                        pipe.buf_offset = cur_off;
                    }
                    let room = WRITE_COALESCE_BYTES.saturating_sub(pipe.buf.len());
                    let take = (src.len() - src_off).min(room);
                    pipe.buf.extend_from_slice(&src[src_off..src_off + take]);
                    src_off += take;
                    cur_off = cur_off.saturating_add(take as u64);
                    if pipe.buf.len() >= WRITE_COALESCE_BYTES {
                        let flush_off = pipe.buf_offset;
                        let flush_data = std::mem::take(&mut pipe.buf);
                        if let Err(st) =
                            session.submit_async_write(&mut pipe, handle, flush_off, flush_data)
                        {
                            return st;
                        }
                    }
                }
            }
        }

        let new_end = effective_offset.saturating_add(effective_len as u64);
        let now_s = now_epoch_secs();
        ctx.explicit_mtime.on_write(constrained_io != 0);
        let (eff_mtime_sec, eff_mtime_nsec) = ctx.explicit_mtime.resolve_close_mtime(now_s);
        ctx.dirty.store(true, Ordering::Release);
        session.counters.add_write_bytes(effective_len as u64);
        unsafe {
            *p_bytes_transferred = effective_len as u32;
        }

        let updated = ctx.update_cached_write(new_end, eff_mtime_sec, eff_mtime_nsec);
        session
            .meta_cache_for(vol_id)
            .on_write_update(vol_id, &io_rel, new_end, eff_mtime_sec, Instant::now());

        // Populate FileInfo directly from locally updated attributes (eliminating the extra
        // `OP_GETATTR` RTT that previously doubled latency on every single Write).
        if !file_info.is_null() {
            let attr = match updated {
                Some(a) => a,
                None => match session.rpc_getattr(NodeTarget::Handle(HandleTarget::new(
                    handle.vol_id,
                    handle.fh,
                ))) {
                    Ok(a) => {
                        ctx.set_cached_attr(a);
                        a
                    }
                    Err(st) => return st,
                },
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
                session.materialize_all_pending();
                session.create_batcher.flush_blocking(&session.rt);
                let vol_ids: Vec<u32> = session
                    .volumes
                    .iter()
                    .filter(|v| !v.forced_read_only)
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
                let eff_ro = read_only || session.is_vol_read_only(vol_id);
                if ctx.is_dir {
                    if !file_info.is_null() {
                        if let Ok(attr) = ctx
                            .get_cached_attr()
                            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND)
                            .or_else(|_| session.lookup_cached(vol_id, &rel_path))
                        {
                            unsafe {
                                *file_info = stat_attr_to_file_info(
                                    &attr,
                                    eff_ro,
                                    session.ignore_permissions,
                                );
                            }
                        }
                    }
                    return STATUS_SUCCESS;
                }

                // Explicit FlushFileBuffers/os.fsync must materialize deferred creates and
                // drain all buffered/in-flight writes before syncing on the guest.
                if let Some(ref slot) = ctx.pending_create {
                    if let Err(st) = session.materialize_slot(slot) {
                        return st;
                    }
                    ctx.adopt_materialized_handle();
                }
                if let Err(st) = session.drain_writes(ctx) {
                    return st;
                }

                let handle = ctx.current_handle();
                if !session.global_read_only && !read_only && !ctx.dangling_symlink {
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
                    let attr_opt = ctx.get_cached_attr().or_else(|| {
                        let io_rel = ctx.io_rel_path(&rel_path);
                        let node_target = match handle {
                            Some(h) => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
                            None => NodeTarget::Path(PathTarget::new(vol_id, io_rel.to_string())),
                        };
                        session.rpc_getattr(node_target).ok()
                    });
                    if let Some(attr) = attr_opt {
                        unsafe {
                            *file_info = stat_attr_to_file_info(
                                &attr,
                                eff_ro || ctx.dangling_symlink,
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
                let attr_vol_ro = read_only || session.is_vol_attr_read_only(vol_id);
                // Fast path: return locally maintained handle/cache attributes without an RPC RTT.
                if let Some(attr) = ctx.get_cached_attr() {
                    session.counters.inc_cache_hits();
                    unsafe {
                        *file_info = stat_attr_to_file_info(
                            &attr,
                            attr_vol_ro || ctx.dangling_symlink,
                            session.ignore_permissions,
                        );
                    }
                    return STATUS_SUCCESS;
                }
                let raw_attr = match session.lookup_cached(vol_id, &rel_path) {
                    Ok(a) => a,
                    Err(st) => return st,
                };
                let (eff_attr, eff_ro) =
                    session.effective_entry_attr(vol_id, &rel_path, raw_attr, attr_vol_ro);
                ctx.set_cached_attr(eff_attr);
                unsafe {
                    *file_info =
                        stat_attr_to_file_info(&eff_attr, eff_ro, session.ignore_permissions);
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
        if ctx.dangling_symlink {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = ctx.snapshot_target()
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only || session.is_vol_read_only(vol_id) {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        if let Some(ref slot) = ctx.pending_create {
            if let Err(st) = session.materialize_slot(slot) {
                return st;
            }
            ctx.adopt_materialized_handle();
        }
        if let Err(st) = session.drain_writes(ctx) {
            return st;
        }

        let io_rel = ctx.io_rel_path(&rel_path).to_string();
        let node_target = match ctx.current_handle() {
            Some(h) if h.writable => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
            _ => {
                session.sync_pending_path(vol_id, &io_rel);
                NodeTarget::Path(PathTarget::new(vol_id, io_rel.clone()))
            }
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

        // Reflect Windows FILE_ATTRIBUTE_READONLY onto POSIX mode write bits and
        // FILE_ATTRIBUTE_HIDDEN onto macOS BSD UF_HIDDEN (`st_flags`).
        let mut flags = 0u32;
        if file_attributes != 0 && file_attributes != u32::MAX {
            let cur_opt = ctx
                .get_cached_attr()
                .or_else(|| session.rpc_getattr(node_target.clone()).ok());
            if let Some(cur) = cur_opt {
                if !ctx.is_dir && !session.ignore_permissions {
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
                let want_hidden = (file_attributes & FILE_ATTRIBUTE_HIDDEN) != 0;
                let cur_hidden = (cur.flags & DARWIN_UF_HIDDEN) != 0;
                if want_hidden != cur_hidden {
                    flags = if want_hidden {
                        cur.flags | DARWIN_UF_HIDDEN
                    } else {
                        cur.flags & !DARWIN_UF_HIDDEN
                    };
                    valid |= SETATTR_FLAGS;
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
                flags,
            };
            match session.rpc_setattr(&req) {
                Ok(a) => a,
                Err(st) if (valid & SETATTR_CRTIME) != 0 => {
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
                        match ctx
                            .get_cached_attr()
                            .ok_or(st)
                            .or_else(|_| session.rpc_getattr(node_target))
                        {
                            Ok(a) => a,
                            Err(_) => return st,
                        }
                    }
                }
                Err(st) => return st,
            }
        } else {
            match ctx.get_cached_attr() {
                Some(a) => a,
                None => match session.rpc_getattr(node_target) {
                    Ok(a) => a,
                    Err(st) => return st,
                },
            }
        };

        if (valid & SETATTR_MTIME) != 0 {
            ctx.explicit_mtime.set(mtime_sec, mtime_nsec);
        }

        ctx.set_cached_attr(attr);
        session
            .meta_cache_for(vol_id)
            .insert_attr(vol_id, &io_rel, attr, Instant::now());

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
        if ctx.dangling_symlink {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        let ResolvedTarget::VolumePath {
            vol_id,
            rel_path,
            read_only,
        } = ctx.snapshot_target()
        else {
            return STATUS_MEDIA_WRITE_PROTECTED;
        };
        if read_only || session.is_vol_read_only(vol_id) {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        // Fast no-op for growing AllocationSize (very common right before writing on Windows).
        if set_allocation_size != 0 {
            if let Some(cur_attr) = ctx.get_cached_attr() {
                if new_size >= cur_attr.size {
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
            }
        }

        let io_rel = ctx.io_rel_path(&rel_path).to_string();
        session.invalidate_recent_small_data(vol_id, &io_rel, false);
        ctx.invalidate_read_prefetch();
        if let Some(ref slot) = ctx.pending_create {
            if let Err(st) = session.materialize_slot(slot) {
                return st;
            }
            ctx.adopt_materialized_handle();
        }
        if let Err(st) = session.drain_writes(ctx) {
            return st;
        }

        let node_target = match ctx.current_handle() {
            Some(h) if h.writable => NodeTarget::Handle(HandleTarget::new(h.vol_id, h.fh)),
            _ => {
                session.sync_pending_path(vol_id, &io_rel);
                NodeTarget::Path(PathTarget::new(vol_id, io_rel.clone()))
            }
        };

        if set_allocation_size != 0 {
            let cur_attr = match ctx.get_cached_attr() {
                Some(a) => a,
                None => match session.rpc_getattr(node_target.clone()) {
                    Ok(a) => a,
                    Err(st) => return st,
                },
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
        if set_allocation_size == 0 {
            ctx.explicit_mtime.clear();
        }
        ctx.dirty.store(true, Ordering::Release);
        ctx.set_cached_attr(attr);
        session
            .meta_cache_for(vol_id)
            .insert_attr(vol_id, &io_rel, attr, Instant::now());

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
        if read_only || session.is_vol_read_only(vol_id) {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if rel_path.is_empty() {
            return STATUS_CANNOT_DELETE;
        }

        // Only real directories require emptiness checks; symlinks pointing to directories are
        // unlinked as single link entries and never delete their target directory.
        if ctx.should_remove_as_dir() {
            session.sync_pending_dir(vol_id, &rel_path);
            if let Some(snap) = session
                .meta_cache_for(vol_id)
                .get_dir_membership(vol_id, &rel_path, Instant::now())
            {
                if !snap.children_by_lower.is_empty() {
                    return STATUS_DIRECTORY_NOT_EMPTY;
                }
                if snap.known_complete {
                    return STATUS_SUCCESS;
                }
            }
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
        if old_ro
            || new_ro
            || session.is_vol_read_only(old_vol)
            || session.is_vol_read_only(new_vol)
        {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if old_rel.is_empty() || new_rel.is_empty() {
            return STATUS_ACCESS_DENIED;
        }
        if old_rel == new_rel {
            return STATUS_SUCCESS;
        }

        if let Some(ref slot) = ctx.pending_create {
            if let Err(st) = session.materialize_slot(slot) {
                return st;
            }
            ctx.adopt_materialized_handle();
        }
        if let Err(st) = session.drain_writes(ctx) {
            return st;
        }
        session.invalidate_recent_small_data(old_vol, &old_rel, ctx.is_dir);
        session.invalidate_recent_small_data(new_vol, &new_rel, ctx.is_dir);
        session.sync_pending_path(old_vol, &old_rel);
        session.sync_pending_path(new_vol, &new_rel);

        // Allow case-only renames on case-insensitive APFS/HFS+ even when ReplaceIfExists == 0.
        let flags = if replace_if_exists == 0 && !is_case_only_rename(&old_rel, &new_rel) {
            PROTO_RENAME_NOREPLACE
        } else {
            0
        };

        if let Err(st) = session.rpc_rename(old_vol, &old_rel, &new_rel, flags) {
            return st;
        }

        session
            .meta_cache_for(old_vol)
            .on_rename(old_vol, &old_rel, &new_rel, ctx.is_dir, Instant::now());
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
            ResolvedTarget::VolumePath {
                vol_id, read_only, ..
            } if read_only || session.is_vol_read_only(vol_id) => STATUS_MEDIA_WRITE_PROTECTED,
            // POSIX/APFS does not persist Windows NTFS ACLs; succeed as a no-op so Explorer/robocopy work.
            ResolvedTarget::VolumePath { .. } => STATUS_SUCCESS,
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

        let snap = {
            let mut cache_guard = ctx.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            if marker.is_null() || cache_guard.is_none() {
                let target = ctx.snapshot_target();
                let loaded = match session.load_dir_snapshot(&target, ctx.get_cached_attr()) {
                    Ok(s) => s,
                    Err(st) => return st,
                };
                *cache_guard = Some(Arc::clone(&loaded));
                loaded
            } else {
                session.counters.inc_cache_hits();
                Arc::clone(cache_guard.as_ref().unwrap())
            }
        };

        // O(1) pagination resume using WinFsp's standard NUL-terminated UTF-16 Marker string.
        let start_idx = if marker.is_null() {
            0usize
        } else {
            let mut mlen = 0usize;
            while unsafe { *marker.add(mlen) } != 0 {
                mlen += 1;
            }
            let marker_u16 = unsafe { std::slice::from_raw_parts(marker, mlen) };
            resolve_marker_start_idx(&snap.entries, &snap.marker_index, Some(marker_u16))
        };

        // Stack-allocated 8-byte aligned scratch buffer (640 bytes >= 104 + 255*2 = 614 bytes).
        const _: () = assert!(
            size_of::<FSP_FSCTL_DIR_INFO>() + MAX_WIN_COMPONENT_WCHARS * size_of::<u16>()
                <= 80 * size_of::<u64>()
        );
        let mut scratch = [0u64; 80];

        for entry in snap.entries.iter().skip(start_idx) {
            let name_bytes = entry.name_u16.len() * size_of::<u16>();
            let total_bytes = size_of::<FSP_FSCTL_DIR_INFO>() + name_bytes;
            let words = total_bytes.div_ceil(size_of::<u64>());
            scratch[..words].fill(0);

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
                let fi = match session.lookup_cached(vol.vol_id, "") {
                    Ok(attr) => {
                        let mut info = stat_attr_to_file_info(
                            &attr,
                            session.is_vol_attr_read_only(vol.vol_id),
                            session.ignore_permissions,
                        );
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
                let attr_vol_ro = read_only || session.is_vol_attr_read_only(vol_id);
                let (display_name, child_rel, raw_attr) =
                    match session.lookup_child_in_dir(vol_id, &rel_path, attr_vol_ro, &child_name) {
                        Ok(v) => v,
                        Err(st) => return st,
                    };
                let (eff_attr, eff_ro) =
                    session.effective_entry_attr(vol_id, &child_rel, raw_attr, attr_vol_ro);
                let fi = stat_attr_to_file_info(&eff_attr, eff_ro, session.ignore_permissions);
                (display_name, fi)
            }
        };

        let mut name_buf = [0u16; MAX_WIN_COMPONENT_WCHARS];
        let mut name_len = 0usize;
        for u in display_name.encode_utf16().take(MAX_WIN_COMPONENT_WCHARS) {
            name_buf[name_len] = u;
            name_len += 1;
        }
        let total_bytes = size_of::<FSP_FSCTL_DIR_INFO>() + name_len * size_of::<u16>();

        unsafe {
            (*dir_info).Size = total_bytes as u16;
            (*dir_info).FileInfo = file_info;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_attr(ino: u64, mode: u32) -> StatAttr {
        StatAttr {
            ino,
            size: 16,
            blocks: 1,
            atime_sec: 1,
            atime_nsec: 0,
            mtime_sec: 1,
            mtime_nsec: 0,
            ctime_sec: 1,
            ctime_nsec: 0,
            crtime_sec: 1,
            crtime_nsec: 0,
            mode,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    #[test]
    fn meta_cache_rename_and_remove_are_case_insensitive() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let dir_attr = sample_attr(10, 0o040_755);
        let file_attr = sample_attr(11, 0o100_644);

        cache.on_mkdir(1, "ren_diag", dir_attr, now);
        cache.on_create(1, "ren_diag/before.txt", file_attr, now);
        cache.insert_negative(1, "ren_diag/after.txt", now);

        // WinFsp uppercases normalized path components in Rename callbacks.
        cache.on_rename(1, "REN_DIAG/BEFORE.TXT", "REN_DIAG/after.txt", false, now);

        assert!(matches!(
            cache.lookup(1, "ren_diag/before.txt", now),
            MetaLookup::NotFound
        ));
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
        assert!(matches!(
            cache.lookup(1, "ren_diag/after.txt", now),
            MetaLookup::NotFound
        ));
    }

    fn make_test_prefetch() -> Arc<HandleReadPrefetch> {
        Arc::new(HandleReadPrefetch::new(
            Arc::new(AtomicUsize::new(0)),
            Arc::new(PrefetchBufPool::new()),
        ))
    }

    #[test]
    fn deferred_create_external_materialization_reclaimed_once_by_context() {
        let slot = Arc::new(PendingCreateSlot::new_pending(
            1,
            "deferred.txt".into(),
            0o644,
            1_700_000_000,
        ));
        let ctx = RwFileContext::new_file(
            ResolvedTarget::VolumePath {
                vol_id: 1,
                rel_path: "deferred.txt".into(),
                read_only: false,
            },
            false,
            false,
            None,
            None,
            Some(sample_attr(20, 0o100_644)),
            make_test_prefetch(),
            Some(Arc::clone(&slot)),
            None,
        );

        // Still Pending -> no open guest handle yet.
        assert_eq!(ctx.current_handle(), None);

        // Simulate external materialization (`sync_pending_path` / `sync_pending_dir` / `materialize_all_pending`).
        let handle = OpenGuestHandle {
            vol_id: 1,
            fh: 77,
            writable: true,
        };
        {
            let mut st = slot.state.lock().unwrap();
            *st = PendingCreateState::Materialized(Some(handle));
        }

        // `cb_close` / `adopt_materialized_handle` claims ownership of the handle once.
        assert_eq!(ctx.adopt_materialized_handle(), Some(handle));
        assert_eq!(slot.take_materialized_handle(), None);

        // Final `take_handle` returns the handle exactly once (no leak, no double-release).
        assert_eq!(ctx.take_handle(), Some(handle));
        assert_eq!(ctx.take_handle(), None);
        assert_eq!(ctx.current_handle(), None);
    }

    #[test]
    fn rw_context_explicit_mtime_preserved_across_paging_io_and_cleared_on_user_write() {
        let ctx = RwFileContext::new_file(
            ResolvedTarget::VolumePath {
                vol_id: 1,
                rel_path: "ts.bin".into(),
                read_only: false,
            },
            false,
            false,
            None,
            None,
            Some(sample_attr(21, 0o100_644)),
            make_test_prefetch(),
            None,
            None,
        );

        ctx.explicit_mtime.set(1_600_000_000, 500_000_000);
        assert_eq!(
            ctx.explicit_mtime.resolve_close_mtime(1_700_000_999),
            (1_600_000_000, 500_000_000)
        );

        // Paging I/O (`constrained_io == true`) keeps explicit mtime and requests reapply on close.
        ctx.explicit_mtime.on_write(true);
        assert_eq!(
            ctx.explicit_mtime.resolve_close_mtime(1_700_000_999),
            (1_600_000_000, 500_000_000)
        );
        assert_eq!(
            ctx.explicit_mtime.take_reapply_mtime(),
            Some((1_600_000_000, 500_000_000))
        );
        assert_eq!(ctx.explicit_mtime.take_reapply_mtime(), None);

        // Normal user write (`constrained_io == false`) supersedes explicit mtime.
        ctx.explicit_mtime.on_write(false);
        assert_eq!(
            ctx.explicit_mtime.resolve_close_mtime(1_700_001_234),
            (1_700_001_234, 0)
        );
    }

    #[test]
    fn rw_context_symlink_io_path_and_delete_semantics() {
        let dir_attr = sample_attr(30, 0o040_755);
        let dir_link_ctx = RwFileContext::new_dir_symlink(
            ResolvedTarget::VolumePath {
                vol_id: 1,
                rel_path: "links/to_dir".into(),
                read_only: false,
            },
            dir_attr,
            "real_dir".into(),
        );
        assert!(dir_link_ctx.is_dir);
        assert!(dir_link_ctx.is_symlink);
        assert!(!dir_link_ctx.dangling_symlink);
        // Deleting a directory symlink must unlink the link itself, never `rmdir` the target.
        assert!(!dir_link_ctx.should_remove_as_dir());
        assert_eq!(dir_link_ctx.io_rel_path("links/to_dir"), "real_dir");

        let real_dir_ctx = RwFileContext::new_dir(
            ResolvedTarget::VolumePath {
                vol_id: 1,
                rel_path: "real_dir".into(),
                read_only: false,
            },
            Some(dir_attr),
        );
        assert!(real_dir_ctx.should_remove_as_dir());

        let file_link_ctx = RwFileContext::new_file(
            ResolvedTarget::VolumePath {
                vol_id: 1,
                rel_path: "links/to_big".into(),
                read_only: false,
            },
            true,
            false,
            Some("data/big.bin".into()),
            None,
            Some(sample_attr(31, 0o100_644)),
            make_test_prefetch(),
            None,
            None,
        );
        assert!(!file_link_ctx.is_dir);
        assert!(file_link_ctx.is_symlink);
        assert!(!file_link_ctx.dangling_symlink);
        assert_eq!(file_link_ctx.io_rel_path("links/to_big"), "data/big.bin");

        let link_text = "../missing_target.txt";
        let dangling_attr =
            dangling_symlink_stat_attr(&sample_attr(32, 0o120_777), link_text.len() as u64);
        let dangling_ctx = RwFileContext::new_file(
            ResolvedTarget::VolumePath {
                vol_id: 1,
                rel_path: "links/dangling".into(),
                read_only: false,
            },
            true,
            true,
            None,
            None,
            Some(dangling_attr),
            make_test_prefetch(),
            None,
            Some(Arc::new(link_text.as_bytes().to_vec())),
        );
        assert!(dangling_ctx.dangling_symlink);
        assert_eq!(
            dangling_ctx.get_cached_attr().map(|a| a.size),
            Some(link_text.len() as u64)
        );
        assert_eq!(
            dangling_ctx.inline_read_data.as_deref().map(|v| v.as_slice()),
            Some(link_text.as_bytes())
        );
    }

    #[test]
    fn meta_cache_dir_info_by_name_preserves_disk_case_and_sanitized_names() {
        let cache = RwMetaCache::new();
        let now = Instant::now();
        let a_readme = sample_attr(40, 0o100_644);
        let a_colon = sample_attr(41, 0o100_644);
        let colon_disp = sanitize_windows_name("Log:2026.txt");

        let mut children_by_lower = HashMap::new();
        children_by_lower.insert("readme.md".to_string(), ("ReadMe.MD".to_string(), a_readme));
        children_by_lower.insert(
            cache_path_key("Log:2026.txt"),
            (colon_disp.clone(), a_colon),
        );
        children_by_lower.insert(cache_path_key(&colon_disp), (colon_disp.clone(), a_colon));

        let snap = Arc::new(CachedDirSnapshot {
            entries: Vec::new(),
            marker_index: HashMap::new(),
            entries_valid: true,
            children_by_lower,
            known_complete: true,
        });
        cache.insert_dir_snapshot(
            1,
            "docs",
            snap,
            &[
                ("ReadMe.MD".into(), a_readme),
                ("Log:2026.txt".into(), a_colon),
            ],
            now,
        );

        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", "readme.md", now),
            DirChildLookup::Hit("ReadMe.MD".to_string(), a_readme)
        );
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", &sanitize_windows_name("log:2026.TXT"), now),
            DirChildLookup::Hit(colon_disp, a_colon)
        );
        assert_eq!(
            cache.lookup_child_in_cached_dir(1, "docs", "absent.txt", now),
            DirChildLookup::NotFound
        );
    }

    #[test]
    fn per_volume_meta_cache_swap_and_access_table_preserve_rw_mount() {
        let now = Instant::now();
        let meta_caches: HashMap<u32, RwLock<Arc<RwMetaCache>>> = [1u32, 2u32]
            .into_iter()
            .map(|id| (id, RwLock::new(Arc::new(RwMetaCache::new()))))
            .collect();
        let a1 = sample_attr(50, 0o100_644);
        let a2 = sample_attr(51, 0o100_644);
        meta_caches[&1]
            .read()
            .unwrap()
            .insert_attr(1, "a.txt", a1, now);
        meta_caches[&2]
            .read()
            .unwrap()
            .insert_attr(2, "b.txt", a2, now);

        // Clearing volume 1 cache must not disturb volume 2 cache.
        *meta_caches[&1].write().unwrap() = Arc::new(RwMetaCache::new());
        assert!(matches!(
            meta_caches[&1].read().unwrap().lookup(1, "a.txt", now),
            MetaLookup::Miss
        ));
        assert!(matches!(
            meta_caches[&2].read().unwrap().lookup(2, "b.txt", now),
            MetaLookup::Hit(a) if a.ino == 51
        ));

        // RW mount with all volumes initially RO keeps global_read_only == false so toggling back works.
        let cfg = FuseMountConfig::default().with_initial_ro_vol_ids([1u32, 2u32].into_iter().collect());
        let access = VolumeAccessTable::new(
            cfg.read_only,
            [
                (1u32, cfg.read_only, cfg.initial_ro_vol_ids.contains(&1)),
                (2u32, cfg.read_only, cfg.initial_ro_vol_ids.contains(&2)),
            ],
        );
        assert!(!access.disk_read_only());
        assert!(access.is_vol_read_only(1));
        assert!(access.is_vol_read_only(2));
        assert!(access.can_toggle_vol(1));
        assert_eq!(access.set_vol_read_only(1, false).unwrap(), false);
        assert!(!access.is_vol_read_only(1));
        assert!(access.is_vol_read_only(2));
    }
}
