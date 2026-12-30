// SPDX-License-Identifier: Apache-2.0

//! Read-only Linux `/dev/fuse` adapter backed directly by `anymacfs_ro::RoVfs`.
//!
//! Mounts are strictly enforced read-only (`MS_RDONLY` / `fusermount3 -o ro`),
//! `FUSE_WRITEBACK_CACHE` and experimental `FUSE over io_uring` are never negotiated,
//! all mutating opcodes unconditionally fail with `-EROFS`, and `FUSE_OPEN` with
//! write intent flags (`O_WRONLY`, `O_RDWR`, `O_TRUNC`, `O_CREAT`) returns `-EROFS`.

use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anymacfs_proto::control::MountedVolume;
use anymacfs_ro::{RoAttr, RoFileKind, RoStatFs, RoVfs, FUSE_ROOT_ID};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::{watch, Semaphore};
use tracing::{debug, info, trace, warn};

use crate::fuse::cache::{ATTR_TTL, ENTRY_TTL};
use crate::fuse::fs::{
    as_bytes, dirent_align, kernel_max_pages_limit, parse_cstr, push_pod, read_pod, FuseAccessIn,
    FuseAttr, FuseAttrOut, FuseBatchForgetIn, FuseDirent, FuseDirentplus, FuseEntryOut,
    FuseForgetIn, FuseForgetOne, FuseGetxattrIn, FuseGetxattrOut, FuseInHeader, FuseInitIn,
    FuseInitOut, FuseKstatfs, FuseOpenIn, FuseOpenOut, FuseReadIn, FuseReleaseIn, FOPEN_CACHE_DIR,
    FOPEN_DIRECT_IO, FOPEN_KEEP_CACHE, FUSE_ACCESS, FUSE_ASYNC_DIO, FUSE_ASYNC_READ,
    FUSE_AUTO_INVAL_DATA, FUSE_BATCH_FORGET, FUSE_CACHE_SYMLINKS, FUSE_CONGESTION_THRESHOLD,
    FUSE_COPY_FILE_RANGE, FUSE_COPY_FILE_RANGE_64, FUSE_CREATE, FUSE_DESIRED_MAX_PAGES,
    FUSE_DESTROY, FUSE_DO_READDIRPLUS, FUSE_FALLOCATE, FUSE_FLUSH, FUSE_FORGET,
    FUSE_FSYNC, FUSE_FSYNCDIR, FUSE_GETATTR, FUSE_GETLK, FUSE_GETXATTR, FUSE_INIT_EXT,
    FUSE_INTERRUPT, FUSE_KERNEL_MINOR_VERSION, FUSE_KERNEL_VERSION, FUSE_LINK, FUSE_LISTXATTR,
    FUSE_LOOKUP, FUSE_LSEEK, FUSE_MAX_BACKGROUND, FUSE_MAX_PAGES, FUSE_MAX_PAGES_VAL,
    FUSE_MAX_READAHEAD, FUSE_MKDIR, FUSE_MKNOD, FUSE_NO_OPENDIR_SUPPORT, FUSE_NO_OPEN_SUPPORT,
    FUSE_OPEN, FUSE_OPENDIR, FUSE_PARALLEL_DIROPS, FUSE_READ, FUSE_READDIR, FUSE_READDIRPLUS,
    FUSE_READDIRPLUS_AUTO, FUSE_READLINK, FUSE_RELEASE, FUSE_RELEASEDIR, FUSE_REMOVEXATTR,
    FUSE_RENAME, FUSE_RENAME2, FUSE_RMDIR, FUSE_SETATTR, FUSE_SETLK, FUSE_SETLKW, FUSE_SETXATTR,
    FUSE_SPLICE_READ, FUSE_STATFS, FUSE_SYMLINK, FUSE_UNLINK, FUSE_WRITE, FUSE_WRITEBACK_CACHE,
};
use crate::fuse::session::{
    cleanup_failed_mount_workers, heal_stale_mount, is_clone_unsupported_err, open_and_mount_fuse,
    path_to_cstring, read_fuse_init_request, set_nonblocking, try_clone_fuse_dev, unmount_path,
    write_fuse_reply_sync, ActiveTasks, FuseDevFd, FuseSessionHandle,
};
use crate::fuse::{
    FuseCapabilitiesInfo, FuseCounters, FuseError, FuseMountConfig, MountedVolumeRoute,
};

/// Max number of FUSE requests processed concurrently by one read-only session.
const MAX_RO_INFLIGHT_REQUESTS: usize = 256;
/// Generation value advertised for immutable read-only entries.
const RO_GENERATION: u64 = 1;
/// Hard cap on directory entries requested per `RoVfs::readdir` / `readdirplus` call.
const MAX_READDIR_BATCH: usize = 4096;
/// Read-only mounts reject all writes, so advertise a minimal `max_write` to shrink request buffers.
const RO_FUSE_MAX_WRITE: u32 = 4096;
/// Per-request `/dev/fuse` read buffer (`>= max(8192, RO_FUSE_MAX_WRITE + headers)`).
const RO_FUSE_REQ_BUF_SIZE: usize = 16 * 1024;
/// Initial capacity for metadata/readdir response buffers.
const RO_FUSE_RESP_INIT_CAP: usize = 8 * 1024;
/// Upper capacity retained on pooled response buffers to avoid pinning rare large replies.
const RO_FUSE_RESP_MAX_RETAIN_CAP: usize = 128 * 1024;
/// Max number of idle read-only request contexts retained in [`RoCtxPool`].
const MAX_RO_FREE_CONTEXTS: usize = 24;

struct RoReqCtx {
    req_buf: Vec<u8>,
    resp_buf: Vec<u8>,
}

struct RoCtxPool {
    free: std::sync::Mutex<Vec<RoReqCtx>>,
}

impl RoCtxPool {
    fn new() -> Self {
        Self {
            free: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> RoReqCtx {
        if let Some(ctx) = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return ctx;
        }
        RoReqCtx {
            req_buf: vec![0u8; RO_FUSE_REQ_BUF_SIZE],
            resp_buf: Vec::with_capacity(RO_FUSE_RESP_INIT_CAP),
        }
    }

    fn put(&self, mut ctx: RoReqCtx) {
        ctx.resp_buf.clear();
        if ctx.resp_buf.capacity() > RO_FUSE_RESP_MAX_RETAIN_CAP {
            ctx.resp_buf = Vec::with_capacity(RO_FUSE_RESP_INIT_CAP);
        }
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        if free.len() < MAX_RO_FREE_CONTEXTS {
            free.push(ctx);
        }
    }
}

enum RoReply {
    NoReply,
    Ok,
    Owned(Vec<u8>),
    Errno(i32),
}

/// Mounts `vfs` read-only at `cfg.mount_point` via `/dev/fuse`, completes `FUSE_INIT`,
/// and spawns concurrent worker tasks serving read-only POSIX requests.
///
/// `cfg.read_only` is unconditionally forced to `true`.
pub async fn mount_and_serve_ro(
    mut cfg: FuseMountConfig,
    vfs: Arc<RoVfs>,
    volumes: &[MountedVolume],
) -> Result<FuseSessionHandle, FuseError> {
    cfg.read_only = true;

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

    let routed_volumes = build_routed_volumes(&vfs, volumes);
    let counters = Arc::new(FuseCounters::new());
    let shutting_down = Arc::new(AtomicBool::new(false));
    let active_tasks = Arc::new(ActiveTasks::new());

    let cfg_mount = cfg.clone();
    let fuse_fd = tokio::task::spawn_blocking(move || open_and_mount_fuse(&cfg_mount))
        .await
        .map_err(|e| FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!("mount task panicked: {e}"),
        })??;

    let mp_init = cfg.mount_point.clone();
    let init_join = tokio::task::spawn_blocking(move || {
        match perform_ro_fuse_init(&fuse_fd, &mp_init) {
            Ok((caps, max_out)) => Ok((fuse_fd, caps, max_out)),
            Err(err) => {
                drop(fuse_fd);
                if let Err(uerr) = unmount_path(&mp_init) {
                    warn!(
                        mount_point = %mp_init.display(),
                        error = %uerr,
                        "cleanup unmount after read-only FUSE_INIT failure returned error"
                    );
                }
                Err(err)
            }
        }
    })
    .await;

    let (fuse_fd, capabilities, max_out_cap) = match init_join {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => return Err(err),
        Err(e) => {
            let mp_cleanup = cfg.mount_point.clone();
            let _ = tokio::task::spawn_blocking(move || unmount_path(&mp_cleanup)).await;
            return Err(FuseError::InitFailed(format!(
                "read-only FUSE_INIT task panicked: {e}"
            )));
        }
    };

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

    let (stop_tx, stop_rx) = watch::channel(false);
    let ctxs = Arc::new(RoCtxPool::new());
    let inflight = Arc::new(Semaphore::new(MAX_RO_INFLIGHT_REQUESTS));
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

        let vfs_w = Arc::clone(&vfs);
        let counters_w = Arc::clone(&counters);
        let stop_w = stop_rx.clone();
        let ctxs_w = Arc::clone(&ctxs);
        let inflight_w = Arc::clone(&inflight);
        let active_w = Arc::clone(&active_tasks);
        workers.push(tokio::spawn(async move {
            fuse_ro_worker_loop(
                worker_id,
                dev_async,
                vfs_w,
                counters_w,
                max_out_cap,
                stop_w,
                ctxs_w,
                inflight_w,
                active_w,
            )
            .await;
        }));
    }

    info!(
        mount_point = %cfg.mount_point.display(),
        read_only = true,
        ignore_permissions = cfg.ignore_permissions,
        proto = %format!("{}.{}", capabilities.proto_major, capabilities.proto_minor),
        workers = worker_count,
        volumes = routed_volumes.len(),
        "read-only native FUSE3 filesystem mounted via /dev/fuse"
    );

    Ok(FuseSessionHandle::from_ro(
        cfg.mount_point,
        capabilities,
        routed_volumes,
        counters,
        shutting_down,
        stop_tx,
        workers,
        master_async,
        active_tasks,
    ))
}

