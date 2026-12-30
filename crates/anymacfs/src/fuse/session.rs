use std::ffi::CString;
use std::fs;
use std::io::{IoSlice, Read};
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anymacfs_proto::control::MountedVolume;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use crate::fuse::fs::{
    as_bytes, read_pod, AnymacFs, FuseAccessIn, FuseBatchForgetIn, FuseCopyFileRangeIn,
    FuseCreateIn, FuseFallocateIn, FuseFlushIn, FuseForgetIn, FuseFsyncIn, FuseGetattrIn,
    FuseGetxattrIn, FuseInHeader, FuseInitIn, FuseInitOut, FuseLinkIn, FuseLseekIn, FuseMkdirIn,
    FuseMknodIn, FuseOpenIn, FuseOutHeader, FuseReadIn, FuseReleaseIn, FuseRename2In, FuseRenameIn,
    FuseReply, FuseSetattrIn, FuseSetxattrInCompat, FuseWriteIn, InlineFuseReply, FUSE_ACCESS,
    FUSE_BATCH_FORGET,
    FUSE_COPY_FILE_RANGE, FUSE_COPY_FILE_RANGE_64, FUSE_CREATE, FUSE_DEV_BUF_SIZE, FUSE_FALLOCATE,
    FUSE_FLUSH, FUSE_FORGET, FUSE_FSYNC, FUSE_FSYNCDIR, FUSE_GETATTR, FUSE_GETXATTR, FUSE_INIT,
    FUSE_INIT_EXT, FUSE_LINK, FUSE_LISTXATTR, FUSE_LSEEK, FUSE_MKDIR, FUSE_MKNOD, FUSE_OPEN,
    FUSE_OPENDIR, FUSE_READ, FUSE_READDIR, FUSE_READDIRPLUS, FUSE_RELEASE, FUSE_RELEASEDIR,
    FUSE_RENAME, FUSE_RENAME2, FUSE_SETATTR, FUSE_SETXATTR, FUSE_WRITE,
};
use crate::fuse::{
    FuseCapabilitiesInfo, FuseCounters, FuseError, FuseMountConfig, FuseStatsSnapshot,
    MountedVolumeRoute,
};
use crate::net::pool::AgentPool;

const FUSE_DEV_IOC_MAGIC: u32 = 229;

// ============================================================================
// Pure-Rust Linux 7.3.8 FUSE-over-io_uring & io_uring ABI (/usr/include/linux/{fuse,io_uring}.h)
// ============================================================================

/// `FUSE_OVER_IO_URING` capability bit (bit 41 -> bit 9 of `flags2`).
pub const FUSE_OVER_IO_URING: u64 = 1u64 << 41;
/// `FUSE_HAS_IO_URING_BUFPOOL` capability bit (bit 43 -> bit 11 of `flags2`).
pub const FUSE_HAS_IO_URING_BUFPOOL: u64 = 1u64 << 43;

pub const FUSE_URING_IN_OUT_HEADER_SZ: usize = 128;
pub const FUSE_URING_OP_IN_OUT_SZ: usize = 128;
#[allow(dead_code)]
pub const FUSE_URING_ENT_ZERO_COPY: u64 = 1 << 0;
#[allow(dead_code)]
pub const FUSE_URING_ZERO_COPY: u64 = 1 << 0;
pub const FUSE_MIN_READ_BUFFER: usize = 8192;

pub const FUSE_IO_URING_CMD_INVALID: u32 = 0;
pub const FUSE_IO_URING_CMD_REGISTER: u32 = 1;
pub const FUSE_IO_URING_CMD_COMMIT_AND_FETCH: u32 = 2;
pub const FUSE_IO_URING_CMD_ADD_QUEUE: u32 = 3;
pub const FUSE_IO_URING_CMD_ADD_BUFPOOL: u32 = 4;

// Linux io_uring syscall numbers (asm-generic / x86_64 / aarch64).
pub const SYS_IO_URING_SETUP: libc::c_long = libc::SYS_io_uring_setup;
pub const SYS_IO_URING_ENTER: libc::c_long = libc::SYS_io_uring_enter;
pub const SYS_IO_URING_REGISTER: libc::c_long = libc::SYS_io_uring_register;

// io_uring_setup() flags
pub const IORING_SETUP_CQSIZE: u32 = 1 << 3;
pub const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;
pub const IORING_SETUP_SQE128: u32 = 1 << 10;
pub const IORING_SETUP_CQE32: u32 = 1 << 11;

// io_uring opcodes & flags
pub const IORING_OP_NOP: u8 = 0;
pub const IORING_OP_URING_CMD: u8 = 46;
pub const IOSQE_FIXED_FILE: u8 = 1 << 0;
pub const IORING_URING_CMD_FIXED: u32 = 1 << 0;

// io_uring mmap offsets
pub const IORING_OFF_SQ_RING: libc::off_t = 0;
pub const IORING_OFF_CQ_RING: libc::off_t = 0x800_0000;
pub const IORING_OFF_SQES: libc::off_t = 0x1000_0000;

// io_uring_params.features
pub const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;

// io_uring_enter() flags
pub const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
pub const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;

// sq_ring->flags
pub const IORING_SQ_NEED_WAKEUP: u32 = 1 << 0;

// io_uring_register() opcodes
pub const IORING_REGISTER_BUFFERS: libc::c_uint = 0;
pub const IORING_REGISTER_FILES: libc::c_uint = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseUringEntInOut {
    pub flags: u64,
    pub commit_id: u64,
    pub payload_sz: u32,
    pub offset: u32,
    pub reserved: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FuseUringReqHeader {
    pub in_out: [u8; FUSE_URING_IN_OUT_HEADER_SZ],
    pub op_in: [u8; FUSE_URING_OP_IN_OUT_SZ],
    pub ring_ent_in_out: FuseUringEntInOut,
}

impl Default for FuseUringReqHeader {
    fn default() -> Self {
        Self {
            in_out: [0u8; FUSE_URING_IN_OUT_HEADER_SZ],
            op_in: [0u8; FUSE_URING_OP_IN_OUT_SZ],
            ring_ent_in_out: FuseUringEntInOut::default(),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseUringCmdReqBufpool {
    pub uaddr: u64,
    pub len: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union FuseUringCmdReqPayload {
    pub bufpool: FuseUringCmdReqBufpool,
    pub ent_zero_copy_buf_index: u16,
    pub raw: [u8; 16],
}

impl Default for FuseUringCmdReqPayload {
    fn default() -> Self {
        Self { raw: [0u8; 16] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FuseUringCmdReq {
    pub flags: u64,
    pub commit_id: u64,
    pub qid: u16,
    pub padding: [u8; 6],
    pub payload: FuseUringCmdReqPayload,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoSqringOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub flags: u32,
    pub dropped: u32,
    pub array: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoCqringOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    pub overflow: u32,
    pub cqes: u32,
    pub flags: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringParams {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: IoSqringOffsets,
    pub cq_off: IoCqringOffsets,
}

/// 128-byte `io_uring_sqe` (`IORING_SETUP_SQE128`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoUringSqe128 {
    pub opcode: u8,
    pub flags: u8,
    pub ioprio: u16,
    pub fd: i32,
    pub cmd_op: u32,
    pub __pad1: u32,
    pub addr: u64,
    pub len: u32,
    pub uring_cmd_flags: u32,
    pub user_data: u64,
    pub buf_index: u16,
    pub personality: u16,
    pub file_index: u32,
    pub cmd: [u8; 80],
}

impl Default for IoUringSqe128 {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// 32-byte `io_uring_cqe` (`IORING_SETUP_CQE32`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoUringCqe32 {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
    pub big_cqe: [u64; 2],
}

const _: () = {
    assert!(size_of::<FuseUringEntInOut>() == 32);
    assert!(offset_of!(FuseUringEntInOut, flags) == 0);
    assert!(offset_of!(FuseUringEntInOut, commit_id) == 8);
    assert!(offset_of!(FuseUringEntInOut, payload_sz) == 16);
    assert!(offset_of!(FuseUringEntInOut, offset) == 20);
    assert!(offset_of!(FuseUringEntInOut, reserved) == 24);

    assert!(size_of::<FuseUringReqHeader>() == 288);
    assert!(offset_of!(FuseUringReqHeader, in_out) == 0);
    assert!(offset_of!(FuseUringReqHeader, op_in) == 128);
    assert!(offset_of!(FuseUringReqHeader, ring_ent_in_out) == 256);

    assert!(size_of::<FuseUringCmdReq>() == 40);
    assert!(size_of::<FuseUringCmdReq>() <= 80);
    assert!(offset_of!(FuseUringCmdReq, flags) == 0);
    assert!(offset_of!(FuseUringCmdReq, commit_id) == 8);
    assert!(offset_of!(FuseUringCmdReq, qid) == 16);
    assert!(offset_of!(FuseUringCmdReq, padding) == 18);
    assert!(offset_of!(FuseUringCmdReq, payload) == 24);

    assert!(size_of::<IoSqringOffsets>() == 40);
    assert!(size_of::<IoCqringOffsets>() == 40);
    assert!(size_of::<IoUringParams>() == 120);
    assert!(offset_of!(IoUringParams, sq_off) == 40);
    assert!(offset_of!(IoUringParams, cq_off) == 80);

    assert!(size_of::<IoUringSqe128>() == 128);
    assert!(offset_of!(IoUringSqe128, opcode) == 0);
    assert!(offset_of!(IoUringSqe128, flags) == 1);
    assert!(offset_of!(IoUringSqe128, ioprio) == 2);
    assert!(offset_of!(IoUringSqe128, fd) == 4);
    assert!(offset_of!(IoUringSqe128, cmd_op) == 8);
    assert!(offset_of!(IoUringSqe128, addr) == 16);
    assert!(offset_of!(IoUringSqe128, len) == 24);
    assert!(offset_of!(IoUringSqe128, uring_cmd_flags) == 28);
    assert!(offset_of!(IoUringSqe128, user_data) == 32);
    assert!(offset_of!(IoUringSqe128, buf_index) == 40);
    assert!(offset_of!(IoUringSqe128, personality) == 42);
    assert!(offset_of!(IoUringSqe128, file_index) == 44);
    assert!(offset_of!(IoUringSqe128, cmd) == 48);

    assert!(size_of::<IoUringCqe32>() == 32);
    assert!(offset_of!(IoUringCqe32, user_data) == 0);
    assert!(offset_of!(IoUringCqe32, res) == 8);
    assert!(offset_of!(IoUringCqe32, flags) == 12);
    assert!(offset_of!(IoUringCqe32, big_cqe) == 16);
};

/// Wrapper around a `/dev/fuse` file descriptor so it can be wrapped in `AsyncFd`.
pub(crate) struct FuseDevFd {
    pub(crate) fd: OwnedFd,
}

impl AsRawFd for FuseDevFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Handle to a running pure-Rust `/dev/fuse` mount session.
#[allow(dead_code)]
pub struct FuseSessionHandle {
    pub mount_point: PathBuf,
    /// `true` when `FUSE over io_uring` (`sqe128`) is active (probed/enabled in M4).
    pub io_uring_active: bool,
    pub capabilities: FuseCapabilitiesInfo,
    pub routed_volumes: Vec<MountedVolumeRoute>,
    counters: Arc<FuseCounters>,
    shutting_down: Arc<AtomicBool>,
    stop_tx: watch::Sender<bool>,
    workers: Vec<JoinHandle<()>>,
    uring_thread: Option<std::thread::JoinHandle<()>>,
    _master_fd: Option<Arc<AsyncFd<FuseDevFd>>>,
    unmounted: bool,
    fs: Option<Arc<AnymacFs>>,
    active_tasks: Arc<ActiveTasks>,
}

/// Counts dispatched FUSE request tasks and background prefetch tasks (separate from idle worker
/// permits waiting on `/dev/fuse` readiness) so `drain_pending()` returns immediately when no
/// request or background prefetch is in flight.
pub(crate) struct ActiveTasks {
    count: AtomicUsize,
    notify: Notify,
}

impl ActiveTasks {
    pub(crate) fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            notify: Notify::new(),
        }
    }

    pub(crate) fn enter(self: &Arc<Self>) -> ActiveTaskGuard {
        self.count.fetch_add(1, Ordering::AcqRel);
        ActiveTaskGuard {
            tracker: Arc::clone(self),
        }
    }

    pub(crate) async fn wait_idle(&self, timeout: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            let pending = self.count.load(Ordering::Acquire);
            if pending == 0 {
                return 0;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.count.load(Ordering::Acquire);
            }
        }
    }
}

pub(crate) struct ActiveTaskGuard {
    tracker: Arc<ActiveTasks>,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if self.tracker.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.tracker.notify.notify_waiters();
        }
    }
}

/// Max number of FUSE requests being processed concurrently by one session.
const MAX_INFLIGHT_REQUESTS: usize = 256;
/// Max number of idle request contexts (buffers) kept for reuse.
const MAX_FREE_CONTEXTS: usize = 48;

/// Reusable per-request buffers (request, response and RPC scratch).
pub(crate) struct ReqCtx {
    pub(crate) req_buf: Vec<u8>,
    pub(crate) resp_buf: Vec<u8>,
    pub(crate) rpc_scratch: Vec<u8>,
}

/// Free-list of `ReqCtx`: the big buffers are zero-allocated lazily by the OS once and then
/// recycled, instead of being re-created for every `/dev/fuse` read.
pub(crate) struct CtxPool {
    free: std::sync::Mutex<Vec<ReqCtx>>,
    buf_len: usize,
}

impl CtxPool {
    pub(crate) fn new(buf_len: usize) -> Self {
        Self {
            free: std::sync::Mutex::new(Vec::new()),
            buf_len,
        }
    }

    pub(crate) fn take(&self) -> ReqCtx {
        if let Some(ctx) = self.free.lock().unwrap().pop() {
            return ctx;
        }
        ReqCtx {
            req_buf: vec![0u8; self.buf_len],
            resp_buf: Vec::with_capacity(self.buf_len),
            rpc_scratch: Vec::with_capacity(self.buf_len),
        }
    }

    pub(crate) fn put(&self, mut ctx: ReqCtx) {
        ctx.resp_buf.clear();
        ctx.rpc_scratch.clear();
        let mut free = self.free.lock().unwrap();
        if free.len() < MAX_FREE_CONTEXTS {
            free.push(ctx);
        }
    }
}

#[allow(dead_code)]
impl FuseSessionHandle {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_ro(
        mount_point: PathBuf,
        capabilities: FuseCapabilitiesInfo,
        routed_volumes: Vec<MountedVolumeRoute>,
        counters: Arc<FuseCounters>,
        shutting_down: Arc<AtomicBool>,
        stop_tx: watch::Sender<bool>,
        workers: Vec<JoinHandle<()>>,
        master_fd: Arc<AsyncFd<FuseDevFd>>,
        active_tasks: Arc<ActiveTasks>,
    ) -> Self {
        Self {
            mount_point,
            io_uring_active: false,
            capabilities,
            routed_volumes,
            counters,
            shutting_down,
            stop_tx,
            workers,
            uring_thread: None,
            _master_fd: Some(master_fd),
            unmounted: false,
            fs: None,
            active_tasks,
        }
    }

    pub fn counters(&self) -> &Arc<FuseCounters> {
        &self.counters
    }

    pub fn stats(&self) -> FuseStatsSnapshot {
        self.counters.snapshot()
    }

    pub fn set_shutting_down(&self, val: bool) {
        self.shutting_down.store(val, Ordering::Release);
        if val {
            if let Some(fs) = &self.fs {
                fs.bdi_tuner().notify_shutdown();
            }
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn is_volume_read_only(&self, vol_id: u32) -> bool {
        match &self.fs {
            Some(fs) => fs.vol_access().is_vol_read_only(vol_id),
            None => true,
        }
    }

    pub fn can_toggle_volume_read_only(&self, vol_id: u32) -> bool {
        match &self.fs {
            Some(fs) => fs.vol_access().can_toggle_vol(vol_id),
            None => false,
        }
    }

    pub async fn set_volume_read_only(
        &self,
        vol_id: u32,
        read_only: bool,
    ) -> Result<bool, FuseError> {
        match &self.fs {
            Some(fs) => fs.set_volume_read_only(vol_id, read_only).await,
            None => {
                if read_only {
                    Ok(true)
                } else {
                    Err(FuseError::InvalidConfig(
                        "只读模式下分区固定为只读状态".to_string(),
                    ))
                }
            }
        }
    }

    /// Cleanly unmounts the FUSE filesystem (`umount2` -> retries -> `fusermount3 -uz` -> `fusermount -uz` -> `umount -l`)
    /// and awaits termination of all `/dev/fuse` worker tasks. Idempotent.
    pub async fn unmount(&mut self) -> Result<(), FuseError> {
        if self.unmounted {
            return Ok(());
        }
        self.set_shutting_down(true);

        let mp = self.mount_point.clone();
        let unmount_res = tokio::task::spawn_blocking(move || unmount_path(&mp))
            .await
            .map_err(|e| FuseError::UnmountFailed {
                path: self.mount_point.clone(),
                reason: format!("unmount task panicked: {e}"),
            })?;

        let _ = self.stop_tx.send(true);

        // Give workers a brief window to observe ENODEV/stop after unmount; abort any stragglers.
        let drain_deadline = Duration::from_secs(3);
        let workers = std::mem::take(&mut self.workers);
        let abort_handles: Vec<_> = workers.iter().map(|h| h.abort_handle()).collect();
        let join_fut = async {
            for handle in workers {
                let _ = handle.await;
            }
        };
        if tokio::time::timeout(drain_deadline, join_fut).await.is_err() {
            warn!(
                mount_point = %self.mount_point.display(),
                "timed out waiting for FUSE worker tasks after unmount; aborting remaining workers"
            );
            for ah in abort_handles {
                ah.abort();
            }
        }

        if let Some(th) = self.uring_thread.take() {
            let _ = tokio::time::timeout(
                drain_deadline,
                tokio::task::spawn_blocking(move || {
                    let _ = th.join();
                }),
            )
            .await;
        }

        // Release our master `/dev/fuse` reference before draining guest closes so the kernel
        // disconnects the FUSE queue as soon as in-flight request tasks finish replying.
        self._master_fd = None;

        self.drain_pending().await;

        self.unmounted = true;
        unmount_res
    }

    /// Waits for every request still being processed and for all asynchronous guest
    /// `RELEASE`/`RELEASEDIR` calls so that the guest sees all closes before sync/eject.
    pub async fn drain_pending(&self) {
        let tasks_left = self.active_tasks.wait_idle(Duration::from_secs(10)).await;
        if tasks_left > 0 {
            warn!(pending = tasks_left, "timed out waiting for in-flight FUSE requests to finish");
        }
        if let Some(fs) = &self.fs {
            let left = fs.drain_closes(Duration::from_secs(15)).await;
            if left > 0 {
                warn!(pending = left, "timed out waiting for asynchronous guest closes");
            }
        }
    }
}

impl Drop for FuseSessionHandle {
    fn drop(&mut self) {
        if !self.unmounted {
            self.shutting_down.store(true, Ordering::Release);
            if let Some(fs) = &self.fs {
                fs.bdi_tuner().notify_shutdown();
            }
            let _ = self.stop_tx.send(true);
            for w in &self.workers {
                w.abort();
            }
        }
    }
}

/// Probes `mount_point` via `lstat(2)` and `/proc/self/mountinfo` and heals any stale
/// `ENOTCONN` (`Transport endpoint is not connected`) or leftover `fuse.anymacfs` mount.
pub fn heal_stale_mount(mount_point: &Path) -> Result<(), FuseError> {
    let mut needs_cleanup = false;

    if let Some(c_path) = path_to_cstring(mount_point) {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut st) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOTCONN) {
                warn!(
                    mount_point = %mount_point.display(),
                    "detected stale FUSE mount (ENOTCONN); cleaning up"
                );
                needs_cleanup = true;
            }
        }
    }

    if is_mountpoint_in_mountinfo(mount_point, true) {
        warn!(
            mount_point = %mount_point.display(),
            "detected leftover FUSE entry in /proc/self/mountinfo; cleaning up"
        );
        needs_cleanup = true;
    }

    if needs_cleanup {
        lazy_unmount_fallback(mount_point)?;
    }

    fs::create_dir_all(mount_point).map_err(|source| FuseError::MountPointIo {
        path: mount_point.to_path_buf(),
        source,
    })?;

    // Re-verify lstat no longer returns ENOTCONN.
    if let Some(c_path) = path_to_cstring(mount_point) {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::lstat(c_path.as_ptr(), &mut st) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(FuseError::StaleMountCleanup {
                path: mount_point.to_path_buf(),
                reason: format!("lstat after cleanup failed: {err}"),
            });
        }
    }

    Ok(())
}

/// Unmounts `mount_point` cleanly using `umount2(2)` with short retries on `EBUSY`,
/// falling back to `fusermount3 -uz` -> `fusermount -uz` -> `umount -l`.
pub fn unmount_path(mount_point: &Path) -> Result<(), FuseError> {
    if !is_mounted_or_stale(mount_point) {
        return Ok(());
    }

    let c_path = path_to_cstring(mount_point).ok_or_else(|| FuseError::InvalidConfig(
        format!("mount point contains NUL byte: {}", mount_point.display()),
    ))?;

    for attempt in 0..5 {
        let rc = unsafe { libc::umount2(c_path.as_ptr(), 0) };
        if rc == 0 {
            debug!(mount_point = %mount_point.display(), "umount2 succeeded cleanly");
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINVAL) | Some(libc::ENOENT) => {
                // Already unmounted.
                if !is_mounted_or_stale(mount_point) {
                    return Ok(());
                }
                break;
            }
            Some(libc::EBUSY) if attempt < 4 => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Some(libc::EPERM) | Some(libc::EACCES) => break,
            _ => {
                if attempt == 4 {
                    warn!(
                        mount_point = %mount_point.display(),
                        error = %err,
                        "umount2 failed after retries; falling back to lazy unmount"
                    );
                }
            }
        }
    }

    lazy_unmount_fallback(mount_point)
}

