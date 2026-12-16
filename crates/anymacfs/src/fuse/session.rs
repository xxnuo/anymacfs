use std::ffi::CString;
use std::fs;
use std::io::{IoSlice, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anymacfs_proto::control::MountedVolume;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

use crate::fuse::fs::{
    as_bytes, read_pod, AnymacFs, FuseInHeader, FuseInitIn, FuseOutHeader, FuseReply,
    FUSE_DEV_BUF_SIZE, FUSE_INIT,
};
use crate::fuse::{
    FuseCapabilitiesInfo, FuseCounters, FuseError, FuseMountConfig, FuseStatsSnapshot,
    MountedVolumeRoute,
};
use crate::net::pool::AgentPool;

const FUSE_DEV_IOC_MAGIC: u32 = 229;

/// Wrapper around a `/dev/fuse` file descriptor so it can be wrapped in `AsyncFd`.
struct FuseDevFd {
    fd: OwnedFd,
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
    _master_fd: Option<Arc<AsyncFd<FuseDevFd>>>,
    unmounted: bool,
}

#[allow(dead_code)]
impl FuseSessionHandle {
    pub fn counters(&self) -> &Arc<FuseCounters> {
        &self.counters
    }

    pub fn stats(&self) -> FuseStatsSnapshot {
        self.counters.snapshot()
    }

    pub fn set_shutting_down(&self, val: bool) {
        self.shutting_down.store(val, Ordering::Release);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Cleanly unmounts the FUSE filesystem (`umount2` -> retries -> `fusermount3 -uz` fallback)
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

        // Give workers a brief window to observe ENODEV/stop after unmount.
        let drain_deadline = Duration::from_secs(3);
        let workers = std::mem::take(&mut self.workers);
        let join_fut = async {
            for handle in workers {
                let _ = handle.await;
            }
        };
        if tokio::time::timeout(drain_deadline, join_fut).await.is_err() {
            warn!(
                mount_point = %self.mount_point.display(),
                "timed out waiting for FUSE worker tasks after unmount"
            );
        }

        self._master_fd = None;
        self.unmounted = true;
        unmount_res
    }
}

impl Drop for FuseSessionHandle {
    fn drop(&mut self) {
        if !self.unmounted {
            self.shutting_down.store(true, Ordering::Release);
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

/// Unmounts `mount_point` cleanly using `umount2(2)` with short retries, falling back to
/// `fusermount3 -uz` / `umount -l` if still busy.
pub fn unmount_path(mount_point: &Path) -> Result<(), FuseError> {
    if !is_mountpoint_in_mountinfo(mount_point, false) {
        // Check lstat for ENOTCONN even if not listed cleanly.
        if let Some(c_path) = path_to_cstring(mount_point) {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut st) };
            if rc == 0 {
                return Ok(());
            }
        } else {
            return Ok(());
        }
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
                return Ok(());
            }
            Some(libc::EBUSY) if attempt < 4 => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Some(libc::EPERM) => break,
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

fn lazy_unmount_fallback(mount_point: &Path) -> Result<(), FuseError> {
    if let Ok(out) = Command::new("fusermount3")
        .arg("-uz")
        .arg(mount_point)
        .output()
    {
        if out.status.success() {
            debug!(mount_point = %mount_point.display(), "fusermount3 -uz succeeded");
            return Ok(());
        }
        debug!(
            mount_point = %mount_point.display(),
            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
            "fusermount3 -uz returned non-zero, trying umount -l"
        );
    }

    match Command::new("umount").arg("-l").arg(mount_point).output() {
        Ok(out) if out.status.success() => {
            debug!(mount_point = %mount_point.display(), "umount -l succeeded");
            Ok(())
        }
        Ok(out) => Err(FuseError::UnmountFailed {
            path: mount_point.to_path_buf(),
            reason: format!(
                "umount -l failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }),
        Err(e) => Err(FuseError::UnmountFailed {
            path: mount_point.to_path_buf(),
            reason: format!("neither fusermount3 nor umount could be executed: {e}"),
        }),
    }
}

/// Mounts the pure-Rust `/dev/fuse` filesystem at `cfg.mount_point`, performs `FUSE_INIT`
/// negotiation, and spawns concurrent worker tasks dispatching requests to `AnymacFs`.
pub async fn mount_and_serve(
    cfg: FuseMountConfig,
    pool: Arc<AgentPool>,
    volumes: &[MountedVolume],
) -> Result<FuseSessionHandle, FuseError> {
    let mp_for_heal = cfg.mount_point.clone();
    tokio::task::spawn_blocking(move || heal_stale_mount(&mp_for_heal))
        .await
        .map_err(|e| FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!("stale-mount heal task panicked: {e}"),
        })??;

    let counters = Arc::new(FuseCounters::new());
    let shutting_down = Arc::new(AtomicBool::new(false));
    let fs = Arc::new(AnymacFs::new(
        pool,
        cfg.clone(),
        volumes,
        Arc::clone(&counters),
        Arc::clone(&shutting_down),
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
    let (fuse_fd, capabilities) = tokio::task::spawn_blocking(move || {
        perform_fuse_init(&fuse_fd, &fs_init, &mp_init).map(|caps| (fuse_fd, caps))
    })
    .await
    .map_err(|e| FuseError::InitFailed(format!("FUSE_INIT task panicked: {e}")))??;

    // Set O_NONBLOCK for async Tokio epoll workers.
    set_nonblocking(fuse_fd.as_raw_fd())?;
    let master_raw = fuse_fd.as_raw_fd();
    let master_async = Arc::new(
        unsafe { AsyncFd::register_with_interest(FuseDevFd { fd: fuse_fd }, Interest::READABLE) }
            .map_err(|e| FuseError::Io(e.into()))?,
    );

    let (stop_tx, stop_rx) = watch::channel(false);
    let worker_count = cfg.effective_workers();
    let mut workers = Vec::with_capacity(worker_count);

    for worker_id in 0..worker_count {
        let dev_async = if worker_id == 0 {
            Arc::clone(&master_async)
        } else {
            match try_clone_fuse_dev(master_raw) {
                Ok(cloned_fd) => {
                    set_nonblocking(cloned_fd.as_raw_fd())?;
                    Arc::new(
                        unsafe {
                            AsyncFd::register_with_interest(
                                FuseDevFd { fd: cloned_fd },
                                Interest::READABLE,
                            )
                        }
                        .map_err(|e| FuseError::Io(e.into()))?,
                    )
                }
                Err(e) => {
                    trace!(
                        worker_id,
                        error = %e,
                        "FUSE_DEV_IOC_CLONE unavailable; sharing /dev/fuse AsyncFd"
                    );
                    Arc::clone(&master_async)
                }
            }
        };

        let fs_w = Arc::clone(&fs);
        let stop_w = stop_rx.clone();
        workers.push(tokio::spawn(async move {
            fuse_worker_loop(worker_id, dev_async, fs_w, stop_w).await;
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

    Ok(FuseSessionHandle {
        mount_point: cfg.mount_point,
        io_uring_active: false,
        capabilities,
        routed_volumes,
        counters,
        shutting_down,
        stop_tx,
        workers,
        _master_fd: Some(master_async),
        unmounted: false,
    })
}

fn open_and_mount_fuse(cfg: &FuseMountConfig) -> Result<OwnedFd, FuseError> {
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

    let mut opts = format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,allow_other,max_read=1048576",
        owned.as_raw_fd()
    );
    if !cfg.ignore_permissions {
        opts.push_str(",default_permissions");
    }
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
            "direct mount(2) returned EPERM/EACCES; falling back to fusermount3"
        );
        return mount_via_fusermount3(cfg);
    }

    Err(FuseError::MountFailed {
        path: cfg.mount_point.clone(),
        reason: format!("mount(2) failed: {err}"),
    })
}

fn mount_via_fusermount3(cfg: &FuseMountConfig) -> Result<OwnedFd, FuseError> {
    let mut sv = [-1i32; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        return Err(FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!(
                "socketpair for fusermount3 failed: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    let parent_sock = unsafe { OwnedFd::from_raw_fd(sv[0]) };
    let child_sock = unsafe { OwnedFd::from_raw_fd(sv[1]) };

    // Parent end gets FD_CLOEXEC; child end must remain open across exec for _FUSE_COMMFD.
    unsafe {
        libc::fcntl(parent_sock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(child_sock.as_raw_fd(), libc::F_SETFD, 0);
    }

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

    let try_spawn = |opts: &[String]| -> Result<OwnedFd, FuseError> {
        let mut child = Command::new("fusermount3")
            .arg("-o")
            .arg(opts.join(","))
            .arg("--")
            .arg(&cfg.mount_point)
            .env("_FUSE_COMMFD", child_sock.as_raw_fd().to_string())
            .spawn()
            .map_err(|e| FuseError::MountFailed {
                path: cfg.mount_point.clone(),
                reason: format!("failed to spawn fusermount3: {e}"),
            })?;

        let fd = recv_fd_from_unix_socket(parent_sock.as_raw_fd()).map_err(|e| {
            let _ = child.wait();
            FuseError::MountFailed {
                path: cfg.mount_point.clone(),
                reason: format!("failed to receive /dev/fuse fd from fusermount3: {e}"),
            }
        })?;

        let status = child.wait().map_err(|e| FuseError::MountFailed {
            path: cfg.mount_point.clone(),
            reason: format!("waiting on fusermount3 failed: {e}"),
        })?;
        if !status.success() {
            return Err(FuseError::MountFailed {
                path: cfg.mount_point.clone(),
                reason: format!("fusermount3 exited with status {status}"),
            });
        }
        Ok(fd)
    };

    match try_spawn(&with_allow_other) {
        Ok(fd) => Ok(fd),
        Err(first_err) => {
            warn!(
                mount_point = %cfg.mount_point.display(),
                error = %first_err,
                "fusermount3 with allow_other failed; retrying without allow_other"
            );
            // Need a fresh socketpair for the retry.
            drop(parent_sock);
            drop(child_sock);
            let mut sv2 = [-1i32; 2];
            if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv2.as_mut_ptr()) }
                != 0
            {
                return Err(first_err);
            }
            let p2 = unsafe { OwnedFd::from_raw_fd(sv2[0]) };
            let c2 = unsafe { OwnedFd::from_raw_fd(sv2[1]) };
            unsafe {
                libc::fcntl(p2.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(c2.as_raw_fd(), libc::F_SETFD, 0);
            }
            let mut child = Command::new("fusermount3")
                .arg("-o")
                .arg(base_opts.join(","))
                .arg("--")
                .arg(&cfg.mount_point)
                .env("_FUSE_COMMFD", c2.as_raw_fd().to_string())
                .spawn()
                .map_err(|e| FuseError::MountFailed {
                    path: cfg.mount_point.clone(),
                    reason: format!("failed to spawn fusermount3 fallback: {e}"),
                })?;
            let fd = recv_fd_from_unix_socket(p2.as_raw_fd()).map_err(|e| {
                let _ = child.wait();
                FuseError::MountFailed {
                    path: cfg.mount_point.clone(),
                    reason: format!("fusermount3 fallback fd receive failed: {e}"),
                }
            })?;
            let status = child.wait().map_err(|e| FuseError::MountFailed {
                path: cfg.mount_point.clone(),
                reason: format!("waiting on fusermount3 fallback failed: {e}"),
            })?;
            if !status.success() {
                return Err(first_err);
            }
            Ok(fd)
        }
    }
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
        "no SCM_RIGHTS fd received from fusermount3",
    ))
}

fn perform_fuse_init(
    fuse_fd: &OwnedFd,
    fs: &AnymacFs,
    mount_point: &Path,
) -> Result<FuseCapabilitiesInfo, FuseError> {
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

    match fs.negotiate_init(&init_in) {
        Ok((init_out, caps)) => {
            write_fuse_reply_sync(fuse_fd.as_raw_fd(), hdr.unique, 0, as_bytes(&init_out))
                .map_err(|e| FuseError::InitFailed(format!("writing FUSE_INIT reply failed: {e}")))?;
            Ok(caps)
        }
        Err(errno) => {
            let _ = write_fuse_reply_sync(fuse_fd.as_raw_fd(), hdr.unique, -errno, &[]);
            Err(FuseError::InitFailed(format!(
                "kernel FUSE version {}.{} incompatible (errno={errno})",
                init_in.major, init_in.minor
            )))
        }
    }
}

fn try_clone_fuse_dev(master_raw: RawFd) -> Result<OwnedFd, std::io::Error> {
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

fn set_nonblocking(fd: RawFd) -> Result<(), std::io::Error> {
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
) {
    let mut req_buf = vec![0u8; FUSE_DEV_BUF_SIZE];
    let mut resp_buf = Vec::with_capacity(FUSE_DEV_BUF_SIZE);
    let mut rpc_scratch = Vec::with_capacity(FUSE_DEV_BUF_SIZE);

    loop {
        let n = loop {
            let mut guard = tokio::select! {
                res = dev.readable() => match res {
                    Ok(g) => g,
                    Err(e) => {
                        debug!(worker_id, error = %e, "AsyncFd readable failed; exiting FUSE worker");
                        return;
                    }
                },
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        return;
                    }
                    continue;
                }
            };

            let rc = unsafe {
                libc::read(
                    dev.get_ref().as_raw_fd(),
                    req_buf.as_mut_ptr().cast(),
                    req_buf.len(),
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

        if n < std::mem::size_of::<FuseInHeader>() {
            continue;
        }
        let Ok(hdr) = read_pod::<FuseInHeader>(&req_buf[..n]) else {
            continue;
        };
        let hdr_len = std::mem::size_of::<FuseInHeader>();
        let end = (hdr.len as usize).min(n);
        let body = if end > hdr_len {
            &req_buf[hdr_len..end]
        } else {
            &[]
        };

        let reply = fs
            .dispatch(&hdr, body, &mut resp_buf, &mut rpc_scratch)
            .await;

        let write_res = match reply {
            FuseReply::NoReply => continue,
            FuseReply::Ok => {
                write_fuse_reply_sync(dev.get_ref().as_raw_fd(), hdr.unique, 0, &resp_buf)
            }
            FuseReply::Errno(errno) => {
                write_fuse_reply_sync(dev.get_ref().as_raw_fd(), hdr.unique, -errno, &[])
            }
        };

        if let Err(e) = write_res {
            match e.raw_os_error() {
                // Kernel cancels interrupted requests with ENOENT on reply write.
                Some(libc::ENOENT) => continue,
                Some(libc::ENODEV) | Some(libc::EBADF) | Some(libc::ECONNABORTED) => return,
                _ => {
                    debug!(worker_id, unique = hdr.unique, opcode = hdr.opcode, error = %e, "write reply to /dev/fuse failed");
                }
            }
        }
    }
}

fn write_fuse_reply_sync(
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

fn path_to_cstring(p: &Path) -> Option<CString> {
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
    let s = abs.to_string_lossy();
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