fn perform_ro_fuse_init(
    fuse_fd: &std::os::fd::OwnedFd,
    mount_point: &std::path::Path,
) -> Result<(FuseCapabilitiesInfo, usize), FuseError> {
    let (unique, init_in) = read_fuse_init_request(fuse_fd, mount_point)?;
    match negotiate_ro_init(&init_in) {
        Ok((init_out, caps)) => {
            write_fuse_reply_sync(fuse_fd.as_raw_fd(), unique, 0, as_bytes(&init_out)).map_err(
                |e| FuseError::InitFailed(format!("writing read-only FUSE_INIT reply failed: {e}")),
            )?;
            let max_out_cap = (init_out.max_pages as usize)
                .saturating_mul(4096)
                .max(64 * 1024);
            Ok((caps, max_out_cap))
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

fn negotiate_ro_init(init_in: &FuseInitIn) -> Result<(FuseInitOut, FuseCapabilitiesInfo), i32> {
    negotiate_ro_init_with_limit(init_in, kernel_max_pages_limit())
}

fn negotiate_ro_init_with_limit(
    init_in: &FuseInitIn,
    max_pages_limit: u32,
) -> Result<(FuseInitOut, FuseCapabilitiesInfo), i32> {
    if init_in.major != FUSE_KERNEL_VERSION {
        return Err(libc::EPROTO);
    }

    let minor = init_in.minor.min(FUSE_KERNEL_MINOR_VERSION);
    let wanted: u32 = FUSE_ASYNC_READ
        | FUSE_PARALLEL_DIROPS
        | FUSE_DO_READDIRPLUS
        | FUSE_READDIRPLUS_AUTO
        | FUSE_MAX_PAGES
        | FUSE_CACHE_SYMLINKS
        | FUSE_ASYNC_DIO
        | FUSE_SPLICE_READ
        | FUSE_AUTO_INVAL_DATA;

    let flags = (init_in.flags & wanted)
        & !(FUSE_WRITEBACK_CACHE | FUSE_NO_OPEN_SUPPORT | FUSE_NO_OPENDIR_SUPPORT);
    let max_readahead = init_in.max_readahead.min(FUSE_MAX_READAHEAD);
    let pages = if (flags & FUSE_MAX_PAGES) != 0 {
        FUSE_DESIRED_MAX_PAGES
            .min(max_pages_limit.max(u32::from(FUSE_MAX_PAGES_VAL)))
            .clamp(u32::from(FUSE_MAX_PAGES_VAL), u32::from(u16::MAX))
    } else {
        u32::from(FUSE_MAX_PAGES_VAL)
    };

    let mut out = FuseInitOut::default();
    out.major = FUSE_KERNEL_VERSION;
    out.minor = minor;
    out.max_readahead = max_readahead;
    out.flags = flags;
    out.max_background = FUSE_MAX_BACKGROUND;
    out.congestion_threshold = FUSE_CONGESTION_THRESHOLD;
    out.max_write = RO_FUSE_MAX_WRITE;
    out.time_gran = 1;
    out.max_pages = pages as u16;
    if (init_in.flags & FUSE_INIT_EXT) != 0 {
        // Keep flags2 = 0 so experimental FUSE_OVER_IO_URING is never negotiated here.
        out.flags |= FUSE_INIT_EXT;
    }

    let caps = FuseCapabilitiesInfo {
        proto_major: FUSE_KERNEL_VERSION,
        proto_minor: minor,
        writeback_cache: false,
        async_read: (flags & FUSE_ASYNC_READ) != 0,
        parallel_dirops: (flags & FUSE_PARALLEL_DIROPS) != 0,
        readdirplus: (flags & FUSE_DO_READDIRPLUS) != 0,
        splice: (flags & FUSE_SPLICE_READ) != 0,
        max_write: out.max_write,
        max_readahead: out.max_readahead,
        io_uring_active: false,
    };

    Ok((out, caps))
}

fn build_routed_volumes(vfs: &RoVfs, volumes: &[MountedVolume]) -> Vec<MountedVolumeRoute> {
    let ro_vols = vfs.volumes();
    let multi = vfs.is_multi_volume();
    let root_names: Vec<String> = if multi {
        vfs.readdir(FUSE_ROOT_ID, 0, MAX_READDIR_BATCH)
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

#[allow(clippy::too_many_arguments)]
async fn fuse_ro_worker_loop(
    worker_id: usize,
    dev: Arc<AsyncFd<FuseDevFd>>,
    vfs: Arc<RoVfs>,
    counters: Arc<FuseCounters>,
    max_out_cap: usize,
    mut stop_rx: watch::Receiver<bool>,
    ctxs: Arc<RoCtxPool>,
    inflight: Arc<Semaphore>,
    active_tasks: Arc<ActiveTasks>,
) {
    let hdr_len = size_of::<FuseInHeader>();

    loop {
        if *stop_rx.borrow() {
            return;
        }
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
                        debug!(worker_id, error = %e, "AsyncFd readable failed; exiting read-only FUSE worker");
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
                Some(libc::EINTR) | Some(libc::ENOENT) => continue,
                Some(libc::ENODEV) | Some(libc::EBADF) | Some(libc::ECONNABORTED) => {
                    debug!(worker_id, error = %err, "read-only FUSE device disconnected; exiting worker");
                    return;
                }
                _ => {
                    warn!(worker_id, error = %err, "unexpected /dev/fuse read error; exiting read-only worker");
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
        let body: &[u8] = if end > hdr_len {
            &ctx.req_buf[hdr_len..end]
        } else {
            &[]
        };

        // Fast inline path for pure in-memory responses and unconditional EROFS rejections.
        if let Some(reply) = try_dispatch_ro_inline(&vfs, &hdr, body, &counters) {
            write_ro_reply(dev.get_ref().as_raw_fd(), &hdr, &ctx.resp_buf, reply);
            ctxs.put(ctx);
            drop(permit);
            continue;
        }

        let vfs_t = Arc::clone(&vfs);
        let dev_t = Arc::clone(&dev);
        let counters_t = Arc::clone(&counters);
        let ctxs_t = Arc::clone(&ctxs);
        let task_guard = active_tasks.enter();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _task_guard = task_guard;
            let RoReqCtx { req_buf, resp_buf } = &mut ctx;
            let body: &[u8] = if end > hdr_len {
                &req_buf[hdr_len..end]
            } else {
                &[]
            };
            let reply = dispatch_ro_request(&vfs_t, &hdr, body, &counters_t, max_out_cap, resp_buf);
            write_ro_reply(dev_t.get_ref().as_raw_fd(), &hdr, resp_buf, reply);
            ctxs_t.put(ctx);
        });
    }
}

fn write_ro_reply(fd: std::os::fd::RawFd, hdr: &FuseInHeader, resp_buf: &[u8], reply: RoReply) {
    let write_res = match reply {
        RoReply::NoReply => Ok(()),
        RoReply::Ok => write_fuse_reply_sync(fd, hdr.unique, 0, resp_buf),
        RoReply::Owned(ref data) => write_fuse_reply_sync(fd, hdr.unique, 0, data),
        RoReply::Errno(errno) => write_fuse_reply_sync(fd, hdr.unique, -errno, &[]),
    };
    if let Err(e) = write_res {
        match e.raw_os_error() {
            Some(libc::ENOENT)
            | Some(libc::ENODEV)
            | Some(libc::EBADF)
            | Some(libc::ECONNABORTED) => {}
            _ => {
                debug!(
                    unique = hdr.unique,
                    opcode = hdr.opcode,
                    error = %e,
                    "write reply to /dev/fuse failed"
                );
            }
        }
    }
}

#[inline]
fn is_ro_write_opcode(opcode: u32) -> bool {
    matches!(
        opcode,
        FUSE_CREATE
            | FUSE_MKDIR
            | FUSE_UNLINK
            | FUSE_RMDIR
            | FUSE_RENAME
            | FUSE_RENAME2
            | FUSE_WRITE
            | FUSE_SETATTR
            | FUSE_SYMLINK
            | FUSE_LINK
            | FUSE_MKNOD
            | FUSE_SETXATTR
            | FUSE_REMOVEXATTR
            | FUSE_FALLOCATE
            | FUSE_COPY_FILE_RANGE
            | FUSE_COPY_FILE_RANGE_64
    )
}

#[inline]
fn open_flags_are_writable(flags: u32) -> bool {
    let acc = flags & (libc::O_ACCMODE as u32);
    acc == (libc::O_WRONLY as u32)
        || acc == (libc::O_RDWR as u32)
        || (flags & ((libc::O_TRUNC as u32) | (libc::O_CREAT as u32))) != 0
}

fn try_dispatch_ro_inline(
    vfs: &RoVfs,
    hdr: &FuseInHeader,
    body: &[u8],
    counters: &FuseCounters,
) -> Option<RoReply> {
    if is_ro_write_opcode(hdr.opcode) {
        counters.inc_ops();
        return Some(RoReply::Errno(libc::EROFS));
    }

    match hdr.opcode {
        FUSE_OPEN => {
            if let Ok(open_in) = read_pod::<FuseOpenIn>(body) {
                if open_flags_are_writable(open_in.flags) {
                    counters.inc_ops();
                    return Some(RoReply::Errno(libc::EROFS));
                }
            }
            None
        }
        FUSE_FORGET => {
            counters.inc_ops();
            if let Ok(f) = read_pod::<FuseForgetIn>(body) {
                vfs.forget(hdr.nodeid, f.nlookup);
            }
            Some(RoReply::NoReply)
        }
        FUSE_BATCH_FORGET => {
            counters.inc_ops();
            op_batch_forget(vfs, body);
            Some(RoReply::NoReply)
        }
        FUSE_INTERRUPT => {
            counters.inc_ops();
            Some(RoReply::NoReply)
        }
        FUSE_FLUSH | FUSE_FSYNC | FUSE_FSYNCDIR | FUSE_RELEASEDIR | FUSE_DESTROY => {
            counters.inc_ops();
            Some(RoReply::Ok)
        }
        FUSE_GETLK | FUSE_SETLK | FUSE_SETLKW | FUSE_LSEEK => {
            counters.inc_ops();
            Some(RoReply::Errno(libc::ENOSYS))
        }
        _ => None,
    }
}

fn dispatch_ro_request(
    vfs: &RoVfs,
    hdr: &FuseInHeader,
    body: &[u8],
    counters: &FuseCounters,
    max_out_cap: usize,
    resp_buf: &mut Vec<u8>,
) -> RoReply {
    resp_buf.clear();
    counters.inc_ops();

    if is_ro_write_opcode(hdr.opcode) {
        return RoReply::Errno(libc::EROFS);
    }

    let res = match hdr.opcode {
        FUSE_FORGET => {
            if let Ok(f) = read_pod::<FuseForgetIn>(body) {
                vfs.forget(hdr.nodeid, f.nlookup);
            }
            return RoReply::NoReply;
        }
        FUSE_BATCH_FORGET => {
            op_batch_forget(vfs, body);
            return RoReply::NoReply;
        }
        FUSE_INTERRUPT => return RoReply::NoReply,
        FUSE_LOOKUP => op_lookup(vfs, hdr.nodeid, body, resp_buf),
        FUSE_GETATTR => op_getattr(vfs, hdr.nodeid, resp_buf),
        FUSE_READLINK => op_readlink(vfs, hdr.nodeid, resp_buf),
        FUSE_OPEN => op_open(vfs, hdr.nodeid, body, resp_buf),
        FUSE_READ => match op_read(vfs, body, counters) {
            Ok(data) => return RoReply::Owned(data),
            Err(errno) => Err(errno),
        },
        FUSE_RELEASE => op_release(vfs, body),
        FUSE_OPENDIR => op_opendir(vfs, hdr.nodeid, resp_buf),
        FUSE_READDIR => op_readdir(vfs, hdr.nodeid, body, false, max_out_cap, resp_buf),
        FUSE_READDIRPLUS => op_readdir(vfs, hdr.nodeid, body, true, max_out_cap, resp_buf),
        FUSE_RELEASEDIR | FUSE_FLUSH | FUSE_FSYNC | FUSE_FSYNCDIR | FUSE_DESTROY => Ok(()),
        FUSE_STATFS => op_statfs(vfs, hdr.nodeid, resp_buf),
        FUSE_GETXATTR => op_getxattr(vfs, hdr.nodeid, body, resp_buf),
        FUSE_LISTXATTR => op_listxattr(vfs, hdr.nodeid, body, resp_buf),
        FUSE_ACCESS => op_access(vfs, hdr, body),
        FUSE_GETLK | FUSE_SETLK | FUSE_SETLKW | FUSE_LSEEK => Err(libc::ENOSYS),
        _ => Err(libc::ENOSYS),
    };

    match res {
        Ok(()) => RoReply::Ok,
        Err(errno) => RoReply::Errno(errno),
    }
}

fn op_batch_forget(vfs: &RoVfs, body: &[u8]) {
    let Ok(bf) = read_pod::<FuseBatchForgetIn>(body) else {
        return;
    };
    let item_sz = size_of::<FuseForgetOne>();
    let rest = body.get(size_of::<FuseBatchForgetIn>()..).unwrap_or(&[]);
    let max_items = rest.len() / item_sz;
    let count = (bf.count as usize).min(max_items);
    for i in 0..count {
        let start = i * item_sz;
        if let Ok(one) = read_pod::<FuseForgetOne>(&rest[start..start + item_sz]) {
            vfs.forget(one.nodeid, one.nlookup);
        }
    }
}

fn op_lookup(vfs: &RoVfs, parent: u64, body: &[u8], resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let (name, _) = parse_cstr(body)?;
    let (ino, attr) = vfs.lookup(parent, name).map_err(|e| e.to_errno())?;
    push_pod(resp_buf, &to_entry_out(ino, &attr));
    Ok(())
}

fn op_getattr(vfs: &RoVfs, ino: u64, resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let attr = vfs.getattr(ino).map_err(|e| e.to_errno())?;
    push_pod(resp_buf, &to_attr_out(&attr));
    Ok(())
}

fn op_readlink(vfs: &RoVfs, ino: u64, resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let target = vfs.readlink(ino).map_err(|e| e.to_errno())?;
    resp_buf.extend_from_slice(target.as_bytes());
    Ok(())
}

fn op_open(vfs: &RoVfs, ino: u64, body: &[u8], resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let open_in = read_pod::<FuseOpenIn>(body)?;
    if open_flags_are_writable(open_in.flags) {
        return Err(libc::EROFS);
    }
    let fh = vfs.open(ino).map_err(|e| e.to_errno())?;
    let open_flags = if (open_in.flags & (libc::O_DIRECT as u32)) != 0 {
        FOPEN_DIRECT_IO
    } else {
        FOPEN_KEEP_CACHE
    };
    push_pod(
        resp_buf,
        &FuseOpenOut {
            fh,
            open_flags,
            backing_id: 0,
        },
    );
    Ok(())
}

fn op_read(vfs: &RoVfs, body: &[u8], counters: &FuseCounters) -> Result<Vec<u8>, i32> {
    let rd_in = read_pod::<FuseReadIn>(body)?;
    let data = vfs
        .read(rd_in.fh, rd_in.offset, rd_in.size)
        .map_err(|e| e.to_errno())?;
    if !data.is_empty() {
        counters.add_read_bytes(data.len() as u64);
    }
    Ok(data)
}

fn op_release(vfs: &RoVfs, body: &[u8]) -> Result<(), i32> {
    let rel_in = read_pod::<FuseReleaseIn>(body)?;
    vfs.release(rel_in.fh);
    Ok(())
}

fn op_opendir(vfs: &RoVfs, ino: u64, resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let attr = vfs.getattr(ino).map_err(|e| e.to_errno())?;
    if attr.kind != RoFileKind::Directory {
        return Err(libc::ENOTDIR);
    }
    push_pod(
        resp_buf,
        &FuseOpenOut {
            fh: ino,
            open_flags: FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR,
            backing_id: 0,
        },
    );
    Ok(())
}

fn op_readdir(
    vfs: &RoVfs,
    dir_ino: u64,
    body: &[u8],
    plus: bool,
    max_out_cap: usize,
    resp_buf: &mut Vec<u8>,
) -> Result<(), i32> {
    let rd_in = read_pod::<FuseReadIn>(body)?;
    let max_out = (rd_in.size as usize).min(max_out_cap);
    if max_out == 0 {
        return Ok(());
    }

    if rd_in.offset == 0 {
        if !push_dirent(resp_buf, max_out, plus, dir_ino, 1, libc::DT_DIR as u32, ".", None) {
            return Ok(());
        }
    }
    if rd_in.offset <= 1 {
        if !push_dirent(resp_buf, max_out, plus, dir_ino, 2, libc::DT_DIR as u32, "..", None) {
            return Ok(());
        }
    }

    let vfs_offset = rd_in.offset.saturating_sub(2);
    let rem = max_out.saturating_sub(resp_buf.len());
    let min_entry_sz = if plus {
        size_of::<FuseDirentplus>() + 8
    } else {
        size_of::<FuseDirent>() + 8
    };
    if rem < min_entry_sz {
        return Ok(());
    }
    let max_entries = (rem / min_entry_sz).clamp(1, MAX_READDIR_BATCH);

    let entries = if plus {
        vfs.readdirplus(dir_ino, vfs_offset, max_entries)
    } else {
        vfs.readdir(dir_ino, vfs_offset, max_entries)
    }
    .map_err(|e| e.to_errno())?;

    for (idx, entry) in entries.iter().enumerate() {
        let fuse_off = entry.off.saturating_add(2);
        let typ = kind_to_dtype(entry.kind);
        let entry_out = if plus {
            entry.attr.as_ref().map(|a| to_entry_out(entry.ino, a))
        } else {
            None
        };
        if !push_dirent(
            resp_buf,
            max_out,
            plus,
            entry.ino,
            fuse_off,
            typ,
            &entry.name,
            entry_out,
        ) {
            if plus {
                // Release pre-incremented `readdirplus` lookup refs for entries not sent to kernel.
                for unsent in &entries[idx..] {
                    vfs.forget(unsent.ino, 1);
                }
            }
            break;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_dirent(
    resp_buf: &mut Vec<u8>,
    max_out: usize,
    plus: bool,
    ino: u64,
    off: u64,
    typ: u32,
    name: &str,
    entry_out: Option<FuseEntryOut>,
) -> bool {
    let name_bytes = name.as_bytes();
    let padded_name = dirent_align(name_bytes.len());
    let hdr_sz = if plus {
        size_of::<FuseDirentplus>()
    } else {
        size_of::<FuseDirent>()
    };
    let wire_sz = hdr_sz + padded_name;
    if resp_buf.len() + wire_sz > max_out {
        return false;
    }

    let dirent = FuseDirent {
        ino,
        off,
        namelen: name_bytes.len() as u32,
        typ,
    };
    if plus {
        let dp = FuseDirentplus {
            // Dot/dotdot pass nodeid = 0 so the kernel skips entry linking and nlookup bumps.
            entry_out: entry_out.unwrap_or_default(),
            dirent,
        };
        push_pod(resp_buf, &dp);
    } else {
        push_pod(resp_buf, &dirent);
    }
    resp_buf.extend_from_slice(name_bytes);
    let pad = padded_name - name_bytes.len();
    if pad > 0 {
        resp_buf.resize(resp_buf.len() + pad, 0);
    }
    true
}

fn op_statfs(vfs: &RoVfs, ino: u64, resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let sf = vfs.statfs(ino).map_err(|e| e.to_errno())?;
    push_pod(resp_buf, &to_kstatfs(sf));
    Ok(())
}

fn op_getxattr(vfs: &RoVfs, ino: u64, body: &[u8], resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let gx_in = read_pod::<FuseGetxattrIn>(body)?;
    let (name, _) = parse_cstr(&body[size_of::<FuseGetxattrIn>()..])?;

    if gx_in.size == 0 {
        let Some(sz) = vfs.getxattr_size(ino, name).map_err(|e| e.to_errno())? else {
            return Err(libc::ENODATA);
        };
        let sz_u32 = u32::try_from(sz).map_err(|_| libc::E2BIG)?;
        push_pod(
            resp_buf,
            &FuseGetxattrOut {
                size: sz_u32,
                padding: 0,
            },
        );
        return Ok(());
    }

    let Some(data) = vfs
        .getxattr(ino, name, gx_in.size as usize)
        .map_err(|e| e.to_errno())?
    else {
        return Err(libc::ENODATA);
    };
    if data.len() > gx_in.size as usize {
        return Err(libc::ERANGE);
    }
    resp_buf.extend_from_slice(&data);
    Ok(())
}

fn op_listxattr(vfs: &RoVfs, ino: u64, body: &[u8], resp_buf: &mut Vec<u8>) -> Result<(), i32> {
    let lx_in = read_pod::<FuseGetxattrIn>(body)?;
    let names = vfs.listxattr(ino).map_err(|e| e.to_errno())?;
    let total: usize = names.iter().map(|n| n.len() + 1).sum();

    if lx_in.size == 0 {
        let total_u32 = u32::try_from(total).map_err(|_| libc::E2BIG)?;
        push_pod(
            resp_buf,
            &FuseGetxattrOut {
                size: total_u32,
                padding: 0,
            },
        );
        return Ok(());
    }

    if total > lx_in.size as usize {
        return Err(libc::ERANGE);
    }
    for name in names {
        resp_buf.extend_from_slice(name.as_bytes());
        resp_buf.push(0);
    }
    Ok(())
}

fn op_access(vfs: &RoVfs, hdr: &FuseInHeader, body: &[u8]) -> Result<(), i32> {
    let acc_in = read_pod::<FuseAccessIn>(body)?;
    if (acc_in.mask & (libc::W_OK as u32)) != 0 {
        return Err(libc::EROFS);
    }
    vfs.access(hdr.nodeid, acc_in.mask, hdr.uid, hdr.gid)
        .map_err(|e| e.to_errno())
}

#[inline]
fn to_fuse_attr(a: &RoAttr) -> FuseAttr {
    FuseAttr {
        ino: a.ino,
        size: a.size,
        blocks: a.blocks,
        atime: a.atime.max(0) as u64,
        mtime: a.mtime.max(0) as u64,
        ctime: a.ctime.max(0) as u64,
        atimensec: a.atime_nsec,
        mtimensec: a.mtime_nsec,
        ctimensec: a.ctime_nsec,
        mode: a.mode,
        nlink: a.nlink.max(1),
        uid: a.uid,
        gid: a.gid,
        rdev: 0,
        blksize: a.blksize.max(4096),
        flags: 0,
    }
}

#[inline]
fn to_entry_out(ino: u64, a: &RoAttr) -> FuseEntryOut {
    FuseEntryOut {
        nodeid: ino,
        generation: RO_GENERATION,
        entry_valid: ENTRY_TTL.as_secs(),
        attr_valid: ATTR_TTL.as_secs(),
        entry_valid_nsec: 0,
        attr_valid_nsec: 0,
        attr: to_fuse_attr(a),
    }
}

#[inline]
fn to_attr_out(a: &RoAttr) -> FuseAttrOut {
    FuseAttrOut {
        attr_valid: ATTR_TTL.as_secs(),
        attr_valid_nsec: 0,
        dummy: 0,
        attr: to_fuse_attr(a),
    }
}

#[inline]
fn to_kstatfs(sf: RoStatFs) -> FuseKstatfs {
    FuseKstatfs {
        blocks: sf.blocks,
        bfree: sf.bfree,
        bavail: sf.bavail,
        files: sf.files,
        ffree: sf.ffree,
        bsize: sf.bsize.max(4096),
        namelen: if sf.namelen > 0 { sf.namelen } else { 255 },
        frsize: sf.frsize.max(4096),
        padding: 0,
        spare: [0; 6],
    }
}

#[inline]
fn kind_to_dtype(kind: RoFileKind) -> u32 {
    match kind {
        RoFileKind::Directory => libc::DT_DIR as u32,
        RoFileKind::RegularFile => libc::DT_REG as u32,
        RoFileKind::Symlink => libc::DT_LNK as u32,
        RoFileKind::Other => libc::DT_UNKNOWN as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use anymacfs_ro::{RoDiskSession, RoOpenOptions, RoVfsOptions};
    use serde::Deserialize;
    use sha2::{Digest, Sha256};

    use crate::fuse::session::{is_mountpoint_in_mountinfo, FUSE_OVER_IO_URING};

    #[derive(Debug, Deserialize)]
    struct GroundTruth {
        files: BTreeMap<String, GtFile>,
        #[serde(default)]
        xattrs: Option<GtXattrs>,
        #[serde(default)]
        symlinks: BTreeMap<String, String>,
        #[serde(default)]
        hardlinks: Vec<[String; 2]>,
    }

    #[derive(Debug, Deserialize)]
    struct GtFile {
        size: u64,
        sha256: String,
        #[serde(default)]
        slices_4k: BTreeMap<String, String>,
    }

    #[derive(Debug, Deserialize)]
    struct GtXattrs {
        path: String,
        entries: BTreeMap<String, GtXattrEntry>,
    }

    #[derive(Debug, Deserialize)]
    struct GtXattrEntry {
        size: usize,
        sha256: String,
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("resolve repo root")
    }

    fn fixture_path(rel: &str) -> PathBuf {
        repo_root().join(rel)
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex::encode(h.finalize())
    }

    fn sha256_file(path: &Path) -> std::io::Result<(u64, String)> {
        let mut f = File::open(path)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut total = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            total += n as u64;
        }
        Ok((total, hex::encode(h.finalize())))
    }

    fn can_mount_fuse() -> bool {
        if !Path::new("/dev/fuse").exists() {
            return false;
        }
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }
        for bin in ["fusermount3", "fusermount"] {
            if let Ok(out) = std::process::Command::new(bin).arg("-V").output() {
                if out.status.success() {
                    return true;
                }
            }
        }
        false
    }

    struct RoMountGuard {
        handle: Option<FuseSessionHandle>,
        mount_point: PathBuf,
    }

    impl RoMountGuard {
        async fn unmount(mut self) {
            if let Some(mut h) = self.handle.take() {
                h.unmount().await.expect("unmount read-only FUSE session");
            }
            let _ = fs::remove_dir(&self.mount_point);
            assert!(
                !is_mountpoint_in_mountinfo(&self.mount_point, true),
                "mountpoint {} still present in /proc/self/mountinfo after unmount",
                self.mount_point.display()
            );
        }
    }

    impl Drop for RoMountGuard {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let mp = self.mount_point.clone();
                let _ = std::thread::spawn(move || {
                    let _ = unmount_path(&mp);
                })
                .join();
                drop(handle);
            }
            let _ = fs::remove_dir(&self.mount_point);
        }
    }

    fn make_hdr(opcode: u32, nodeid: u64, unique: u64) -> FuseInHeader {
        FuseInHeader {
            len: size_of::<FuseInHeader>() as u32,
            opcode,
            unique,
            nodeid,
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            pid: std::process::id(),
            total_extlen: 0,
            padding: 0,
        }
    }

    #[test]
    fn negotiate_ro_init_disables_writeback_and_uring() {
        let over_uring_bit = (FUSE_OVER_IO_URING >> 32) as u32;
        let init_in = FuseInitIn {
            major: FUSE_KERNEL_VERSION,
            minor: FUSE_KERNEL_MINOR_VERSION,
            max_readahead: 16 * 1024 * 1024,
            flags: FUSE_ASYNC_READ
                | FUSE_PARALLEL_DIROPS
                | FUSE_DO_READDIRPLUS
                | FUSE_READDIRPLUS_AUTO
                | FUSE_MAX_PAGES
                | FUSE_CACHE_SYMLINKS
                | FUSE_ASYNC_DIO
                | FUSE_SPLICE_READ
                | FUSE_AUTO_INVAL_DATA
                | FUSE_WRITEBACK_CACHE
                | FUSE_NO_OPEN_SUPPORT
                | FUSE_NO_OPENDIR_SUPPORT
                | FUSE_INIT_EXT,
            flags2: over_uring_bit,
            unused: [0; 11],
        };

        let (out, caps) = negotiate_ro_init_with_limit(&init_in, 512).expect("negotiate");
        assert_eq!(out.major, FUSE_KERNEL_VERSION);
        assert_eq!(out.flags & FUSE_WRITEBACK_CACHE, 0);
        assert_eq!(out.flags & FUSE_NO_OPEN_SUPPORT, 0);
        assert_eq!(out.flags & FUSE_NO_OPENDIR_SUPPORT, 0);
        assert_eq!(out.flags2, 0);
        assert!(!caps.writeback_cache);
        assert!(!caps.io_uring_active);
        assert!(caps.async_read);
        assert!(caps.readdirplus);
        assert_eq!(out.max_readahead, FUSE_MAX_READAHEAD);
        assert_eq!(out.max_write, RO_FUSE_MAX_WRITE);
        assert_eq!(caps.max_write, RO_FUSE_MAX_WRITE);
        assert_eq!(out.max_pages, 512);
    }

    #[test]
    fn ro_ctx_pool_reuses_and_shrinks_oversized_resp_buf() {
        let pool = RoCtxPool::new();
        let mut ctx = pool.take();
        assert_eq!(ctx.req_buf.len(), RO_FUSE_REQ_BUF_SIZE);
        assert!(ctx.resp_buf.capacity() >= RO_FUSE_RESP_INIT_CAP);

        ctx.resp_buf.reserve(RO_FUSE_RESP_MAX_RETAIN_CAP * 2);
        assert!(ctx.resp_buf.capacity() > RO_FUSE_RESP_MAX_RETAIN_CAP);
        pool.put(ctx);

        let reused = pool.take();
        assert!(reused.resp_buf.is_empty());
        assert_eq!(reused.resp_buf.capacity(), RO_FUSE_RESP_INIT_CAP);

        let mut held = Vec::new();
        for _ in 0..(MAX_RO_FREE_CONTEXTS + 8) {
            held.push(pool.take());
        }
        for c in held {
            pool.put(c);
        }
        assert_eq!(
            pool.free.lock().unwrap().len(),
            MAX_RO_FREE_CONTEXTS
        );
    }

    #[test]
    fn negotiate_ro_init_rejects_wrong_major() {
        let init_in = FuseInitIn {
            major: FUSE_KERNEL_VERSION + 1,
            minor: FUSE_KERNEL_MINOR_VERSION,
            ..Default::default()
        };
        assert_eq!(negotiate_ro_init_with_limit(&init_in, 256).unwrap_err(), libc::EPROTO);
    }

    #[test]
    fn all_write_opcodes_return_erofs() {
        let img = fixture_path(".tmp/ro-smoke-test/fixtures/rich_apfs_plain.img");
        if !img.exists() {
            eprintln!("skipping: fixture missing at {}", img.display());
            return;
        }
        let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open apfs");
        let vfs = session.build_vfs(None, RoVfsOptions::default()).expect("build vfs");
        let counters = FuseCounters::new();
        let mut resp = Vec::new();

        let write_ops = [
            FUSE_CREATE,
            FUSE_MKDIR,
            FUSE_UNLINK,
            FUSE_RMDIR,
            FUSE_RENAME,
            FUSE_RENAME2,
            FUSE_WRITE,
            FUSE_SETATTR,
            FUSE_SYMLINK,
            FUSE_LINK,
            FUSE_MKNOD,
            FUSE_SETXATTR,
            FUSE_REMOVEXATTR,
            FUSE_FALLOCATE,
            FUSE_COPY_FILE_RANGE,
            FUSE_COPY_FILE_RANGE_64,
        ];

        for (i, &op) in write_ops.iter().enumerate() {
            let hdr = make_hdr(op, FUSE_ROOT_ID, (i + 1) as u64);
            match try_dispatch_ro_inline(&vfs, &hdr, &[], &counters) {
                Some(RoReply::Errno(e)) => assert_eq!(e, libc::EROFS, "inline opcode {op}"),
                other => panic!("expected inline EROFS for opcode {op}, got {:?}", other.is_some()),
            }
            match dispatch_ro_request(&vfs, &hdr, &[], &counters, 1024 * 1024, &mut resp) {
                RoReply::Errno(e) => assert_eq!(e, libc::EROFS, "dispatch opcode {op}"),
                _ => panic!("expected dispatch EROFS for opcode {op}"),
            }
        }
        assert_eq!(counters.snapshot().ops_total, (write_ops.len() * 2) as u64);
    }

    #[test]
    fn open_write_flags_return_erofs() {
        for flag in [
            libc::O_WRONLY as u32,
            libc::O_RDWR as u32,
            (libc::O_RDONLY | libc::O_TRUNC) as u32,
            (libc::O_RDONLY | libc::O_CREAT) as u32,
            (libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC) as u32,
        ] {
            assert!(open_flags_are_writable(flag), "flag {flag:#x} must be rejected");
        }
        assert!(!open_flags_are_writable(libc::O_RDONLY as u32));
        assert!(!open_flags_are_writable((libc::O_RDONLY | libc::O_DIRECT) as u32));
    }

    #[test]
    fn push_dirent_alignment_and_truncation() {
        let mut buf = Vec::new();
        assert!(push_dirent(
            &mut buf,
            1024,
            true,
            1,
            1,
            libc::DT_DIR as u32,
            ".",
            None
        ));
        assert_eq!(buf.len(), size_of::<FuseDirentplus>() + 8);
        let dp = read_pod::<FuseDirentplus>(&buf).unwrap();
        assert_eq!(dp.entry_out.nodeid, 0);
        assert_eq!(dp.dirent.off, 1);
        assert_eq!(dp.dirent.namelen, 1);

        let before = buf.len();
        assert!(!push_dirent(
            &mut buf,
            before + size_of::<FuseDirentplus>() + 4,
            true,
            2,
            2,
            libc::DT_REG as u32,
            "toolong",
            Some(FuseEntryOut {
                nodeid: 2,
                ..Default::default()
            })
        ));
        assert_eq!(buf.len(), before);
    }

    #[test]
    fn dispatch_ro_ops_over_apfs_fixture() {
        let img = fixture_path(".tmp/ro-smoke-test/fixtures/rich_apfs_plain.img");
        if !img.exists() {
            eprintln!("skipping: fixture missing at {}", img.display());
            return;
        }
        let session = RoDiskSession::open(&img, &RoOpenOptions::default()).expect("open apfs");
        let vfs = session
            .build_vfs(
                None,
                RoVfsOptions {
                    ignore_permissions: true,
                    puid: unsafe { libc::geteuid() },
                    pgid: unsafe { libc::getegid() },
                    max_open_handles: 0,
                },
            )
            .expect("build vfs");
        let counters = FuseCounters::new();
        let mut resp = Vec::new();

        // GETATTR root
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_GETATTR, FUSE_ROOT_ID, 1),
                &[],
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let root_attr = read_pod::<FuseAttrOut>(&resp).unwrap();
        assert_eq!(root_attr.attr.ino, FUSE_ROOT_ID);
        assert_ne!(root_attr.attr.mode & libc::S_IFDIR as u32, 0);

        // OPEN with write flags rejected inline
        let open_wr = FuseOpenIn {
            flags: libc::O_RDWR as u32,
            open_flags: 0,
        };
        assert!(matches!(
            try_dispatch_ro_inline(&vfs, &make_hdr(FUSE_OPEN, FUSE_ROOT_ID, 2), as_bytes(&open_wr), &counters),
            Some(RoReply::Errno(e)) if e == libc::EROFS
        ));

        // READDIRPLUS root includes dot/dotdot with nodeid == 0
        let rd_in = FuseReadIn {
            fh: FUSE_ROOT_ID,
            offset: 0,
            size: 64 * 1024,
            ..Default::default()
        };
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_READDIRPLUS, FUSE_ROOT_ID, 3),
                as_bytes(&rd_in),
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let dot = read_pod::<FuseDirentplus>(&resp).unwrap();
        assert_eq!(dot.entry_out.nodeid, 0);
        assert_eq!(dot.dirent.off, 1);

        // ACCESS with W_OK returns EROFS
        let acc = FuseAccessIn {
            mask: libc::W_OK as u32,
            padding: 0,
        };
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_ACCESS, FUSE_ROOT_ID, 4),
                as_bytes(&acc),
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Errno(e) if e == libc::EROFS
        ));

        // STATFS
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_STATFS, FUSE_ROOT_ID, 5),
                &[],
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let sf = read_pod::<FuseKstatfs>(&resp).unwrap();
        assert!(sf.blocks > 0);

        // LOOKUP -> OPEN -> READ -> RELEASE on sparse/xattr file
        let mut lookup_body = b"xattrs\0".to_vec();
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 6),
                &lookup_body,
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let xdir = read_pod::<FuseEntryOut>(&resp).unwrap();
        lookup_body = b"with_xattrs.txt\0".to_vec();
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_LOOKUP, xdir.nodeid, 7),
                &lookup_body,
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let xfile = read_pod::<FuseEntryOut>(&resp).unwrap();

        // LISTXATTR size query
        let lx_sz = FuseGetxattrIn { size: 0, padding: 0 };
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_LISTXATTR, xfile.nodeid, 8),
                as_bytes(&lx_sz),
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let lx_out = read_pod::<FuseGetxattrOut>(&resp).unwrap();
        assert!(lx_out.size > 0);

        // GETXATTR missing -> ENODATA
        let mut gx_body = as_bytes(&FuseGetxattrIn { size: 0, padding: 0 }).to_vec();
        gx_body.extend_from_slice(b"user.does_not_exist\0");
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_GETXATTR, xfile.nodeid, 9),
                &gx_body,
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Errno(e) if e == libc::ENODATA
        ));

        // GETXATTR small buffer -> ERANGE
        let mut gx_small = as_bytes(&FuseGetxattrIn { size: 4, padding: 0 }).to_vec();
        gx_small.extend_from_slice(b"user.anymacfs.large\0");
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_GETXATTR, xfile.nodeid, 10),
                &gx_small,
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Errno(e) if e == libc::ERANGE
        ));

        // OPEN (O_RDONLY) -> READ -> RELEASE
        let open_ro = FuseOpenIn {
            flags: libc::O_RDONLY as u32,
            open_flags: 0,
        };
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_OPEN, xfile.nodeid, 11),
                as_bytes(&open_ro),
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        let opened = read_pod::<FuseOpenOut>(&resp).unwrap();
        assert_eq!(opened.open_flags & FOPEN_KEEP_CACHE, FOPEN_KEEP_CACHE);
        let read_in = FuseReadIn {
            fh: opened.fh,
            offset: 0,
            size: 4096,
            ..Default::default()
        };
        match dispatch_ro_request(
            &vfs,
            &make_hdr(FUSE_READ, xfile.nodeid, 12),
            as_bytes(&read_in),
            &counters,
            1024 * 1024,
            &mut resp,
        ) {
            RoReply::Owned(data) => {
                assert_eq!(data.len(), 53);
                assert_eq!(counters.snapshot().read_bytes, 53);
            }
            _ => panic!("expected Owned read reply"),
        }
        let rel = FuseReleaseIn {
            fh: opened.fh,
            ..Default::default()
        };
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_RELEASE, xfile.nodeid, 13),
                as_bytes(&rel),
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::Ok
        ));
        assert_eq!(vfs.open_handle_count(), 0);

        // FORGET / BATCH_FORGET return NoReply
        let f_in = FuseForgetIn { nlookup: 1 };
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_FORGET, xfile.nodeid, 14),
                as_bytes(&f_in),
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::NoReply
        ));
        let mut bf_body = as_bytes(&FuseBatchForgetIn { count: 1, dummy: 0 }).to_vec();
        bf_body.extend_from_slice(as_bytes(&FuseForgetOne {
            nodeid: xdir.nodeid,
            nlookup: 1,
        }));
        assert!(matches!(
            dispatch_ro_request(
                &vfs,
                &make_hdr(FUSE_BATCH_FORGET, FUSE_ROOT_ID, 15),
                &bf_body,
                &counters,
                1024 * 1024,
                &mut resp
            ),
            RoReply::NoReply
        ));
    }

    fn verify_write_erofs(mp: &Path) {
        let probe_file = mp.join("should_fail_create.txt");
        assert_eq!(
            OpenOptions::new()
                .create(true)
                .write(true)
                .open(&probe_file)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EROFS)
        );
        assert_eq!(
            fs::create_dir(mp.join("should_fail_dir"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EROFS)
        );
        assert_eq!(
            std::os::unix::fs::symlink("x", mp.join("should_fail_sym"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EROFS)
        );
        if let Ok(mut entries) = fs::read_dir(mp) {
            if let Some(Ok(first)) = entries.next() {
                let p = first.path();
                if p.is_file() {
                    assert_eq!(
                        OpenOptions::new()
                            .write(true)
                            .open(&p)
                            .unwrap_err()
                            .raw_os_error(),
                        Some(libc::EROFS)
                    );
                    assert_eq!(
                        OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&p)
                            .unwrap_err()
                            .raw_os_error(),
                        Some(libc::EROFS)
                    );
                    assert_eq!(
                        std::os::unix::fs::OpenOptionsExt::custom_flags(
                            OpenOptions::new().read(true),
                            libc::O_TRUNC,
                        )
                        .open(&p)
                        .unwrap_err()
                        .raw_os_error(),
                        Some(libc::EROFS)
                    );
                    assert_eq!(
                        fs::remove_file(&p).unwrap_err().raw_os_error(),
                        Some(libc::EROFS)
                    );
                    assert_eq!(
                        fs::rename(&p, mp.join("renamed_fail"))
                            .unwrap_err()
                            .raw_os_error(),
                        Some(libc::EROFS)
                    );
                    // setxattr must also fail with EROFS
                    let c_path = CString::new(p.as_os_str().as_bytes()).unwrap();
                    let c_name = CString::new("user.anymacfs.ro_test").unwrap();
                    let val = b"nope";
                    let rc = unsafe {
                        libc::setxattr(
                            c_path.as_ptr(),
                            c_name.as_ptr(),
                            val.as_ptr().cast(),
                            val.len(),
                            0,
                        )
                    };
                    assert_eq!(rc, -1);
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::EROFS)
                    );
                }
            }
        }
    }

    fn verify_ground_truth_on_mount(
        mp: &Path,
        gt: &GroundTruth,
        check_xattrs: bool,
        is_hfs: bool,
    ) {
        for (rel, spec) in &gt.files {
            if is_hfs && (rel == "/clone_128m.bin" || rel == "/sparse_32m.bin") {
                // HFS+ does not support APFS clonefile or sparse files.
                continue;
            }
            if rel.starts_with("/compressed_zlib/") {
                // Absent on the Sequoia fixtures (same skip rule as anymacfs-ro).
                continue;
            }
            let full = mp.join(rel.trim_start_matches('/'));
            let (sz, digest) = sha256_file(&full)
                .unwrap_or_else(|e| panic!("failed reading {}: {e}", full.display()));
            assert_eq!(sz, spec.size, "size mismatch for {}", rel);
            assert_eq!(digest, spec.sha256, "sha256 mismatch for {}", rel);

            if !spec.slices_4k.is_empty() {
                let mut f = File::open(&full).unwrap();
                let mut buf = [0u8; 4096];
                for (off_str, expected_sha) in &spec.slices_4k {
                    let off: u64 = off_str.parse().unwrap();
                    f.seek(SeekFrom::Start(off)).unwrap();
                    f.read_exact(&mut buf).unwrap();
                    assert_eq!(
                        sha256_hex(&buf),
                        *expected_sha,
                        "4k slice mismatch for {} at {}",
                        rel,
                        off
                    );
                }
            }
        }

        for (rel, target) in &gt.symlinks {
            let full = mp.join(rel.trim_start_matches('/'));
            let actual = fs::read_link(&full)
                .unwrap_or_else(|e| panic!("read_link failed for {}: {e}", full.display()));
            assert_eq!(
                actual.as_os_str().to_string_lossy(),
                *target,
                "symlink mismatch for {}",
                rel
            );
        }

        for pair in &gt.hardlinks {
            use std::os::unix::fs::MetadataExt;
            let p0 = mp.join(pair[0].trim_start_matches('/'));
            let p1 = mp.join(pair[1].trim_start_matches('/'));
            assert_eq!(
                fs::metadata(&p0).unwrap().ino(),
                fs::metadata(&p1).unwrap().ino(),
                "hardlink inode mismatch for {:?}",
                pair
            );
            let (_, h0) = sha256_file(&p0).unwrap();
            let (_, h1) = sha256_file(&p1).unwrap();
            assert_eq!(h0, h1, "hardlink content mismatch for {:?}", pair);
        }

        if check_xattrs {
            if let Some(gt_x) = &gt.xattrs {
                let full = mp.join(gt_x.path.trim_start_matches('/'));
                let c_path = CString::new(full.as_os_str().as_bytes()).unwrap();
                let list_len = unsafe { libc::listxattr(c_path.as_ptr(), std::ptr::null_mut(), 0) };
                assert!(list_len >= 0, "listxattr failed: {}", std::io::Error::last_os_error());
                let mut list_buf = vec![0u8; list_len as usize];
                let got = unsafe {
                    libc::listxattr(
                        c_path.as_ptr(),
                        list_buf.as_mut_ptr().cast(),
                        list_buf.len(),
                    )
                };
                assert_eq!(got, list_len);
                let names: Vec<String> = list_buf
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();

                for (name, spec) in &gt_x.entries {
                    assert!(
                        names.iter().any(|n| n == name),
                        "xattr {name} missing from {:?}",
                        names
                    );
                    let c_name = CString::new(name.as_str()).unwrap();
                    let sz = unsafe {
                        libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0)
                    };
                    assert_eq!(sz as usize, spec.size, "xattr size mismatch for {name}");
                    let mut val_buf = vec![0u8; sz as usize];
                    let got_sz = unsafe {
                        libc::getxattr(
                            c_path.as_ptr(),
                            c_name.as_ptr(),
                            val_buf.as_mut_ptr().cast(),
                            val_buf.len(),
                        )
                    };
                    assert_eq!(got_sz, sz);
                    assert_eq!(sha256_hex(&val_buf), spec.sha256, "xattr sha mismatch for {name}");
                }
            }
        }
    }

    async fn mount_and_verify_fixture(
        test_name: &str,
        img_rel: &str,
        keyfile_rel: Option<&str>,
        check_xattrs: bool,
        is_hfs: bool,
    ) {
        if !can_mount_fuse() {
            eprintln!("skipping {test_name}: /dev/fuse or fusermount3 unavailable");
            return;
        }
        let img = fixture_path(img_rel);
        let gt_path = fixture_path(".tmp/ro-smoke-test/fixtures/ground_truth.json");
        if !img.exists() || !gt_path.exists() {
            eprintln!("skipping {test_name}: fixture missing ({})", img.display());
            return;
        }
        let gt: GroundTruth =
            serde_json::from_str(&fs::read_to_string(&gt_path).unwrap()).unwrap();

        let mut opts = RoOpenOptions::default();
        if let Some(kf) = keyfile_rel {
            let kf_path = fixture_path(kf);
            assert!(kf_path.exists(), "keyfile missing: {}", kf_path.display());
            opts.key_file = Some(kf_path);
        }

        let session = RoDiskSession::open(&img, &opts)
            .unwrap_or_else(|e| panic!("{test_name}: open failed: {e}"));
        let vfs = Arc::new(
            session
                .build_vfs(
                    None,
                    RoVfsOptions {
                        ignore_permissions: true,
                        puid: unsafe { libc::geteuid() },
                        pgid: unsafe { libc::getegid() },
                        max_open_handles: 0,
                    },
                )
                .unwrap_or_else(|e| panic!("{test_name}: build_vfs failed: {e}")),
        );

        let mp = fixture_path(&format!(".tmp/fuse-ro-tests/{test_name}"));
        let cfg = FuseMountConfig {
            mount_point: mp.clone(),
            read_only: false, // mount_and_serve_ro must force read_only = true
            ignore_permissions: true,
            puid: unsafe { libc::geteuid() },
            pgid: unsafe { libc::getegid() },
            worker_count: 8,
            fast_disk_bus: false,
            initial_ro_vol_ids: Default::default(),
        };
        let handle = mount_and_serve_ro(cfg, vfs, &[])
            .await
            .unwrap_or_else(|e| panic!("{test_name}: mount_and_serve_ro failed: {e}"));
        assert!(!handle.capabilities.writeback_cache);
        assert!(!handle.capabilities.io_uring_active);
        assert!(!handle.routed_volumes.is_empty());
        assert!(handle.routed_volumes.iter().all(|v| v.read_only));
        let guard = RoMountGuard {
            handle: Some(handle),
            mount_point: mp.clone(),
        };

        let mp_verify = mp.clone();
        tokio::task::spawn_blocking(move || {
            verify_ground_truth_on_mount(&mp_verify, &gt, check_xattrs, is_hfs);
            verify_write_erofs(&mp_verify);
        })
        .await
        .expect("verification task panicked");

        let stats = guard.handle.as_ref().unwrap().stats();
        assert!(stats.ops_total > 0, "expected ops_total > 0");
        assert!(stats.read_bytes > 0, "expected read_bytes > 0");
        assert_eq!(stats.write_bytes, 0, "expected write_bytes == 0");

        guard.unmount().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_fuse_rich_apfs_plain() {
        mount_and_verify_fixture(
            "rich_apfs_plain",
            ".tmp/ro-smoke-test/fixtures/rich_apfs_plain.img",
            None,
            true,
            false,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_fuse_rich_apfs_fv() {
        mount_and_verify_fixture(
            "rich_apfs_fv",
            ".tmp/ro-smoke-test/fixtures/rich_apfs_fv.img",
            Some(".tmp/test-disks/fv.keyfile"),
            true,
            false,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_fuse_rich_hfs_plain() {
        mount_and_verify_fixture(
            "rich_hfs_plain",
            ".tmp/ro-smoke-test/fixtures/rich_hfs_plain.img",
            None,
            true,
            true,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_fuse_apfs_snapshot_r3() {
        if !can_mount_fuse() {
            eprintln!("skipping live_fuse_apfs_snapshot_r3: /dev/fuse or fusermount3 unavailable");
            return;
        }
        let img = fixture_path(".tmp/verify-r3/disk_r3.img");
        if !img.exists() {
            eprintln!("skipping live_fuse_apfs_snapshot_r3: fixture missing");
            return;
        }
        let mut opts = RoOpenOptions::default();
        opts.snapshot = Some("r3_snap_1".to_string());
        let session = RoDiskSession::open(&img, &opts).expect("open r3 disk snapshot");
        let vfs = Arc::new(
            session
                .build_vfs(
                    None,
                    RoVfsOptions {
                        ignore_permissions: true,
                        puid: unsafe { libc::geteuid() },
                        pgid: unsafe { libc::getegid() },
                        max_open_handles: 0,
                    },
                )
                .expect("build snapshot vfs"),
        );

        let mp = fixture_path(".tmp/fuse-ro-tests/apfs_snapshot_r3");
        let cfg = FuseMountConfig {
            mount_point: mp.clone(),
            read_only: false,
            ignore_permissions: true,
            puid: unsafe { libc::geteuid() },
            pgid: unsafe { libc::getegid() },
            worker_count: 8,
            fast_disk_bus: false,
            initial_ro_vol_ids: Default::default(),
        };
        let handle = mount_and_serve_ro(cfg, vfs, &[])
            .await
            .expect("mount snapshot r3_snap_1");
        let guard = RoMountGuard {
            handle: Some(handle),
            mount_point: mp.clone(),
        };

        let mp_verify = mp.clone();
        tokio::task::spawn_blocking(move || {
            let entries: Vec<_> = fs::read_dir(&mp_verify)
                .expect("read_dir on snapshot mount")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect snapshot entries");
            assert!(!entries.is_empty(), "snapshot root must be readable and non-empty");
            verify_write_erofs(&mp_verify);
        })
        .await
        .expect("snapshot verify task panicked");

        let stats = guard.handle.as_ref().unwrap().stats();
        assert!(stats.ops_total > 0);
        assert_eq!(stats.write_bytes, 0);

        guard.unmount().await;
    }

    fn find_basesystem_dmg() -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(cache_dir) = std::env::var("CACHE_DIR") {
            if !cache_dir.trim().is_empty() {
                candidates.push(PathBuf::from(cache_dir).join("sequoia/BaseSystem.dmg"));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                candidates.push(PathBuf::from(home).join(".cache/anymacfs/sequoia/BaseSystem.dmg"));
            }
        }
        candidates.push(fixture_path(".tmp/cache-sudo/sequoia/BaseSystem.dmg"));
        candidates.push(fixture_path(".tmp/m1-cache/sequoia/BaseSystem.dmg"));
        candidates.into_iter().find(|p| p.is_file())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_fuse_basesystem_dmg() {
        if !can_mount_fuse() {
            eprintln!("skipping live_fuse_basesystem_dmg: /dev/fuse or fusermount3 unavailable");
            return;
        }
        let Some(dmg) = find_basesystem_dmg() else {
            eprintln!("skipping live_fuse_basesystem_dmg: no BaseSystem.dmg found");
            return;
        };
        let session = RoDiskSession::open(&dmg, &RoOpenOptions::default())
            .expect("open BaseSystem.dmg via atlas-dmg");
        assert!(session.is_dmg());
        let vfs = Arc::new(
            session
                .build_vfs(
                    None,
                    RoVfsOptions {
                        ignore_permissions: true,
                        puid: unsafe { libc::geteuid() },
                        pgid: unsafe { libc::getegid() },
                        max_open_handles: 0,
                    },
                )
                .expect("build DMG vfs"),
        );

        let mp = fixture_path(".tmp/fuse-ro-tests/basesystem_dmg");
        let cfg = FuseMountConfig {
            mount_point: mp.clone(),
            read_only: false,
            ignore_permissions: true,
            puid: unsafe { libc::geteuid() },
            pgid: unsafe { libc::getegid() },
            worker_count: 8,
            fast_disk_bus: false,
            initial_ro_vol_ids: Default::default(),
        };
        let handle = mount_and_serve_ro(cfg, vfs, &[])
            .await
            .expect("mount BaseSystem.dmg");
        let guard = RoMountGuard {
            handle: Some(handle),
            mount_point: mp.clone(),
        };

        let mp_verify = mp.clone();
        tokio::task::spawn_blocking(move || {
            let plist = fs::read(mp_verify.join("System/Library/CoreServices/SystemVersion.plist"))
                .expect("read SystemVersion.plist from DMG mount");
            assert!(
                plist.starts_with(b"<?xml") || plist.starts_with(b"bplist"),
                "unexpected plist header"
            );
            assert!(
                String::from_utf8_lossy(&plist).contains("15."),
                "expected macOS 15.x in SystemVersion.plist"
            );
            let mount_bin =
                fs::read(mp_verify.join("sbin/mount")).expect("read /sbin/mount from DMG mount");
            assert!(
                mount_bin.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]),
                "expected MH_MAGIC_64 for /sbin/mount"
            );
            verify_write_erofs(&mp_verify);
        })
        .await
        .expect("DMG FUSE verify task panicked");

        let stats = guard.handle.as_ref().unwrap().stats();
        assert!(stats.ops_total > 0);
        assert!(stats.read_bytes > 0);
        assert_eq!(stats.write_bytes, 0);

        guard.unmount().await;
    }

    /// Synthesizes a minimal valid 32 KiB HFS+ volume image (8 x 4096-byte blocks) purely in
    /// Rust so `RoVfs` unit tests never require `/dev/fuse` or external `.img` fixtures.
    fn build_minimal_hfsplus_image() -> Vec<u8> {
        const BS: usize = 4096;
        const TOTAL_BLOCKS: u32 = 8;
        const HFS_EPOCH: u32 = 2_082_844_800;

        let put16 = |b: &mut [u8], at: usize, v: u16| b[at..at + 2].copy_from_slice(&v.to_be_bytes());
        let put32 = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_be_bytes());
        let put64 = |b: &mut [u8], at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_be_bytes());

        let encode_node = |kind: u8, height: u8, records: &[&[u8]]| -> Vec<u8> {
            let mut node = vec![0u8; BS];
            node[8] = kind;
            node[9] = height;
            put16(&mut node, 10, records.len() as u16);
            let mut at = 14usize;
            for (i, rec) in records.iter().enumerate() {
                node[at..at + rec.len()].copy_from_slice(rec);
                put16(&mut node, BS - (i + 1) * 2, at as u16);
                at += rec.len();
            }
            put16(&mut node, BS - (records.len() + 1) * 2, at as u16);
            node
        };

        let encode_header_node =
            |depth: u16, root_node: u32, leaf_records: u32, first_leaf: u32, last_leaf: u32, max_key: u16, total_nodes: u32, free_nodes: u32, attrs: u32| -> Vec<u8> {
                let mut hdr = vec![0u8; 106];
                put16(&mut hdr, 0, depth);
                put32(&mut hdr, 2, root_node);
                put32(&mut hdr, 6, leaf_records);
                put32(&mut hdr, 10, first_leaf);
                put32(&mut hdr, 14, last_leaf);
                put16(&mut hdr, 18, BS as u16);
                put16(&mut hdr, 20, max_key);
                put32(&mut hdr, 22, total_nodes);
                put32(&mut hdr, 26, free_nodes);
                put32(&mut hdr, 38, attrs);
                let user = vec![0u8; 128];
                let map_len = BS - (14 + 106 + 128) - 8;
                let mut map = vec![0u8; map_len];
                for n in 0..(total_nodes - free_nodes) as usize {
                    map[n >> 3] |= 0x80 >> (n & 7);
                }
                encode_node(1, 0, &[&hdr, &user, &map])
            };

        let mut img = vec![0u8; BS * TOTAL_BLOCKS as usize];

        // Block 1: Allocation bitmap (blocks 0..5 and block 7 marked used).
        img[BS] = 0b1111_1001;

        // Block 2: Empty extents overflow B-tree (1 node).
        let ext_hdr = encode_header_node(0, 0, 0, 0, 0, 10, 1, 0, 0x2);
        img[2 * BS..3 * BS].copy_from_slice(&ext_hdr);

        // Blocks 3..5: Catalog B-tree (node 0 = header, node 1 = leaf with root folder + thread).
        let cat_hdr = encode_header_node(1, 1, 2, 1, 1, 516, 2, 0, 0x6);
        img[3 * BS..4 * BS].copy_from_slice(&cat_hdr);

        let name_units: [u16; 4] = [b'T' as u16, b'e' as u16, b's' as u16, b't' as u16];
        let cat_key = |parent: u32, units: &[u16]| -> Vec<u8> {
            let mut k = Vec::new();
            let klen = (6 + units.len() * 2) as u16;
            k.extend_from_slice(&klen.to_be_bytes());
            k.extend_from_slice(&parent.to_be_bytes());
            k.extend_from_slice(&(units.len() as u16).to_be_bytes());
            for &u in units {
                k.extend_from_slice(&u.to_be_bytes());
            }
            k
        };

        // Record 1: Root folder (parent=1, name="Test", folder_id=2, mode=0o040755).
        let mut r1 = cat_key(1, &name_units);
        let mut folder = vec![0u8; 88];
        put16(&mut folder, 0, 1); // kHFSPlusFolderRecord
        put32(&mut folder, 8, 2); // CNID 2 = root folder
        put32(&mut folder, 12, HFS_EPOCH + 1000);
        put32(&mut folder, 16, HFS_EPOCH + 1000);
        put32(&mut folder, 20, HFS_EPOCH + 1000);
        put32(&mut folder, 24, HFS_EPOCH + 1000);
        put16(&mut folder, 42, 0o040_755);
        r1.extend_from_slice(&folder);

        // Record 2: Root folder thread (parent=2, name="", points to parent=1, name="Test").
        let mut r2 = cat_key(2, &[]);
        r2.extend_from_slice(&3u16.to_be_bytes()); // kHFSPlusFolderThreadRecord
        r2.extend_from_slice(&[0, 0]);
        r2.extend_from_slice(&1u32.to_be_bytes());
        r2.extend_from_slice(&(name_units.len() as u16).to_be_bytes());
        for &u in &name_units {
            r2.extend_from_slice(&u.to_be_bytes());
        }

        let cat_leaf = encode_node(0xFF, 1, &[&r1, &r2]);
        img[4 * BS..5 * BS].copy_from_slice(&cat_leaf);

        // Volume Header at byte 1024 and Alternate Volume Header at len - 1024.
        let mut vh = vec![0u8; 512];
        vh[0..2].copy_from_slice(b"H+");
        put16(&mut vh, 2, 4); // version
        put32(&mut vh, 4, 1 << 8); // kHFSVolumeUnmountedBit
        put32(&mut vh, 8, 0x382E_3000); // lastMountedVersion
        put32(&mut vh, 16, HFS_EPOCH + 500);
        put32(&mut vh, 20, HFS_EPOCH + 1000);
        put32(&mut vh, 40, BS as u32);
        put32(&mut vh, 44, TOTAL_BLOCKS);
        put32(&mut vh, 48, 2); // freeBlocks
        put32(&mut vh, 52, 5); // nextAllocation
        put32(&mut vh, 56, BS as u32);
        put32(&mut vh, 60, BS as u32);
        put32(&mut vh, 64, 16); // nextCatalogID
        put32(&mut vh, 68, 1); // writeCount

        let put_fork = |vh: &mut [u8], at: usize, logical: u64, start: u32, blocks: u32| {
            put64(vh, at, logical);
            put32(vh, at + 12, blocks);
            put32(vh, at + 16, start);
            put32(vh, at + 20, blocks);
        };
        put_fork(&mut vh, 112, BS as u64, 1, 1); // allocationFile
        put_fork(&mut vh, 192, BS as u64, 2, 1); // extentsFile
        put_fork(&mut vh, 272, (2 * BS) as u64, 3, 2); // catalogFile

        img[1024..1536].copy_from_slice(&vh);
        let len = img.len();
        img[len - 1024..len - 512].copy_from_slice(&vh);
        img
    }

    fn build_fixtureless_ro_vfs(tag: &str) -> (RoVfs, PathBuf) {
        let dir = repo_root().join(".tmp").join(format!(
            "fuse_ro_unit_{tag}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let img_path = dir.join("tiny_hfsplus.img");
        fs::write(&img_path, build_minimal_hfsplus_image()).unwrap();
        let session = RoDiskSession::open(&img_path, &RoOpenOptions::default())
            .expect("open synthesized HFS+ image");
        let vfs = session
            .build_vfs(
                None,
                RoVfsOptions {
                    ignore_permissions: true,
                    puid: unsafe { libc::geteuid() },
                    pgid: unsafe { libc::getegid() },
                    max_open_handles: 0,
                },
            )
            .expect("build RoVfs from synthesized HFS+ image");
        (vfs, dir)
    }

    #[test]
    fn op_access_w_ok_returns_erofs_without_fixtures() {
        let (vfs, tmp_dir) = build_fixtureless_ro_vfs("access");
        let counters = FuseCounters::new();
        let mut resp = Vec::new();

        // W_OK alone and combined with R_OK/X_OK must return EROFS.
        for mask in [
            libc::W_OK as u32,
            (libc::R_OK | libc::W_OK) as u32,
            (libc::R_OK | libc::W_OK | libc::X_OK) as u32,
        ] {
            let acc = FuseAccessIn { mask, padding: 0 };
            let hdr = make_hdr(FUSE_ACCESS, FUSE_ROOT_ID, 1);
            assert_eq!(
                op_access(&vfs, &hdr, as_bytes(&acc)),
                Err(libc::EROFS),
                "op_access mask={mask:#x} must return EROFS"
            );
            assert!(matches!(
                dispatch_ro_request(&vfs, &hdr, as_bytes(&acc), &counters, 64 * 1024, &mut resp),
                RoReply::Errno(e) if e == libc::EROFS
            ));
        }

        // Read/execute/existence checks on root succeed.
        for mask in [libc::F_OK as u32, libc::R_OK as u32, (libc::R_OK | libc::X_OK) as u32] {
            let acc = FuseAccessIn { mask, padding: 0 };
            let hdr = make_hdr(FUSE_ACCESS, FUSE_ROOT_ID, 2);
            assert_eq!(op_access(&vfs, &hdr, as_bytes(&acc)), Ok(()));
        }

        // Truncated FuseAccessIn body returns EINVAL.
        let hdr = make_hdr(FUSE_ACCESS, FUSE_ROOT_ID, 3);
        assert_eq!(op_access(&vfs, &hdr, &[0u8; 2]), Err(libc::EINVAL));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn fuse_batch_forget_dispatch_inline_and_blocking_without_fixtures() {
        let (vfs, tmp_dir) = build_fixtureless_ro_vfs("batch_forget");
        let counters = FuseCounters::new();
        let mut resp = Vec::new();

        // Build valid FUSE_BATCH_FORGET payload with 3 entries.
        let mut body = as_bytes(&FuseBatchForgetIn { count: 3, dummy: 0 }).to_vec();
        for (nodeid, nlookup) in [(100u64, 1u64), (200, 2), (1u64 << 63, 5)] {
            body.extend_from_slice(as_bytes(&FuseForgetOne { nodeid, nlookup }));
        }

        // 1. Inline fast-path dispatch returns NoReply and increments ops counter.
        let hdr = make_hdr(FUSE_BATCH_FORGET, 0, 10);
        assert!(matches!(
            try_dispatch_ro_inline(&vfs, &hdr, &body, &counters),
            Some(RoReply::NoReply)
        ));
        assert_eq!(counters.snapshot().ops_total, 1);

        // 2. Full dispatch_ro_request also returns NoReply and increments ops counter.
        assert!(matches!(
            dispatch_ro_request(&vfs, &hdr, &body, &counters, 64 * 1024, &mut resp),
            RoReply::NoReply
        ));
        assert_eq!(counters.snapshot().ops_total, 2);

        // 3. Oversized count exceeding payload length is safely clamped (no panic/OOB).
        let mut over_body = as_bytes(&FuseBatchForgetIn {
            count: 1000,
            dummy: 0,
        })
        .to_vec();
        over_body.extend_from_slice(as_bytes(&FuseForgetOne {
            nodeid: 999,
            nlookup: 1,
        }));
        assert!(matches!(
            try_dispatch_ro_inline(&vfs, &hdr, &over_body, &counters),
            Some(RoReply::NoReply)
        ));

        // 4. Truncated body (< size_of::<FuseBatchForgetIn>()) returns NoReply safely.
        assert!(matches!(
            dispatch_ro_request(&vfs, &hdr, &[0u8; 3], &counters, 64 * 1024, &mut resp),
            RoReply::NoReply
        ));
        assert_eq!(counters.snapshot().ops_total, 4);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn ro_ctx_pool_evicts_excess_contexts_above_24_cap() {
        assert_eq!(MAX_RO_FREE_CONTEXTS, 24);
        let pool = RoCtxPool::new();

        // Allocate 30 distinct contexts with tag bytes in req_buf[0] so we can observe exact eviction.
        let mut ctxs: Vec<RoReqCtx> = (0..30u8)
            .map(|i| {
                let mut c = pool.take();
                c.req_buf[0] = i;
                c.resp_buf.extend_from_slice(&[i; 32]);
                c
            })
            .collect();

        // Return first 24 -> all 24 are retained.
        for c in ctxs.drain(..24) {
            pool.put(c);
        }
        assert_eq!(pool.free.lock().unwrap().len(), 24);

        // Return 6 more (tags 24..30) -> all 6 must be evicted, pool size stays capped at 24.
        for c in ctxs {
            pool.put(c);
        }
        assert_eq!(pool.free.lock().unwrap().len(), 24);

        // Draining the pool yields tags 23 down to 0 (LIFO) with cleared resp_bufs; none of 24..30.
        let mut seen = Vec::new();
        for _ in 0..24 {
            let c = pool.take();
            assert!(c.resp_buf.is_empty());
            assert_eq!(c.req_buf.len(), RO_FUSE_REQ_BUF_SIZE);
            seen.push(c.req_buf[0]);
        }
        assert_eq!(pool.free.lock().unwrap().len(), 0);
        let expected: Vec<u8> = (0..24u8).rev().collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn op_readdir_plus_truncation_cleanly_forgets_unsent_entries() {
        let (vfs, tmp_dir) = build_fixtureless_ro_vfs("readdirplus_trunc");
        let mut resp = Vec::new();
        // Provide a buffer too small to fit entries beyond `.` and `..` in READDIRPLUS mode.
        let tiny_size = (size_of::<FuseDirentplus>() + 8) * 2 + 4;
        let rd_in = FuseReadIn {
            fh: 0,
            offset: 0,
            size: tiny_size as u32,
            ..Default::default()
        };
        let res = op_readdir(
            &vfs,
            FUSE_ROOT_ID,
            as_bytes(&rd_in),
            true,
            64 * 1024,
            &mut resp,
        );
        assert!(res.is_ok());
        assert!(resp.len() <= tiny_size);
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