fn is_mounted_or_stale(mount_point: &Path) -> bool {
    if is_mountpoint_in_mountinfo(mount_point, false) {
        return true;
    }
    if let Some(c_path) = path_to_cstring(mount_point) {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut st) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOTCONN) {
            return true;
        }
    }
    false
}

fn run_unmount_fallback_sequence_with<F, M>(
    mount_point: &Path,
    mut run_cmd: F,
    mut is_still_mounted: M,
) -> Result<(), FuseError>
where
    F: FnMut(&str, &str, &Path) -> std::io::Result<std::process::Output>,
    M: FnMut(&Path) -> bool,
{
    let candidates = [
        ("fusermount3", "-uz"),
        ("fusermount", "-uz"),
        ("umount", "-l"),
    ];
    let mut errors = Vec::new();

    for (bin, arg) in candidates {
        match run_cmd(bin, arg, mount_point) {
            Ok(out) => {
                if out.status.success() || !is_still_mounted(mount_point) {
                    debug!(
                        mount_point = %mount_point.display(),
                        cmd = bin,
                        arg,
                        "lazy unmount succeeded"
                    );
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                debug!(
                    mount_point = %mount_point.display(),
                    cmd = bin,
                    arg,
                    status = %out.status,
                    stderr = %stderr,
                    "unmount command returned non-zero; trying next fallback"
                );
                errors.push(format!("{bin} {arg}: {} ({stderr})", out.status));
            }
            Err(e) => {
                debug!(
                    mount_point = %mount_point.display(),
                    cmd = bin,
                    arg,
                    error = %e,
                    "failed to spawn unmount command; trying next fallback"
                );
                errors.push(format!("{bin} {arg}: {e}"));
            }
        }
    }

    if !is_still_mounted(mount_point) {
        return Ok(());
    }

    Err(FuseError::UnmountFailed {
        path: mount_point.to_path_buf(),
        reason: if errors.is_empty() {
            "all lazy unmount attempts failed".to_string()
        } else {
            errors.join("; ")
        },
    })
}

fn lazy_unmount_fallback(mount_point: &Path) -> Result<(), FuseError> {
    run_unmount_fallback_sequence_with(
        mount_point,
        |bin, arg, mp| Command::new(bin).arg(arg).arg(mp).output(),
        is_mounted_or_stale,
    )
}

/// Mounts the pure-Rust `/dev/fuse` filesystem at `cfg.mount_point`, performs `FUSE_INIT`
/// negotiation, and spawns concurrent worker tasks dispatching requests to `AnymacFs`.
pub async fn mount_and_serve(
    cfg: FuseMountConfig,
    pool: Arc<AgentPool>,
    volumes: &[MountedVolume],
) -> Result<FuseSessionHandle, FuseError> {
    let mp_existed = cfg.mount_point.exists();
    let mp_for_heal = cfg.mount_point.clone();
    tokio::task::spawn_blocking(move || heal_stale_mount(&mp_for_heal))
        .await
        .map_err(|e| FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!("stale-mount heal task panicked: {e}"),
        })??;
    if !mp_existed && unsafe { libc::geteuid() } == 0 && cfg.puid != 0 {
        if let Some(c_mp) = path_to_cstring(&cfg.mount_point) {
            let _ = unsafe { libc::chown(c_mp.as_ptr(), cfg.puid, cfg.pgid) };
        }
    }

    maybe_enable_kernel_uring();

    let counters = Arc::new(FuseCounters::new());
    let shutting_down = Arc::new(AtomicBool::new(false));
    let active_tasks = Arc::new(ActiveTasks::new());
    let fs = Arc::new(AnymacFs::new_with_tasks(
        pool,
        cfg.clone(),
        volumes,
        Arc::clone(&counters),
        Arc::clone(&shutting_down),
        Arc::clone(&active_tasks),
    )?);
    let routed_volumes = fs.routed_volumes();

    let cfg_mount = cfg.clone();
    let fuse_fd = tokio::task::spawn_blocking(move || open_and_mount_fuse(&cfg_mount))
        .await
        .map_err(|e| FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!("mount task panicked: {e}"),
        })??;

    // Perform synchronous FUSE_INIT negotiation on the mounted /dev/fuse fd before returning.
    let fs_init = Arc::clone(&fs);
    let mp_init = cfg.mount_point.clone();
    let init_join = tokio::task::spawn_blocking(move || {
        match perform_fuse_init(&fuse_fd, &fs_init, &mp_init) {
            Ok((caps, plan)) => Ok((fuse_fd, caps, plan)),
            Err(err) => {
                drop(fuse_fd);
                if let Err(uerr) = unmount_path(&mp_init) {
                    warn!(
                        mount_point = %mp_init.display(),
                        error = %uerr,
                        "cleanup unmount after FUSE_INIT failure returned error"
                    );
                }
                Err(err)
            }
        }
    })
    .await;
    let (fuse_fd, mut capabilities, uring_plan) = match init_join {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => return Err(err),
        Err(e) => {
            let mp_cleanup = cfg.mount_point.clone();
            let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup)).await;
            return Err(FuseError::InitFailed(format!("FUSE_INIT task panicked: {e}")));
        }
    };

    let (stop_tx, stop_rx) = watch::channel(false);
    let ctxs = Arc::new(CtxPool::new(fs.max_write() + 4096));
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS));

    if uring_plan.enabled {
        let fuse_raw = fuse_fd.as_raw_fd();
        let bufpool = uring_plan.bufpool;
        let uring_max_write = fs.max_write();
        let main_rt = tokio::runtime::Handle::current();
        let fs_uring = Arc::clone(&fs);
        let stop_uring = stop_rx.clone();
        let active_uring = Arc::clone(&active_tasks);
        let (ready_tx, ready_rx) =
            tokio::sync::oneshot::channel::<Result<(usize, usize, bool), std::io::Error>>();

        // Run all io_uring setup, REGISTER, and COMMIT_AND_FETCH operations on one dedicated OS
        // thread that never touches the FUSE mountpoint and never exits until unmount. Linux
        // binds io_uring task_work to the submitting OS thread: running setup on Tokio's
        // spawn_blocking pool would self-deadlock if that pool thread later accessed the mount
        // (e.g. `tune_bdi` or caller blocking I/O) and would cancel idle queues on pool shrink.
        let thread_spawn = std::thread::Builder::new()
            .name("anymacfs-uring".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let queues = match setup_fuse_io_uring_queues(fuse_raw, bufpool, uring_max_write) {
                    Ok(q) => q,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let queue_count = queues.len();
                let queue_depth = queues.first().map(|q| q.queue_depth()).unwrap_or(0);
                let active_bufpool = queues.first().map(|q| q.use_bufpool()).unwrap_or(false);

                rt.block_on(async move {
                    let mut registered = Vec::with_capacity(queue_count);
                    for queue in queues {
                        let (ring_fd, state) = queue.into_async_parts();
                        match unsafe { AsyncFd::register_with_interest(ring_fd, Interest::READABLE) }
                        {
                            Ok(ring_async) => registered.push((ring_async, state)),
                            Err(e) => {
                                let _ = ready_tx.send(Err(e.into()));
                                return;
                            }
                        }
                    }

                    if ready_tx
                        .send(Ok((queue_count, queue_depth, active_bufpool)))
                        .is_err()
                    {
                        return;
                    }

                    let local = tokio::task::LocalSet::new();
                    for (ring_async, state) in registered {
                        let main_rt_q = main_rt.clone();
                        let fs_q = Arc::clone(&fs_uring);
                        let stop_q = stop_uring.clone();
                        let active_q = Arc::clone(&active_uring);
                        local.spawn_local(async move {
                            fuse_uring_queue_loop(
                                main_rt_q,
                                ring_async,
                                state,
                                fs_q,
                                stop_q,
                                active_q,
                            )
                            .await;
                        });
                    }
                    local.await;
                });
            });

        match thread_spawn {
            Ok(uring_thread) => match ready_rx.await {
                Ok(Ok((queue_count, queue_depth, active_bufpool))) => {
                    if let Err(err) = set_nonblocking(fuse_fd.as_raw_fd()) {
                        let _ = stop_tx.send(true);
                        drop(fuse_fd);
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = uring_thread.join();
                        })
                        .await;
                        let mp_cleanup = cfg.mount_point.clone();
                        let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup)).await;
                        return Err(FuseError::Io(err));
                    }
                    let master_async = match unsafe {
                        AsyncFd::register_with_interest(
                            FuseDevFd { fd: fuse_fd },
                            Interest::READABLE,
                        )
                    } {
                        Ok(fd) => Arc::new(fd),
                        Err(err) => {
                            let _ = stop_tx.send(true);
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = uring_thread.join();
                            })
                            .await;
                            let mp_cleanup = cfg.mount_point.clone();
                            let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup))
                                .await;
                            return Err(FuseError::Io(err.into()));
                        }
                    };

                    // Keep one /dev/fuse reader task for FUSE_FORGET / FUSE_BATCH_FORGET /
                    // FUSE_INTERRUPT, which Linux FUSE over io_uring still routes via /dev/fuse.
                    let dev_async = Arc::clone(&master_async);
                    let fs_dev = Arc::clone(&fs);
                    let ctxs_dev = Arc::clone(&ctxs);
                    let inflight_dev = Arc::clone(&inflight);
                    let active_dev = Arc::clone(&active_tasks);
                    let stop_dev = stop_rx.clone();
                    let workers = vec![tokio::spawn(async move {
                        fuse_worker_loop(
                            0,
                            dev_async,
                            fs_dev,
                            stop_dev,
                            ctxs_dev,
                            inflight_dev,
                            active_dev,
                        )
                        .await;
                    })];

                    capabilities.io_uring_active = true;
                    info!(
                        mount_point = %cfg.mount_point.display(),
                        read_only = cfg.read_only,
                        ignore_permissions = cfg.ignore_permissions,
                        writeback_cache = capabilities.writeback_cache,
                        proto = %format!("{}.{}", capabilities.proto_major, capabilities.proto_minor),
                        io_uring_active = true,
                        queues = queue_count,
                        queue_depth,
                        bufpool = active_bufpool,
                        fast_disk_bus = cfg.fast_disk_bus,
                        volumes = routed_volumes.len(),
                        "FUSE3 filesystem mounted via FUSE over io_uring (sqe128) data plane"
                    );

                    let mp_tune = cfg.mount_point.clone();
                    let fast_bus = cfg.fast_disk_bus;
                    let bdi_tuner = Arc::clone(fs.bdi_tuner());
                    let bdi_sd = Arc::clone(&shutting_down);
                    let rt_handle = tokio::runtime::Handle::current();
                    tokio::task::spawn_blocking(move || {
                        tune_bdi(&mp_tune, fast_bus, bdi_tuner, bdi_sd, &rt_handle)
                    });
                    return Ok(FuseSessionHandle {
                        mount_point: cfg.mount_point,
                        io_uring_active: true,
                        capabilities,
                        routed_volumes,
                        counters,
                        shutting_down,
                        stop_tx,
                        workers,
                        uring_thread: Some(uring_thread),
                        _master_fd: Some(master_async),
                        unmounted: false,
                        fs: Some(Arc::clone(&fs)),
                        active_tasks: Arc::clone(&active_tasks),
                    });
                }
                Ok(Err(err)) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = uring_thread.join();
                    })
                    .await;
                    warn!(
                        mount_point = %cfg.mount_point.display(),
                        error = %err,
                        "FUSE over io_uring registration failed; falling back to standard /dev/fuse workers"
                    );
                }
                Err(_) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = uring_thread.join();
                    })
                    .await;
                    warn!(
                        mount_point = %cfg.mount_point.display(),
                        "FUSE over io_uring setup thread exited unexpectedly; falling back to standard /dev/fuse workers"
                    );
                }
            },
            Err(err) => {
                warn!(
                    mount_point = %cfg.mount_point.display(),
                    error = %err,
                    "failed to spawn FUSE over io_uring thread; falling back to standard /dev/fuse workers"
                );
            }
        }
    }

    // Set O_NONBLOCK for async Tokio epoll workers.
    if let Err(err) = set_nonblocking(fuse_fd.as_raw_fd()) {
        drop(fuse_fd);
        let mp_cleanup = cfg.mount_point.clone();
        let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup)).await;
        return Err(FuseError::Io(err));
    }
    let master_raw = fuse_fd.as_raw_fd();
    let master_async = match unsafe {
        AsyncFd::register_with_interest(FuseDevFd { fd: fuse_fd }, Interest::READABLE)
    } {
        Ok(fd) => Arc::new(fd),
        Err(err) => {
            let mp_cleanup = cfg.mount_point.clone();
            let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup)).await;
            return Err(FuseError::Io(err.into()));
        }
    };

    let worker_count = cfg.effective_workers();
    let mut workers = Vec::with_capacity(worker_count);

    for worker_id in 0..worker_count {
        let dev_async = if worker_id == 0 {
            Arc::clone(&master_async)
        } else {
            match try_clone_fuse_dev(master_raw) {
                Ok(cloned_fd) => {
                    let reg_res: Result<Arc<AsyncFd<FuseDevFd>>, FuseError> =
                        set_nonblocking(cloned_fd.as_raw_fd())
                            .map_err(FuseError::Io)
                            .and_then(|()| {
                                unsafe {
                                    AsyncFd::register_with_interest(
                                        FuseDevFd { fd: cloned_fd },
                                        Interest::READABLE,
                                    )
                                }
                                .map(Arc::new)
                                .map_err(|e| FuseError::Io(e.into()))
                            });
                    match reg_res {
                        Ok(fd) => fd,
                        Err(err) => {
                            cleanup_failed_mount_workers(
                                &stop_tx,
                                workers,
                                master_async,
                                &cfg.mount_point,
                            )
                            .await;
                            return Err(err);
                        }
                    }
                }
                Err(e) if is_clone_unsupported_err(&e) => {
                    trace!(
                        worker_id,
                        error = %e,
                        "FUSE_DEV_IOC_CLONE unavailable; sharing /dev/fuse AsyncFd"
                    );
                    Arc::clone(&master_async)
                }
                Err(e) => {
                    cleanup_failed_mount_workers(
                        &stop_tx,
                        workers,
                        master_async,
                        &cfg.mount_point,
                    )
                    .await;
                    return Err(FuseError::Io(e));
                }
            }
        };

        let fs_w = Arc::clone(&fs);
        let stop_w = stop_rx.clone();
        let ctxs_w = Arc::clone(&ctxs);
        let inflight_w = Arc::clone(&inflight);
        let active_w = Arc::clone(&active_tasks);
        workers.push(tokio::spawn(async move {
            fuse_worker_loop(worker_id, dev_async, fs_w, stop_w, ctxs_w, inflight_w, active_w).await;
        }));
    }

    info!(
        mount_point = %cfg.mount_point.display(),
        read_only = cfg.read_only,
        ignore_permissions = cfg.ignore_permissions,
        writeback_cache = capabilities.writeback_cache,
        proto = %format!("{}.{}", capabilities.proto_major, capabilities.proto_minor),
        workers = worker_count,
        volumes = routed_volumes.len(),
        "FUSE3 filesystem mounted via pure-Rust /dev/fuse driver"
    );

    let mp_tune = cfg.mount_point.clone();
    let fast_bus = cfg.fast_disk_bus;
    let bdi_tuner = Arc::clone(fs.bdi_tuner());
    let bdi_sd = Arc::clone(&shutting_down);
    let rt_handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || tune_bdi(&mp_tune, fast_bus, bdi_tuner, bdi_sd, &rt_handle));
    Ok(FuseSessionHandle {
        mount_point: cfg.mount_point,
        io_uring_active: false,
        capabilities,
        routed_volumes,
        counters,
        shutting_down,
        stop_tx,
        workers,
        uring_thread: None,
        _master_fd: Some(master_async),
        unmounted: false,
        fs: Some(fs),
        active_tasks,
    })
}

fn build_direct_mount_opts(
    fd: RawFd,
    euid: u32,
    egid: u32,
    ignore_permissions: bool,
) -> String {
    let mut opts = format!(
        "fd={fd},rootmode=40000,user_id={euid},group_id={egid},allow_other,max_read=1048576"
    );
    if !ignore_permissions {
        opts.push_str(",default_permissions");
    }
    opts
}

pub(crate) fn open_and_mount_fuse(cfg: &FuseMountConfig) -> Result<OwnedFd, FuseError> {
    fs::create_dir_all(&cfg.mount_point).map_err(|source| FuseError::MountPointIo {
        path: cfg.mount_point.clone(),
        source,
    })?;

    let dev_cstr = CString::new("/dev/fuse").unwrap();
    let raw_fd = unsafe { libc::open(dev_cstr.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if raw_fd < 0 {
        return Err(FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!(
                "failed to open /dev/fuse: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let source = CString::new("anymacfs").unwrap();
    let fstype = CString::new("fuse.anymacfs").unwrap();
    let target = path_to_cstring(&cfg.mount_point).ok_or_else(|| {
        FuseError::InvalidConfig(format!(
            "mount point contains NUL byte: {}",
            cfg.mount_point.display()
        ))
    })?;

    let mut flags: libc::c_ulong = (libc::MS_NOSUID | libc::MS_NODEV) as libc::c_ulong;
    if cfg.read_only {
        flags |= libc::MS_RDONLY as libc::c_ulong;
    }

    let euid = unsafe { libc::geteuid() };
    let egid = unsafe { libc::getegid() };
    let opts = build_direct_mount_opts(owned.as_raw_fd(), euid, egid, cfg.ignore_permissions);
    let opts_cstr = CString::new(opts).unwrap();

    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            flags,
            opts_cstr.as_ptr().cast(),
        )
    };
    if rc == 0 {
        return Ok(owned);
    }

    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EPERM) || err.raw_os_error() == Some(libc::EACCES) {
        drop(owned);
        debug!(
            mount_point = %cfg.mount_point.display(),
            error = %err,
            "direct mount(2) returned EPERM/EACCES; falling back to fusermount"
        );
        return mount_via_fusermount(cfg);
    }

    Err(FuseError::MountFailed {
        path: cfg.mount_point.clone(),
        reason: format!("mount(2) failed: {err}"),
    })
}

fn spawn_fusermount_cmd_with<T, F>(
    mount_point: &Path,
    opts_csv: &str,
    comm_fd: RawFd,
    mut spawn_bin: F,
) -> Result<(&'static str, T), FuseError>
where
    F: FnMut(&str, &Path, &str, RawFd) -> std::io::Result<T>,
{
    match spawn_bin("fusermount3", mount_point, opts_csv, comm_fd) {
        Ok(child) => Ok(("fusermount3", child)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            debug!(
                mount_point = %mount_point.display(),
                "fusermount3 not found; falling back to fusermount"
            );
            spawn_bin("fusermount", mount_point, opts_csv, comm_fd)
                .map(|child| ("fusermount", child))
                .map_err(|e2| FuseError::MountFailed {
                    path: mount_point.to_path_buf(),
                    reason: format!(
                        "failed to spawn fusermount (after fusermount3 NotFound): {e2}"
                    ),
                })
        }
        Err(e) => Err(FuseError::MountFailed {
            path: mount_point.to_path_buf(),
            reason: format!("failed to spawn fusermount3: {e}"),
        }),
    }
}

fn spawn_fusermount_once(mount_point: &Path, opts: &[String]) -> Result<OwnedFd, FuseError> {
    let mut sv = [-1i32; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        return Err(FuseError::MountFailed {
            path: mount_point.to_path_buf(),
            reason: format!(
                "socketpair for fusermount failed: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    let parent_sock = unsafe { OwnedFd::from_raw_fd(sv[0]) };
    let child_sock = unsafe { OwnedFd::from_raw_fd(sv[1]) };

    let opts_csv = opts.join(",");
    let child_fd = child_sock.as_raw_fd();
    let (bin_name, mut child) = spawn_fusermount_cmd_with(
        mount_point,
        &opts_csv,
        child_fd,
        |bin, mp, o, fd| {
            use std::os::unix::process::CommandExt as _;
            let mut cmd = Command::new(bin);
            cmd.arg("-o")
                .arg(o)
                .arg("--")
                .arg(mp)
                .env("_FUSE_COMMFD", fd.to_string());
            // Clear FD_CLOEXEC ONLY in the forked fusermount child so concurrent forks in
            // other threads never inherit `child_sock`.
            unsafe {
                cmd.pre_exec(move || {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 && (flags & libc::FD_CLOEXEC) != 0 {
                        let _ = libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                    }
                    Ok(())
                });
            }
            cmd.spawn()
        },
    )?;

    // Close the parent's copy of child_sock immediately after spawn so recvmsg gets EOF
    // (instead of blocking forever) if fusermount exits without passing a /dev/fuse fd.
    drop(child_sock);

    let fd = recv_fd_from_unix_socket(parent_sock.as_raw_fd()).map_err(|e| {
        let _ = child.wait();
        FuseError::MountFailed {
            path: mount_point.to_path_buf(),
            reason: format!("failed to receive /dev/fuse fd from {bin_name}: {e}"),
        }
    })?;

    let status = child.wait().map_err(|e| FuseError::MountFailed {
        path: mount_point.to_path_buf(),
        reason: format!("waiting on {bin_name} failed: {e}"),
    })?;
    if !status.success() {
        return Err(FuseError::MountFailed {
            path: mount_point.to_path_buf(),
            reason: format!("{bin_name} exited with status {status}"),
        });
    }
    Ok(fd)
}

fn mount_via_fusermount_with<T, F>(
    cfg: &FuseMountConfig,
    mut mount_fn: F,
) -> Result<T, FuseError>
where
    F: FnMut(&Path, &[String]) -> Result<T, FuseError>,
{
    let mut base_opts = vec![
        "fsname=anymacfs".to_string(),
        "subtype=anymacfs".to_string(),
        "max_read=1048576".to_string(),
    ];
    if cfg.read_only {
        base_opts.push("ro".to_string());
    }
    if !cfg.ignore_permissions {
        base_opts.push("default_permissions".to_string());
    }
    let mut with_allow_other = base_opts.clone();
    with_allow_other.push("allow_other".to_string());

    match mount_fn(&cfg.mount_point, &with_allow_other) {
        Ok(fd) => Ok(fd),
        Err(first_err) => {
            warn!(
                mount_point = %cfg.mount_point.display(),
                error = %first_err,
                "fusermount with allow_other failed; retrying without allow_other"
            );
            mount_fn(&cfg.mount_point, &base_opts)
        }
    }
}

fn mount_via_fusermount(cfg: &FuseMountConfig) -> Result<OwnedFd, FuseError> {
    mount_via_fusermount_with(cfg, spawn_fusermount_once)
}

fn recv_fd_from_unix_socket(sock: RawFd) -> Result<OwnedFd, std::io::Error> {
    let mut buf = [0u8; 4];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    let n = unsafe { libc::recvmsg(sock, &mut msg, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }

    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                let mut fd: RawFd = -1;
                std::ptr::copy_nonoverlapping(
                    data,
                    (&mut fd as *mut RawFd).cast::<u8>(),
                    std::mem::size_of::<RawFd>(),
                );
                if fd >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    return Ok(OwnedFd::from_raw_fd(fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "no SCM_RIGHTS fd received from fusermount",
    ))
}

#[derive(Debug, Clone, Copy, Default)]
struct FuseIoUringPlan {
    enabled: bool,
    bufpool: bool,
}

/// Returns `true` only when `ANYMACFS_FUSE_IO_URING` explicitly opts in to experimental
/// `FUSE over io_uring` (`force` or `experimental-uring`).
///
/// Default is strictly off (`false`) because Linux 7.3.x `fs/fuse/dev_uring.c` has a kernel bug
/// where in-flight `FRRS_FUSE_REQ` (`state=3`) entries can wedge in an unabortable D-state
/// deadlock (even `/sys/fs/fuse/connections/<N>/abort` cannot release them until reboot). Standard
/// multi-worker `/dev/fuse` (`FUSE_DEV_IOC_CLONE`) is the safe, high-throughput default.
fn is_fuse_io_uring_forced_by_env() -> bool {
    match std::env::var("ANYMACFS_FUSE_IO_URING") {
        Ok(val) => parse_fuse_io_uring_forced(&val),
        Err(_) => false,
    }
}

fn parse_fuse_io_uring_forced(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "force" | "experimental-uring"
    )
}

fn negotiate_uring_init_flags<F>(
    init_in: &FuseInitIn,
    init_out: &mut FuseInitOut,
    allow_uring: bool,
    probe_fn: F,
) -> FuseIoUringPlan
where
    F: FnOnce() -> Result<(), std::io::Error>,
{
    let ext_supported = (init_in.flags & FUSE_INIT_EXT) != 0;
    let over_uring_bit = (FUSE_OVER_IO_URING >> 32) as u32;
    let bufpool_bit = (FUSE_HAS_IO_URING_BUFPOOL >> 32) as u32;
    let kernel_offers_uring = ext_supported && (init_in.flags2 & over_uring_bit) != 0;

    if !allow_uring || !kernel_offers_uring {
        return FuseIoUringPlan::default();
    }

    match probe_fn() {
        Ok(()) => {
            init_out.flags |= FUSE_INIT_EXT;
            init_out.flags2 |= over_uring_bit;
            let bufpool = (init_in.flags2 & bufpool_bit) != 0;
            if bufpool {
                init_out.flags2 |= bufpool_bit;
            }
            FuseIoUringPlan {
                enabled: true,
                bufpool,
            }
        }
        Err(err) => {
            info!(
                error = %err,
                "io_uring SQE128/CQE32 probe unavailable; using standard /dev/fuse workers"
            );
            FuseIoUringPlan::default()
        }
    }
}

const KERNEL_FUSE_URING_PARAM: &str = "/sys/module/fuse/parameters/enable_uring";

/// One INFO line explaining why FUSE over io_uring is inactive, with the exact fix.
fn log_uring_unavailable(init_in: &FuseInitIn) {
    let over_uring_bit = (FUSE_OVER_IO_URING >> 32) as u32;
    let offered = (init_in.flags & FUSE_INIT_EXT) != 0 && (init_in.flags2 & over_uring_bit) != 0;
    if offered {
        return;
    }
    match fs::read_to_string(KERNEL_FUSE_URING_PARAM) {
        Ok(v) if v.trim().eq_ignore_ascii_case("n") || v.trim() == "0" => info!(
            "FUSE over io_uring inactive: kernel module parameter fuse.enable_uring=N \
             (enable with `echo Y > {KERNEL_FUSE_URING_PARAM}` as root or `options fuse enable_uring=1`, \
             and opt in explicitly via ANYMACFS_FUSE_IO_URING=force); using /dev/fuse workers"
        ),
        Ok(_) => info!("FUSE over io_uring not offered by this kernel; using /dev/fuse workers"),
        Err(_) => info!("kernel has no FUSE over io_uring support; using /dev/fuse workers"),
    }
}

/// Returns `true` only when running as root (`euid == 0`) AND `ANYMACFS_FUSE_IO_URING` explicitly
/// opts in (`force` or `experimental-uring`).
///
/// `anymacfs` NEVER flips `/sys/module/fuse/parameters/enable_uring` to `Y` by default—even as
/// root—to guard against the Linux 7.3.x `fs/fuse/dev_uring.c` `FRRS_FUSE_REQ (state=3)`
/// unabortable D-state kernel deadlock.
fn should_auto_enable_kernel_uring(euid: u32, env_val: Option<&str>) -> bool {
    euid == 0 && env_val.is_some_and(parse_fuse_io_uring_forced)
}

/// Strictly opt-in (`ANYMACFS_FUSE_IO_URING=force` or `experimental-uring` with `euid == 0`):
/// flips `/sys/module/fuse/parameters/enable_uring` to `Y\n` before `mount(2)`. Never executed by
/// default and never fatal.
fn maybe_enable_kernel_uring() {
    let env_val = std::env::var("ANYMACFS_FUSE_IO_URING").ok();
    if !should_auto_enable_kernel_uring(unsafe { libc::geteuid() }, env_val.as_deref()) {
        return;
    }
    match fs::read_to_string(KERNEL_FUSE_URING_PARAM) {
        Ok(v) if v.trim().eq_ignore_ascii_case("y") || v.trim() == "1" => {}
        Ok(_) => match fs::write(KERNEL_FUSE_URING_PARAM, "Y\n") {
            Ok(()) => info!("enabled kernel fuse.enable_uring=Y (experimental FUSE over io_uring opt-in)"),
            Err(e) => debug!(error = %e, "could not enable fuse.enable_uring"),
        },
        Err(_) => {}
    }
}

pub const BDI_RA_LOW_KB: u32 = 128;
pub const BDI_RA_HIGH_KB: u32 = 2048;
const BDI_PROMOTE_SEQ_BYTES: u64 = 4 * 1024 * 1024;
const BDI_PROMOTE_MAX_RAND_OPS: u32 = 4;
const BDI_DEMOTE_RAND_OPS: u32 = 6;
const BDI_BULK_READ_MIN: usize = 64 * 1024;

fn pwrite_bdi_kb(raw_fd: RawFd, kb: u32) -> bool {
    let bytes: &[u8] = if kb >= BDI_RA_HIGH_KB {
        b"2048\n"
    } else {
        b"128\n"
    };
    let rc = unsafe { libc::pwrite(raw_fd, bytes.as_ptr().cast(), bytes.len(), 0) };
    rc == bytes.len() as isize
}

/// Lock-free adaptive BDI `read_ahead_kb` tuner (`128 KiB <-> 2048 KiB`).
///
/// Starts at `128 KiB` so buffered 4K random reads never suffer read amplification. Promotes to
/// `2048 KiB` once a sustained sequential bulk stream (`>= 4 MiB` with `< 4` random ops)
/// is observed, and demotes immediately back to `128 KiB` when `>= 6` non-sequential reads of
/// any size occur (including `128 KiB - 1 MiB` readahead-amplified random misses). When disabled
/// (non-fast bus, explicit `ANYMACFS_BDI_RA_KB`, `ANYMACFS_DYNAMIC_BDI=0`, or unprivileged
/// `EACCES`), hot-path overhead is 1 relaxed atomic load.
pub struct BdiReadAheadTuner {
    enabled: AtomicBool,
    current_kb: AtomicU32,
    seq_bulk_bytes: AtomicU64,
    rand_small_ops: AtomicU32,
    notify: Notify,
}

impl BdiReadAheadTuner {
    pub fn new_inactive() -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(false),
            current_kb: AtomicU32::new(BDI_RA_LOW_KB),
            seq_bulk_bytes: AtomicU64::new(0),
            rand_small_ops: AtomicU32::new(0),
            notify: Notify::new(),
        })
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn current_kb(&self) -> u32 {
        self.current_kb.load(Ordering::Acquire)
    }

    pub fn notify_shutdown(&self) {
        self.notify.notify_waiters();
    }

    /// Activates dynamic tuning against an already-opened writable `read_ahead_kb` file descriptor.
    pub fn activate_with_fd(
        self: &Arc<Self>,
        fd: OwnedFd,
        shutting_down: Arc<AtomicBool>,
        rt: &tokio::runtime::Handle,
    ) -> bool {
        if !pwrite_bdi_kb(fd.as_raw_fd(), BDI_RA_LOW_KB) {
            return false;
        }
        self.current_kb.store(BDI_RA_LOW_KB, Ordering::Release);
        self.seq_bulk_bytes.store(0, Ordering::Relaxed);
        self.rand_small_ops.store(0, Ordering::Relaxed);
        self.enabled.store(true, Ordering::Release);

        let tuner = Arc::clone(self);
        rt.spawn(Self::run_tuner_loop(tuner, shutting_down, move |target| {
            pwrite_bdi_kb(fd.as_raw_fd(), target)
        }));
        true
    }

    async fn run_tuner_loop<F>(
        tuner: Arc<Self>,
        shutting_down: Arc<AtomicBool>,
        mut write_kb: F,
    ) where
        F: FnMut(u32) -> bool + Send + 'static,
    {
        let mut last_written = BDI_RA_LOW_KB;
        loop {
            let notified = tuner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let target = tuner.current_kb.load(Ordering::Acquire);
            if target != last_written {
                let ok = write_kb(target);
                last_written = target;
                if shutting_down.load(Ordering::Acquire) {
                    break;
                }
                if ok {
                    continue;
                }
            }
            if shutting_down.load(Ordering::Acquire) {
                break;
            }
            notified.await;
        }
    }

    #[inline]
    pub fn record_read(&self, size: usize, is_sequential: bool) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        if is_sequential && size >= BDI_BULK_READ_MIN {
            let seq = self
                .seq_bulk_bytes
                .fetch_add(size as u64, Ordering::Relaxed)
                .saturating_add(size as u64);
            if self.current_kb.load(Ordering::Relaxed) == BDI_RA_LOW_KB
                && seq >= BDI_PROMOTE_SEQ_BYTES
            {
                if self.rand_small_ops.load(Ordering::Relaxed) < BDI_PROMOTE_MAX_RAND_OPS {
                    if self
                        .current_kb
                        .compare_exchange(
                            BDI_RA_LOW_KB,
                            BDI_RA_HIGH_KB,
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                    {
                        self.seq_bulk_bytes.store(0, Ordering::Relaxed);
                        self.rand_small_ops.store(0, Ordering::Relaxed);
                        self.notify.notify_one();
                    }
                } else {
                    self.seq_bulk_bytes.store(0, Ordering::Relaxed);
                    self.rand_small_ops.store(0, Ordering::Relaxed);
                }
            }
        } else if !is_sequential {
            self.seq_bulk_bytes.store(0, Ordering::Relaxed);
            let rand = self
                .rand_small_ops
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            if self.current_kb.load(Ordering::Relaxed) == BDI_RA_HIGH_KB
                && rand >= BDI_DEMOTE_RAND_OPS
            {
                if self
                    .current_kb
                    .compare_exchange(
                        BDI_RA_HIGH_KB,
                        BDI_RA_LOW_KB,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    self.seq_bulk_bytes.store(0, Ordering::Relaxed);
                    self.rand_small_ops.store(0, Ordering::Relaxed);
                    self.notify.notify_one();
                }
            }
        }
    }
}

fn dynamic_bdi_enabled(
    explicit_ra_env: Option<&str>,
    dynamic_env: Option<&str>,
    fast_disk_bus: bool,
) -> bool {
    if resolve_bdi_ra_kb(explicit_ra_env, fast_disk_bus).is_some() {
        return false;
    }
    if !fast_disk_bus {
        return false;
    }
    dynamic_env.map(str::trim) != Some("0")
}

fn resolve_bdi_ra_kb(env_val: Option<&str>, _fast_disk_bus: bool) -> Option<String> {
    if let Some(v) = env_val {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Configures bdi `read_ahead_kb` at mount time:
/// - Explicit `ANYMACFS_BDI_RA_KB` writes a fixed value and disables dynamic tuning.
/// - Otherwise on `fast_disk_bus` (unless `ANYMACFS_DYNAMIC_BDI=0`), opens
///   `/sys/class/bdi/<major>:<minor>/read_ahead_kb` for write at `128 KiB` and activates
///   [`BdiReadAheadTuner`] (`128 <-> 2048 KiB`); if opening fails (e.g. `EACCES` in unprivileged
///   `native` mode), silently disables dynamic tuning with zero hot-path cost.
fn tune_bdi(
    mount_point: &Path,
    fast_disk_bus: bool,
    tuner: Arc<BdiReadAheadTuner>,
    shutting_down: Arc<AtomicBool>,
    rt: &tokio::runtime::Handle,
) {
    let env_val = std::env::var("ANYMACFS_BDI_RA_KB").ok();
    let dyn_env = std::env::var("ANYMACFS_DYNAMIC_BDI").ok();
    let explicit_ra = resolve_bdi_ra_kb(env_val.as_deref(), fast_disk_bus);
    let want_dynamic = dynamic_bdi_enabled(env_val.as_deref(), dyn_env.as_deref(), fast_disk_bus);
    if explicit_ra.is_none() && !want_dynamic {
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let Ok(md) = fs::metadata(mount_point) else {
        return;
    };
    let dev = md.dev();
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let path = format!("/sys/class/bdi/{major}:{minor}/read_ahead_kb");

    if let Some(ra_kb) = explicit_ra {
        if let Err(e) = fs::write(&path, &ra_kb) {
            debug!(knob = "read_ahead_kb", value = %ra_kb, error = %e, "bdi tuning not applied");
        } else {
            debug!(knob = "read_ahead_kb", value = %ra_kb, bdi = %format!("{major}:{minor}"), "applied bdi tuning");
        }
        return;
    }

    match fs::OpenOptions::new().write(true).open(&path) {
        Ok(file) => {
            let owned_fd: OwnedFd = file.into();
            if tuner.activate_with_fd(owned_fd, shutting_down, rt) {
                debug!(
                    bdi = %format!("{major}:{minor}"),
                    initial_kb = BDI_RA_LOW_KB,
                    high_kb = BDI_RA_HIGH_KB,
                    "activated dynamic bdi read_ahead_kb tuner"
                );
            }
        }
        Err(e) => {
            debug!(
                knob = "read_ahead_kb",
                bdi = %format!("{major}:{minor}"),
                error = %e,
                "dynamic bdi tuning disabled"
            );
        }
    }
}

pub(crate) fn read_fuse_init_request(
    fuse_fd: &OwnedFd,
    mount_point: &Path,
) -> Result<(u64, FuseInitIn), FuseError> {
    let mut buf = vec![0u8; FUSE_DEV_BUF_SIZE];
    let n = loop {
        let rc = unsafe {
            libc::read(
                fuse_fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if rc >= 0 {
            break rc as usize;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(FuseError::InitFailed(format!(
            "reading FUSE_INIT from /dev/fuse at {} failed: {err}",
            mount_point.display()
        )));
    };

    if n < std::mem::size_of::<FuseInHeader>() {
        return Err(FuseError::InitFailed(format!(
            "short FUSE_INIT read: {n} bytes"
        )));
    }
    let hdr = read_pod::<FuseInHeader>(&buf[..n])
        .map_err(|e| FuseError::InitFailed(format!("invalid FUSE_INIT header (errno={e})")))?;
    if hdr.opcode != FUSE_INIT {
        return Err(FuseError::InitFailed(format!(
            "expected FUSE_INIT ({FUSE_INIT}), got opcode {}",
            hdr.opcode
        )));
    }

    let body = &buf[std::mem::size_of::<FuseInHeader>()..n];
    let init_in = read_pod::<FuseInitIn>(body).or_else(|_| {
        if body.len() >= 16 {
            let mut init = FuseInitIn::default();
            init.major = u32::from_ne_bytes(body[0..4].try_into().unwrap());
            init.minor = u32::from_ne_bytes(body[4..8].try_into().unwrap());
            init.max_readahead = u32::from_ne_bytes(body[8..12].try_into().unwrap());
            init.flags = u32::from_ne_bytes(body[12..16].try_into().unwrap());
            Ok(init)
        } else {
            Err(FuseError::InitFailed("truncated FuseInitIn".into()))
        }
    })?;

    Ok((hdr.unique, init_in))
}

fn perform_fuse_init(
    fuse_fd: &OwnedFd,
    fs: &AnymacFs,
    mount_point: &Path,
) -> Result<(FuseCapabilitiesInfo, FuseIoUringPlan), FuseError> {
    let (unique, init_in) = read_fuse_init_request(fuse_fd, mount_point)?;

    match fs.negotiate_init(&init_in) {
        Ok((mut init_out, caps)) => {
            let allow_uring = is_fuse_io_uring_forced_by_env();
            let plan = negotiate_uring_init_flags(
                &init_in,
                &mut init_out,
                allow_uring,
                probe_io_uring_sqe128_support,
            );
            if allow_uring && !plan.enabled {
                log_uring_unavailable(&init_in);
            }
            write_fuse_reply_sync(fuse_fd.as_raw_fd(), unique, 0, as_bytes(&init_out))
                .map_err(|e| FuseError::InitFailed(format!("writing FUSE_INIT reply failed: {e}")))?;
            Ok((caps, plan))
        }
        Err(errno) => {
            let _ = write_fuse_reply_sync(fuse_fd.as_raw_fd(), unique, -errno, &[]);
            Err(FuseError::InitFailed(format!(
                "kernel FUSE version {}.{} incompatible (errno={errno})",
                init_in.major, init_in.minor
            )))
        }
    }
}

pub(crate) fn try_clone_fuse_dev(master_raw: RawFd) -> Result<OwnedFd, std::io::Error> {
    let dev_cstr = CString::new("/dev/fuse").unwrap();
    let new_raw = unsafe { libc::open(dev_cstr.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if new_raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let new_fd = unsafe { OwnedFd::from_raw_fd(new_raw) };
    let mut src_fd: u32 = master_raw as u32;
    let req = libc::_IOR::<u32>(FUSE_DEV_IOC_MAGIC, 0);
    let rc = unsafe { libc::ioctl(new_fd.as_raw_fd(), req as _, &mut src_fd) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(new_fd)
}

pub(crate) fn is_clone_unsupported_err(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOTTY | libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP | libc::EACCES | libc::EPERM)
    )
}

pub(crate) async fn cleanup_failed_mount_workers(
    stop_tx: &watch::Sender<bool>,
    workers: Vec<JoinHandle<()>>,
    master_async: Arc<AsyncFd<FuseDevFd>>,
    mount_point: &Path,
) {
    let _ = stop_tx.send(true);
    for w in &workers {
        w.abort();
    }
    for w in workers {
        let _ = w.await;
    }
    drop(master_async);
    let mp_cleanup = mount_point.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup)).await;
}

pub(crate) fn set_nonblocking(fd: RawFd) -> Result<(), std::io::Error> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

async fn fuse_worker_loop(
    worker_id: usize,
    dev: Arc<AsyncFd<FuseDevFd>>,
    fs: Arc<AnymacFs>,
    mut stop_rx: watch::Receiver<bool>,
    ctxs: Arc<CtxPool>,
    inflight: Arc<Semaphore>,
    active_tasks: Arc<ActiveTasks>,
) {
    let hdr_len = std::mem::size_of::<FuseInHeader>();

    loop {
        if *stop_rx.borrow() {
            return;
        }
        // The permit is held while waiting for a request and handed to the processing task,
        // bounding the number of concurrently served requests (and thus buffers).
        let permit = tokio::select! {
            p = Arc::clone(&inflight).acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return,
            },
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    return;
                }
                continue;
            }
        };
        let mut ctx = ctxs.take();

        let n = loop {
            let mut guard = tokio::select! {
                res = dev.readable() => match res {
                    Ok(g) => g,
                    Err(e) => {
                        debug!(worker_id, error = %e, "AsyncFd readable failed; exiting FUSE worker");
                        return;
                    }
                },
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        return;
                    }
                    continue;
                }
            };

            let rc = unsafe {
                libc::read(
                    dev.get_ref().as_raw_fd(),
                    ctx.req_buf.as_mut_ptr().cast(),
                    ctx.req_buf.len(),
                )
            };
            if rc >= 0 {
                break rc as usize;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN) => {
                    guard.clear_ready();
                    continue;
                }
                Some(libc::EINTR) | Some(libc::ENOENT) => {
                    // ENOENT on /dev/fuse read means request was interrupted before read completed.
                    continue;
                }
                Some(libc::ENODEV) | Some(libc::EBADF) | Some(libc::ECONNABORTED) => {
                    debug!(worker_id, error = %err, "FUSE device disconnected; exiting worker");
                    return;
                }
                _ => {
                    warn!(worker_id, error = %err, "unexpected /dev/fuse read error; exiting worker");
                    return;
                }
            }
        };

        if n < hdr_len {
            ctxs.put(ctx);
            continue;
        }
        let Ok(hdr) = read_pod::<FuseInHeader>(&ctx.req_buf[..n]) else {
            ctxs.put(ctx);
            continue;
        };
        let end = (hdr.len as usize).min(n);
        let body: &[u8] = if end > hdr_len { &ctx.req_buf[hdr_len..end] } else { &[] };

        // Inline sync fast-path: pure in-memory hits (FORGET, LOOKUP/GETATTR/OPENDIR/READDIR/READ
        // cache hits, FLUSH, stateless RELEASEDIR) reply directly on the worker task with zero
        // `tokio::spawn` hop and zero extra payload copy.
        if let Some(reply) = fs.try_dispatch_inline(&hdr, body, &mut ctx.resp_buf) {
            let write_res = match reply {
                InlineFuseReply::NoReply => Ok(()),
                InlineFuseReply::Ok => write_fuse_reply_sync(
                    dev.get_ref().as_raw_fd(),
                    hdr.unique,
                    0,
                    &ctx.resp_buf,
                ),
                InlineFuseReply::Slice(slice) => write_fuse_reply_sync(
                    dev.get_ref().as_raw_fd(),
                    hdr.unique,
                    0,
                    slice.as_slice(),
                ),
                InlineFuseReply::Errno(errno) => {
                    write_fuse_reply_sync(dev.get_ref().as_raw_fd(), hdr.unique, -errno, &[])
                }
            };
            if let Err(e) = write_res {
                match e.raw_os_error() {
                    Some(libc::ENOENT) | Some(libc::ENODEV) | Some(libc::EBADF)
                    | Some(libc::ECONNABORTED) => {}
                    _ => {
                        debug!(unique = hdr.unique, opcode = hdr.opcode, error = %e, "inline write reply to /dev/fuse failed");
                    }
                }
            }
            ctxs.put(ctx);
            drop(permit);
            continue;
        }

        let fs_t = Arc::clone(&fs);
        let dev_t = Arc::clone(&dev);
        let ctxs_t = Arc::clone(&ctxs);
        let task_guard = active_tasks.enter();
        tokio::spawn(async move {
            let _permit = permit;
            let _task_guard = task_guard;
            let ReqCtx {
                req_buf,
                resp_buf,
                rpc_scratch,
            } = &mut ctx;
            let body: &[u8] = if end > hdr_len { &req_buf[hdr_len..end] } else { &[] };
            let reply = fs_t.dispatch_zero_copy(&hdr, body, resp_buf, rpc_scratch).await;

            let write_res = match reply {
                InlineFuseReply::NoReply => Ok(()),
                InlineFuseReply::Ok => {
                    write_fuse_reply_sync(dev_t.get_ref().as_raw_fd(), hdr.unique, 0, resp_buf)
                }
                InlineFuseReply::Slice(slice) => write_fuse_reply_sync(
                    dev_t.get_ref().as_raw_fd(),
                    hdr.unique,
                    0,
                    slice.as_slice(),
                ),
                InlineFuseReply::Errno(errno) => {
                    write_fuse_reply_sync(dev_t.get_ref().as_raw_fd(), hdr.unique, -errno, &[])
                }
            };
            if let Err(e) = write_res {
                match e.raw_os_error() {
                    // Kernel cancels interrupted requests with ENOENT on reply write.
                    Some(libc::ENOENT) | Some(libc::ENODEV) | Some(libc::EBADF)
                    | Some(libc::ECONNABORTED) => {}
                    _ => {
                        debug!(unique = hdr.unique, opcode = hdr.opcode, error = %e, "write reply to /dev/fuse failed");
                    }
                }
            }
            ctxs_t.put(ctx);
        });
    }
}

pub(crate) fn write_fuse_reply_sync(
    fd: RawFd,
    unique: u64,
    error: i32,
    payload: &[u8],
) -> Result<(), std::io::Error> {
    let out_hdr = FuseOutHeader {
        len: (std::mem::size_of::<FuseOutHeader>() + payload.len()) as u32,
        error,
        unique,
    };
    let hdr_bytes = as_bytes(&out_hdr);

    if payload.is_empty() {
        let rc = unsafe { libc::write(fd, hdr_bytes.as_ptr().cast(), hdr_bytes.len()) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        return Ok(());
    }

    let iov = [
        IoSlice::new(hdr_bytes),
        IoSlice::new(payload),
    ];
    let rc = unsafe {
        libc::writev(
            fd,
            iov.as_ptr().cast::<libc::iovec>(),
            iov.len() as libc::c_int,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn path_to_cstring(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

/// Parses `/proc/self/mountinfo` to determine if `mount_point` has an active mount
/// (optionally restricting to `fuse*` filesystems).
pub fn is_mountpoint_in_mountinfo(mount_point: &Path, fuse_only: bool) -> bool {
    let Ok(mut file) = fs::File::open("/proc/self/mountinfo") else {
        return false;
    };
    let mut content = String::new();
    if file.read_to_string(&mut content).is_err() {
        return false;
    }
    mountinfo_contains(&content, mount_point, fuse_only)
}

fn mountinfo_contains(content: &str, mount_point: &Path, fuse_only: bool) -> bool {
    let target = normalize_mount_path(mount_point);
    for line in content.lines() {
        // Format: id parent_id maj:min root mount_point options [optional...] - fstype source super_opts
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut left_cols = left.split_whitespace();
        let _id = left_cols.next();
        let _parent = left_cols.next();
        let _dev = left_cols.next();
        let _root = left_cols.next();
        let Some(mp_escaped) = left_cols.next() else {
            continue;
        };
        let mp_unescaped = unescape_mountinfo_field(mp_escaped);
        let norm_mp = mp_unescaped.trim_end_matches('/');
        let norm_mp = if norm_mp.is_empty() { "/" } else { norm_mp };
        if norm_mp != target {
            continue;
        }
        if !fuse_only {
            return true;
        }
        let fstype = right.split_whitespace().next().unwrap_or("");
        if fstype == "fuse" || fstype.starts_with("fuse.") {
            return true;
        }
    }
    false
}

fn normalize_mount_path(p: &Path) -> String {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::RootDir => normalized.push("/"),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::Normal(seg) => normalized.push(seg),
            std::path::Component::Prefix(pref) => normalized.push(pref.as_os_str()),
        }
    }
    let s = normalized.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unescape_mountinfo_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4]) {
                if let Ok(val) = u8::from_str_radix(oct, 8) {
                    out.push(val as char);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

// ============================================================================
// Pure-Rust io_uring Ring & FUSE-over-io_uring Data Plane
// ============================================================================

struct MmapRegion {
    ptr: *mut libc::c_void,
    len: usize,
}

unsafe impl Send for MmapRegion {}
unsafe impl Sync for MmapRegion {}

impl MmapRegion {
    fn map_fd(fd: RawFd, len: usize, offset: libc::off_t) -> Result<Self, std::io::Error> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                offset,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { ptr, len })
    }

    fn anon_rw(len: usize) -> Result<Self, std::io::Error> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { ptr, len })
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.ptr != libc::MAP_FAILED && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }
}

struct IoUringRingInner {
    _sq_mmap: MmapRegion,
    _cq_mmap: Option<MmapRegion>,
    _sqes_mmap: MmapRegion,
    sq_head: *const AtomicU32,
    sq_tail: *mut AtomicU32,
    sq_flags: *const AtomicU32,
    sq_ring_mask: u32,
    sq_ring_entries: u32,
    sq_array: *mut u32,
    sqes: *mut IoUringSqe128,
    cq_head: *mut AtomicU32,
    cq_tail: *const AtomicU32,
    cq_ring_mask: u32,
    cqes: *const IoUringCqe32,
    sq_pending: u32,
}

unsafe impl Send for IoUringRingInner {}
unsafe impl Sync for IoUringRingInner {}

impl IoUringRingInner {
    fn setup(entries: u32, flags: u32, cq_entries: u32) -> Result<(OwnedFd, Self), std::io::Error> {
        let mut params = IoUringParams {
            flags,
            cq_entries,
            ..Default::default()
        };
        let raw_fd = unsafe {
            libc::syscall(
                SYS_IO_URING_SETUP,
                entries as libc::c_uint,
                (&mut params as *mut IoUringParams).cast::<libc::c_void>(),
            )
        };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ring_fd = unsafe { OwnedFd::from_raw_fd(raw_fd as RawFd) };

        let sq_sz = (params.sq_off.array as usize)
            .saturating_add((params.sq_entries as usize) * size_of::<u32>());
        let cq_sz = (params.cq_off.cqes as usize)
            .saturating_add((params.cq_entries as usize) * size_of::<IoUringCqe32>());

        let single_mmap = (params.features & IORING_FEAT_SINGLE_MMAP) != 0;
        let (sq_mmap, cq_mmap) = if single_mmap {
            let map_sz = sq_sz.max(cq_sz);
            (
                MmapRegion::map_fd(ring_fd.as_raw_fd(), map_sz, IORING_OFF_SQ_RING)?,
                None,
            )
        } else {
            (
                MmapRegion::map_fd(ring_fd.as_raw_fd(), sq_sz, IORING_OFF_SQ_RING)?,
                Some(MmapRegion::map_fd(
                    ring_fd.as_raw_fd(),
                    cq_sz,
                    IORING_OFF_CQ_RING,
                )?),
            )
        };

        let sqes_sz = (params.sq_entries as usize) * size_of::<IoUringSqe128>();
        let sqes_mmap = MmapRegion::map_fd(ring_fd.as_raw_fd(), sqes_sz, IORING_OFF_SQES)?;

        let sq_base = sq_mmap.ptr.cast::<u8>();
        let cq_base = cq_mmap
            .as_ref()
            .map(|m| m.ptr.cast::<u8>())
            .unwrap_or(sq_base);

        let inner = unsafe {
            Self {
                sq_head: sq_base.add(params.sq_off.head as usize).cast(),
                sq_tail: sq_base.add(params.sq_off.tail as usize).cast(),
                sq_flags: sq_base.add(params.sq_off.flags as usize).cast(),
                sq_ring_mask: *sq_base.add(params.sq_off.ring_mask as usize).cast::<u32>(),
                sq_ring_entries: *sq_base
                    .add(params.sq_off.ring_entries as usize)
                    .cast::<u32>(),
                sq_array: sq_base.add(params.sq_off.array as usize).cast(),
                sqes: sqes_mmap.ptr.cast(),
                cq_head: cq_base.add(params.cq_off.head as usize).cast(),
                cq_tail: cq_base.add(params.cq_off.tail as usize).cast(),
                cq_ring_mask: *cq_base.add(params.cq_off.ring_mask as usize).cast::<u32>(),
                cqes: cq_base.add(params.cq_off.cqes as usize).cast(),
                _sq_mmap: sq_mmap,
                _cq_mmap: cq_mmap,
                _sqes_mmap: sqes_mmap,
                sq_pending: 0,
            }
        };

        Ok((ring_fd, inner))
    }

    #[inline]
    fn next_sqe(&mut self) -> Option<&mut IoUringSqe128> {
        let tail = unsafe { (*self.sq_tail).load(Ordering::Relaxed) };
        let head = unsafe { (*self.sq_head).load(Ordering::Acquire) };
        let next = tail.wrapping_add(self.sq_pending);
        if next.wrapping_sub(head) >= self.sq_ring_entries {
            return None;
        }
        let idx = (next & self.sq_ring_mask) as usize;
        unsafe {
            *self.sq_array.add(idx) = idx as u32;
            let sqe = &mut *self.sqes.add(idx);
            *sqe = IoUringSqe128::default();
            self.sq_pending += 1;
            Some(sqe)
        }
    }

    #[inline]
    fn flush_sq(&mut self) -> u32 {
        let tail = unsafe { (*self.sq_tail).load(Ordering::Relaxed) };
        if self.sq_pending > 0 {
            let new_tail = tail.wrapping_add(self.sq_pending);
            unsafe { (*self.sq_tail).store(new_tail, Ordering::Release) };
            self.sq_pending = 0;
        }
        let cur_tail = unsafe { (*self.sq_tail).load(Ordering::Relaxed) };
        let cur_head = unsafe { (*self.sq_head).load(Ordering::Acquire) };
        cur_tail.wrapping_sub(cur_head)
    }

    fn submit(&mut self, ring_fd: RawFd, min_complete: u32) -> Result<usize, std::io::Error> {
        let mut to_submit = self.flush_sq();
        let mut flags = 0u32;
        if min_complete > 0 {
            flags |= IORING_ENTER_GETEVENTS;
        }
        if unsafe { (*self.sq_flags).load(Ordering::Acquire) } & IORING_SQ_NEED_WAKEUP != 0 {
            flags |= IORING_ENTER_SQ_WAKEUP;
        }
        if to_submit == 0 && min_complete == 0 {
            return Ok(0);
        }

        let mut total = 0usize;
        loop {
            let rc = unsafe {
                libc::syscall(
                    SYS_IO_URING_ENTER,
                    ring_fd,
                    to_submit as libc::c_uint,
                    min_complete as libc::c_uint,
                    flags as libc::c_uint,
                    std::ptr::null::<libc::c_void>(),
                    0usize,
                )
            };
            if rc >= 0 {
                total += rc as usize;
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                let cur_tail = unsafe { (*self.sq_tail).load(Ordering::Relaxed) };
                let cur_head = unsafe { (*self.sq_head).load(Ordering::Acquire) };
                to_submit = cur_tail.wrapping_sub(cur_head);
                continue;
            }
            return Err(err);
        }
        Ok(total)
    }

    #[inline]
    fn peek_cqe(&self) -> Option<IoUringCqe32> {
        let head = unsafe { (*self.cq_head).load(Ordering::Relaxed) };
        let tail = unsafe { (*self.cq_tail).load(Ordering::Acquire) };
        if head == tail {
            return None;
        }
        let idx = (head & self.cq_ring_mask) as usize;
        Some(unsafe { std::ptr::read(self.cqes.add(idx)) })
    }

    #[inline]
    fn pop_cqe(&mut self) -> Option<IoUringCqe32> {
        let head = unsafe { (*self.cq_head).load(Ordering::Relaxed) };
        let tail = unsafe { (*self.cq_tail).load(Ordering::Acquire) };
        if head == tail {
            return None;
        }
        let idx = (head & self.cq_ring_mask) as usize;
        let cqe = unsafe { std::ptr::read(self.cqes.add(idx)) };
        unsafe { (*self.cq_head).store(head.wrapping_add(1), Ordering::Release) };
        Some(cqe)
    }
}

fn io_uring_register(
    ring_fd: RawFd,
    opcode: libc::c_uint,
    arg: *const libc::c_void,
    nr_args: libc::c_uint,
) -> Result<(), std::io::Error> {
    let rc = unsafe { libc::syscall(SYS_IO_URING_REGISTER, ring_fd, opcode, arg, nr_args) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Lightweight pre-`FUSE_INIT` probe checking whether `io_uring_setup` (`SQE128 | CQE32`)
/// and `io_uring_enter` are allowed by the current kernel and container seccomp policy.
fn probe_io_uring_sqe128_support() -> Result<(), std::io::Error> {
    let (ring_fd, mut ring) =
        IoUringRingInner::setup(4, IORING_SETUP_SQE128 | IORING_SETUP_CQE32, 0)?;
    let sqe = ring.next_sqe().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "probe SQ ring unexpectedly full")
    })?;
    sqe.opcode = IORING_OP_NOP;
    sqe.user_data = 0xCAFE_BEEF_1234_5678;

    ring.submit(ring_fd.as_raw_fd(), 1)?;
    let cqe = ring.pop_cqe().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "probe CQE missing after wait")
    })?;
    if cqe.res < 0 {
        return Err(std::io::Error::from_raw_os_error(-cqe.res));
    }
    Ok(())
}

fn page_size() -> usize {
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 {
        ps as usize
    } else {
        4096
    }
}

#[inline]
const fn round_up(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

fn possible_cpu_count() -> usize {
    if let Ok(text) = fs::read_to_string("/sys/devices/system/cpu/possible") {
        if let Some(n) = parse_cpu_list_count(&text) {
            return n.max(1);
        }
    }
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    if n > 0 {
        n as usize
    } else {
        1
    }
}

fn parse_cpu_list_count(spec: &str) -> Option<usize> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut max_cpu: Option<usize> = None;
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = p.split_once('-') {
            let start: usize = start_s.trim().parse().ok()?;
            let end: usize = end_s.trim().parse().ok()?;
            if end < start {
                return None;
            }
            max_cpu = Some(max_cpu.map_or(end, |m| m.max(end)));
        } else {
            let id: usize = p.parse().ok()?;
            max_cpu = Some(max_cpu.map_or(id, |m| m.max(id)));
        }
    }
    max_cpu.map(|m| m + 1)
}

#[derive(Clone, Copy)]
struct UringEntryMeta {
    commit_id: u64,
    last_cmd: u32,
    bufpool_offset: u32,
    header_ptr: *mut FuseUringReqHeader,
    payload_ptr: *mut u8,
}

unsafe impl Send for UringEntryMeta {}
unsafe impl Sync for UringEntryMeta {}

struct EntryBuffers {
    body_buf: Vec<u8>,
    resp_buf: Vec<u8>,
    rpc_scratch: Vec<u8>,
}

impl EntryBuffers {
    fn with_capacity(cap: usize) -> Self {
        Self {
            body_buf: Vec::with_capacity(4096),
            resp_buf: Vec::with_capacity(cap.min(64 * 1024)),
            rpc_scratch: Vec::with_capacity(cap.min(64 * 1024)),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UringIovec {
    iov_base: usize,
    iov_len: usize,
}

const _: () = {
    assert!(size_of::<UringIovec>() == size_of::<libc::iovec>());
};

struct IoUringQueueState {
    ring: IoUringRingInner,
    _headers_mem: MmapRegion,
    payload_mem: MmapRegion,
    iovecs: Box<[[UringIovec; 2]]>,
    entries: Vec<UringEntryMeta>,
    entry_bufs: Vec<Option<EntryBuffers>>,
    qid: u16,
    queue_depth: usize,
    chunk_sz: usize,
    use_bufpool: bool,
    bufpool_buf_index: Option<u16>,
    fixed_file: bool,
    fuse_raw_fd: RawFd,
}

struct IoUringQueue {
    // Field order guarantees `ring_fd` closes before `state` unmaps rings/buffers.
    ring_fd: OwnedFd,
    state: IoUringQueueState,
}

impl IoUringQueue {
    fn queue_depth(&self) -> usize {
        self.state.queue_depth
    }

    fn use_bufpool(&self) -> bool {
        self.state.use_bufpool
    }

    fn into_async_parts(self) -> (OwnedFd, IoUringQueueState) {
        (self.ring_fd, self.state)
    }
}

struct AsyncIoUringQueue {
    // Field order guarantees `ring_async` closes `ring_fd` before `state` unmaps rings/buffers.
    ring_async: AsyncFd<OwnedFd>,
    state: IoUringQueueState,
}

impl IoUringQueueState {
    fn prepare_uring_cmd_sqe(
        &mut self,
        cmd_op: u32,
        user_data: u64,
        qid: u16,
        commit_id: u64,
        addr: u64,
        len: u32,
        set_bufpool_fixed: bool,
        bufpool: Option<FuseUringCmdReqBufpool>,
    ) -> Result<(), std::io::Error> {
        let fixed_file = self.fixed_file;
        let fuse_raw_fd = self.fuse_raw_fd;
        let buf_idx = self.bufpool_buf_index;

        let sqe = self.ring.next_sqe().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Other, "io_uring SQ ring unexpectedly full")
        })?;
        sqe.opcode = IORING_OP_URING_CMD;
        if fixed_file {
            sqe.flags = IOSQE_FIXED_FILE;
            sqe.fd = 0;
        } else {
            sqe.flags = 0;
            sqe.fd = fuse_raw_fd;
        }
        sqe.cmd_op = cmd_op;
        sqe.addr = addr;
        sqe.len = len;
        sqe.user_data = user_data;
        if set_bufpool_fixed {
            if let Some(idx) = buf_idx {
                sqe.uring_cmd_flags |= IORING_URING_CMD_FIXED;
                sqe.buf_index = idx;
            }
        }

        let mut cmd_req = FuseUringCmdReq {
            flags: 0,
            commit_id,
            qid,
            padding: [0u8; 6],
            payload: FuseUringCmdReqPayload::default(),
        };
        if let Some(bp) = bufpool {
            cmd_req.payload.bufpool = bp;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&cmd_req as *const FuseUringCmdReq).cast::<u8>(),
                sqe.cmd.as_mut_ptr(),
                size_of::<FuseUringCmdReq>(),
            );
        }
        Ok(())
    }

    fn submit_setup_cmd(
        &mut self,
        ring_fd: RawFd,
        cmd_op: u32,
        set_bufpool_fixed: bool,
        bufpool: Option<FuseUringCmdReqBufpool>,
    ) -> Result<(), std::io::Error> {
        let qid = self.qid;
        self.prepare_uring_cmd_sqe(
            cmd_op,
            u64::MAX,
            qid,
            0,
            0,
            0,
            set_bufpool_fixed,
            bufpool,
        )?;
        self.ring.submit(ring_fd, 1)?;
        loop {
            if let Some(cqe) = self.ring.pop_cqe() {
                if cqe.res < 0 {
                    return Err(std::io::Error::from_raw_os_error(-cqe.res));
                }
                return Ok(());
            }
            self.ring.submit(ring_fd, 1)?;
        }
    }

    fn queue_register_entry(&mut self, ent_idx: usize) -> Result<(), std::io::Error> {
        let iov_ptr = self.iovecs[ent_idx].as_ptr() as u64;
        let qid = self.qid;
        let use_bp = self.use_bufpool;
        self.entries[ent_idx].last_cmd = FUSE_IO_URING_CMD_REGISTER;
        self.prepare_uring_cmd_sqe(
            FUSE_IO_URING_CMD_REGISTER,
            ent_idx as u64,
            qid,
            0,
            iov_ptr,
            2,
            use_bp,
            None,
        )
    }

    fn queue_commit_and_fetch(
        &mut self,
        ent_idx: usize,
        commit_id: u64,
    ) -> Result<(), std::io::Error> {
        let qid = self.qid;
        let use_bp = self.use_bufpool;
        self.entries[ent_idx].last_cmd = FUSE_IO_URING_CMD_COMMIT_AND_FETCH;
        self.entries[ent_idx].commit_id = commit_id;
        self.prepare_uring_cmd_sqe(
            FUSE_IO_URING_CMD_COMMIT_AND_FETCH,
            ent_idx as u64,
            qid,
            commit_id,
            0,
            0,
            use_bp,
            None,
        )
    }

    fn payload_slice_mut(&mut self, ent_idx: usize) -> &mut [u8] {
        let ent = self.entries[ent_idx];
        if self.use_bufpool {
            let base = self.payload_mem.ptr.cast::<u8>();
            let off = ent.bufpool_offset as usize;
            let avail = self.payload_mem.len.saturating_sub(off).min(self.chunk_sz);
            unsafe { std::slice::from_raw_parts_mut(base.add(off), avail) }
        } else {
            unsafe { std::slice::from_raw_parts_mut(ent.payload_ptr, self.chunk_sz) }
        }
    }

    fn payload_slice(&self, ent_idx: usize, payload_sz: usize) -> Result<&[u8], i32> {
        let ent = self.entries[ent_idx];
        if payload_sz == 0 {
            return Ok(&[]);
        }
        if self.use_bufpool {
            let off = ent.bufpool_offset as usize;
            let end = off.checked_add(payload_sz).ok_or(libc::EINVAL)?;
            if end > self.payload_mem.len || payload_sz > self.chunk_sz {
                return Err(libc::EINVAL);
            }
            let base = self.payload_mem.ptr.cast::<u8>();
            Ok(unsafe { std::slice::from_raw_parts(base.add(off), payload_sz) })
        } else {
            if payload_sz > self.chunk_sz {
                return Err(libc::EINVAL);
            }
            Ok(unsafe { std::slice::from_raw_parts(ent.payload_ptr, payload_sz) })
        }
    }
}

fn setup_fuse_io_uring_queues(
    fuse_raw_fd: RawFd,
    try_bufpool: bool,
    max_write: usize,
) -> Result<Vec<IoUringQueue>, std::io::Error> {
    let nr_queues = possible_cpu_count().clamp(1, u16::MAX as usize);
    let queue_depth = if nr_queues <= 8 { 8usize } else { 4usize };
    let page_sz = page_size();
    let chunk_sz = round_up(max_write.max(FUSE_MIN_READ_BUFFER), page_sz);
    let header_stride = round_up(size_of::<FuseUringReqHeader>(), page_sz);

    let mut queues = Vec::with_capacity(nr_queues);

    for qid in 0..nr_queues {
        let ring_depth = (queue_depth + 2) as u32;
        let setup_res = IoUringRingInner::setup(
            ring_depth,
            IORING_SETUP_SQE128 | IORING_SETUP_CQE32 | IORING_SETUP_SUBMIT_ALL | IORING_SETUP_CQSIZE,
            ring_depth * 2,
        )
        .or_else(|_| {
            IoUringRingInner::setup(ring_depth, IORING_SETUP_SQE128 | IORING_SETUP_CQE32, 0)
        });

        let (ring_fd, ring) = match setup_res {
            Ok(pair) => pair,
            Err(err) => {
                clear_kernel_uring_on_partial_failure(&mut queues);
                return Err(err);
            }
        };

        let fixed_file = io_uring_register(
            ring_fd.as_raw_fd(),
            IORING_REGISTER_FILES,
            (&fuse_raw_fd as *const RawFd).cast(),
            1,
        )
        .is_ok();

        let headers_mem = match MmapRegion::anon_rw(queue_depth * header_stride) {
            Ok(m) => m,
            Err(err) => {
                clear_kernel_uring_on_partial_failure(&mut queues);
                return Err(err);
            }
        };
        let payload_mem = match MmapRegion::anon_rw(queue_depth * chunk_sz) {
            Ok(m) => m,
            Err(err) => {
                clear_kernel_uring_on_partial_failure(&mut queues);
                return Err(err);
            }
        };

        let mut use_bufpool = try_bufpool && payload_mem.len <= u32::MAX as usize;
        let mut bufpool_buf_index = None;
        if use_bufpool {
            let reg_iov = libc::iovec {
                iov_base: payload_mem.ptr,
                iov_len: payload_mem.len,
            };
            if io_uring_register(
                ring_fd.as_raw_fd(),
                IORING_REGISTER_BUFFERS,
                (&reg_iov as *const libc::iovec).cast(),
                1,
            )
            .is_ok()
            {
                bufpool_buf_index = Some(0);
            }
        }

        let mut iovecs = Vec::with_capacity(queue_depth);
        let mut entries = Vec::with_capacity(queue_depth);
        let mut entry_bufs = Vec::with_capacity(queue_depth);

        for idx in 0..queue_depth {
            let hdr_ptr = unsafe { headers_mem.ptr.cast::<u8>().add(idx * header_stride) }
                .cast::<FuseUringReqHeader>();
            let pay_ptr = unsafe { payload_mem.ptr.cast::<u8>().add(idx * chunk_sz) };
            entries.push(UringEntryMeta {
                commit_id: 0,
                last_cmd: FUSE_IO_URING_CMD_INVALID,
                bufpool_offset: 0,
                header_ptr: hdr_ptr,
                payload_ptr: pay_ptr,
            });
            entry_bufs.push(Some(EntryBuffers::with_capacity(chunk_sz)));
            iovecs.push([
                UringIovec {
                    iov_base: hdr_ptr as usize,
                    iov_len: header_stride,
                },
                UringIovec {
                    iov_base: 0,
                    iov_len: 0,
                },
            ]);
        }

        // Wrap `(ring_fd, state)` immediately so every early-return error path closes `ring_fd`
        // BEFORE `state` unmaps rings, header pages, or registered payload buffers.
        let mut queue = IoUringQueue {
            ring_fd,
            state: IoUringQueueState {
                ring,
                _headers_mem: headers_mem,
                payload_mem,
                iovecs: iovecs.into_boxed_slice(),
                entries,
                entry_bufs,
                qid: qid as u16,
                queue_depth,
                chunk_sz,
                use_bufpool,
                bufpool_buf_index,
                fixed_file,
                fuse_raw_fd,
            },
        };

        if use_bufpool {
            let ring_raw = queue.ring_fd.as_raw_fd();
            let add_q = queue.state.submit_setup_cmd(
                ring_raw,
                FUSE_IO_URING_CMD_ADD_QUEUE,
                false,
                None,
            );
            let add_bp = add_q.and_then(|()| {
                let bp = FuseUringCmdReqBufpool {
                    uaddr: queue.state.payload_mem.ptr as u64,
                    len: queue.state.payload_mem.len as u32,
                    reserved: 0,
                };
                queue.state.submit_setup_cmd(
                    ring_raw,
                    FUSE_IO_URING_CMD_ADD_BUFPOOL,
                    true,
                    Some(bp),
                )
            });
            if let Err(err) = add_bp {
                debug!(
                    qid,
                    error = %err,
                    "FUSE over io_uring bufpool setup unavailable; falling back to per-entry buffers"
                );
                use_bufpool = false;
                queue.state.use_bufpool = false;
                queue.state.bufpool_buf_index = None;
            }
        }

        if !use_bufpool {
            for idx in 0..queue_depth {
                queue.state.iovecs[idx][1] = UringIovec {
                    iov_base: queue.state.entries[idx].payload_ptr as usize,
                    iov_len: chunk_sz,
                };
            }
        }

        for idx in 0..queue_depth {
            if let Err(err) = queue.state.queue_register_entry(idx) {
                queues.push(queue);
                clear_kernel_uring_on_partial_failure(&mut queues);
                return Err(err);
            }
        }

        let ring_raw = queue.ring_fd.as_raw_fd();
        if let Err(err) = queue.state.ring.submit(ring_raw, 0) {
            queues.push(queue);
            clear_kernel_uring_on_partial_failure(&mut queues);
            return Err(err);
        }

        // Peek CQ without consuming in case a valid FUSE request already arrived.
        if let Some(cqe) = queue.state.ring.peek_cqe() {
            if cqe.res < 0 {
                queues.push(queue);
                clear_kernel_uring_on_partial_failure(&mut queues);
                return Err(std::io::Error::from_raw_os_error(-cqe.res));
            }
        }

        queues.push(queue);
    }

    Ok(queues)
}

/// Ensures the kernel clears `fch->io_uring = 0` and unblocks `fch->blocked_waitq` if
/// queue setup fails partway through `0..nr_queues`.
fn clear_kernel_uring_on_partial_failure(queues: &mut [IoUringQueue]) {
    if let Some(first) = queues.first_mut() {
        let qid = first.state.qid;
        let _ = first.state.prepare_uring_cmd_sqe(
            FUSE_IO_URING_CMD_REGISTER,
            u64::MAX,
            qid,
            0,
            0,
            0, // invalid iov len = 0 -> kernel fuse_uring_register returns -EINVAL and sets fch->io_uring = 0
            false,
            None,
        );
        let _ = first.state.ring.submit(first.ring_fd.as_raw_fd(), 1);
    }
}

#[inline]
fn fuse_op_in_len(opcode: u32) -> usize {
    match opcode {
        FUSE_FORGET => size_of::<FuseForgetIn>(),
        FUSE_BATCH_FORGET => size_of::<FuseBatchForgetIn>(),
        FUSE_GETATTR => size_of::<FuseGetattrIn>(),
        FUSE_SETATTR => size_of::<FuseSetattrIn>(),
        FUSE_MKNOD => size_of::<FuseMknodIn>(),
        FUSE_MKDIR => size_of::<FuseMkdirIn>(),
        FUSE_RENAME => size_of::<FuseRenameIn>(),
        FUSE_RENAME2 => size_of::<FuseRename2In>(),
        FUSE_LINK => size_of::<FuseLinkIn>(),
        FUSE_OPEN | FUSE_OPENDIR => size_of::<FuseOpenIn>(),
        FUSE_CREATE => size_of::<FuseCreateIn>(),
        FUSE_READ | FUSE_READDIR | FUSE_READDIRPLUS => size_of::<FuseReadIn>(),
        FUSE_WRITE => size_of::<FuseWriteIn>(),
        FUSE_RELEASE | FUSE_RELEASEDIR => size_of::<FuseReleaseIn>(),
        FUSE_FLUSH => size_of::<FuseFlushIn>(),
        FUSE_FSYNC | FUSE_FSYNCDIR => size_of::<FuseFsyncIn>(),
        FUSE_SETXATTR => size_of::<FuseSetxattrInCompat>(),
        FUSE_GETXATTR | FUSE_LISTXATTR => size_of::<FuseGetxattrIn>(),
        FUSE_ACCESS => size_of::<FuseAccessIn>(),
        FUSE_FALLOCATE => size_of::<FuseFallocateIn>(),
        FUSE_LSEEK => size_of::<FuseLseekIn>(),
        FUSE_COPY_FILE_RANGE | FUSE_COPY_FILE_RANGE_64 => size_of::<FuseCopyFileRangeIn>(),
        _ => 0,
    }
}

/// Copies the contiguous `AnymacFs::dispatch` `body` directly into `dst` (reusable per-entry
/// buffer), avoiding an extra temporary allocation and memcpy on every `FUSE_WRITE`.
fn write_uring_request_body_into(
    hdr: &FuseInHeader,
    op_in: &[u8; FUSE_URING_OP_IN_OUT_SZ],
    op_payload: &[u8],
    dst: &mut Vec<u8>,
) {
    let op_len = fuse_op_in_len(hdr.opcode).min(FUSE_URING_OP_IN_OUT_SZ);
    let ext_skip = (hdr.total_extlen as usize).min(op_payload.len());
    let payload = &op_payload[ext_skip..];

    dst.clear();
    dst.reserve(op_len + payload.len());
    if op_len > 0 {
        dst.extend_from_slice(&op_in[..op_len]);
    }
    if !payload.is_empty() {
        dst.extend_from_slice(payload);
    }
}

/// Assembles the contiguous `AnymacFs::dispatch` `body` slice from a `fuse_uring_req_header`'s
/// `op_in` and the inbound `op_payload` buffer (stripping any FUSE request extensions).
#[cfg(test)]
fn assemble_uring_request_body<'a>(
    hdr: &FuseInHeader,
    op_in: &'a [u8; FUSE_URING_OP_IN_OUT_SZ],
    op_payload: &'a [u8],
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let op_len = fuse_op_in_len(hdr.opcode).min(FUSE_URING_OP_IN_OUT_SZ);
    let ext_skip = (hdr.total_extlen as usize).min(op_payload.len());
    let payload = &op_payload[ext_skip..];

    if op_len == 0 {
        payload
    } else if payload.is_empty() {
        &op_in[..op_len]
    } else {
        scratch.clear();
        scratch.reserve(op_len + payload.len());
        scratch.extend_from_slice(&op_in[..op_len]);
        scratch.extend_from_slice(payload);
        scratch.as_slice()
    }
}

/// Writes `FuseOutHeader`, `ring_ent_in_out.payload_sz`, and optional response payload
/// into the entry's shared header + payload buffers.
fn write_uring_reply_into_entry(
    rrh: &mut FuseUringReqHeader,
    payload_dst: &mut [u8],
    unique: u64,
    reply: FuseReply,
    resp_buf: &[u8],
) {
    let (error, payload_sz) = match reply {
        FuseReply::NoReply => (0, 0),
        FuseReply::Ok => {
            if resp_buf.len() > payload_dst.len() {
                (-libc::EINVAL, 0)
            } else {
                if !resp_buf.is_empty() {
                    payload_dst[..resp_buf.len()].copy_from_slice(resp_buf);
                }
                (0, resp_buf.len())
            }
        }
        FuseReply::Errno(errno) => (-errno, 0),
    };

    let out_hdr = FuseOutHeader {
        len: (size_of::<FuseOutHeader>() + payload_sz) as u32,
        error,
        unique,
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            as_bytes(&out_hdr).as_ptr(),
            rrh.in_out.as_mut_ptr(),
            size_of::<FuseOutHeader>(),
        );
    }
    rrh.ring_ent_in_out.flags = 0;
    rrh.ring_ent_in_out.payload_sz = payload_sz as u32;
}

struct UringDispatchDone {
    ent_idx: usize,
    unique: u64,
    commit_id: u64,
    reply: FuseReply,
    bufs: EntryBuffers,
}

async fn dispatch_uring_entry(
    main_rt: tokio::runtime::Handle,
    fs: Arc<AnymacFs>,
    active_tasks: Arc<ActiveTasks>,
    ent_idx: usize,
    hdr: FuseInHeader,
    commit_id: u64,
    mut bufs: EntryBuffers,
) -> UringDispatchDone {
    let unique = hdr.unique;
    match main_rt
        .spawn(async move {
            let _task_guard = active_tasks.enter();
            let reply = fs
                .dispatch(&hdr, &bufs.body_buf, &mut bufs.resp_buf, &mut bufs.rpc_scratch)
                .await;
            UringDispatchDone {
                ent_idx,
                unique,
                commit_id,
                reply,
                bufs,
            }
        })
        .await
    {
        Ok(done) => done,
        Err(_) => UringDispatchDone {
            ent_idx,
            unique,
            commit_id,
            reply: FuseReply::Errno(libc::EIO),
            bufs: EntryBuffers::with_capacity(4096),
        },
    }
}

async fn drain_uring_inflight<F>(
    q: &mut AsyncIoUringQueue,
    in_flight: &mut FuturesUnordered<F>,
    ring_raw: RawFd,
    commit_replies: bool,
) where
    F: std::future::Future<Output = UringDispatchDone>,
{
    if in_flight.is_empty() {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(done) = in_flight.next().await {
            let ent_idx = done.ent_idx;
            if commit_replies {
                let rrh_mut = unsafe { &mut *q.state.entries[ent_idx].header_ptr };
                let payload_dst = q.state.payload_slice_mut(ent_idx);
                write_uring_reply_into_entry(
                    rrh_mut,
                    payload_dst,
                    done.unique,
                    done.reply,
                    &done.bufs.resp_buf,
                );
                let _ = q.state.queue_commit_and_fetch(ent_idx, done.commit_id);
            }
            q.state.entry_bufs[ent_idx] = Some(done.bufs);
        }
        if commit_replies {
            let _ = q.state.ring.submit(ring_raw, 0);
        }
    })
    .await;
}

async fn fuse_uring_queue_loop(
    main_rt: tokio::runtime::Handle,
    ring_async: AsyncFd<OwnedFd>,
    state: IoUringQueueState,
    fs: Arc<AnymacFs>,
    mut stop_rx: watch::Receiver<bool>,
    active_tasks: Arc<ActiveTasks>,
) {
    let mut q = AsyncIoUringQueue { ring_async, state };
    let mut in_flight = FuturesUnordered::new();

    loop {
        let ring_raw = q.ring_async.get_ref().as_raw_fd();

        while let Some(cqe) = q.state.ring.pop_cqe() {
            let ent_idx = cqe.user_data as usize;
            if cqe.res != 0 {
                match -cqe.res {
                    libc::EAGAIN | libc::EINTR => {
                        if ent_idx < q.state.queue_depth {
                            let last_cmd = q.state.entries[ent_idx].last_cmd;
                            let commit_id = q.state.entries[ent_idx].commit_id;
                            let res = match last_cmd {
                                FUSE_IO_URING_CMD_REGISTER => q.state.queue_register_entry(ent_idx),
                                FUSE_IO_URING_CMD_COMMIT_AND_FETCH => {
                                    q.state.queue_commit_and_fetch(ent_idx, commit_id)
                                }
                                _ => Ok(()),
                            };
                            if let Err(err) = res {
                                warn!(qid = q.state.qid, error = %err, "failed to resubmit io_uring FUSE SQE");
                                drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                                return;
                            }
                        }
                        continue;
                    }
                    libc::ENOTCONN
                    | libc::ECONNABORTED
                    | libc::ENODEV
                    | libc::EBADF
                    | libc::ECANCELED => {
                        debug!(qid = q.state.qid, res = cqe.res, "FUSE io_uring queue disconnected; exiting");
                        drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                        return;
                    }
                    errno => {
                        warn!(qid = q.state.qid, errno, "FUSE io_uring CQE error; exiting queue loop");
                        drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                        return;
                    }
                }
            }

            if ent_idx >= q.state.queue_depth {
                continue;
            }

            let rrh = unsafe { &*q.state.entries[ent_idx].header_ptr };
            let Ok(hdr) = read_pod::<FuseInHeader>(&rrh.in_out) else {
                warn!(qid = q.state.qid, ent_idx, "invalid FuseInHeader in io_uring entry");
                drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                return;
            };
            let ent_in_out = rrh.ring_ent_in_out;
            let commit_id = ent_in_out.commit_id;
            if commit_id == 0 {
                warn!(qid = q.state.qid, ent_idx, "received commit_id=0 from kernel");
                drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                return;
            }
            if q.state.use_bufpool {
                q.state.entries[ent_idx].bufpool_offset = ent_in_out.offset;
            }

            let Some(mut bufs) = q.state.entry_bufs[ent_idx].take() else {
                warn!(qid = q.state.qid, ent_idx, "duplicate CQE for busy io_uring entry");
                drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                return;
            };

            let op_in = &rrh.op_in;
            match q.state.payload_slice(ent_idx, ent_in_out.payload_sz as usize) {
                Ok(payload) => {
                    write_uring_request_body_into(&hdr, op_in, payload, &mut bufs.body_buf);
                    in_flight.push(dispatch_uring_entry(
                        main_rt.clone(),
                        Arc::clone(&fs),
                        Arc::clone(&active_tasks),
                        ent_idx,
                        hdr,
                        commit_id,
                        bufs,
                    ));
                }
                Err(errno) => {
                    let rrh_mut = unsafe { &mut *q.state.entries[ent_idx].header_ptr };
                    let payload_dst = q.state.payload_slice_mut(ent_idx);
                    write_uring_reply_into_entry(
                        rrh_mut,
                        payload_dst,
                        hdr.unique,
                        FuseReply::Errno(errno),
                        &[],
                    );
                    q.state.entry_bufs[ent_idx] = Some(bufs);
                    if let Err(err) = q.state.queue_commit_and_fetch(ent_idx, commit_id) {
                        warn!(qid = q.state.qid, error = %err, "failed to queue COMMIT_AND_FETCH");
                        drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                        return;
                    }
                }
            }
        }

        if let Err(err) = q.state.ring.submit(ring_raw, 0) {
            match err.raw_os_error() {
                Some(libc::ENOTCONN)
                | Some(libc::ECONNABORTED)
                | Some(libc::ENODEV)
                | Some(libc::EBADF)
                | Some(libc::ECANCELED) => {
                    drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                    return;
                }
                _ => {
                    warn!(qid = q.state.qid, error = %err, "io_uring_enter submit failed; exiting");
                    drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                    return;
                }
            }
        }

        // Re-check CQ immediately after `io_uring_enter`: if submitting COMMIT_AND_FETCH posted an
        // inline CQE synchronously, process it now without risking an epoll roundtrip or missed edge.
        if q.state.ring.peek_cqe().is_some() {
            continue;
        }

        if *stop_rx.borrow() {
            drain_uring_inflight(&mut q, &mut in_flight, ring_raw, true).await;
            return;
        }

        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    drain_uring_inflight(&mut q, &mut in_flight, ring_raw, true).await;
                    return;
                }
            }
            Some(done) = in_flight.next(), if !in_flight.is_empty() => {
                let ent_idx = done.ent_idx;
                let rrh_mut = unsafe { &mut *q.state.entries[ent_idx].header_ptr };
                let payload_dst = q.state.payload_slice_mut(ent_idx);
                write_uring_reply_into_entry(
                    rrh_mut,
                    payload_dst,
                    done.unique,
                    done.reply,
                    &done.bufs.resp_buf,
                );
                q.state.entry_bufs[ent_idx] = Some(done.bufs);
                if let Err(err) = q.state.queue_commit_and_fetch(ent_idx, done.commit_id) {
                    warn!(qid = q.state.qid, error = %err, "failed to queue COMMIT_AND_FETCH");
                    drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                    return;
                }
            }
            res = q.ring_async.readable() => {
                match res {
                    Ok(mut guard) => {
                        guard.clear_ready();
                    }
                    Err(e) => {
                        debug!(qid = q.state.qid, error = %e, "io_uring AsyncFd readable failed; exiting");
                        drain_uring_inflight(&mut q, &mut in_flight, ring_raw, false).await;
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuse::fs::FUSE_LOOKUP;

    #[test]
    fn parses_mountinfo_and_unescapes_spaces() {
        let sample = "\
29 24 0:26 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
142 29 0:55 / /mnt/my\\040apfs rw,nosuid,nodev,relatime shared:99 - fuse.anymacfs anymacfs rw,allow_other
143 29 0:56 / /mnt/other rw,relatime shared:100 - ext4 /dev/sdb1 rw
";
        assert!(mountinfo_contains(sample, Path::new("/mnt/my apfs"), true));
        assert!(mountinfo_contains(sample, Path::new("/mnt/my apfs/"), true));
        assert!(!mountinfo_contains(sample, Path::new("/mnt/other"), true));
        assert!(mountinfo_contains(sample, Path::new("/mnt/other"), false));
        assert!(!mountinfo_contains(sample, Path::new("/mnt/missing"), false));
    }

    #[test]
    fn fuse_dev_ioc_clone_layout_matches_linux_abi() {
        // _IOR(229, 0, uint32_t) == 0x8004E500 on Linux x86_64.
        let ioc = libc::_IOR::<u32>(FUSE_DEV_IOC_MAGIC, 0) as u32;
        assert_eq!(ioc, 0x8004_E500);
    }

    #[test]
    fn linux_7_3_8_fuse_uring_and_io_uring_abi_layout() {
        assert_eq!(FUSE_OVER_IO_URING, 1u64 << 41);
        assert_eq!(FUSE_HAS_IO_URING_BUFPOOL, 1u64 << 43);
        assert_eq!(FUSE_IO_URING_CMD_INVALID, 0);
        assert_eq!(FUSE_IO_URING_CMD_REGISTER, 1);
        assert_eq!(FUSE_IO_URING_CMD_COMMIT_AND_FETCH, 2);
        assert_eq!(FUSE_IO_URING_CMD_ADD_QUEUE, 3);
        assert_eq!(FUSE_IO_URING_CMD_ADD_BUFPOOL, 4);
        assert_eq!(IORING_SETUP_SQE128, 0x400);
        assert_eq!(IORING_SETUP_CQE32, 0x800);
        assert_eq!(IORING_OP_URING_CMD, 46);
        assert_eq!(SYS_IO_URING_SETUP, 425);
        assert_eq!(SYS_IO_URING_ENTER, 426);
        assert_eq!(SYS_IO_URING_REGISTER, 427);

        assert_eq!(size_of::<FuseUringEntInOut>(), 32);
        assert_eq!(offset_of!(FuseUringEntInOut, flags), 0);
        assert_eq!(offset_of!(FuseUringEntInOut, commit_id), 8);
        assert_eq!(offset_of!(FuseUringEntInOut, payload_sz), 16);
        assert_eq!(offset_of!(FuseUringEntInOut, offset), 20);
        assert_eq!(offset_of!(FuseUringEntInOut, reserved), 24);

        assert_eq!(size_of::<FuseUringReqHeader>(), 288);
        assert_eq!(offset_of!(FuseUringReqHeader, in_out), 0);
        assert_eq!(offset_of!(FuseUringReqHeader, op_in), 128);
        assert_eq!(offset_of!(FuseUringReqHeader, ring_ent_in_out), 256);

        assert_eq!(size_of::<FuseUringCmdReq>(), 40);
        assert_eq!(offset_of!(FuseUringCmdReq, flags), 0);
        assert_eq!(offset_of!(FuseUringCmdReq, commit_id), 8);
        assert_eq!(offset_of!(FuseUringCmdReq, qid), 16);
        assert_eq!(offset_of!(FuseUringCmdReq, padding), 18);
        assert_eq!(offset_of!(FuseUringCmdReq, payload), 24);

        assert_eq!(size_of::<IoUringParams>(), 120);
        assert_eq!(offset_of!(IoUringParams, sq_off), 40);
        assert_eq!(offset_of!(IoUringParams, cq_off), 80);
        assert_eq!(size_of::<IoSqringOffsets>(), 40);
        assert_eq!(size_of::<IoCqringOffsets>(), 40);

        assert_eq!(size_of::<IoUringSqe128>(), 128);
        assert_eq!(offset_of!(IoUringSqe128, opcode), 0);
        assert_eq!(offset_of!(IoUringSqe128, flags), 1);
        assert_eq!(offset_of!(IoUringSqe128, ioprio), 2);
        assert_eq!(offset_of!(IoUringSqe128, fd), 4);
        assert_eq!(offset_of!(IoUringSqe128, cmd_op), 8);
        assert_eq!(offset_of!(IoUringSqe128, addr), 16);
        assert_eq!(offset_of!(IoUringSqe128, len), 24);
        assert_eq!(offset_of!(IoUringSqe128, uring_cmd_flags), 28);
        assert_eq!(offset_of!(IoUringSqe128, user_data), 32);
        assert_eq!(offset_of!(IoUringSqe128, buf_index), 40);
        assert_eq!(offset_of!(IoUringSqe128, personality), 42);
        assert_eq!(offset_of!(IoUringSqe128, file_index), 44);
        assert_eq!(offset_of!(IoUringSqe128, cmd), 48);

        assert_eq!(size_of::<IoUringCqe32>(), 32);
        assert_eq!(offset_of!(IoUringCqe32, user_data), 0);
        assert_eq!(offset_of!(IoUringCqe32, res), 8);
        assert_eq!(offset_of!(IoUringCqe32, flags), 12);
        assert_eq!(offset_of!(IoUringCqe32, big_cqe), 16);
    }

    #[test]
    fn env_flag_parsing_is_strictly_opt_in() {
        assert!(!parse_fuse_io_uring_forced(""));
        assert!(!parse_fuse_io_uring_forced("0"));
        assert!(!parse_fuse_io_uring_forced("false"));
        assert!(!parse_fuse_io_uring_forced("FALSE"));
        assert!(!parse_fuse_io_uring_forced(" off "));
        assert!(!parse_fuse_io_uring_forced("no"));
        assert!(!parse_fuse_io_uring_forced("auto"));
        assert!(!parse_fuse_io_uring_forced("1"));
        assert!(!parse_fuse_io_uring_forced("true"));
        assert!(parse_fuse_io_uring_forced("force"));
        assert!(parse_fuse_io_uring_forced(" FORCE "));
        assert!(parse_fuse_io_uring_forced("experimental-uring"));
        assert!(parse_fuse_io_uring_forced("EXPERIMENTAL-URING"));
    }

    #[test]
    fn auto_enable_kernel_uring_and_bus_aware_bdi_tuning_policy() {
        // Strictly opt-in even as root: never touches /sys/module/fuse/parameters/enable_uring
        // unless ANYMACFS_FUSE_IO_URING=force or experimental-uring.
        assert!(!should_auto_enable_kernel_uring(0, None));
        assert!(!should_auto_enable_kernel_uring(0, Some("0")));
        assert!(!should_auto_enable_kernel_uring(0, Some("false")));
        assert!(!should_auto_enable_kernel_uring(0, Some("off")));
        assert!(!should_auto_enable_kernel_uring(0, Some("auto")));
        assert!(!should_auto_enable_kernel_uring(0, Some("1")));
        assert!(!should_auto_enable_kernel_uring(0, Some("true")));
        assert!(should_auto_enable_kernel_uring(0, Some("force")));
        assert!(should_auto_enable_kernel_uring(0, Some("experimental-uring")));
        // Non-root never attempts to write sysfs even when forced.
        assert!(!should_auto_enable_kernel_uring(1000, None));
        assert!(!should_auto_enable_kernel_uring(1000, Some("force")));
        assert!(!should_auto_enable_kernel_uring(1000, Some("experimental-uring")));

        // bdi read_ahead_kb: default preserves kernel 128 KiB (avoids 4K rand_read amplification;
        // sequential streams are coalesced by 8-slot HandleReadPrefetch); explicit ANYMACFS_BDI_RA_KB overrides.
        assert_eq!(resolve_bdi_ra_kb(None, false), None);
        assert_eq!(resolve_bdi_ra_kb(Some("  "), false), None);
        assert_eq!(resolve_bdi_ra_kb(None, true), None);
        assert_eq!(resolve_bdi_ra_kb(Some("2048"), false), Some("2048".to_string()));
        assert_eq!(resolve_bdi_ra_kb(Some("1024"), true), Some("1024".to_string()));
    }

    #[test]
    fn cpu_possible_list_parser_handles_ranges() {
        assert_eq!(parse_cpu_list_count("0-15\n"), Some(16));
        assert_eq!(parse_cpu_list_count("0,2-3,7"), Some(8));
        assert_eq!(parse_cpu_list_count("0"), Some(1));
        assert_eq!(parse_cpu_list_count(""), None);
        assert!(possible_cpu_count() >= 1);
    }

    #[test]
    fn negotiate_uring_init_flags_handles_probe_and_fallback() {
        let mut init_in = FuseInitIn::default();
        init_in.flags = FUSE_INIT_EXT;
        init_in.flags2 = ((FUSE_OVER_IO_URING | FUSE_HAS_IO_URING_BUFPOOL) >> 32) as u32;

        let mut out_ok = FuseInitOut::default();
        let plan_ok = negotiate_uring_init_flags(&init_in, &mut out_ok, true, || Ok(()));
        assert!(plan_ok.enabled);
        assert!(plan_ok.bufpool);
        assert_ne!(out_ok.flags & FUSE_INIT_EXT, 0);
        assert_ne!(out_ok.flags2 & ((FUSE_OVER_IO_URING >> 32) as u32), 0);
        assert_ne!(
            out_ok.flags2 & ((FUSE_HAS_IO_URING_BUFPOOL >> 32) as u32),
            0
        );

        let mut out_denied = FuseInitOut::default();
        let plan_denied = negotiate_uring_init_flags(&init_in, &mut out_denied, true, || {
            Err(std::io::Error::from_raw_os_error(libc::EPERM))
        });
        assert!(!plan_denied.enabled);
        assert_eq!(out_denied.flags2 & ((FUSE_OVER_IO_URING >> 32) as u32), 0);

        let mut out_env_off = FuseInitOut::default();
        let plan_env_off = negotiate_uring_init_flags(&init_in, &mut out_env_off, false, || Ok(()));
        assert!(!plan_env_off.enabled);
        assert_eq!(out_env_off.flags2, 0);
    }

    #[test]
    fn uring_request_assembly_and_reply_encoding() {
        let mut op_in = [0u8; FUSE_URING_OP_IN_OUT_SZ];
        let mut scratch = Vec::new();

        // 1. FUSE_LOOKUP has zero-sized op_in, filename in op_payload.
        let hdr_lookup = FuseInHeader {
            opcode: FUSE_LOOKUP,
            unique: 42,
            ..Default::default()
        };
        let body = assemble_uring_request_body(&hdr_lookup, &op_in, b"hello.txt\0", &mut scratch);
        assert_eq!(body, b"hello.txt\0");

        // 2. FUSE_WRITE has 40-byte FuseWriteIn in op_in + write bytes in op_payload.
        let win = FuseWriteIn {
            fh: 7,
            offset: 4096,
            size: 5,
            ..Default::default()
        };
        op_in[..size_of::<FuseWriteIn>()].copy_from_slice(as_bytes(&win));
        let hdr_write = FuseInHeader {
            opcode: FUSE_WRITE,
            unique: 99,
            total_extlen: 8,
            ..Default::default()
        };
        let payload_with_ext = [0xAAu8, 0, 0, 0, 0, 0, 0, 0, b'w', b'o', b'r', b'l', b'd'];
        let body_w =
            assemble_uring_request_body(&hdr_write, &op_in, &payload_with_ext, &mut scratch);
        assert_eq!(body_w.len(), size_of::<FuseWriteIn>() + 5);
        assert_eq!(&body_w[size_of::<FuseWriteIn>()..], b"world");

        // 3. Reply encoding for Ok, Errno, NoReply.
        let mut rrh = FuseUringReqHeader::default();
        let mut dst = [0u8; 64];
        write_uring_reply_into_entry(&mut rrh, &mut dst, 99, FuseReply::Ok, b"abc");
        let out_ok = read_pod::<FuseOutHeader>(&rrh.in_out).unwrap();
        assert_eq!(out_ok.error, 0);
        assert_eq!(out_ok.unique, 99);
        assert_eq!(out_ok.len, size_of::<FuseOutHeader>() as u32 + 3);
        assert_eq!(rrh.ring_ent_in_out.payload_sz, 3);
        assert_eq!(&dst[..3], b"abc");

        write_uring_reply_into_entry(&mut rrh, &mut dst, 100, FuseReply::Errno(libc::ENOENT), &[]);
        let out_err = read_pod::<FuseOutHeader>(&rrh.in_out).unwrap();
        assert_eq!(out_err.error, -libc::ENOENT);
        assert_eq!(out_err.unique, 100);
        assert_eq!(rrh.ring_ent_in_out.payload_sz, 0);

        write_uring_reply_into_entry(&mut rrh, &mut dst, 101, FuseReply::NoReply, &[]);
        let out_none = read_pod::<FuseOutHeader>(&rrh.in_out).unwrap();
        assert_eq!(out_none.error, 0);
        assert_eq!(out_none.unique, 101);
        assert_eq!(rrh.ring_ent_in_out.payload_sz, 0);
    }

    #[test]
    fn io_uring_sqe128_probe_and_nop_roundtrip() {
        match probe_io_uring_sqe128_support() {
            Ok(()) => {}
            Err(e) => {
                // In restricted seccomp sandboxes (e.g. Docker default), EPERM/ENOSYS is expected
                // and must trigger safe fallback rather than panic.
                assert!(
                    matches!(
                        e.raw_os_error(),
                        Some(libc::EPERM) | Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
                    ),
                    "unexpected io_uring probe error: {e}"
                );
            }
        }
    }

    #[test]
    fn unmounted_dev_fuse_uring_setup_fails_cleanly_for_fallback() {
        let Ok(dev_cstr) = CString::new("/dev/fuse") else {
            return;
        };
        let raw_fd = unsafe { libc::open(dev_cstr.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw_fd < 0 {
            return;
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let res = setup_fuse_io_uring_queues(owned.as_raw_fd(), true, crate::fuse::fs::FUSE_MAX_WRITE as usize);
        assert!(res.is_err(), "unmounted /dev/fuse must reject FUSE_IO_URING_CMD_REGISTER");
    }

    #[test]
    fn direct_mount_opts_use_real_euid_and_egid() {
        let opts = build_direct_mount_opts(7, 1000, 1001, false);
        assert!(opts.contains("fd=7,"));
        assert!(opts.contains("user_id=1000,group_id=1001"));
        assert!(opts.contains("default_permissions"));

        let opts_ign = build_direct_mount_opts(9, 0, 0, true);
        assert!(opts_ign.contains("user_id=0,group_id=0"));
        assert!(!opts_ign.contains("default_permissions"));
    }

    #[test]
    fn spawn_fusermount_falls_back_from_fusermount3_not_found_to_fusermount() {
        let mp = Path::new("/tmp/nonexistent-mp");
        let mut called = Vec::new();
        let (bin, val) = spawn_fusermount_cmd_with(mp, "fsname=anymacfs", 12, |b, _, _, fd| {
            called.push((b.to_string(), fd));
            if b == "fusermount3" {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "fusermount3 not found",
                ))
            } else {
                Ok(42usize)
            }
        })
        .unwrap();

        assert_eq!(bin, "fusermount");
        assert_eq!(val, 42);
        assert_eq!(
            called,
            vec![
                ("fusermount3".to_string(), 12),
                ("fusermount".to_string(), 12),
            ]
        );

        // Non-NotFound error from fusermount3 must not silently invoke fusermount.
        let mut called_perm = Vec::new();
        let err = spawn_fusermount_cmd_with(mp, "fsname=anymacfs", 13, |b, _, _, _| {
            called_perm.push(b.to_string());
            Err::<usize, _>(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "permission denied",
            ))
        })
        .unwrap_err();
        assert_eq!(called_perm, vec!["fusermount3".to_string()]);
        assert!(err.to_string().contains("fusermount3"));
    }

    #[test]
    fn mount_via_fusermount_retry_returns_real_retry_error() {
        let cfg = FuseMountConfig {
            mount_point: PathBuf::from(".tmp/test-fm-retry"),
            read_only: false,
            ignore_permissions: false,
            puid: 1000,
            pgid: 1000,
            worker_count: 2,
            fast_disk_bus: false,
            initial_ro_vol_ids: std::collections::HashSet::new(),
        };

        let mut seen_opts: Vec<Vec<String>> = Vec::new();
        let err = mount_via_fusermount_with(&cfg, |mp, opts| {
            seen_opts.push(opts.to_vec());
            if opts.iter().any(|o| o == "allow_other") {
                Err::<usize, _>(FuseError::MountFailed {
                    path: mp.to_path_buf(),
                    reason: "FIRST_ALLOW_OTHER_ERR".to_string(),
                })
            } else {
                Err::<usize, _>(FuseError::MountFailed {
                    path: mp.to_path_buf(),
                    reason: "REAL_RETRY_ERR".to_string(),
                })
            }
        })
        .unwrap_err();

        assert_eq!(seen_opts.len(), 2);
        assert!(seen_opts[0].iter().any(|o| o == "allow_other"));
        assert!(!seen_opts[1].iter().any(|o| o == "allow_other"));
        let msg = err.to_string();
        assert!(msg.contains("REAL_RETRY_ERR"), "got: {msg}");
        assert!(!msg.contains("FIRST_ALLOW_OTHER_ERR"), "masked error: {msg}");
    }

    #[test]
    fn unmount_fallback_sequence_runs_fusermount3_fusermount_umount() {
        use std::os::unix::process::ExitStatusExt;

        let mp = Path::new(".tmp/test-unmount-seq");
        let mut calls = Vec::new();
        let res = run_unmount_fallback_sequence_with(
            mp,
            |bin, arg, _| {
                calls.push(format!("{bin} {arg}"));
                if bin == "umount" {
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                } else if bin == "fusermount3" {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "no fusermount3",
                    ))
                } else {
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(1 << 8),
                        stdout: Vec::new(),
                        stderr: b"busy".to_vec(),
                    })
                }
            },
            |_| true,
        );
        assert!(res.is_ok());
        assert_eq!(calls, vec!["fusermount3 -uz", "fusermount -uz", "umount -l"]);

        // Clean unmounted directory returns Ok(()) immediately from unmount_path.
        let dir = PathBuf::from(format!(".tmp/test-fuse-unmount-clean-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(unmount_path(&dir).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bdi_read_ahead_tuner_promotes_and_demotes() {
        assert!(!dynamic_bdi_enabled(Some("512"), None, true));
        assert!(!dynamic_bdi_enabled(None, Some("0"), true));
        assert!(!dynamic_bdi_enabled(None, None, false));
        assert!(dynamic_bdi_enabled(None, None, true));
        assert!(dynamic_bdi_enabled(None, Some("1"), true));

        let name = CString::new("bdi_tuner_test").unwrap();
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw_fd >= 0);
        let dup_fd = unsafe { libc::dup(raw_fd) };
        assert!(dup_fd >= 0);
        let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let read_fd = unsafe { OwnedFd::from_raw_fd(dup_fd) };

        let read_cur = |fd: RawFd| -> String {
            let mut buf = [0u8; 32];
            let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            assert!(n > 0);
            String::from_utf8_lossy(&buf[..n as usize]).to_string()
        };

        let tuner = BdiReadAheadTuner::new_inactive();
        assert!(!tuner.is_enabled());
        let shutting_down = Arc::new(AtomicBool::new(false));
        assert!(tuner.activate_with_fd(
            owned_fd,
            Arc::clone(&shutting_down),
            &tokio::runtime::Handle::current(),
        ));
        assert!(tuner.is_enabled());
        assert_eq!(tuner.current_kb(), BDI_RA_LOW_KB);
        assert!(read_cur(read_fd.as_raw_fd()).starts_with("128\n"));

        // Mixed workload (>= 4 rand small ops during 4 MiB seq) must NOT promote.
        for _ in 0..4 {
            tuner.record_read(4096, false);
        }
        for _ in 0..32 {
            tuner.record_read(128 * 1024, true);
        }
        assert_eq!(tuner.current_kb(), BDI_RA_LOW_KB);

        // Pure 4 MiB sequential bulk stream promotes 128 -> 2048 KiB.
        for _ in 0..32 {
            tuner.record_read(128 * 1024, true);
        }
        assert_eq!(tuner.current_kb(), BDI_RA_HIGH_KB);
        for _ in 0..50 {
            if read_cur(read_fd.as_raw_fd()).starts_with("2048\n") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            read_cur(read_fd.as_raw_fd()).starts_with("2048\n"),
            "expected 2048\\n written to bdi fd, got {:?}",
            read_cur(read_fd.as_raw_fd())
        );

        // 5 non-sequential reads do not demote yet; 6th demotes 2048 -> 128 KiB immediately.
        for _ in 0..5 {
            tuner.record_read(4096, false);
        }
        assert_eq!(tuner.current_kb(), BDI_RA_HIGH_KB);
        tuner.record_read(4096, false);
        assert_eq!(tuner.current_kb(), BDI_RA_LOW_KB);
        for _ in 0..50 {
            if read_cur(read_fd.as_raw_fd()).starts_with("128\n") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            read_cur(read_fd.as_raw_fd()).starts_with("128\n"),
            "expected 128\\n written to bdi fd after demotion, got {:?}",
            read_cur(read_fd.as_raw_fd())
        );

        // Re-promote to 2048 KiB and verify readahead-amplified 256 KiB / 1 MiB non-sequential
        // reads also demote 2048 -> 128 KiB after 6 ops and reset seq_bulk_bytes.
        for _ in 0..32 {
            tuner.record_read(128 * 1024, true);
        }
        assert_eq!(tuner.current_kb(), BDI_RA_HIGH_KB);
        for i in 0..5 {
            let sz = if i % 2 == 0 { 256 * 1024 } else { 1024 * 1024 };
            tuner.record_read(sz, false);
        }
        assert_eq!(tuner.current_kb(), BDI_RA_HIGH_KB);
        tuner.record_read(1024 * 1024, false);
        assert_eq!(tuner.current_kb(), BDI_RA_LOW_KB);
        for _ in 0..50 {
            if read_cur(read_fd.as_raw_fd()).starts_with("128\n") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            read_cur(read_fd.as_raw_fd()).starts_with("128\n"),
            "expected 128\\n written to bdi fd after large random demotion, got {:?}",
            read_cur(read_fd.as_raw_fd())
        );

        shutting_down.store(true, Ordering::Release);
        tuner.notify_shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bdi_tuner_write_failure_does_not_spin_and_exits_on_shutdown() {
        let tuner = BdiReadAheadTuner::new_inactive();
        tuner.current_kb.store(BDI_RA_LOW_KB, Ordering::Release);
        tuner.enabled.store(true, Ordering::Release);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let write_calls = Arc::new(AtomicUsize::new(0));
        let write_calls_c = Arc::clone(&write_calls);

        let handle = tokio::spawn(BdiReadAheadTuner::run_tuner_loop(
            Arc::clone(&tuner),
            Arc::clone(&shutting_down),
            move |_kb| {
                write_calls_c.fetch_add(1, Ordering::AcqRel);
                false
            },
        ));

        // Promote 128 -> 2048 KiB; write_kb returns false.
        for _ in 0..32 {
            tuner.record_read(128 * 1024, true);
        }
        assert_eq!(tuner.current_kb(), BDI_RA_HIGH_KB);

        // Give the background task time; if it spun on failure, write_calls would explode.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            write_calls.load(Ordering::Acquire),
            1,
            "failed BDI write must update last_written and park instead of spinning"
        );

        shutting_down.store(true, Ordering::Release);
        tuner.notify_shutdown();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("tuner loop must exit cleanly on shutdown")
            .unwrap();
    }

    #[tokio::test]
    async fn stop_rx_dropped_sender_exits_select_without_spinning() {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        drop(stop_tx);

        let mut iters = 0usize;
        loop {
            iters += 1;
            let res = stop_rx.changed().await;
            if res.is_err() || *stop_rx.borrow() {
                break;
            }
            assert!(iters < 4, "must not spin after stop_tx drop");
        }
        assert_eq!(iters, 1);
    }
}
