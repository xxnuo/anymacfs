use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};

use anymacfs_proto::fs::{
    proto_to_darwin_rename_flags, proto_to_darwin_xattr_flags, CopyFileRangeReq,
    CopyFileRangeResp, DirEntryPlus, FallocateReq, FileKind, FlushReq, FsyncReq, GetattrReq,
    GetxattrReq, GetxattrResp, LinkReq, ListxattrReq, ListxattrResp, LookupReq, MkdirReq,
    MknodReq, NodeTarget, OpenReq, OpenResp, OpendirResp, PathTarget, ReadReq, ReaddirPlusReq,
    ReaddirPlusResp, ReadlinkResp, ReleaseReq, ReleasedirReq, RemovexattrReq, RenameReq,
    SetattrReq, SetxattrReq, StatAttr, StatFsInfo, StatfsReq, SymlinkReq, WriteHeader, WriteResp,
    PROTO_FALLOC_DEFAULT, PROTO_FALLOC_KEEP_SIZE, PROTO_O_ACCMODE, PROTO_O_APPEND, PROTO_O_CREAT,
    PROTO_O_EXCL, PROTO_O_RDONLY, PROTO_O_TRUNC, PROTO_O_WRONLY, SETATTR_ATIME, SETATTR_ATIME_NOW,
    SETATTR_GID, SETATTR_MODE, SETATTR_MTIME, SETATTR_MTIME_NOW, SETATTR_SIZE, SETATTR_UID,
};
#[cfg(target_os = "macos")]
use anymacfs_proto::fs::{SETATTR_CRTIME, SETATTR_FLAGS};
#[cfg(not(target_os = "macos"))]
use anymacfs_proto::fs::{
    PROTO_O_DIRECTORY, PROTO_O_NOFOLLOW, PROTO_O_NONBLOCK, PROTO_O_RDWR, PROTO_O_SYNC,
};
#[cfg(any(not(target_os = "macos"), test))]
use anymacfs_proto::fs::{
    PROTO_RENAME_EXCHANGE, PROTO_RENAME_NOREPLACE, PROTO_XATTR_CREATE, PROTO_XATTR_REPLACE,
};
use anymacfs_proto::{
    BatchCreateWriteCloseItem, BatchCreateWriteCloseReq, BatchCreateWriteCloseResp,
    BatchCreateWriteCloseResult, BatchOpendirItem, BatchOpendirReq, BatchOpendirResp,
    BatchReleaseReq, BatchReleaseResp, BatchUnlinkReq, BatchUnlinkResp, BatchWriteCloseReq,
    BatchWriteCloseResp, WriteCloseHeader, WriteCloseResp, MAX_PAYLOAD_LEN, STATELESS_EOF_DH_FLAG,
    WRITE_CLOSE_DATASYNC, WRITE_CLOSE_FSYNC, WRITE_CLOSE_HAS_DATA, WRITE_CLOSE_SET_MTIME,
};

use crate::diskutil::MountRegistry;
use crate::fd_pool::{
    guest_fullfsync_enabled, guest_nocache_enabled, last_os_errno_linux, os_errno_to_linux,
    sync_raw_fd_mode, CachedPathFd, FdPool, OpenFile, PooledBuf, SyncMode, WorkerPool, BUFFER_SIZE,
    BULK_IO_MIN_OP_BYTES, RELEASE_NOCACHE_THRESHOLD,
};

const COPY_FILE_RANGE_FALLBACK_MAX: u64 = 16 * 1024 * 1024;
#[cfg(target_os = "macos")]
const GETATTRLISTBULK_BUF_BYTES: usize = 128 * 1024;
#[cfg(target_os = "macos")]
static CLONE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct VolumeRoot {
    pub path: PathBuf,
    pub read_only: bool,
}

/// Result buffer for `OP_READ` enabling zero-copy pooled response framing.
pub enum ReadData {
    Pooled { buf: PooledBuf, len: usize },
    Heap(Vec<u8>),
}

impl ReadData {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Pooled { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

/// Guest data-plane filesystem engine backing all `0x20..=0x4B` opcodes.
pub struct FsState {
    pub pool: FdPool,
    volumes: RwLock<HashMap<u32, VolumeRoot>>,
}

impl FsState {
    pub fn new() -> Self {
        Self {
            pool: FdPool::new(),
            volumes: RwLock::new(HashMap::new()),
        }
    }

    /// Refreshes the fast volume-root cache from `MountRegistry`.
    pub fn sync_volumes(&self, registry: &MountRegistry) {
        let snap = registry.snapshot();
        let mut guard = self.volumes.write().expect("volumes lock poisoned");
        guard.clear();
        for m in snap {
            guard.insert(
                m.vol_id,
                VolumeRoot {
                    path: m.mount_path,
                    read_only: m.read_only,
                },
            );
        }
    }

    pub fn clear_volumes(&self) {
        self.pool.dir_fd_cache.clear();
        self.pool.lru_pool.clear();
        let mut guard = self.volumes.write().expect("volumes lock poisoned");
        guard.clear();
    }

    /// Flushes dirty active file handles and cached LRU path FDs belonging to `vol_ids`
    /// plus `libc::sync()`, without closing or blocking other mounted volumes.
    pub fn sync_volume_ids(&self, vol_ids: &[u32]) -> Result<(), i32> {
        self.pool.sync_volume_ids(vol_ids)
    }

    /// Removes `vol_ids` from `volumes` and closes/evicts only matching active FDs,
    /// directory snapshots, LRU path FDs, and cached dir FDs.
    pub fn close_volume_ids(&self, vol_ids: &[u32]) -> Result<(), i32> {
        if vol_ids.is_empty() {
            return Ok(());
        }
        {
            let mut guard = self.volumes.write().expect("volumes lock poisoned");
            for &id in vol_ids {
                guard.remove(&id);
            }
        }
        self.pool.close_volume_ids(vol_ids)
    }

    fn resolve_volume(&self, registry: &MountRegistry, vol_id: u32) -> Result<VolumeRoot, i32> {
        {
            let guard = self.volumes.read().expect("volumes lock poisoned");
            if let Some(v) = guard.get(&vol_id) {
                return Ok(v.clone());
            }
        }
        // Fallback to MountRegistry snapshot on cache miss (e.g. unit tests registering directly).
        self.sync_volumes(registry);
        let guard = self.volumes.read().expect("volumes lock poisoned");
        guard
            .get(&vol_id)
            .cloned()
            .ok_or_else(|| os_errno_to_linux(libc::ENOENT))
    }

    // ========================================================================
    // Node / Metadata Opcodes (0x20..=0x2B)
    // ========================================================================

    pub fn lookup(&self, registry: &MountRegistry, req: &LookupReq) -> Result<StatAttr, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        self.stat_path(req.vol_id, &vol.path, &req.rel_path)
    }

    pub fn getattr(&self, registry: &MountRegistry, req: &GetattrReq) -> Result<StatAttr, i32> {
        match &req.target {
            NodeTarget::Handle(h) => {
                let file = self.pool.active_fds.get(h.vol_id, h.fh)?;
                fstat_fd(file.fd)
            }
            NodeTarget::Path(p) => {
                let vol = self.resolve_volume(registry, p.vol_id)?;
                self.stat_path(p.vol_id, &vol.path, &p.rel_path)
            }
        }
    }

    pub fn setattr(&self, registry: &MountRegistry, req: &SetattrReq) -> Result<StatAttr, i32> {
        match &req.target {
            NodeTarget::Handle(h) => {
                let file = self.pool.active_fds.get(h.vol_id, h.fh)?;
                if file.read_only {
                    return Err(os_errno_to_linux(libc::EROFS));
                }
                self.setattr_fd(file.fd, req)?;
                if (req.valid & SETATTR_SIZE) != 0 {
                    file.mark_dirty();
                }
                fstat_fd(file.fd)
            }
            NodeTarget::Path(p) => {
                let vol = self.resolve_volume(registry, p.vol_id)?;
                if vol.read_only {
                    return Err(os_errno_to_linux(libc::EROFS));
                }
                let norm = normalize_rel_path(&p.rel_path)?;
                let c_path = resolve_host_cstr(&vol.path, &norm)?;
                self.pool.lru_pool.invalidate_path(p.vol_id, &norm);
                self.setattr_path(&c_path, req)?;
                lstat_cstr(&c_path)
            }
        }
    }

    pub fn readlink(
        &self,
        registry: &MountRegistry,
        req: &PathTarget,
    ) -> Result<ReadlinkResp, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        let norm = normalize_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;

        let mut buf_size = 4096usize;
        loop {
            let mut buf = vec![0u8; buf_size];
            let n = unsafe {
                libc::readlink(
                    c_path.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(last_os_errno_linux());
            }
            let n = n as usize;
            if n < buf.len() || buf_size >= 65536 {
                buf.truncate(n);
                let target = String::from_utf8(buf)
                    .map_err(|_| os_errno_to_linux(libc::EIO))?;
                return Ok(ReadlinkResp { target });
            }
            buf_size *= 2;
        }
    }

    pub fn symlink(&self, registry: &MountRegistry, req: &SymlinkReq) -> Result<StatAttr, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_nonempty_rel_path(&req.link_path)?;
        let target_c = CString::new(req.target.as_str())
            .map_err(|_| os_errno_to_linux(libc::EINVAL))?;

        if let Some((parent_rel, base)) = split_parent_basename(&norm) {
            if let Some(dir) = self.get_or_open_parent_dir(req.vol_id, &vol.path, parent_rel)? {
                let base_c =
                    CString::new(base).map_err(|_| os_errno_to_linux(libc::EINVAL))?;
                let rc = unsafe { libc::symlinkat(target_c.as_ptr(), dir.fd, base_c.as_ptr()) };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
                return fstatat_cstr(dir.fd, &base_c);
            }
        }

        let link_c = resolve_host_cstr(&vol.path, &norm)?;
        let rc = unsafe { libc::symlink(target_c.as_ptr(), link_c.as_ptr()) };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        lstat_cstr(&link_c)
    }

    pub fn mknod(&self, registry: &MountRegistry, req: &MknodReq) -> Result<StatAttr, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_nonempty_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;

        let file_type = req.mode & 0o170000;
        let perms = (req.mode & 0o7777) & !(req.umask & 0o777);
        let eff_mode = file_type | perms;

        let rc = match file_type {
            0o010000 => unsafe { libc::mkfifo(c_path.as_ptr(), perms as libc::mode_t) },
            0 | 0o100000 => {
                let fd = unsafe {
                    libc::open(
                        c_path.as_ptr(),
                        libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC,
                        perms as libc::c_uint,
                    )
                };
                if fd >= 0 {
                    unsafe {
                        libc::close(fd);
                    }
                    0
                } else {
                    -1
                }
            }
            _ => unsafe {
                libc::mknod(
                    c_path.as_ptr(),
                    eff_mode as libc::mode_t,
                    req.rdev as libc::dev_t,
                )
            },
        };

        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        lstat_cstr(&c_path)
    }

    pub fn mkdir(&self, registry: &MountRegistry, req: &MkdirReq) -> Result<StatAttr, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_nonempty_rel_path(&req.rel_path)?;
        let perms = (req.mode & 0o7777) & !(req.umask & 0o777);

        if let Some((parent_rel, base)) = split_parent_basename(&norm) {
            if let Some(dir) = self.get_or_open_parent_dir(req.vol_id, &vol.path, parent_rel)? {
                let base_c =
                    CString::new(base).map_err(|_| os_errno_to_linux(libc::EINVAL))?;
                let rc = unsafe { libc::mkdirat(dir.fd, base_c.as_ptr(), perms as libc::mode_t) };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
                return fstatat_cstr(dir.fd, &base_c);
            }
        }

        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        let rc = unsafe { libc::mkdir(c_path.as_ptr(), perms as libc::mode_t) };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        lstat_cstr(&c_path)
    }

    pub fn unlink(&self, registry: &MountRegistry, req: &PathTarget) -> Result<(), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        self.unlink_in_vol(&vol, req.vol_id, &req.rel_path)
    }

    fn unlink_in_vol(&self, vol: &VolumeRoot, vol_id: u32, rel_path: &str) -> Result<(), i32> {
        let norm = normalize_nonempty_rel_path(rel_path)?;
        self.pool.lru_pool.invalidate_path(vol_id, &norm);
        self.pool.dir_fd_cache.invalidate_path(vol_id, &norm);

        if let Some((parent_rel, base)) = split_parent_basename(&norm) {
            if let Some(dir) = self.get_or_open_parent_dir(vol_id, &vol.path, parent_rel)? {
                let base_c =
                    CString::new(base).map_err(|_| os_errno_to_linux(libc::EINVAL))?;
                let rc = unsafe { libc::unlinkat(dir.fd, base_c.as_ptr(), 0) };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
                return Ok(());
            }
        }

        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        let rc = unsafe { libc::unlink(c_path.as_ptr()) };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        Ok(())
    }

    /// Unlinks up to 64 paths in one RPC (`OP_BATCH_UNLINK`), dispatching `>= 4` paths in
    /// parallel across `WorkerPool` and continuing across per-item errors.
    pub fn batch_unlink(
        self: &Arc<Self>,
        registry: &MountRegistry,
        req: &BatchUnlinkReq,
    ) -> Result<BatchUnlinkResp, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let n = req.rel_paths.len();
        if n == 0 {
            return Ok(BatchUnlinkResp {
                unlinked: 0,
                first_errno: 0,
            });
        }
        if n < 4 {
            let mut unlinked: u16 = 0;
            let mut first_errno: i32 = 0;
            for rel_path in &req.rel_paths {
                match self.unlink_in_vol(&vol, req.vol_id, rel_path) {
                    Ok(()) => unlinked = unlinked.saturating_add(1),
                    Err(e) => {
                        if first_errno == 0 {
                            first_errno = e;
                        }
                    }
                }
            }
            return Ok(BatchUnlinkResp {
                unlinked,
                first_errno,
            });
        }

        let paths = Arc::new(req.rel_paths.clone());
        let next_idx = Arc::new(AtomicUsize::new(0));
        let remaining = Arc::new(AtomicUsize::new(n));
        let errnos: Arc<Mutex<Vec<i32>>> = Arc::new(Mutex::new(vec![0; n]));
        let done = Arc::new((Mutex::new(()), Condvar::new()));
        let vol_id = req.vol_id;
        let pool = WorkerPool::global();

        for _ in 0..(n - 1) {
            let fs_c = Arc::clone(self);
            let vol_c = vol.clone();
            let paths_c = Arc::clone(&paths);
            let next_c = Arc::clone(&next_idx);
            let rem_c = Arc::clone(&remaining);
            let err_c = Arc::clone(&errnos);
            let done_c = Arc::clone(&done);
            pool.submit(move || loop {
                let idx = next_c.fetch_add(1, Ordering::Relaxed);
                if idx >= n {
                    break;
                }
                let rc = match fs_c.unlink_in_vol(&vol_c, vol_id, &paths_c[idx]) {
                    Ok(()) => 0,
                    Err(e) => e,
                };
                err_c.lock().expect("batch_unlink errnos lock poisoned")[idx] = rc;
                if rem_c.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _g = done_c.0.lock().expect("batch_unlink done lock poisoned");
                    done_c.1.notify_one();
                }
            });
        }

        loop {
            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
            if idx >= n {
                break;
            }
            let rc = match self.unlink_in_vol(&vol, vol_id, &paths[idx]) {
                Ok(()) => 0,
                Err(e) => e,
            };
            errnos.lock().expect("batch_unlink errnos lock poisoned")[idx] = rc;
            if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _g = done.0.lock().expect("batch_unlink done lock poisoned");
                done.1.notify_one();
            }
        }

        {
            let mut guard = done.0.lock().expect("batch_unlink done lock poisoned");
            while remaining.load(Ordering::Acquire) != 0 {
                guard = done.1.wait(guard).expect("batch_unlink condvar poisoned");
            }
        }

        let mut unlinked: u16 = 0;
        let mut first_errno: i32 = 0;
        for &e in errnos.lock().expect("batch_unlink errnos lock poisoned").iter() {
            if e == 0 {
                unlinked = unlinked.saturating_add(1);
            } else if first_errno == 0 {
                first_errno = e;
            }
        }
        Ok(BatchUnlinkResp {
            unlinked,
            first_errno,
        })
    }

    pub fn rmdir(&self, registry: &MountRegistry, req: &PathTarget) -> Result<(), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_nonempty_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        self.pool.lru_pool.invalidate_path(req.vol_id, &norm);
        self.pool.dir_fd_cache.invalidate_prefix(req.vol_id, &norm);

        let rc = unsafe { libc::rmdir(c_path.as_ptr()) };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        Ok(())
    }

    pub fn rename(&self, registry: &MountRegistry, req: &RenameReq) -> Result<(), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let old_norm = normalize_nonempty_rel_path(&req.old_path)?;
        let new_norm = normalize_nonempty_rel_path(&req.new_path)?;
        let old_c = resolve_host_cstr(&vol.path, &old_norm)?;
        let new_c = resolve_host_cstr(&vol.path, &new_norm)?;

        self.pool.lru_pool.invalidate_prefix(req.vol_id, &old_norm);
        self.pool.lru_pool.invalidate_prefix(req.vol_id, &new_norm);
        self.pool
            .dir_fd_cache
            .invalidate_prefix(req.vol_id, &old_norm);
        self.pool
            .dir_fd_cache
            .invalidate_prefix(req.vol_id, &new_norm);

        if req.flags == 0 {
            let rc = unsafe { libc::rename(old_c.as_ptr(), new_c.as_ptr()) };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
            return Ok(());
        }

        // Validate normalized protocol flags first
        let darwin_flags = proto_to_darwin_rename_flags(req.flags)
            .map_err(|e| e)?;

        #[cfg(target_os = "macos")]
        {
            let rc = unsafe {
                libc::renamex_np(old_c.as_ptr(), new_c.as_ptr(), darwin_flags as libc::c_uint)
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
            Ok(())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = darwin_flags;
            let mut linux_flags: libc::c_uint = 0;
            if (req.flags & PROTO_RENAME_NOREPLACE) != 0 {
                linux_flags |= libc::RENAME_NOREPLACE;
            }
            if (req.flags & PROTO_RENAME_EXCHANGE) != 0 {
                linux_flags |= libc::RENAME_EXCHANGE;
            }
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    old_c.as_ptr(),
                    libc::AT_FDCWD,
                    new_c.as_ptr(),
                    linux_flags,
                )
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
            Ok(())
        }
    }

    pub fn link(&self, registry: &MountRegistry, req: &LinkReq) -> Result<StatAttr, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let existing_norm = normalize_nonempty_rel_path(&req.existing_path)?;
        let new_norm = normalize_nonempty_rel_path(&req.new_path)?;
        let existing_c = resolve_host_cstr(&vol.path, &existing_norm)?;
        let new_c = resolve_host_cstr(&vol.path, &new_norm)?;

        let rc = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                existing_c.as_ptr(),
                libc::AT_FDCWD,
                new_c.as_ptr(),
                0,
            )
        };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        lstat_cstr(&new_c)
    }

    pub fn statfs(&self, registry: &MountRegistry, req: &StatfsReq) -> Result<StatFsInfo, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        let root_c = resolve_host_cstr(&vol.path, "")?;
        let mut svfs: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(root_c.as_ptr(), &mut svfs) };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        Ok(StatFsInfo {
            blocks: svfs.f_blocks as u64,
            bfree: svfs.f_bfree as u64,
            bavail: svfs.f_bavail as u64,
            files: svfs.f_files as u64,
            ffree: svfs.f_ffree as u64,
            bsize: svfs.f_bsize as u32,
            frsize: svfs.f_frsize as u32,
            namelen: svfs.f_namemax as u32,
            flags: svfs.f_flag as u32,
        })
    }

    // ========================================================================
    // File I/O Opcodes (0x30..=0x36)
    // ========================================================================

    pub fn open(&self, registry: &MountRegistry, req: &OpenReq) -> Result<OpenResp, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        let norm = normalize_rel_path(&req.rel_path)?;

        let acc = req.flags & PROTO_O_ACCMODE;
        let is_mutating = acc != PROTO_O_RDONLY
            || (req.flags & (PROTO_O_CREAT | PROTO_O_TRUNC)) != 0;

        if vol.read_only && is_mutating {
            return Err(os_errno_to_linux(libc::EROFS));
        }

        let is_exclusive_create =
            (req.flags & (PROTO_O_CREAT | PROTO_O_EXCL)) == (PROTO_O_CREAT | PROTO_O_EXCL);
        if (req.flags & (PROTO_O_CREAT | PROTO_O_TRUNC)) != 0 && !is_exclusive_create {
            self.pool.lru_pool.invalidate_path(req.vol_id, &norm);
        }

        let os_flags = proto_to_os_open_flags(req.flags, true) | libc::O_CLOEXEC;
        let mode = (req.mode & 0o7777) as libc::c_uint;

        let fd = if let Some((parent_rel, base)) = split_parent_basename(&norm) {
            if let Some(dir) = self.get_or_open_parent_dir(req.vol_id, &vol.path, parent_rel)? {
                let base_c =
                    CString::new(base).map_err(|_| os_errno_to_linux(libc::EINVAL))?;
                let mut f = unsafe { libc::openat(dir.fd, base_c.as_ptr(), os_flags, mode) };
                if f < 0 && acc == PROTO_O_WRONLY && (req.flags & PROTO_O_CREAT) == 0 {
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == libc::EACCES {
                        let raw_flags =
                            proto_to_os_open_flags(req.flags, false) | libc::O_CLOEXEC;
                        f = unsafe { libc::openat(dir.fd, base_c.as_ptr(), raw_flags, mode) };
                    }
                }
                f
            } else {
                let c_path = resolve_host_cstr(&vol.path, &norm)?;
                let mut f = unsafe { libc::open(c_path.as_ptr(), os_flags, mode) };
                if f < 0 && acc == PROTO_O_WRONLY && (req.flags & PROTO_O_CREAT) == 0 {
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == libc::EACCES {
                        let raw_flags =
                            proto_to_os_open_flags(req.flags, false) | libc::O_CLOEXEC;
                        f = unsafe { libc::open(c_path.as_ptr(), raw_flags, mode) };
                    }
                }
                f
            }
        } else {
            let c_path = resolve_host_cstr(&vol.path, &norm)?;
            let mut f = unsafe { libc::open(c_path.as_ptr(), os_flags, mode) };
            if f < 0 && acc == PROTO_O_WRONLY && (req.flags & PROTO_O_CREAT) == 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EACCES {
                    let raw_flags = proto_to_os_open_flags(req.flags, false) | libc::O_CLOEXEC;
                    f = unsafe { libc::open(c_path.as_ptr(), raw_flags, mode) };
                }
            }
            f
        };

        if fd < 0 {
            return Err(last_os_errno_linux());
        }

        let attr = match fstat_fd(fd) {
            Ok(a) => a,
            Err(e) => {
                unsafe {
                    libc::close(fd);
                }
                return Err(e);
            }
        };

        let fh = self
            .pool
            .active_fds
            .insert(req.vol_id, fd, is_mutating, vol.read_only);

        Ok(OpenResp {
            fh,
            open_flags: req.flags & !PROTO_O_APPEND,
            attr,
        })
    }

    pub fn read(&self, req: &ReadReq) -> Result<ReadData, i32> {
        let file = self.pool.active_fds.get(req.vol_id, req.fh)?;
        let req_size = (req.size as usize).min(MAX_PAYLOAD_LEN as usize);
        if req_size == 0 {
            return Ok(ReadData::Heap(Vec::new()));
        }
        if req.offset > i64::MAX as u64 {
            return Err(os_errno_to_linux(libc::EINVAL));
        }

        if req_size <= BUFFER_SIZE {
            let mut buf = self.pool.buf_pool.acquire();
            let n = pread_loop(file.fd, &mut buf[..req_size], req.offset)?;
            file.record_bulk_read(n);
            Ok(ReadData::Pooled { buf, len: n })
        } else {
            let mut vec_buf = vec![0u8; req_size];
            let n = pread_loop(file.fd, &mut vec_buf, req.offset)?;
            file.record_bulk_read(n);
            vec_buf.truncate(n);
            Ok(ReadData::Heap(vec_buf))
        }
    }

    pub fn write(&self, hdr: &WriteHeader, data: &[u8]) -> Result<WriteResp, i32> {
        let file = self.pool.active_fds.get(hdr.vol_id, hdr.fh)?;
        if file.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        if !file.writable {
            return Err(os_errno_to_linux(libc::EBADF));
        }
        if hdr.offset > i64::MAX as u64 {
            return Err(os_errno_to_linux(libc::EINVAL));
        }

        let is_bulk = data.len() >= BULK_IO_MIN_OP_BYTES;
        file.prepare_write(is_bulk);
        let written = if is_bulk {
            file.write_gate.begin_with_len(hdr.offset, data.len());
            match pwrite_loop(file.fd, data, hdr.offset) {
                Ok(n) => {
                    file.write_gate.finish(hdr.offset, n);
                    n
                }
                Err(e) => {
                    file.write_gate.abort(hdr.offset);
                    return Err(e);
                }
            }
        } else {
            pwrite_loop(file.fd, data, hdr.offset)?
        };
        if written > 0 {
            file.mark_dirty();
            file.record_write(written, is_bulk);
        }
        let written_u32 = u32::try_from(written)
            .map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?;
        Ok(WriteResp {
            written: written_u32,
        })
    }

    pub fn flush(&self, req: &FlushReq) -> Result<(), i32> {
        // Validate handle existence only: POSIX close(2) / FUSE_FLUSH does not imply fsync(2).
        // Writes are already in the guest kernel page cache via pwrite(2); explicit durability
        // uses OP_FSYNC, OP_SYNC_ALL, and OP_UNMOUNT_ALL. Preserve `dirty` so OP_SYNC_ALL /
        // OP_FSYNC still flush if the handle stays open.
        let _file = self.pool.active_fds.get(req.vol_id, req.fh)?;
        Ok(())
    }

    pub fn release(&self, req: &ReleaseReq) -> Result<(), i32> {
        // Close the guest FD without forcing an APFS fsync(2) on every close(2).
        let file = self.pool.active_fds.remove(req.vol_id, req.fh)?;
        file.prepare_close_nocache();
        drop(file);
        Ok(())
    }

    pub fn fsync(&self, req: &FsyncReq) -> Result<(), i32> {
        let file = self.pool.active_fds.get(req.vol_id, req.fh)?;
        if !file.writable && !file.is_dirty() {
            return Ok(());
        }
        let mode = if req.datasync {
            SyncMode::DataSync
        } else if guest_fullfsync_enabled() {
            SyncMode::Full
        } else {
            SyncMode::Barrier
        };
        file.sync_fd_mode(mode)?;
        file.dirty.store(false, Ordering::Release);
        file.unflushed_write_bytes.store(0, Ordering::Release);
        Ok(())
    }

    /// Fused final write + optional mtime + optional fsync + close (`OP_WRITE_CLOSE`).
    /// Always removes and closes `(hdr.vol_id, hdr.fh)` even if write, mtime, or sync fails.
    pub fn write_close(&self, hdr: &WriteCloseHeader, data: &[u8]) -> Result<WriteCloseResp, i32> {
        let file = self.pool.active_fds.remove(hdr.vol_id, hdr.fh)?;
        self.write_close_open_file(file, hdr, data)
            .map(|written| WriteCloseResp { written })
    }

    fn write_close_open_file(
        &self,
        file: Arc<OpenFile>,
        hdr: &WriteCloseHeader,
        data: &[u8],
    ) -> Result<u32, i32> {
        let result: Result<u32, i32> = (|| {
            let mut written_u32 = 0u32;
            let has_data = (hdr.flags & WRITE_CLOSE_HAS_DATA) != 0 || !data.is_empty();
            if has_data {
                if file.read_only {
                    return Err(os_errno_to_linux(libc::EROFS));
                }
                if !file.writable {
                    return Err(os_errno_to_linux(libc::EBADF));
                }
                if hdr.offset > i64::MAX as u64 {
                    return Err(os_errno_to_linux(libc::EINVAL));
                }
                let is_bulk = data.len() >= BULK_IO_MIN_OP_BYTES;
                file.prepare_write(is_bulk);
                let written = pwrite_loop(file.fd, data, hdr.offset)?;
                if written > 0 {
                    file.mark_dirty();
                    file.total_write_bytes
                        .fetch_add(written as u64, Ordering::Relaxed);
                }
                written_u32 = u32::try_from(written)
                    .map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?;
            }

            if (hdr.flags & WRITE_CLOSE_SET_MTIME) != 0 {
                if file.read_only {
                    return Err(os_errno_to_linux(libc::EROFS));
                }
                set_fd_mtime(file.fd, hdr.mtime_sec, hdr.mtime_nsec)?;
            }

            if (hdr.flags & (WRITE_CLOSE_FSYNC | WRITE_CLOSE_DATASYNC)) != 0 {
                let mode = if (hdr.flags & WRITE_CLOSE_FSYNC) != 0 {
                    if guest_fullfsync_enabled() {
                        SyncMode::Full
                    } else {
                        SyncMode::Barrier
                    }
                } else {
                    SyncMode::DataSync
                };
                file.sync_fd_mode(mode)?;
                file.dirty.store(false, Ordering::Release);
                file.unflushed_write_bytes.store(0, Ordering::Release);
            }

            Ok(written_u32)
        })();

        file.prepare_close_nocache();
        drop(file);
        result
    }

    /// Batched fused write + optional mtime + optional fsync + close (`OP_BATCH_WRITE_CLOSE`).
    /// Continues closing every item in the batch even if an earlier item fails so no FDs leak.
    pub fn batch_write_close(
        &self,
        req: &BatchWriteCloseReq,
    ) -> Result<BatchWriteCloseResp, i32> {
        let mut closed: u16 = 0;
        let mut first_errno: i32 = 0;
        for item in &req.items {
            match self
                .pool
                .active_fds
                .remove(item.header.vol_id, item.header.fh)
            {
                Ok(file) => {
                    if let Err(e) = self.write_close_open_file(file, &item.header, &item.data) {
                        if first_errno == 0 {
                            first_errno = e;
                        }
                    }
                    closed = closed.saturating_add(1);
                }
                Err(e) => {
                    if first_errno == 0 {
                        first_errno = e;
                    }
                }
            }
        }
        Ok(BatchWriteCloseResp {
            closed,
            first_errno,
        })
    }

    fn create_write_close_one(
        &self,
        vol: &VolumeRoot,
        vol_id: u32,
        item: &BatchCreateWriteCloseItem,
    ) -> BatchCreateWriteCloseResult {
        let run = || -> Result<StatAttr, i32> {
            let norm = normalize_rel_path(&item.rel_path)?;
            let effective_flags = item.flags | PROTO_O_CREAT;
            let is_exclusive_create =
                (effective_flags & (PROTO_O_CREAT | PROTO_O_EXCL))
                    == (PROTO_O_CREAT | PROTO_O_EXCL);
            if !is_exclusive_create {
                self.pool.lru_pool.invalidate_path(vol_id, &norm);
            }

            let os_flags = proto_to_os_open_flags(effective_flags, true) | libc::O_CLOEXEC;
            let perms = (item.mode & 0o7777) as libc::c_uint;

            let fd = if let Some((parent_rel, base)) = split_parent_basename(&norm) {
                if let Some(dir) = self.get_or_open_parent_dir(vol_id, &vol.path, parent_rel)? {
                    let base_c =
                        CString::new(base).map_err(|_| os_errno_to_linux(libc::EINVAL))?;
                    unsafe { libc::openat(dir.fd, base_c.as_ptr(), os_flags, perms) }
                } else {
                    let c_path = resolve_host_cstr(&vol.path, &norm)?;
                    unsafe { libc::open(c_path.as_ptr(), os_flags, perms) }
                }
            } else {
                let c_path = resolve_host_cstr(&vol.path, &norm)?;
                unsafe { libc::open(c_path.as_ptr(), os_flags, perms) }
            };

            if fd < 0 {
                return Err(last_os_errno_linux());
            }

            struct FdGuard(RawFd);
            impl Drop for FdGuard {
                fn drop(&mut self) {
                    if self.0 >= 0 {
                        unsafe {
                            libc::close(self.0);
                        }
                        self.0 = -1;
                    }
                }
            }
            let _guard = FdGuard(fd);

            let res: Result<StatAttr, i32> = (|| {
                if !item.data.is_empty() || (item.write_close_flags & WRITE_CLOSE_HAS_DATA) != 0 {
                    pwrite_loop(fd, &item.data, 0)?;
                }
                if (item.write_close_flags & WRITE_CLOSE_SET_MTIME) != 0 {
                    set_fd_mtime(fd, item.mtime_sec, item.mtime_nsec)?;
                }
                if (item.write_close_flags & (WRITE_CLOSE_FSYNC | WRITE_CLOSE_DATASYNC)) != 0 {
                    let mode = if (item.write_close_flags & WRITE_CLOSE_FSYNC) != 0 {
                        if guest_fullfsync_enabled() {
                            SyncMode::Full
                        } else {
                            SyncMode::Barrier
                        }
                    } else {
                        SyncMode::DataSync
                    };
                    sync_raw_fd_mode(fd, mode)?;
                }
                fstat_fd(fd)
            })();

            if item.data.len() as u64 >= RELEASE_NOCACHE_THRESHOLD && guest_nocache_enabled() {
                #[cfg(target_os = "macos")]
                unsafe {
                    let _ = libc::fcntl(fd, libc::F_NOCACHE, 1);
                }
            }

            res
        };

        match run() {
            Ok(attr) => BatchCreateWriteCloseResult {
                errno: 0,
                attr: Some(attr),
            },
            Err(errno) => BatchCreateWriteCloseResult { errno, attr: None },
        }
    }

    /// Batched fused create + write + optional mtime + optional fsync + close
    /// (`OP_BATCH_CREATE_WRITE_CLOSE`), dispatching `>= 4` items in parallel across `WorkerPool`
    /// while preserving exact input order and closing every FD even on error.
    pub fn batch_create_write_close(
        self: &Arc<Self>,
        registry: &MountRegistry,
        req: BatchCreateWriteCloseReq,
    ) -> Result<BatchCreateWriteCloseResp, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let n = req.items.len();
        if n == 0 {
            return Ok(BatchCreateWriteCloseResp {
                results: Vec::new(),
            });
        }
        if n < 4 {
            let results = req
                .items
                .iter()
                .map(|item| self.create_write_close_one(&vol, req.vol_id, item))
                .collect();
            return Ok(BatchCreateWriteCloseResp { results });
        }

        let items = Arc::new(req.items);
        let next_idx = Arc::new(AtomicUsize::new(0));
        let remaining = Arc::new(AtomicUsize::new(n));
        let results: Arc<Mutex<Vec<Option<BatchCreateWriteCloseResult>>>> =
            Arc::new(Mutex::new(vec![None; n]));
        let done = Arc::new((Mutex::new(()), Condvar::new()));
        let vol_id = req.vol_id;
        let pool = WorkerPool::global();

        for _ in 0..(n - 1) {
            let fs_c = Arc::clone(self);
            let vol_c = vol.clone();
            let items_c = Arc::clone(&items);
            let next_c = Arc::clone(&next_idx);
            let rem_c = Arc::clone(&remaining);
            let res_c = Arc::clone(&results);
            let done_c = Arc::clone(&done);
            pool.submit(move || loop {
                let idx = next_c.fetch_add(1, Ordering::Relaxed);
                if idx >= n {
                    break;
                }
                let r = fs_c.create_write_close_one(&vol_c, vol_id, &items_c[idx]);
                res_c
                    .lock()
                    .expect("batch_create_write_close results lock poisoned")[idx] = Some(r);
                if rem_c.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _g = done_c
                        .0
                        .lock()
                        .expect("batch_create_write_close done lock poisoned");
                    done_c.1.notify_one();
                }
            });
        }

        loop {
            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
            if idx >= n {
                break;
            }
            let r = self.create_write_close_one(&vol, vol_id, &items[idx]);
            results
                .lock()
                .expect("batch_create_write_close results lock poisoned")[idx] = Some(r);
            if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _g = done
                    .0
                    .lock()
                    .expect("batch_create_write_close done lock poisoned");
                done.1.notify_one();
            }
        }

        {
            let mut guard = done
                .0
                .lock()
                .expect("batch_create_write_close done lock poisoned");
            while remaining.load(Ordering::Acquire) != 0 {
                guard = done
                    .1
                    .wait(guard)
                    .expect("batch_create_write_close condvar poisoned");
            }
        }

        let results = results
            .lock()
            .expect("batch_create_write_close results lock poisoned")
            .iter_mut()
            .map(|slot| slot.take().expect("batch_create_write_close slot populated"))
            .collect();
        Ok(BatchCreateWriteCloseResp { results })
    }

    /// Batched close of up to 256 file handles (`OP_BATCH_RELEASE`).
    /// Ignores `EBADF` and records the first non-`EBADF` errno if any.
    pub fn batch_release(&self, req: &BatchReleaseReq) -> Result<BatchReleaseResp, i32> {
        let ebadf = os_errno_to_linux(libc::EBADF);
        let mut closed: u16 = 0;
        let mut first_errno: i32 = 0;
        for h in &req.handles {
            match self.pool.active_fds.remove(h.vol_id, h.fh) {
                Ok(file) => {
                    file.prepare_close_nocache();
                    drop(file);
                    closed = closed.saturating_add(1);
                }
                Err(e) => {
                    if e != ebadf && first_errno == 0 {
                        first_errno = e;
                    }
                }
            }
        }
        Ok(BatchReleaseResp {
            closed,
            first_errno,
        })
    }

    pub fn fallocate(&self, req: &FallocateReq) -> Result<(), i32> {
        let file = self.pool.active_fds.get(req.vol_id, req.fh)?;
        if file.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        if !file.writable {
            return Err(os_errno_to_linux(libc::EBADF));
        }
        if req.mode != PROTO_FALLOC_DEFAULT && req.mode != PROTO_FALLOC_KEEP_SIZE {
            return Err(os_errno_to_linux(libc::EOPNOTSUPP));
        }
        let end = req
            .offset
            .checked_add(req.len)
            .ok_or_else(|| os_errno_to_linux(libc::EFBIG))?;
        if end > i64::MAX as u64 {
            return Err(os_errno_to_linux(libc::EFBIG));
        }

        #[cfg(target_os = "macos")]
        {
            let cur_attr = fstat_fd(file.fd)?;
            if end > cur_attr.size {
                let needed = (end - cur_attr.size) as libc::off_t;
                let mut store: libc::fstore_t = unsafe { std::mem::zeroed() };
                store.fst_flags = libc::F_ALLOCATECONTIG;
                store.fst_posmode = libc::F_PEOFPOSMODE;
                store.fst_offset = 0;
                store.fst_length = needed;

                let mut rc = unsafe { libc::fcntl(file.fd, libc::F_PREALLOCATE, &mut store) };
                if rc != 0 {
                    store.fst_flags = libc::F_ALLOCATEALL;
                    rc = unsafe { libc::fcntl(file.fd, libc::F_PREALLOCATE, &mut store) };
                }
                if rc != 0 {
                    let raw = std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO);
                    // Only tolerate ENOTSUP on default mode where ftruncate extends size.
                    if !(req.mode == PROTO_FALLOC_DEFAULT
                        && (raw == libc::ENOTSUP || raw == libc::EOPNOTSUPP))
                    {
                        return Err(os_errno_to_linux(raw));
                    }
                }
            }
            if req.mode == PROTO_FALLOC_DEFAULT && end > cur_attr.size {
                let rc = unsafe { libc::ftruncate(file.fd, end as libc::off_t) };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
            }
            file.mark_dirty();
            Ok(())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let mode = if req.mode == PROTO_FALLOC_KEEP_SIZE {
                libc::FALLOC_FL_KEEP_SIZE
            } else {
                0
            };
            let rc = unsafe {
                libc::fallocate(
                    file.fd,
                    mode,
                    req.offset as libc::off_t,
                    req.len as libc::off_t,
                )
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
            file.mark_dirty();
            Ok(())
        }
    }

    pub fn copy_file_range(
        &self,
        registry: &MountRegistry,
        req: &CopyFileRangeReq,
    ) -> Result<CopyFileRangeResp, i32> {
        if req.src_vol_id != req.dst_vol_id {
            return Err(os_errno_to_linux(libc::EXDEV));
        }
        let src_file = self.pool.active_fds.get(req.src_vol_id, req.src_fh)?;
        let dst_file = self.pool.active_fds.get(req.dst_vol_id, req.dst_fh)?;
        if dst_file.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        if !dst_file.writable {
            return Err(os_errno_to_linux(libc::EBADF));
        }
        if req.src_off > i64::MAX as u64 || req.dst_off > i64::MAX as u64 {
            return Err(os_errno_to_linux(libc::EINVAL));
        }
        if req.len == 0 {
            return Ok(CopyFileRangeResp {
                copied: 0,
                cloned: false,
                dst_attr: fstat_fd(dst_file.fd)?,
            });
        }

        #[cfg(target_os = "macos")]
        {
            if req.src_off == 0
                && req.dst_off == 0
                && !req.src_rel_path.is_empty()
                && !req.dst_rel_path.is_empty()
                && src_file.fd != dst_file.fd
            {
                if let Some(resp) =
                    self.try_clonefile_whole(registry, req, &src_file, &dst_file)?
                {
                    return Ok(resp);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = registry;

        let max_len = req.len.min(COPY_FILE_RANGE_FALLBACK_MAX);
        if req
            .src_off
            .checked_add(max_len)
            .map_or(true, |end| end > i64::MAX as u64)
            || req
                .dst_off
                .checked_add(max_len)
                .map_or(true, |end| end > i64::MAX as u64)
        {
            return Err(os_errno_to_linux(libc::EFBIG));
        }

        let mut buf = self.pool.buf_pool.acquire();
        let mut copied: u64 = 0;
        while copied < max_len {
            let chunk = ((max_len - copied) as usize).min(BUFFER_SIZE);
            let n = pread_loop(src_file.fd, &mut buf[..chunk], req.src_off + copied)?;
            if n == 0 {
                break;
            }
            src_file.record_bulk_read(n);
            let is_bulk = n >= BULK_IO_MIN_OP_BYTES;
            dst_file.prepare_write(is_bulk);
            let w = pwrite_loop(dst_file.fd, &buf[..n], req.dst_off + copied)?;
            dst_file.record_write(w, w >= BULK_IO_MIN_OP_BYTES);
            copied += w as u64;
            if w < n {
                break;
            }
        }
        if copied > 0 {
            dst_file.mark_dirty();
        }
        let dst_attr = fstat_fd(dst_file.fd)?;
        Ok(CopyFileRangeResp {
            copied,
            cloned: false,
            dst_attr,
        })
    }

    #[cfg(target_os = "macos")]
    fn try_clonefile_whole(
        &self,
        registry: &MountRegistry,
        req: &CopyFileRangeReq,
        src_file: &crate::fd_pool::OpenFile,
        dst_file: &crate::fd_pool::OpenFile,
    ) -> Result<Option<CopyFileRangeResp>, i32> {
        let vol = self.resolve_volume(registry, req.dst_vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let Ok(src_norm) = normalize_nonempty_rel_path(&req.src_rel_path) else {
            return Ok(None);
        };
        let Ok(dst_norm) = normalize_nonempty_rel_path(&req.dst_rel_path) else {
            return Ok(None);
        };
        if src_norm == dst_norm {
            return Ok(None);
        }

        let src_attr = fstat_fd(src_file.fd)?;
        let dst_attr = fstat_fd(dst_file.fd)?;
        if dst_attr.size != 0
            || req.len < src_attr.size
            || src_attr.size == 0
            || dst_attr.nlink > 1
            || FileKind::from_mode(src_attr.mode) != Some(FileKind::Regular)
            || FileKind::from_mode(dst_attr.mode) != Some(FileKind::Regular)
        {
            return Ok(None);
        }

        let src_c = resolve_host_cstr(&vol.path, &src_norm)?;
        let dst_c = resolve_host_cstr(&vol.path, &dst_norm)?;

        // Confirm paths still match the open descriptors before clonefile + atomic rename.
        let Ok(src_path_attr) = lstat_cstr(&src_c) else {
            return Ok(None);
        };
        let Ok(dst_path_attr) = lstat_cstr(&dst_c) else {
            return Ok(None);
        };
        if src_path_attr.ino != src_attr.ino || dst_path_attr.ino != dst_attr.ino {
            return Ok(None);
        }

        if src_file.is_dirty() {
            let _ = src_file.sync_fd(false);
        }

        let dst_full = vol.path.join(&dst_norm);
        let parent = dst_full.parent().unwrap_or(&vol.path);
        let seq = CLONE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".anymacfs_clone_{}_{}", std::process::id(), seq));
        let tmp_c = CString::new(tmp_path.as_os_str().as_bytes())
            .map_err(|_| os_errno_to_linux(libc::EINVAL))?;

        let clone_rc = unsafe { libc::clonefile(src_c.as_ptr(), tmp_c.as_ptr(), 0) };
        if clone_rc != 0 {
            unsafe {
                let _ = libc::unlink(tmp_c.as_ptr());
            }
            return Ok(None);
        }

        // Preserve destination file mode on the cloned file before atomic swap.
        let _ = unsafe { libc::chmod(tmp_c.as_ptr(), (dst_attr.mode & 0o7777) as libc::mode_t) };

        let rename_rc = unsafe { libc::rename(tmp_c.as_ptr(), dst_c.as_ptr()) };
        if rename_rc != 0 {
            unsafe {
                let _ = libc::unlink(tmp_c.as_ptr());
            }
            return Ok(None);
        }

        let new_fd = unsafe { libc::open(dst_c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if new_fd < 0 {
            return Err(last_os_errno_linux());
        }
        let dup_rc = unsafe { libc::dup2(new_fd, dst_file.fd) };
        unsafe {
            libc::close(new_fd);
        }
        if dup_rc < 0 {
            return Err(last_os_errno_linux());
        }

        dst_file.reset_streaming_state();
        dst_file.mark_dirty();
        self.pool.lru_pool.invalidate_path(req.dst_vol_id, &dst_norm);
        let final_attr = fstat_fd(dst_file.fd)?;
        Ok(Some(CopyFileRangeResp {
            copied: src_attr.size,
            cloned: true,
            dst_attr: final_attr,
        }))
    }

    // ========================================================================
    // Directory Opcodes (0x40..=0x42)
    // ========================================================================

    #[allow(dead_code)]
    pub fn opendir(&self, registry: &MountRegistry, req: &PathTarget) -> Result<u64, i32> {
        let entries = self.enumerate_dir(registry, req)?;
        Ok(self.pool.open_dirs.insert(req.vol_id, entries))
    }

    /// Opens a directory, snapshots its entries (using macOS `getattrlistbulk(2)` when available),
    /// and packs the first batch of `ReaddirPlusResp` entries up to `max_initial_bytes` so
    /// small/medium directories complete with zero follow-up `OP_READDIRPLUS` RPCs.
    pub fn opendir_with_initial(
        &self,
        registry: &MountRegistry,
        req: &PathTarget,
        max_initial_bytes: usize,
    ) -> Result<(u64, ReaddirPlusResp), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        self.opendir_with_initial_in_vol(&vol, req.vol_id, &req.rel_path, max_initial_bytes)
    }

    fn opendir_with_initial_in_vol(
        &self,
        vol: &VolumeRoot,
        vol_id: u32,
        rel_path: &str,
        max_initial_bytes: usize,
    ) -> Result<(u64, ReaddirPlusResp), i32> {
        let entries = self.enumerate_dir_in_vol(vol, rel_path)?;
        let budget = max_initial_bytes
            .min((MAX_PAYLOAD_LEN as usize).saturating_sub(OpendirResp::ENCODED_LEN));
        let mut used = ReaddirPlusResp::HEADER_OVERHEAD;
        let mut fit_count = 0usize;
        for entry in &entries {
            let entry_len = entry.encoded_len();
            if used.saturating_add(entry_len) > budget {
                break;
            }
            used += entry_len;
            fit_count += 1;
        }
        if fit_count == entries.len() {
            let dh = self.pool.open_dirs.alloc_stateless_dh();
            return Ok((
                dh,
                ReaddirPlusResp {
                    entries,
                    eof: true,
                },
            ));
        }
        let initial_entries = entries[..fit_count].to_vec();
        let dh = self.pool.open_dirs.insert(vol_id, entries);
        Ok((
            dh,
            ReaddirPlusResp {
                entries: initial_entries,
                eof: false,
            },
        ))
    }

    /// Opens up to 32 directories in one RPC (`OP_BATCH_OPENDIR`), dispatching `>= 2` paths in
    /// parallel across `WorkerPool` while preserving exact input order and per-directory errors.
    pub fn batch_opendir(
        self: &Arc<Self>,
        registry: &MountRegistry,
        req: &BatchOpendirReq,
    ) -> Result<BatchOpendirResp, i32> {
        let n = req.rel_paths.len();
        if n == 0 {
            return Ok(BatchOpendirResp { dirs: Vec::new() });
        }

        let vol = match self.resolve_volume(registry, req.vol_id) {
            Ok(v) => v,
            Err(errno) => {
                let dirs = req
                    .rel_paths
                    .iter()
                    .map(|rel_path| BatchOpendirItem {
                        rel_path: rel_path.clone(),
                        errno,
                        dh: 0,
                        listing: ReaddirPlusResp::default(),
                    })
                    .collect();
                return Ok(BatchOpendirResp { dirs });
            }
        };

        let max_bytes = req.max_entry_bytes_per_dir as usize;
        let open_one = |fs: &FsState, vol: &VolumeRoot, rel_path: String| -> BatchOpendirItem {
            match fs.opendir_with_initial_in_vol(vol, req.vol_id, &rel_path, max_bytes) {
                Ok((dh, listing)) => BatchOpendirItem {
                    rel_path,
                    errno: 0,
                    dh,
                    listing,
                },
                Err(errno) => BatchOpendirItem {
                    rel_path,
                    errno,
                    dh: 0,
                    listing: ReaddirPlusResp::default(),
                },
            }
        };

        if n == 1 {
            let item = open_one(self, &vol, req.rel_paths[0].clone());
            return Ok(BatchOpendirResp { dirs: vec![item] });
        }

        let paths = Arc::new(req.rel_paths.clone());
        let next_idx = Arc::new(AtomicUsize::new(0));
        let remaining = Arc::new(AtomicUsize::new(n));
        let results: Arc<Mutex<Vec<Option<BatchOpendirItem>>>> =
            Arc::new(Mutex::new(vec![None; n]));
        let done = Arc::new((Mutex::new(()), Condvar::new()));
        let vol_id = req.vol_id;
        let pool = WorkerPool::global();

        // Spawn n - 1 helper tasks on WorkerPool while the caller also drains `next_idx`,
        // guaranteeing parallel execution without any possibility of worker-pool deadlock.
        for _ in 0..(n - 1) {
            let fs_c = Arc::clone(self);
            let vol_c = vol.clone();
            let paths_c = Arc::clone(&paths);
            let next_c = Arc::clone(&next_idx);
            let rem_c = Arc::clone(&remaining);
            let res_c = Arc::clone(&results);
            let done_c = Arc::clone(&done);
            pool.submit(move || loop {
                let idx = next_c.fetch_add(1, Ordering::Relaxed);
                if idx >= n {
                    break;
                }
                let rel_path = paths_c[idx].clone();
                let item = match fs_c.opendir_with_initial_in_vol(&vol_c, vol_id, &rel_path, max_bytes) {
                    Ok((dh, listing)) => BatchOpendirItem {
                        rel_path,
                        errno: 0,
                        dh,
                        listing,
                    },
                    Err(errno) => BatchOpendirItem {
                        rel_path,
                        errno,
                        dh: 0,
                        listing: ReaddirPlusResp::default(),
                    },
                };
                res_c.lock().expect("batch_opendir results lock poisoned")[idx] = Some(item);
                if rem_c.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _g = done_c.0.lock().expect("batch_opendir done lock poisoned");
                    done_c.1.notify_one();
                }
            });
        }

        loop {
            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
            if idx >= n {
                break;
            }
            let item = open_one(self, &vol, paths[idx].clone());
            results.lock().expect("batch_opendir results lock poisoned")[idx] = Some(item);
            if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _g = done.0.lock().expect("batch_opendir done lock poisoned");
                done.1.notify_one();
            }
        }

        {
            let mut guard = done.0.lock().expect("batch_opendir done lock poisoned");
            while remaining.load(Ordering::Acquire) != 0 {
                guard = done.1.wait(guard).expect("batch_opendir condvar poisoned");
            }
        }

        let dirs = results
            .lock()
            .expect("batch_opendir results lock poisoned")
            .iter_mut()
            .map(|slot| slot.take().expect("batch_opendir slot populated"))
            .collect();
        Ok(BatchOpendirResp { dirs })
    }

    fn enumerate_dir(
        &self,
        registry: &MountRegistry,
        req: &PathTarget,
    ) -> Result<Vec<DirEntryPlus>, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        self.enumerate_dir_in_vol(&vol, &req.rel_path)
    }

    fn enumerate_dir_in_vol(
        &self,
        vol: &VolumeRoot,
        rel_path: &str,
    ) -> Result<Vec<DirEntryPlus>, i32> {
        let norm = normalize_rel_path(rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;

        #[cfg(target_os = "macos")]
        {
            match self.enumerate_dir_getattrlistbulk(&c_path) {
                Ok(entries) => return Ok(entries),
                Err(_) => {
                    // Fall back cleanly to portable readdir + fstatat on ENOTSUP or error.
                }
            }
        }

        enumerate_dir_readdir(&c_path)
    }

    #[cfg(target_os = "macos")]
    fn enumerate_dir_getattrlistbulk(&self, c_path: &CStr) -> Result<Vec<DirEntryPlus>, i32> {
        let dir_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dir_fd < 0 {
            return Err(last_os_errno_linux());
        }
        struct FdGuard(RawFd);
        impl Drop for FdGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
        let _guard = FdGuard(dir_fd);

        let mut alist: libc::attrlist = unsafe { std::mem::zeroed() };
        alist.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        alist.commonattr = DARWIN_BULK_COMMONATTR;
        alist.fileattr = DARWIN_BULK_FILEATTR;

        let mut pooled = self.pool.buf_pool.acquire();
        let buf = &mut pooled[..GETATTRLISTBULK_BUF_BYTES];
        let mut entries = Vec::new();

        loop {
            let count = unsafe {
                libc::getattrlistbulk(
                    dir_fd,
                    (&mut alist as *mut libc::attrlist).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::FSOPT_PACK_INVAL_ATTRS as u64,
                )
            };
            if count == 0 {
                break;
            }
            if count < 0 {
                let raw = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if raw == libc::EINTR {
                    continue;
                }
                return Err(os_errno_to_linux(raw));
            }
            parse_getattrlistbulk_batch(buf, count as usize, &mut entries)?;
        }

        Ok(entries)
    }

    pub fn readdirplus(&self, req: &ReaddirPlusReq) -> Result<ReaddirPlusResp, i32> {
        if (req.dh & STATELESS_EOF_DH_FLAG) != 0 {
            return Ok(ReaddirPlusResp {
                entries: Vec::new(),
                eof: true,
            });
        }
        let snap = self.pool.open_dirs.get(req.vol_id, req.dh)?;
        let start = usize::try_from(req.offset).unwrap_or(usize::MAX);
        if start >= snap.entries.len() {
            return Ok(ReaddirPlusResp {
                entries: Vec::new(),
                eof: true,
            });
        }

        let budget = (req.max_bytes as usize).min(MAX_PAYLOAD_LEN as usize);
        let mut used = ReaddirPlusResp::HEADER_OVERHEAD;
        let mut out = Vec::new();

        for entry in &snap.entries[start..] {
            let entry_len = entry.encoded_len();
            if used.saturating_add(entry_len) > budget {
                break;
            }
            used += entry_len;
            out.push(entry.clone());
        }

        if out.is_empty() {
            return Err(os_errno_to_linux(libc::EINVAL));
        }

        let eof = start + out.len() >= snap.entries.len();
        Ok(ReaddirPlusResp { entries: out, eof })
    }

    pub fn releasedir(&self, req: &ReleasedirReq) -> Result<(), i32> {
        if (req.dh & STATELESS_EOF_DH_FLAG) != 0 {
            return Ok(());
        }
        self.pool.open_dirs.remove(req.vol_id, req.dh)?;
        Ok(())
    }

    // ========================================================================
    // Extended Attribute (xattr) Opcodes (0x48..=0x4B)
    // ========================================================================

    pub fn getxattr(&self, registry: &MountRegistry, req: &GetxattrReq) -> Result<GetxattrResp, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        let norm = normalize_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        let c_name = CString::new(req.name.as_str())
            .map_err(|_| os_errno_to_linux(libc::EINVAL))?;

        if req.max_size == 0 {
            let sz = call_getxattr(&c_path, &c_name, std::ptr::null_mut(), 0)?;
            return Ok(GetxattrResp {
                total_size: u32::try_from(sz).map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?,
                data: Vec::new(),
            });
        }

        let cap = (req.max_size as usize).min(MAX_PAYLOAD_LEN as usize);
        let mut buf = vec![0u8; cap];
        let n = call_getxattr(&c_path, &c_name, buf.as_mut_ptr(), cap)?;
        buf.truncate(n);
        Ok(GetxattrResp {
            total_size: u32::try_from(n).map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?,
            data: buf,
        })
    }

    pub fn listxattr(
        &self,
        registry: &MountRegistry,
        req: &ListxattrReq,
    ) -> Result<ListxattrResp, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        let norm = normalize_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;

        if req.max_size == 0 {
            let sz = call_listxattr(&c_path, std::ptr::null_mut(), 0)?;
            return Ok(ListxattrResp {
                total_size: u32::try_from(sz).map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?,
                data: Vec::new(),
            });
        }

        let cap = (req.max_size as usize).min(MAX_PAYLOAD_LEN as usize);
        let mut buf = vec![0u8; cap];
        let n = call_listxattr(&c_path, buf.as_mut_ptr(), cap)?;
        buf.truncate(n);
        Ok(ListxattrResp {
            total_size: u32::try_from(n).map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?,
            data: buf,
        })
    }

    pub fn setxattr(&self, registry: &MountRegistry, req: &SetxattrReq) -> Result<(), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        let c_name = CString::new(req.name.as_str())
            .map_err(|_| os_errno_to_linux(libc::EINVAL))?;

        let darwin_flags = proto_to_darwin_xattr_flags(req.flags, true)?;

        #[cfg(target_os = "macos")]
        {
            let rc = unsafe {
                libc::setxattr(
                    c_path.as_ptr(),
                    c_name.as_ptr(),
                    req.value.as_ptr().cast(),
                    req.value.len(),
                    0,
                    darwin_flags,
                )
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
            Ok(())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = darwin_flags;
            let mut linux_flags: libc::c_int = 0;
            if (req.flags & PROTO_XATTR_CREATE) != 0 {
                linux_flags |= libc::XATTR_CREATE;
            }
            if (req.flags & PROTO_XATTR_REPLACE) != 0 {
                linux_flags |= libc::XATTR_REPLACE;
            }
            let rc = unsafe {
                libc::lsetxattr(
                    c_path.as_ptr(),
                    c_name.as_ptr(),
                    req.value.as_ptr().cast(),
                    req.value.len(),
                    linux_flags,
                )
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
            Ok(())
        }
    }

    pub fn removexattr(&self, registry: &MountRegistry, req: &RemovexattrReq) -> Result<(), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        let c_name = CString::new(req.name.as_str())
            .map_err(|_| os_errno_to_linux(libc::EINVAL))?;

        #[cfg(target_os = "macos")]
        let rc = unsafe {
            libc::removexattr(c_path.as_ptr(), c_name.as_ptr(), libc::XATTR_NOFOLLOW)
        };

        #[cfg(not(target_os = "macos"))]
        let rc = unsafe { libc::lremovexattr(c_path.as_ptr(), c_name.as_ptr()) };

        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        Ok(())
    }

    // ========================================================================
    // Internal helpers
    // ========================================================================

    fn get_or_open_parent_dir(
        &self,
        vol_id: u32,
        vol_root: &Path,
        parent_rel: &str,
    ) -> Result<Option<Arc<CachedPathFd>>, i32> {
        if let Some(cached) = self.pool.dir_fd_cache.get(vol_id, parent_rel) {
            return Ok(Some(cached));
        }
        let c_parent = resolve_host_cstr(vol_root, parent_rel)?;
        let fd = unsafe {
            libc::open(
                c_parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let raw = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if raw == libc::EACCES || raw == libc::EMFILE || raw == libc::ENFILE {
                return Ok(None);
            }
            return Err(os_errno_to_linux(raw));
        }
        Ok(Some(self.pool.dir_fd_cache.insert(
            vol_id,
            parent_rel.to_owned(),
            fd,
        )))
    }

    fn stat_path(&self, vol_id: u32, vol_root: &Path, rel_path: &str) -> Result<StatAttr, i32> {
        let norm = normalize_rel_path(rel_path)?;
        if let Some((parent_rel, base)) = split_parent_basename(&norm) {
            if let Some(dir) = self.get_or_open_parent_dir(vol_id, vol_root, parent_rel)? {
                let base_c = CString::new(base).map_err(|_| os_errno_to_linux(libc::EINVAL))?;
                return fstatat_cstr(dir.fd, &base_c);
            }
        }
        let c_path = resolve_host_cstr(vol_root, &norm)?;
        lstat_cstr(&c_path)
    }

    fn setattr_fd(&self, fd: RawFd, req: &SetattrReq) -> Result<(), i32> {
        if (req.valid & SETATTR_MODE) != 0 {
            let rc = unsafe { libc::fchmod(fd, (req.mode & 0o7777) as libc::mode_t) };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }
        if (req.valid & (SETATTR_UID | SETATTR_GID)) != 0 {
            let uid = if (req.valid & SETATTR_UID) != 0 {
                req.uid as libc::uid_t
            } else {
                u32::MAX as libc::uid_t
            };
            let gid = if (req.valid & SETATTR_GID) != 0 {
                req.gid as libc::gid_t
            } else {
                u32::MAX as libc::gid_t
            };
            let rc = unsafe { libc::fchown(fd, uid, gid) };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }
        if (req.valid & SETATTR_SIZE) != 0 {
            if req.size > i64::MAX as u64 {
                return Err(os_errno_to_linux(libc::EFBIG));
            }
            let rc = unsafe { libc::ftruncate(fd, req.size as libc::off_t) };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }
        if (req.valid & (SETATTR_ATIME | SETATTR_MTIME | SETATTR_ATIME_NOW | SETATTR_MTIME_NOW))
            != 0
        {
            let times = build_timespecs(req);
            let rc = unsafe { libc::futimens(fd, times.as_ptr()) };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }

        #[cfg(target_os = "macos")]
        {
            if (req.valid & SETATTR_FLAGS) != 0 {
                let rc = unsafe { libc::fchflags(fd, req.flags as libc::c_uint) };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
            }
            if (req.valid & SETATTR_CRTIME) != 0 {
                let mut alist: libc::attrlist = unsafe { std::mem::zeroed() };
                alist.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
                alist.commonattr = libc::ATTR_CMN_CRTIME;
                let mut ts = libc::timespec {
                    tv_sec: req.crtime_sec as libc::time_t,
                    tv_nsec: req.crtime_nsec as libc::c_long,
                };
                let rc = unsafe {
                    libc::fsetattrlist(
                        fd,
                        (&mut alist as *mut libc::attrlist).cast(),
                        (&mut ts as *mut libc::timespec).cast(),
                        std::mem::size_of::<libc::timespec>(),
                        0,
                    )
                };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
            }
        }

        Ok(())
    }

    fn setattr_path(&self, c_path: &CStr, req: &SetattrReq) -> Result<(), i32> {
        if (req.valid & SETATTR_MODE) != 0 {
            #[cfg(target_os = "macos")]
            let rc = unsafe {
                libc::fchmodat(
                    libc::AT_FDCWD,
                    c_path.as_ptr(),
                    (req.mode & 0o7777) as libc::mode_t,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };

            #[cfg(not(target_os = "macos"))]
            let rc = unsafe {
                // Linux fchmodat does not support AT_SYMLINK_NOFOLLOW on all kernels; verify not symlink first.
                let st = lstat_cstr(c_path)?;
                if FileKind::from_mode(st.mode) == Some(FileKind::Symlink) {
                    return Err(os_errno_to_linux(libc::EOPNOTSUPP));
                }
                libc::chmod(c_path.as_ptr(), (req.mode & 0o7777) as libc::mode_t)
            };

            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }
        if (req.valid & (SETATTR_UID | SETATTR_GID)) != 0 {
            let uid = if (req.valid & SETATTR_UID) != 0 {
                req.uid as libc::uid_t
            } else {
                u32::MAX as libc::uid_t
            };
            let gid = if (req.valid & SETATTR_GID) != 0 {
                req.gid as libc::gid_t
            } else {
                u32::MAX as libc::gid_t
            };
            let rc = unsafe {
                libc::fchownat(
                    libc::AT_FDCWD,
                    c_path.as_ptr(),
                    uid,
                    gid,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }
        if (req.valid & SETATTR_SIZE) != 0 {
            if req.size > i64::MAX as u64 {
                return Err(os_errno_to_linux(libc::EFBIG));
            }
            let rc = unsafe { libc::truncate(c_path.as_ptr(), req.size as libc::off_t) };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }
        if (req.valid & (SETATTR_ATIME | SETATTR_MTIME | SETATTR_ATIME_NOW | SETATTR_MTIME_NOW))
            != 0
        {
            let times = build_timespecs(req);
            let rc = unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    c_path.as_ptr(),
                    times.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                return Err(last_os_errno_linux());
            }
        }

        #[cfg(target_os = "macos")]
        {
            if (req.valid & SETATTR_FLAGS) != 0 {
                let rc = unsafe { libc::lchflags(c_path.as_ptr(), req.flags as libc::c_uint) };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
            }
            if (req.valid & SETATTR_CRTIME) != 0 {
                let mut alist: libc::attrlist = unsafe { std::mem::zeroed() };
                alist.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
                alist.commonattr = libc::ATTR_CMN_CRTIME;
                let mut ts = libc::timespec {
                    tv_sec: req.crtime_sec as libc::time_t,
                    tv_nsec: req.crtime_nsec as libc::c_long,
                };
                let rc = unsafe {
                    libc::setattrlist(
                        c_path.as_ptr(),
                        (&mut alist as *mut libc::attrlist).cast(),
                        (&mut ts as *mut libc::timespec).cast(),
                        std::mem::size_of::<libc::timespec>(),
                        libc::FSOPT_NOFOLLOW,
                    )
                };
                if rc != 0 {
                    return Err(last_os_errno_linux());
                }
            }
        }

        Ok(())
    }
}

impl Default for FsState {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Pure utility helpers
// ============================================================================

#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_NAME: u32 = 0x0000_0001;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_DEVID: u32 = 0x0000_0002;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_CRTIME: u32 = 0x0000_0200;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_MODTIME: u32 = 0x0000_0400;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_ACCTIME: u32 = 0x0000_1000;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_OWNERID: u32 = 0x0000_8000;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_GRPID: u32 = 0x0001_0000;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_FLAGS: u32 = 0x0004_0000;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_FILEID: u32 = 0x0200_0000;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;

#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_FILE_TOTALSIZE: u32 = 0x0000_0002;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_FILE_IOBLOCKSIZE: u32 = 0x0000_0008;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_FILE_DEVTYPE: u32 = 0x0000_0020;
#[cfg(any(target_os = "macos", test))]
const DARWIN_ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

#[cfg(target_os = "macos")]
const DARWIN_BULK_COMMONATTR: u32 = DARWIN_ATTR_CMN_RETURNED_ATTRS
    | DARWIN_ATTR_CMN_NAME
    | DARWIN_ATTR_CMN_DEVID
    | DARWIN_ATTR_CMN_OBJTYPE
    | DARWIN_ATTR_CMN_CRTIME
    | DARWIN_ATTR_CMN_MODTIME
    | DARWIN_ATTR_CMN_CHGTIME
    | DARWIN_ATTR_CMN_ACCTIME
    | DARWIN_ATTR_CMN_OWNERID
    | DARWIN_ATTR_CMN_GRPID
    | DARWIN_ATTR_CMN_ACCESSMASK
    | DARWIN_ATTR_CMN_FLAGS
    | DARWIN_ATTR_CMN_FILEID;

#[cfg(target_os = "macos")]
const DARWIN_BULK_FILEATTR: u32 = DARWIN_ATTR_FILE_LINKCOUNT
    | DARWIN_ATTR_FILE_TOTALSIZE
    | DARWIN_ATTR_FILE_ALLOCSIZE
    | DARWIN_ATTR_FILE_IOBLOCKSIZE
    | DARWIN_ATTR_FILE_DEVTYPE
    | DARWIN_ATTR_FILE_DATALENGTH;

#[cfg(any(target_os = "macos", test))]
const DARWIN_VREG: u32 = 1;
#[cfg(any(target_os = "macos", test))]
const DARWIN_VDIR: u32 = 2;
#[cfg(any(target_os = "macos", test))]
const DARWIN_VBLK: u32 = 3;
#[cfg(any(target_os = "macos", test))]
const DARWIN_VCHR: u32 = 4;
#[cfg(any(target_os = "macos", test))]
const DARWIN_VLNK: u32 = 5;
#[cfg(any(target_os = "macos", test))]
const DARWIN_VSOCK: u32 = 6;
#[cfg(any(target_os = "macos", test))]
const DARWIN_VFIFO: u32 = 7;

#[cfg(any(target_os = "macos", test))]
#[inline]
fn darwin_vtype_to_s_ifmt(vtype: u32) -> u32 {
    match vtype {
        DARWIN_VREG => 0o100000,
        DARWIN_VDIR => 0o040000,
        DARWIN_VBLK => 0o060000,
        DARWIN_VCHR => 0o020000,
        DARWIN_VLNK => 0o120000,
        DARWIN_VSOCK => 0o140000,
        DARWIN_VFIFO => 0o010000,
        _ => 0,
    }
}

#[cfg(any(target_os = "macos", test))]
#[inline]
fn read_u32_ne(buf: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap())
}

#[cfg(any(target_os = "macos", test))]
#[inline]
fn read_i32_ne(buf: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap())
}

#[cfg(any(target_os = "macos", test))]
#[inline]
fn read_u64_ne(buf: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap())
}

#[cfg(any(target_os = "macos", test))]
#[inline]
fn read_i64_ne(buf: &[u8], off: usize) -> i64 {
    i64::from_ne_bytes(buf[off..off + 8].try_into().unwrap())
}

/// Parses one `getattrlistbulk(2)` batch packed with `FSOPT_PACK_INVAL_ATTRS` into `DirEntryPlus`
/// entries using strict 4-byte Darwin packing without unaligned struct casts.
#[cfg(any(target_os = "macos", test))]
fn parse_getattrlistbulk_batch(
    buf: &[u8],
    count: usize,
    entries: &mut Vec<DirEntryPlus>,
) -> Result<(), i32> {
    const COMMON_END: usize = 128;
    const FILE_END: usize = 164;
    let mut pos = 0usize;

    for _ in 0..count {
        if pos + 4 > buf.len() {
            return Err(os_errno_to_linux(libc::EINVAL));
        }
        let entry_len = read_u32_ne(buf, pos) as usize;
        if entry_len < COMMON_END || pos.saturating_add(entry_len) > buf.len() {
            return Err(os_errno_to_linux(libc::EINVAL));
        }
        let entry = &buf[pos..pos + entry_len];
        pos += entry_len;

        let ret_cmn = read_u32_ne(entry, 4);
        let ret_file = read_u32_ne(entry, 16);

        if (ret_cmn & DARWIN_ATTR_CMN_NAME) == 0 {
            continue;
        }
        let name_off = read_i32_ne(entry, 24);
        let name_len = read_u32_ne(entry, 28) as usize;
        let name_start_i = 24isize.checked_add(name_off as isize).unwrap_or(-1);
        if name_start_i < 0 {
            return Err(os_errno_to_linux(libc::EINVAL));
        }
        let name_start = name_start_i as usize;
        let name_end = name_start.saturating_add(name_len);
        if name_end > entry.len() {
            return Err(os_errno_to_linux(libc::EINVAL));
        }
        let raw_name = &entry[name_start..name_end];
        let nul_pos = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_name.len());
        let name_bytes = &raw_name[..nul_pos];
        if name_bytes.is_empty() || name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            continue;
        };

        let _devid = read_i32_ne(entry, 32);
        let objtype = if (ret_cmn & DARWIN_ATTR_CMN_OBJTYPE) != 0 {
            read_u32_ne(entry, 36)
        } else {
            0
        };
        let (crtime_sec, crtime_nsec) = if (ret_cmn & DARWIN_ATTR_CMN_CRTIME) != 0 {
            (read_i64_ne(entry, 40), read_i64_ne(entry, 48).max(0) as u32)
        } else {
            (0, 0)
        };
        let (mtime_sec, mtime_nsec) = if (ret_cmn & DARWIN_ATTR_CMN_MODTIME) != 0 {
            (read_i64_ne(entry, 56), read_i64_ne(entry, 64).max(0) as u32)
        } else {
            (0, 0)
        };
        let (ctime_sec, ctime_nsec) = if (ret_cmn & DARWIN_ATTR_CMN_CHGTIME) != 0 {
            (read_i64_ne(entry, 72), read_i64_ne(entry, 80).max(0) as u32)
        } else {
            (0, 0)
        };
        let (atime_sec, atime_nsec) = if (ret_cmn & DARWIN_ATTR_CMN_ACCTIME) != 0 {
            (read_i64_ne(entry, 88), read_i64_ne(entry, 96).max(0) as u32)
        } else {
            (0, 0)
        };
        let uid = if (ret_cmn & DARWIN_ATTR_CMN_OWNERID) != 0 {
            read_u32_ne(entry, 104)
        } else {
            0
        };
        let gid = if (ret_cmn & DARWIN_ATTR_CMN_GRPID) != 0 {
            read_u32_ne(entry, 108)
        } else {
            0
        };
        let accessmask = if (ret_cmn & DARWIN_ATTR_CMN_ACCESSMASK) != 0 {
            read_u32_ne(entry, 112)
        } else {
            0
        };
        let flags = if (ret_cmn & DARWIN_ATTR_CMN_FLAGS) != 0 {
            read_u32_ne(entry, 116)
        } else {
            0
        };
        let ino = if (ret_cmn & DARWIN_ATTR_CMN_FILEID) != 0 {
            read_u64_ne(entry, 120)
        } else {
            0
        };

        let type_bits = darwin_vtype_to_s_ifmt(objtype);
        let mode = if type_bits != 0 {
            type_bits | (accessmask & 0o7777)
        } else {
            accessmask
        };

        let (size, blocks, nlink, blksize, rdev) = if objtype == DARWIN_VDIR {
            // Use nlink=1 for bulk directory entries so Linux tools like GNU find do not
            // assume leaf-directory optimization when exact subdir counts are omitted.
            (0u64, 0u64, 1u32, 4096u32, 0u32)
        } else {
            if entry.len() < FILE_END {
                return Err(os_errno_to_linux(libc::EINVAL));
            }
            let file_linkcount = read_u32_ne(entry, 128);
            let totalsize = read_i64_ne(entry, 132);
            let allocsize = read_i64_ne(entry, 140);
            let ioblocksize = read_u32_ne(entry, 148);
            let devtype = read_u32_ne(entry, 152);
            let datalength = read_i64_ne(entry, 156);

            let nlink = if (ret_file & DARWIN_ATTR_FILE_LINKCOUNT) != 0 && file_linkcount > 0 {
                file_linkcount
            } else {
                1
            };
            let size = if (ret_file & DARWIN_ATTR_FILE_DATALENGTH) != 0 {
                datalength.max(0) as u64
            } else if (ret_file & DARWIN_ATTR_FILE_TOTALSIZE) != 0 {
                totalsize.max(0) as u64
            } else {
                0
            };
            let blocks = if (ret_file & DARWIN_ATTR_FILE_ALLOCSIZE) != 0 {
                (allocsize.max(0) as u64) / 512
            } else {
                0
            };
            let blksize = if (ret_file & DARWIN_ATTR_FILE_IOBLOCKSIZE) != 0 && ioblocksize > 0 {
                ioblocksize
            } else {
                4096
            };
            let rdev = if (ret_file & DARWIN_ATTR_FILE_DEVTYPE) != 0 {
                devtype
            } else {
                0
            };
            (size, blocks, nlink, blksize, rdev)
        };

        let attr = StatAttr {
            ino,
            size,
            blocks,
            atime_sec,
            atime_nsec,
            mtime_sec,
            mtime_nsec,
            ctime_sec,
            ctime_nsec,
            crtime_sec,
            crtime_nsec,
            mode,
            nlink,
            uid,
            gid,
            rdev,
            blksize,
            flags,
        };
        let kind = FileKind::from_mode(attr.mode).unwrap_or(FileKind::Regular);
        let off = (entries.len() + 1) as u64;
        entries.push(DirEntryPlus {
            ino: attr.ino,
            off,
            kind,
            name: name.to_owned(),
            attr,
        });
    }

    Ok(())
}

fn enumerate_dir_readdir(c_path: &CStr) -> Result<Vec<DirEntryPlus>, i32> {
    let dir_ptr = unsafe { libc::opendir(c_path.as_ptr()) };
    if dir_ptr.is_null() {
        return Err(last_os_errno_linux());
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let _dir_guard = DirGuard(dir_ptr);

    let dir_fd = unsafe { libc::dirfd(dir_ptr) };
    if dir_fd < 0 {
        return Err(last_os_errno_linux());
    }

    let mut entries = Vec::new();
    loop {
        reset_errno();
        let ent = unsafe { libc::readdir(dir_ptr) };
        if ent.is_null() {
            let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if raw != 0 {
                return Err(os_errno_to_linux(raw));
            }
            break;
        }

        let name_c = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let name_bytes = name_c.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            continue;
        };

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                name_c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if raw == libc::ENOENT {
                continue;
            }
            return Err(os_errno_to_linux(raw));
        }

        let attr = stat_to_attr(&st);
        let kind = FileKind::from_mode(attr.mode).unwrap_or(FileKind::Regular);
        let off = (entries.len() + 1) as u64;
        entries.push(DirEntryPlus {
            ino: attr.ino,
            off,
            kind,
            name: name.to_owned(),
            attr,
        });
    }

    Ok(entries)
}

/// Normalizes a client-supplied relative path and rejects `..` traversal escaping the volume root.
pub fn normalize_rel_path(rel_path: &str) -> Result<String, i32> {
    if rel_path.as_bytes().contains(&0) {
        return Err(os_errno_to_linux(libc::EINVAL));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in rel_path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(os_errno_to_linux(libc::EACCES));
                }
            }
            normal => parts.push(normal),
        }
    }
    Ok(parts.join("/"))
}

fn normalize_nonempty_rel_path(rel_path: &str) -> Result<String, i32> {
    let norm = normalize_rel_path(rel_path)?;
    if norm.is_empty() {
        return Err(os_errno_to_linux(libc::EBUSY));
    }
    Ok(norm)
}

fn split_parent_basename(norm_rel: &str) -> Option<(&str, &str)> {
    if norm_rel.is_empty() {
        return None;
    }
    match norm_rel.rsplit_once('/') {
        Some((parent, base)) => Some((parent, base)),
        None => Some(("", norm_rel)),
    }
}

fn resolve_host_cstr(vol_root: &Path, norm_rel: &str) -> Result<CString, i32> {
    let full = if norm_rel.is_empty() {
        vol_root.to_path_buf()
    } else {
        vol_root.join(norm_rel)
    };
    CString::new(full.as_os_str().as_bytes()).map_err(|_| os_errno_to_linux(libc::EINVAL))
}

#[inline]
fn set_fd_mtime(fd: RawFd, mtime_sec: i64, mtime_nsec: u32) -> Result<(), i32> {
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: mtime_sec as libc::time_t,
            tv_nsec: mtime_nsec as libc::c_long,
        },
    ];
    let rc = unsafe { libc::futimens(fd, times.as_ptr()) };
    if rc != 0 {
        return Err(last_os_errno_linux());
    }
    Ok(())
}

#[inline]
fn build_timespecs(req: &SetattrReq) -> [libc::timespec; 2] {
    let atime = if (req.valid & SETATTR_ATIME_NOW) != 0 {
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        }
    } else if (req.valid & SETATTR_ATIME) != 0 {
        libc::timespec {
            tv_sec: req.atime_sec as libc::time_t,
            tv_nsec: req.atime_nsec as libc::c_long,
        }
    } else {
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        }
    };

    let mtime = if (req.valid & SETATTR_MTIME_NOW) != 0 {
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        }
    } else if (req.valid & SETATTR_MTIME) != 0 {
        libc::timespec {
            tv_sec: req.mtime_sec as libc::time_t,
            tv_nsec: req.mtime_nsec as libc::c_long,
        }
    } else {
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        }
    };

    [atime, mtime]
}

fn fstat_fd(fd: RawFd) -> Result<StatAttr, i32> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return Err(last_os_errno_linux());
    }
    Ok(stat_to_attr(&st))
}

fn fstatat_cstr(dir_fd: RawFd, name: &CStr) -> Result<StatAttr, i32> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(last_os_errno_linux());
    }
    Ok(stat_to_attr(&st))
}

fn lstat_cstr(path: &CStr) -> Result<StatAttr, i32> {
    fstatat_cstr(libc::AT_FDCWD, path)
}

#[inline]
fn stat_to_attr(st: &libc::stat) -> StatAttr {
    #[cfg(target_os = "macos")]
    {
        StatAttr {
            ino: st.st_ino as u64,
            size: st.st_size.max(0) as u64,
            blocks: st.st_blocks.max(0) as u64,
            atime_sec: st.st_atime as i64,
            atime_nsec: st.st_atime_nsec.max(0) as u32,
            mtime_sec: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec.max(0) as u32,
            ctime_sec: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec.max(0) as u32,
            crtime_sec: st.st_birthtime as i64,
            crtime_nsec: st.st_birthtime_nsec.max(0) as u32,
            mode: st.st_mode as u32,
            nlink: st.st_nlink as u32,
            uid: st.st_uid,
            gid: st.st_gid,
            rdev: st.st_rdev as u32,
            blksize: st.st_blksize.max(0) as u32,
            flags: st.st_flags,
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        StatAttr {
            ino: st.st_ino as u64,
            size: st.st_size.max(0) as u64,
            blocks: st.st_blocks.max(0) as u64,
            atime_sec: st.st_atime as i64,
            atime_nsec: st.st_atime_nsec.max(0) as u32,
            mtime_sec: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec.max(0) as u32,
            ctime_sec: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec.max(0) as u32,
            crtime_sec: 0,
            crtime_nsec: 0,
            mode: st.st_mode as u32,
            nlink: st.st_nlink as u32,
            uid: st.st_uid,
            gid: st.st_gid,
            rdev: st.st_rdev as u32,
            blksize: st.st_blksize.max(0) as u32,
            flags: 0,
        }
    }
}

#[inline]
fn proto_to_os_open_flags(proto_flags: u32, writeback_safe: bool) -> libc::c_int {
    #[cfg(target_os = "macos")]
    {
        anymacfs_proto::fs::proto_to_darwin_open_flags(proto_flags, writeback_safe)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let acc = proto_flags & PROTO_O_ACCMODE;
        let mut out = match acc {
            PROTO_O_WRONLY => {
                if writeback_safe {
                    libc::O_RDWR
                } else {
                    libc::O_WRONLY
                }
            }
            PROTO_O_RDWR => libc::O_RDWR,
            _ => libc::O_RDONLY,
        };
        if (proto_flags & PROTO_O_CREAT) != 0 {
            out |= libc::O_CREAT;
        }
        if (proto_flags & PROTO_O_EXCL) != 0 {
            out |= libc::O_EXCL;
        }
        if (proto_flags & PROTO_O_TRUNC) != 0 {
            out |= libc::O_TRUNC;
        }
        if !writeback_safe && (proto_flags & PROTO_O_APPEND) != 0 {
            out |= libc::O_APPEND;
        }
        if (proto_flags & PROTO_O_NONBLOCK) != 0 {
            out |= libc::O_NONBLOCK;
        }
        if (proto_flags & PROTO_O_SYNC) != 0 {
            out |= libc::O_SYNC;
        }
        if (proto_flags & PROTO_O_NOFOLLOW) != 0 {
            out |= libc::O_NOFOLLOW;
        }
        if (proto_flags & PROTO_O_DIRECTORY) != 0 {
            out |= libc::O_DIRECTORY;
        }
        out
    }
}

fn pread_loop(fd: RawFd, dst: &mut [u8], offset: u64) -> Result<usize, i32> {
    let mut total = 0usize;
    while total < dst.len() {
        let off = (offset + total as u64) as libc::off_t;
        let n = unsafe {
            libc::pread(
                fd,
                dst[total..].as_mut_ptr().cast(),
                dst.len() - total,
                off,
            )
        };
        if n == 0 {
            break;
        }
        if n < 0 {
            let raw = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if raw == libc::EINTR {
                continue;
            }
            return Err(os_errno_to_linux(raw));
        }
        total += n as usize;
    }
    Ok(total)
}

fn pwrite_loop(fd: RawFd, src: &[u8], offset: u64) -> Result<usize, i32> {
    let mut total = 0usize;
    while total < src.len() {
        let off = (offset + total as u64) as libc::off_t;
        let n = unsafe {
            libc::pwrite(
                fd,
                src[total..].as_ptr().cast(),
                src.len() - total,
                off,
            )
        };
        if n < 0 {
            let raw = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if raw == libc::EINTR {
                continue;
            }
            return Err(os_errno_to_linux(raw));
        }
        if n == 0 {
            return Err(os_errno_to_linux(libc::EIO));
        }
        total += n as usize;
    }
    Ok(total)
}

fn call_getxattr(
    c_path: &CStr,
    c_name: &CStr,
    buf: *mut u8,
    size: usize,
) -> Result<usize, i32> {
    #[cfg(target_os = "macos")]
    let rc = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            buf.cast(),
            size,
            0,
            libc::XATTR_NOFOLLOW,
        )
    };

    #[cfg(not(target_os = "macos"))]
    let rc = unsafe { libc::lgetxattr(c_path.as_ptr(), c_name.as_ptr(), buf.cast(), size) };

    if rc < 0 {
        return Err(last_os_errno_linux());
    }
    Ok(rc as usize)
}

fn call_listxattr(c_path: &CStr, buf: *mut u8, size: usize) -> Result<usize, i32> {
    #[cfg(target_os = "macos")]
    let rc = unsafe {
        libc::listxattr(
            c_path.as_ptr(),
            buf.cast::<libc::c_char>(),
            size,
            libc::XATTR_NOFOLLOW,
        )
    };

    #[cfg(not(target_os = "macos"))]
    let rc = unsafe { libc::llistxattr(c_path.as_ptr(), buf.cast::<libc::c_char>(), size) };

    if rc < 0 {
        return Err(last_os_errno_linux());
    }
    Ok(rc as usize)
}

#[cfg(target_os = "macos")]
#[inline]
fn reset_errno() {
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(not(target_os = "macos"))]
#[inline]
fn reset_errno() {
    unsafe {
        *libc::__errno_location() = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diskutil::ActiveMount;

    fn make_test_env(tag: &str, read_only: bool) -> (PathBuf, MountRegistry, FsState, u32) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!(
                "{tag}_{}_{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let registry = MountRegistry::new();
        let vol_id = registry.allocate_vol_id();
        registry.register(ActiveMount {
            vol_id,
            disk_id: "disk99".into(),
            container_dev: None,
            dev_id: "disk99s1".into(),
            name: "TestVol".into(),
            uuid: "0000-1111".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only,
            disk_ejectable: false,
        });

        let fs = FsState::new();
        fs.sync_volumes(&registry);
        (root, registry, fs, vol_id)
    }

    #[test]
    fn path_normalization_rejects_escape() {
        assert_eq!(normalize_rel_path(""), Ok(String::new()));
        assert_eq!(normalize_rel_path("/"), Ok(String::new()));
        assert_eq!(normalize_rel_path("./a//b/../c"), Ok("a/c".to_string()));
        assert_eq!(
            normalize_rel_path("../etc/passwd"),
            Err(os_errno_to_linux(libc::EACCES))
        );
        assert_eq!(
            normalize_rel_path("a/../../b"),
            Err(os_errno_to_linux(libc::EACCES))
        );
        assert_eq!(
            normalize_rel_path("bad\0name"),
            Err(os_errno_to_linux(libc::EINVAL))
        );
    }

    #[test]
    fn read_only_enforcement_blocks_mutations() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_ro", true);
        std::fs::write(root.join("existing.txt"), b"hello").unwrap();

        // Reads/lookups succeed
        let attr = fs
            .lookup(&reg, &PathTarget::new(vol_id, "existing.txt"))
            .unwrap();
        assert_eq!(attr.size, 5);

        let open_ro = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    rel_path: "existing.txt".into(),
                    flags: PROTO_O_RDONLY,
                    mode: 0,
                },
            )
            .unwrap();
        let data = fs
            .read(&ReadReq {
                vol_id,
                fh: open_ro.fh,
                offset: 0,
                size: 16,
            })
            .unwrap();
        assert_eq!(data.as_slice(), b"hello");
        fs.release(&ReleaseReq {
            vol_id,
            fh: open_ro.fh,
            flags: 0,
        })
        .unwrap();

        let erofs = os_errno_to_linux(libc::EROFS);
        assert_eq!(
            fs.open(
                &reg,
                &OpenReq {
                    vol_id,
                    rel_path: "new.txt".into(),
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    mode: 0o644,
                },
            )
            .err(),
            Some(erofs)
        );
        assert_eq!(
            fs.mkdir(
                &reg,
                &MkdirReq {
                    vol_id,
                    rel_path: "dir".into(),
                    mode: 0o755,
                    umask: 0,
                },
            )
            .err(),
            Some(erofs)
        );
        assert_eq!(
            fs.unlink(&reg, &PathTarget::new(vol_id, "existing.txt")).err(),
            Some(erofs)
        );
        assert_eq!(
            fs.rename(
                &reg,
                &RenameReq {
                    vol_id,
                    old_path: "existing.txt".into(),
                    new_path: "moved.txt".into(),
                    flags: 0,
                },
            )
            .err(),
            Some(erofs)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_read_write_append_strip_truncate_and_unlinked_while_open() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_rw", false);

        // Open with O_WRONLY | O_CREAT | O_APPEND: agent upgrades to O_RDWR and strips O_APPEND
        // so pwrite at offset 2 overwrites bytes [2..5] instead of appending to EOF.
        let resp = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    rel_path: "data.bin".into(),
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_APPEND,
                    mode: 0o644,
                },
            )
            .unwrap();
        assert_eq!(resp.open_flags & PROTO_O_APPEND, 0);

        let w1 = fs
            .write(
                &WriteHeader {
                    vol_id,
                    fh: resp.fh,
                    offset: 0,
                    write_flags: 0,
                },
                b"abcdef",
            )
            .unwrap();
        assert_eq!(w1.written, 6);

        let w2 = fs
            .write(
                &WriteHeader {
                    vol_id,
                    fh: resp.fh,
                    offset: 2,
                    write_flags: 0,
                },
                b"XYZ",
            )
            .unwrap();
        assert_eq!(w2.written, 3);

        // Read back through the same handle (works even though client passed O_WRONLY!)
        let r1 = fs
            .read(&ReadReq {
                vol_id,
                fh: resp.fh,
                offset: 0,
                size: 16,
            })
            .unwrap();
        assert_eq!(r1.as_slice(), b"abXYZf");

        // Unlink while open: fd MUST remain pinned and readable/writable until OP_RELEASE
        fs.unlink(&reg, &PathTarget::new(vol_id, "data.bin")).unwrap();
        assert_eq!(
            fs.lookup(&reg, &PathTarget::new(vol_id, "data.bin")).err(),
            Some(os_errno_to_linux(libc::ENOENT))
        );

        let r2 = fs
            .read(&ReadReq {
                vol_id,
                fh: resp.fh,
                offset: 1,
                size: 4,
            })
            .unwrap();
        assert_eq!(r2.as_slice(), b"bXYZ");

        // Truncate via handle setattr
        let sa = fs
            .setattr(
                &reg,
                &SetattrReq {
                    target: NodeTarget::Handle(anymacfs_proto::fs::HandleTarget::new(vol_id, resp.fh)),
                    valid: SETATTR_SIZE,
                    mode: 0,
                    uid: 0,
                    gid: 0,
                    size: 3,
                    atime_sec: 0,
                    atime_nsec: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    crtime_sec: 0,
                    crtime_nsec: 0,
                    flags: 0,
                },
            )
            .unwrap();
        assert_eq!(sa.size, 3);

        fs.flush(&FlushReq {
            vol_id,
            fh: resp.fh,
            lock_owner: 1,
        })
        .unwrap();
        fs.fsync(&FsyncReq {
            vol_id,
            fh: resp.fh,
            datasync: true,
        })
        .unwrap();
        fs.release(&ReleaseReq {
            vol_id,
            fh: resp.fh,
            flags: 0,
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlink_hardlink_mknod_rename_noreplace_exchange_and_statfs() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_links", false);
        std::fs::write(root.join("alpha.txt"), b"alpha").unwrap();
        std::fs::write(root.join("beta.txt"), b"beta").unwrap();

        // Symlink & readlink
        let sym_attr = fs
            .symlink(
                &reg,
                &SymlinkReq {
                    vol_id,
                    link_path: "sym".into(),
                    target: "alpha.txt".into(),
                },
            )
            .unwrap();
        assert_eq!(FileKind::from_mode(sym_attr.mode), Some(FileKind::Symlink));
        let rl = fs.readlink(&reg, &PathTarget::new(vol_id, "sym")).unwrap();
        assert_eq!(rl.target, "alpha.txt");

        // Hardlink -> nlink == 2
        let link_attr = fs
            .link(
                &reg,
                &LinkReq {
                    vol_id,
                    existing_path: "alpha.txt".into(),
                    new_path: "alpha_hard.txt".into(),
                },
            )
            .unwrap();
        assert_eq!(link_attr.nlink, 2);

        // FIFO mknod
        let fifo_attr = fs
            .mknod(
                &reg,
                &MknodReq {
                    vol_id,
                    rel_path: "my_fifo".into(),
                    mode: 0o010644,
                    rdev: 0,
                    umask: 0o022,
                },
            )
            .unwrap();
        assert_eq!(FileKind::from_mode(fifo_attr.mode), Some(FileKind::Fifo));

        // Rename NOREPLACE fails with EEXIST when target exists
        assert_eq!(
            fs.rename(
                &reg,
                &RenameReq {
                    vol_id,
                    old_path: "alpha.txt".into(),
                    new_path: "beta.txt".into(),
                    flags: PROTO_RENAME_NOREPLACE,
                },
            )
            .err(),
            Some(os_errno_to_linux(libc::EEXIST))
        );

        // Rename EXCHANGE swaps contents atomically
        fs.rename(
            &reg,
            &RenameReq {
                vol_id,
                old_path: "alpha.txt".into(),
                new_path: "beta.txt".into(),
                flags: PROTO_RENAME_EXCHANGE,
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(root.join("alpha.txt")).unwrap(), b"beta");
        assert_eq!(std::fs::read(root.join("beta.txt")).unwrap(), b"alpha");

        // Statfs
        let sf = fs.statfs(&reg, &StatfsReq { vol_id }).unwrap();
        assert!(sf.bsize > 0);
        assert!(sf.blocks > 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn readdirplus_pagination_over_1200_files() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_readdir", false);
        fs.mkdir(
            &reg,
            &MkdirReq {
                vol_id,
                rel_path: "many".into(),
                mode: 0o755,
                umask: 0,
            },
        )
        .unwrap();

        let total_files = 1200usize;
        for i in 0..total_files {
            std::fs::write(root.join(format!("many/file_{i:04}.txt")), b"x").unwrap();
        }

        let dh = fs.opendir(&reg, &PathTarget::new(vol_id, "many")).unwrap();
        let mut collected = Vec::new();
        let mut offset = 0u64;
        loop {
            let page = fs
                .readdirplus(&ReaddirPlusReq {
                    vol_id,
                    dh,
                    offset,
                    max_bytes: 4096,
                })
                .unwrap();
            assert!(!page.entries.is_empty() || page.eof);
            if let Some(last) = page.entries.last() {
                offset = last.off;
            }
            collected.extend(page.entries);
            if page.eof {
                break;
            }
        }
        fs.releasedir(&ReleasedirReq { vol_id, dh }).unwrap();

        assert_eq!(collected.len(), total_files);
        let mut names: std::collections::HashSet<String> =
            collected.into_iter().map(|e| e.name).collect();
        assert_eq!(names.len(), total_files);
        assert!(names.remove("file_0000.txt"));
        assert!(names.remove("file_1199.txt"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn xattr_roundtrip_or_graceful_eopnotsupp() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_xattr", false);
        std::fs::write(root.join("x.txt"), b"xattr").unwrap();

        let set_res = fs.setxattr(
            &reg,
            &SetxattrReq {
                vol_id,
                rel_path: "x.txt".into(),
                name: "user.anymacfs".into(),
                value: b"val1".to_vec(),
                flags: PROTO_XATTR_CREATE,
            },
        );
        if let Err(e) = set_res {
            // Some tmpfs/container filesystems disallow user.* xattrs; verify graceful errno.
            assert!(
                e == os_errno_to_linux(libc::EOPNOTSUPP) || e == os_errno_to_linux(libc::EPERM),
                "unexpected xattr error: {e}"
            );
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        // Duplicate CREATE fails with EEXIST
        assert_eq!(
            fs.setxattr(
                &reg,
                &SetxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    name: "user.anymacfs".into(),
                    value: b"val2".to_vec(),
                    flags: PROTO_XATTR_CREATE,
                },
            )
            .err(),
            Some(os_errno_to_linux(libc::EEXIST))
        );

        // REPLACE updates value
        fs.setxattr(
            &reg,
            &SetxattrReq {
                vol_id,
                rel_path: "x.txt".into(),
                name: "user.anymacfs".into(),
                value: b"val_updated".to_vec(),
                flags: PROTO_XATTR_REPLACE,
            },
        )
        .unwrap();

        // Size query (max_size == 0)
        let sz_q = fs
            .getxattr(
                &reg,
                &GetxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    name: "user.anymacfs".into(),
                    max_size: 0,
                },
            )
            .unwrap();
        assert_eq!(sz_q.total_size, 11);
        assert!(sz_q.data.is_empty());

        // Too-small buffer returns ERANGE
        assert_eq!(
            fs.getxattr(
                &reg,
                &GetxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    name: "user.anymacfs".into(),
                    max_size: 4,
                },
            )
            .err(),
            Some(os_errno_to_linux(libc::ERANGE))
        );

        // Full read
        let gx = fs
            .getxattr(
                &reg,
                &GetxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    name: "user.anymacfs".into(),
                    max_size: 64,
                },
            )
            .unwrap();
        assert_eq!(gx.data, b"val_updated");

        // Listxattr size query & full read
        let lx0 = fs
            .listxattr(
                &reg,
                &ListxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    max_size: 0,
                },
            )
            .unwrap();
        assert!(lx0.total_size >= "user.anymacfs\0".len() as u32);
        let lx = fs
            .listxattr(
                &reg,
                &ListxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    max_size: lx0.total_size + 16,
                },
            )
            .unwrap();
        assert!(lx
            .data
            .windows("user.anymacfs".len())
            .any(|w| w == b"user.anymacfs"));

        // Removexattr
        fs.removexattr(
            &reg,
            &RemovexattrReq {
                vol_id,
                rel_path: "x.txt".into(),
                name: "user.anymacfs".into(),
            },
        )
        .unwrap();
        assert_eq!(
            fs.getxattr(
                &reg,
                &GetxattrReq {
                    vol_id,
                    rel_path: "x.txt".into(),
                    name: "user.anymacfs".into(),
                    max_size: 64,
                },
            )
            .err(),
            Some(os_errno_to_linux(libc::ENODATA))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn adversarial_path_traversal_and_nul_byte_rejected() {
        // `..` escaping volume root MUST be rejected with EACCES
        assert_eq!(normalize_rel_path(".."), Err(os_errno_to_linux(libc::EACCES)));
        assert_eq!(
            normalize_rel_path("../etc/passwd"),
            Err(os_errno_to_linux(libc::EACCES))
        );
        assert_eq!(
            normalize_rel_path("a/../../etc/passwd"),
            Err(os_errno_to_linux(libc::EACCES))
        );
        // Contained `..` normalizes cleanly inside volume root
        assert_eq!(normalize_rel_path("a/b/../c"), Ok("a/c".to_string()));
        // NUL byte anywhere in path MUST be rejected with EINVAL
        assert_eq!(
            normalize_rel_path("a/b\0c"),
            Err(os_errno_to_linux(libc::EINVAL))
        );
        assert_eq!(
            normalize_rel_path("\0"),
            Err(os_errno_to_linux(libc::EINVAL))
        );
    }

    #[test]
    fn opendir_with_initial_packs_full_small_dir_and_paginates_large_dir() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_opendir_init", false);
        std::fs::create_dir_all(root.join("small")).unwrap();
        for i in 0..10 {
            std::fs::write(root.join(format!("small/f_{i}.txt")), b"abc").unwrap();
        }

        // Small directory fits completely in 256 KiB -> eof == true, 0 ReaddirPlus RPCs needed
        let (dh, initial) = fs
            .opendir_with_initial(&reg, &PathTarget::new(vol_id, "small"), 256 * 1024)
            .unwrap();
        assert!(initial.eof);
        assert_eq!(initial.entries.len(), 10);
        fs.releasedir(&ReleasedirReq { vol_id, dh }).unwrap();

        // Tiny budget forces partial first batch with eof == false, followed by readdirplus
        let (dh2, initial2) = fs
            .opendir_with_initial(&reg, &PathTarget::new(vol_id, "small"), 400)
            .unwrap();
        assert!(!initial2.eof);
        assert!(!initial2.entries.is_empty());
        assert!(initial2.entries.len() < 10);

        let mut all = initial2.entries;
        let mut off = all.last().unwrap().off;
        loop {
            let page = fs
                .readdirplus(&ReaddirPlusReq {
                    vol_id,
                    dh: dh2,
                    offset: off,
                    max_bytes: 4096,
                })
                .unwrap();
            if let Some(last) = page.entries.last() {
                off = last.off;
            }
            all.extend(page.entries);
            if page.eof {
                break;
            }
        }
        assert_eq!(all.len(), 10);
        fs.releasedir(&ReleasedirReq { vol_id, dh: dh2 }).unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_file_range_full_partial_and_errors() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_cfr", false);
        let payload: Vec<u8> = (0..(1500 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(root.join("src.bin"), &payload).unwrap();

        let src_open = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    rel_path: "src.bin".into(),
                    flags: PROTO_O_RDONLY,
                    mode: 0,
                },
            )
            .unwrap();
        let dst_open = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    rel_path: "dst.bin".into(),
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_TRUNC,
                    mode: 0o644,
                },
            )
            .unwrap();

        // Cross-volume returns EXDEV
        assert_eq!(
            fs.copy_file_range(
                &reg,
                &CopyFileRangeReq {
                    src_vol_id: vol_id,
                    src_fh: src_open.fh,
                    src_off: 0,
                    dst_vol_id: vol_id + 1,
                    dst_fh: dst_open.fh,
                    dst_off: 0,
                    len: 1024,
                    flags: 0,
                    src_rel_path: "src.bin".into(),
                    dst_rel_path: "dst.bin".into(),
                },
            )
            .err(),
            Some(os_errno_to_linux(libc::EXDEV))
        );

        // Full copy
        let resp = fs
            .copy_file_range(
                &reg,
                &CopyFileRangeReq {
                    src_vol_id: vol_id,
                    src_fh: src_open.fh,
                    src_off: 0,
                    dst_vol_id: vol_id,
                    dst_fh: dst_open.fh,
                    dst_off: 0,
                    len: payload.len() as u64,
                    flags: 0,
                    src_rel_path: "src.bin".into(),
                    dst_rel_path: "dst.bin".into(),
                },
            )
            .unwrap();
        assert_eq!(resp.copied, payload.len() as u64);
        assert_eq!(resp.dst_attr.size, payload.len() as u64);
        assert_eq!(std::fs::read(root.join("dst.bin")).unwrap(), payload);

        // Unaligned partial range copy into a second destination
        let dst2_open = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    rel_path: "dst_partial.bin".into(),
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_TRUNC,
                    mode: 0o644,
                },
            )
            .unwrap();
        let part = fs
            .copy_file_range(
                &reg,
                &CopyFileRangeReq {
                    src_vol_id: vol_id,
                    src_fh: src_open.fh,
                    src_off: 12345,
                    dst_vol_id: vol_id,
                    dst_fh: dst2_open.fh,
                    dst_off: 100,
                    len: 120_000,
                    flags: 0,
                    src_rel_path: "src.bin".into(),
                    dst_rel_path: "dst_partial.bin".into(),
                },
            )
            .unwrap();
        assert!(!part.cloned);
        assert_eq!(part.copied, 120_000);
        let dst2_bytes = std::fs::read(root.join("dst_partial.bin")).unwrap();
        assert_eq!(dst2_bytes.len(), 120_100);
        assert_eq!(&dst2_bytes[..100], &[0u8; 100]);
        assert_eq!(&dst2_bytes[100..], &payload[12345..12345 + 120_000]);

        fs.release(&ReleaseReq {
            vol_id,
            fh: src_open.fh,
            flags: 0,
        })
        .unwrap();
        fs.release(&ReleaseReq {
            vol_id,
            fh: dst_open.fh,
            flags: 0,
        })
        .unwrap();
        fs.release(&ReleaseReq {
            vol_id,
            fh: dst2_open.fh,
            flags: 0,
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_getattrlistbulk_batch_decodes_file_and_dir_entries() {
        fn build_entry(
            name: &str,
            objtype: u32,
            ino: u64,
            mode_perms: u32,
            flags: u32,
            size: i64,
            alloc: i64,
            nlink: u32,
        ) -> Vec<u8> {
            let is_dir = objtype == DARWIN_VDIR;
            let fixed_len = if is_dir { 128usize } else { 164usize };
            let name_bytes = name.as_bytes();
            let name_with_nul = name_bytes.len() + 1;
            let padded_name = (name_with_nul + 3) & !3;
            let total_len = fixed_len + padded_name;
            let mut e = vec![0u8; total_len];

            let ret_cmn = DARWIN_ATTR_CMN_RETURNED_ATTRS
                | DARWIN_ATTR_CMN_NAME
                | DARWIN_ATTR_CMN_DEVID
                | DARWIN_ATTR_CMN_OBJTYPE
                | DARWIN_ATTR_CMN_CRTIME
                | DARWIN_ATTR_CMN_MODTIME
                | DARWIN_ATTR_CMN_CHGTIME
                | DARWIN_ATTR_CMN_ACCTIME
                | DARWIN_ATTR_CMN_OWNERID
                | DARWIN_ATTR_CMN_GRPID
                | DARWIN_ATTR_CMN_ACCESSMASK
                | DARWIN_ATTR_CMN_FLAGS
                | DARWIN_ATTR_CMN_FILEID;
            let ret_file = if is_dir {
                0
            } else {
                DARWIN_ATTR_FILE_LINKCOUNT
                    | DARWIN_ATTR_FILE_TOTALSIZE
                    | DARWIN_ATTR_FILE_ALLOCSIZE
                    | DARWIN_ATTR_FILE_IOBLOCKSIZE
                    | DARWIN_ATTR_FILE_DEVTYPE
                    | DARWIN_ATTR_FILE_DATALENGTH
            };

            e[0..4].copy_from_slice(&(total_len as u32).to_ne_bytes());
            e[4..8].copy_from_slice(&ret_cmn.to_ne_bytes());
            e[16..20].copy_from_slice(&ret_file.to_ne_bytes());
            // attrreference_t at offset 24 -> points to fixed_len
            e[24..28].copy_from_slice(&((fixed_len - 24) as i32).to_ne_bytes());
            e[28..32].copy_from_slice(&(name_with_nul as u32).to_ne_bytes());
            e[32..36].copy_from_slice(&1i32.to_ne_bytes()); // devid
            e[36..40].copy_from_slice(&objtype.to_ne_bytes());
            e[40..48].copy_from_slice(&1_700_000_001i64.to_ne_bytes()); // crtime sec
            e[48..56].copy_from_slice(&111i64.to_ne_bytes()); // crtime nsec
            e[56..64].copy_from_slice(&1_700_000_002i64.to_ne_bytes()); // mtime sec
            e[64..72].copy_from_slice(&222i64.to_ne_bytes()); // mtime nsec
            e[72..80].copy_from_slice(&1_700_000_003i64.to_ne_bytes()); // ctime sec
            e[80..88].copy_from_slice(&333i64.to_ne_bytes()); // ctime nsec
            e[88..96].copy_from_slice(&1_700_000_004i64.to_ne_bytes()); // atime sec
            e[96..104].copy_from_slice(&444i64.to_ne_bytes()); // atime nsec
            e[104..108].copy_from_slice(&501u32.to_ne_bytes()); // uid
            e[108..112].copy_from_slice(&20u32.to_ne_bytes()); // gid
            e[112..116].copy_from_slice(&mode_perms.to_ne_bytes());
            e[116..120].copy_from_slice(&flags.to_ne_bytes());
            e[120..128].copy_from_slice(&ino.to_ne_bytes());

            if !is_dir {
                e[128..132].copy_from_slice(&nlink.to_ne_bytes());
                e[132..140].copy_from_slice(&(size + 16).to_ne_bytes()); // totalsize (with rsrc)
                e[140..148].copy_from_slice(&alloc.to_ne_bytes());
                e[148..152].copy_from_slice(&4096u32.to_ne_bytes());
                e[152..156].copy_from_slice(&0u32.to_ne_bytes());
                e[156..164].copy_from_slice(&size.to_ne_bytes()); // datalength == st_size
            }
            e[fixed_len..fixed_len + name_bytes.len()].copy_from_slice(name_bytes);
            e
        }

        let mut batch = Vec::new();
        batch.extend(build_entry("hello.txt", DARWIN_VREG, 1001, 0o644, 0x20, 8192, 8192, 2));
        batch.extend(build_entry("subdir", DARWIN_VDIR, 1002, 0o755, 0, 0, 0, 1));

        let mut out = Vec::new();
        parse_getattrlistbulk_batch(&batch, 2, &mut out).unwrap();
        assert_eq!(out.len(), 2);

        assert_eq!(out[0].name, "hello.txt");
        assert_eq!(out[0].kind, FileKind::Regular);
        assert_eq!(out[0].ino, 1001);
        assert_eq!(out[0].attr.mode, 0o100644);
        assert_eq!(out[0].attr.size, 8192);
        assert_eq!(out[0].attr.blocks, 16);
        assert_eq!(out[0].attr.nlink, 2);
        assert_eq!(out[0].attr.uid, 501);
        assert_eq!(out[0].attr.gid, 20);
        assert_eq!(out[0].attr.flags, 0x20);
        assert_eq!(out[0].attr.crtime_sec, 1_700_000_001);
        assert_eq!(out[0].attr.mtime_sec, 1_700_000_002);

        assert_eq!(out[1].name, "subdir");
        assert_eq!(out[1].kind, FileKind::Directory);
        assert_eq!(out[1].ino, 1002);
        assert_eq!(out[1].attr.mode, 0o040755);
        assert_eq!(out[1].attr.nlink, 1);
    }

    #[test]
    fn write_close_data_mtime_sync_and_always_closes_on_error() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_write_close", false);

        // 1. Write + set_mtime + fsync in a single write_close
        let opened = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_TRUNC,
                    mode: 0o644,
                    rel_path: "wc.bin".into(),
                },
            )
            .unwrap();
        let wc_resp = fs
            .write_close(
                &WriteCloseHeader {
                    vol_id,
                    fh: opened.fh,
                    offset: 0,
                    flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_SET_MTIME | WRITE_CLOSE_FSYNC,
                    mtime_sec: 1_700_000_555,
                    mtime_nsec: 123_000_000,
                },
                b"fused-write-close",
            )
            .unwrap();
        assert_eq!(wc_resp.written, 17);
        assert_eq!(fs.pool.active_fds.len(), 0);
        assert_eq!(std::fs::read(root.join("wc.bin")).unwrap(), b"fused-write-close");
        let st = fs
            .lookup(
                &reg,
                &LookupReq {
                    vol_id,
                    rel_path: "wc.bin".into(),
                },
            )
            .unwrap();
        assert_eq!(st.mtime_sec, 1_700_000_555);

        // 2. Write-close on a read-only open handle with HAS_DATA returns EBADF AND still closes fh
        let ro_open = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_RDONLY,
                    mode: 0,
                    rel_path: "wc.bin".into(),
                },
            )
            .unwrap();
        assert_eq!(fs.pool.active_fds.len(), 1);
        let err = fs
            .write_close(
                &WriteCloseHeader {
                    vol_id,
                    fh: ro_open.fh,
                    offset: 0,
                    flags: WRITE_CLOSE_HAS_DATA,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                },
                b"should-fail",
            )
            .unwrap_err();
        assert_eq!(err, os_errno_to_linux(libc::EBADF));
        assert_eq!(
            fs.pool.active_fds.len(),
            0,
            "write_close must remove and close fh even when write fails"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_release_closes_valid_and_ignores_ebadf() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_batch_release", false);
        std::fs::write(root.join("f.txt"), b"data").unwrap();

        let mut fhs = Vec::new();
        for _ in 0..4 {
            let o = fs
                .open(
                    &reg,
                    &OpenReq {
                        vol_id,
                        flags: PROTO_O_RDONLY,
                        mode: 0,
                        rel_path: "f.txt".into(),
                    },
                )
                .unwrap();
            fhs.push(o.fh);
        }
        assert_eq!(fs.pool.active_fds.len(), 4);

        let resp = fs
            .batch_release(&BatchReleaseReq {
                handles: vec![
                    anymacfs_proto::fs::HandleTarget::new(vol_id, fhs[0]),
                    anymacfs_proto::fs::HandleTarget::new(vol_id, 999_999), // EBADF
                    anymacfs_proto::fs::HandleTarget::new(vol_id, fhs[1]),
                    anymacfs_proto::fs::HandleTarget::new(vol_id, fhs[2]),
                ],
            })
            .unwrap();
        assert_eq!(resp.closed, 3);
        assert_eq!(resp.first_errno, 0);
        assert_eq!(fs.pool.active_fds.len(), 1);
        assert!(fs.pool.active_fds.get(vol_id, fhs[3]).is_ok());

        fs.release(&ReleaseReq {
            vol_id,
            fh: fhs[3],
            flags: 0,
        })
        .unwrap();
        assert_eq!(fs.pool.active_fds.len(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stateless_opendir_skips_open_dirs_and_releasedir_succeeds() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_stateless_dir", false);
        std::fs::create_dir_all(root.join("small")).unwrap();
        for i in 0..5 {
            std::fs::write(root.join(format!("small/f{i}.txt")), b"x").unwrap();
        }

        // Small dir fits in budget -> eof == true, stateless handle, nothing in open_dirs
        let (dh, resp) = fs
            .opendir_with_initial(&reg, &PathTarget::new(vol_id, "small"), 64 * 1024)
            .unwrap();
        assert!(resp.eof);
        assert_eq!(resp.entries.len(), 5);
        assert_ne!(dh & STATELESS_EOF_DH_FLAG, 0);
        assert_eq!(fs.pool.open_dirs.len(), 0);

        // readdirplus and releasedir on stateless handle both succeed cleanly
        let next = fs
            .readdirplus(&ReaddirPlusReq {
                vol_id,
                dh,
                offset: 5,
                max_bytes: 4096,
            })
            .unwrap();
        assert!(next.eof);
        assert!(next.entries.is_empty());
        fs.releasedir(&ReleasedirReq { vol_id, dh }).unwrap();

        // Tiny budget forces pagination -> eof == false, stateful handle in open_dirs
        let (dh2, resp2) = fs
            .opendir_with_initial(&reg, &PathTarget::new(vol_id, "small"), 256)
            .unwrap();
        assert!(!resp2.eof);
        assert_eq!(dh2 & STATELESS_EOF_DH_FLAG, 0);
        assert_eq!(fs.pool.open_dirs.len(), 1);
        fs.releasedir(&ReleasedirReq { vol_id, dh: dh2 }).unwrap();
        assert_eq!(fs.pool.open_dirs.len(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_fd_cache_populates_and_invalidates_on_rmdir_rename_clear_volumes() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_dir_cache", false);

        fs.mkdir(
            &reg,
            &MkdirReq {
                vol_id,
                mode: 0o755,
                umask: 0,
                rel_path: "a".into(),
            },
        )
        .unwrap();
        fs.mkdir(
            &reg,
            &MkdirReq {
                vol_id,
                mode: 0o755,
                umask: 0,
                rel_path: "a/b".into(),
            },
        )
        .unwrap();

        // Open + lookup inside "a/b" caches parent dirfd "a/b"
        let o = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    mode: 0o644,
                    rel_path: "a/b/file.txt".into(),
                },
            )
            .unwrap();
        fs.release(&ReleaseReq {
            vol_id,
            fh: o.fh,
            flags: 0,
        })
        .unwrap();
        assert!(fs.pool.dir_fd_cache.get(vol_id, "a/b").is_some());

        // Rename "a" -> "a_moved" invalidates "a" and "a/b"
        fs.rename(
            &reg,
            &RenameReq {
                vol_id,
                flags: 0,
                old_path: "a".into(),
                new_path: "a_moved".into(),
            },
        )
        .unwrap();
        assert!(fs.pool.dir_fd_cache.get(vol_id, "a").is_none());
        assert!(fs.pool.dir_fd_cache.get(vol_id, "a/b").is_none());

        // Lookup under "a_moved/b" repopulates cache
        fs.lookup(
            &reg,
            &LookupReq {
                vol_id,
                rel_path: "a_moved/b/file.txt".into(),
            },
        )
        .unwrap();
        assert!(fs.pool.dir_fd_cache.get(vol_id, "a_moved/b").is_some());

        // Unlink + rmdir invalidates "a_moved/b"
        fs.unlink(&reg, &PathTarget::new(vol_id, "a_moved/b/file.txt"))
            .unwrap();
        fs.rmdir(&reg, &PathTarget::new(vol_id, "a_moved/b"))
            .unwrap();
        assert!(fs.pool.dir_fd_cache.get(vol_id, "a_moved/b").is_none());

        // clear_volumes clears all remaining cached dirfds (such as root "")
        assert!(fs.pool.dir_fd_cache.len() > 0);
        fs.clear_volumes();
        assert_eq!(fs.pool.dir_fd_cache.len(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_write_close_writes_mtime_syncs_and_closes_all_even_on_partial_error() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_batch_wc", false);
        std::fs::write(root.join("ro.txt"), b"readonly").unwrap();

        let open_w = |name: &str| {
            fs.open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_TRUNC,
                    mode: 0o644,
                    rel_path: name.into(),
                },
            )
            .unwrap()
            .fh
        };
        let fh_a = open_w("a.txt");
        let fh_b = open_w("b.txt");
        let fh_c = open_w("c.txt");
        let fh_ro = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_RDONLY,
                    mode: 0,
                    rel_path: "ro.txt".into(),
                },
            )
            .unwrap()
            .fh;
        assert_eq!(fs.pool.active_fds.len(), 4);

        let req = BatchWriteCloseReq {
            items: vec![
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: fh_a,
                        offset: 0,
                        flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_SET_MTIME | WRITE_CLOSE_DATASYNC,
                        mtime_sec: 1_700_001_234,
                        mtime_nsec: 0,
                    },
                    data: b"alpha".to_vec(),
                },
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: fh_ro,
                        offset: 0,
                        flags: WRITE_CLOSE_HAS_DATA,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: b"fail".to_vec(),
                },
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: 999_999,
                        offset: 0,
                        flags: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: Vec::new(),
                },
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: fh_b,
                        offset: 0,
                        flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_FSYNC,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: b"bravo".to_vec(),
                },
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: fh_c,
                        offset: 0,
                        flags: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: Vec::new(),
                },
            ],
        };

        let resp = fs.batch_write_close(&req).unwrap();
        assert_eq!(resp.closed, 4, "all 4 valid handles must be closed");
        assert_eq!(resp.first_errno, os_errno_to_linux(libc::EBADF));
        assert_eq!(
            fs.pool.active_fds.len(),
            0,
            "no open handles may leak after partial error in batch_write_close"
        );
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"bravo");
        assert_eq!(std::fs::read(root.join("c.txt")).unwrap(), b"");
        let st_a = fs
            .lookup(
                &reg,
                &LookupReq {
                    vol_id,
                    rel_path: "a.txt".into(),
                },
            )
            .unwrap();
        assert_eq!(st_a.mtime_sec, 1_700_001_234);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_opendir_parallel_order_partial_enoent_and_stateless_eof() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_batch_opendir", false);
        let fs = Arc::new(fs);
        std::fs::create_dir_all(root.join("dir_a")).unwrap();
        std::fs::create_dir_all(root.join("dir_b")).unwrap();
        std::fs::create_dir_all(root.join("dir_big")).unwrap();
        for i in 0..2 {
            std::fs::write(root.join(format!("dir_a/a{i}.txt")), b"a").unwrap();
        }
        for i in 0..3 {
            std::fs::write(root.join(format!("dir_b/b{i}.txt")), b"b").unwrap();
        }
        for i in 0..60 {
            std::fs::write(root.join(format!("dir_big/entry_{i:03}.txt")), b"c").unwrap();
        }

        let req = BatchOpendirReq {
            vol_id,
            max_entry_bytes_per_dir: 2048,
            rel_paths: vec![
                "dir_a".into(),
                "dir_missing".into(),
                "dir_b".into(),
                "dir_big".into(),
            ],
        };
        let resp = fs.batch_opendir(&reg, &req).unwrap();
        assert_eq!(resp.dirs.len(), 4);

        // Input order preserved:
        assert_eq!(resp.dirs[0].rel_path, "dir_a");
        assert_eq!(resp.dirs[0].errno, 0);
        assert!(resp.dirs[0].listing.eof);
        assert_eq!(resp.dirs[0].listing.entries.len(), 2);
        assert_ne!(resp.dirs[0].dh & STATELESS_EOF_DH_FLAG, 0);

        assert_eq!(resp.dirs[1].rel_path, "dir_missing");
        assert_eq!(resp.dirs[1].errno, os_errno_to_linux(libc::ENOENT));
        assert_eq!(resp.dirs[1].dh, 0);
        assert!(resp.dirs[1].listing.entries.is_empty());

        assert_eq!(resp.dirs[2].rel_path, "dir_b");
        assert_eq!(resp.dirs[2].errno, 0);
        assert!(resp.dirs[2].listing.eof);
        assert_eq!(resp.dirs[2].listing.entries.len(), 3);
        assert_ne!(resp.dirs[2].dh & STATELESS_EOF_DH_FLAG, 0);

        assert_eq!(resp.dirs[3].rel_path, "dir_big");
        assert_eq!(resp.dirs[3].errno, 0);
        assert!(!resp.dirs[3].listing.eof);
        assert_eq!(resp.dirs[3].dh & STATELESS_EOF_DH_FLAG, 0);
        assert!(resp.dirs[3].listing.entries.len() < 60);

        // Only dir_big (eof == false) should hold a stateful entry in open_dirs.
        assert_eq!(fs.pool.open_dirs.len(), 1);
        fs.releasedir(&ReleasedirReq {
            vol_id,
            dh: resp.dirs[3].dh,
        })
        .unwrap();
        assert_eq!(fs.pool.open_dirs.len(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_creat_excl_skips_lru_invalidation_while_trunc_invalidates() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_excl_lru", false);
        let dummy_path = root.join("dummy.txt");
        std::fs::write(&dummy_path, b"d").unwrap();
        let dummy_fd = std::os::unix::io::IntoRawFd::into_raw_fd(
            std::fs::File::open(&dummy_path).unwrap(),
        );
        fs.pool
            .lru_pool
            .insert(vol_id, "new_excl.txt".into(), dummy_fd);

        let opened = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_EXCL,
                    mode: 0o644,
                    rel_path: "new_excl.txt".into(),
                },
            )
            .unwrap();
        assert!(
            fs.pool.lru_pool.get(vol_id, "new_excl.txt").is_some(),
            "O_CREAT|O_EXCL must skip lru_pool.invalidate_path"
        );
        fs.release(&ReleaseReq {
            vol_id,
            fh: opened.fh,
            flags: 0,
        })
        .unwrap();

        let opened2 = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_WRONLY | PROTO_O_TRUNC,
                    mode: 0o644,
                    rel_path: "new_excl.txt".into(),
                },
            )
            .unwrap();
        assert!(
            fs.pool.lru_pool.get(vol_id, "new_excl.txt").is_none(),
            "O_TRUNC without O_CREAT|O_EXCL must still invalidate lru_pool"
        );
        fs.release(&ReleaseReq {
            vol_id,
            fh: opened2.fh,
            flags: 0,
        })
        .unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_unlink_sequential_parallel_partial_enoent_and_rofs() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_batch_unlink", false);
        let fs = Arc::new(fs);
        std::fs::create_dir_all(root.join("sub")).unwrap();

        // Sequential path (< 4) with partial ENOENT
        std::fs::write(root.join("s1.txt"), b"1").unwrap();
        std::fs::write(root.join("s2.txt"), b"2").unwrap();
        let seq_resp = fs
            .batch_unlink(
                &reg,
                &BatchUnlinkReq {
                    vol_id,
                    rel_paths: vec!["s1.txt".into(), "missing_seq.txt".into(), "s2.txt".into()],
                },
            )
            .unwrap();
        assert_eq!(seq_resp.unlinked, 2);
        assert_eq!(seq_resp.first_errno, os_errno_to_linux(libc::ENOENT));
        assert!(!root.join("s1.txt").exists());
        assert!(!root.join("s2.txt").exists());

        // Parallel path (>= 4) with partial ENOENT and nested dir_fd_cache entries
        for i in 0..6 {
            std::fs::write(root.join(format!("sub/p{i}.txt")), b"p").unwrap();
        }
        let par_resp = fs
            .batch_unlink(
                &reg,
                &BatchUnlinkReq {
                    vol_id,
                    rel_paths: vec![
                        "sub/p0.txt".into(),
                        "sub/p1.txt".into(),
                        "sub/nope_a.txt".into(),
                        "sub/p2.txt".into(),
                        "sub/p3.txt".into(),
                        "sub/nope_b.txt".into(),
                        "sub/p4.txt".into(),
                        "sub/p5.txt".into(),
                    ],
                },
            )
            .unwrap();
        assert_eq!(par_resp.unlinked, 6);
        assert_eq!(par_resp.first_errno, os_errno_to_linux(libc::ENOENT));
        for i in 0..6 {
            assert!(!root.join(format!("sub/p{i}.txt")).exists());
        }

        // Read-only volume returns EROFS
        let (ro_root, ro_reg, ro_fs, ro_vol_id) = make_test_env("fs_ops_batch_unlink_ro", true);
        let ro_fs = Arc::new(ro_fs);
        std::fs::write(ro_root.join("keep.txt"), b"k").unwrap();
        let err = ro_fs
            .batch_unlink(
                &ro_reg,
                &BatchUnlinkReq {
                    vol_id: ro_vol_id,
                    rel_paths: vec!["keep.txt".into()],
                },
            )
            .unwrap_err();
        assert_eq!(err, os_errno_to_linux(libc::EROFS));
        assert!(ro_root.join("keep.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&ro_root);
    }

    #[test]
    fn batch_create_write_close_data_mtime_attr_partial_error_and_no_fd_leak() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_batch_cwc", false);
        let fs = Arc::new(fs);
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("existing.txt"), b"old").unwrap();

        // Parallel batch (>= 4 items) with data, mtime, fsync/datasync, empty file,
        // O_CREAT|O_EXCL collision (EEXIST), missing parent (ENOENT), and O_RDONLY+data (EBADF on pwrite).
        let req = BatchCreateWriteCloseReq {
            vol_id,
            items: vec![
                BatchCreateWriteCloseItem {
                    rel_path: "dir/f0.txt".into(),
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_TRUNC,
                    write_close_flags: WRITE_CLOSE_HAS_DATA
                        | WRITE_CLOSE_SET_MTIME
                        | WRITE_CLOSE_DATASYNC,
                    mtime_sec: 1_700_005_555,
                    mtime_nsec: 0,
                    data: b"hello batch 0".to_vec(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "existing.txt".into(),
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_EXCL,
                    write_close_flags: WRITE_CLOSE_HAS_DATA,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: b"should fail".to_vec(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "no_such_dir/f2.txt".into(),
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    write_close_flags: WRITE_CLOSE_HAS_DATA,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: b"nope".to_vec(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "dir/f3.txt".into(),
                    mode: 0o640,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_EXCL,
                    write_close_flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_FSYNC,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: b"file three payload".to_vec(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "dir/f4_empty.txt".into(),
                    mode: 0o600,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    write_close_flags: WRITE_CLOSE_SET_MTIME,
                    mtime_sec: 1_700_006_666,
                    mtime_nsec: 0,
                    data: Vec::new(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "dir/f5_rdonly_fail.txt".into(),
                    mode: 0o644,
                    flags: PROTO_O_RDONLY | PROTO_O_CREAT,
                    write_close_flags: WRITE_CLOSE_HAS_DATA,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: b"cannot write rdonly".to_vec(),
                },
            ],
        };

        let resp = fs.batch_create_write_close(&reg, req).unwrap();
        assert_eq!(resp.results.len(), 6);

        // Item 0: success with data + mtime + real StatAttr
        assert_eq!(resp.results[0].errno, 0);
        let attr0 = resp.results[0].attr.expect("item 0 must return StatAttr");
        assert_eq!(attr0.size, b"hello batch 0".len() as u64);
        assert_eq!(attr0.mtime_sec, 1_700_005_555);
        assert!(attr0.ino != 0);
        assert_eq!(std::fs::read(root.join("dir/f0.txt")).unwrap(), b"hello batch 0");

        // Item 1: EEXIST
        assert_eq!(resp.results[1].errno, os_errno_to_linux(libc::EEXIST));
        assert!(resp.results[1].attr.is_none());
        assert_eq!(std::fs::read(root.join("existing.txt")).unwrap(), b"old");

        // Item 2: ENOENT
        assert_eq!(resp.results[2].errno, os_errno_to_linux(libc::ENOENT));
        assert!(resp.results[2].attr.is_none());

        // Item 3: success with fsync
        assert_eq!(resp.results[3].errno, 0);
        let attr3 = resp.results[3].attr.expect("item 3 must return StatAttr");
        assert_eq!(attr3.size, b"file three payload".len() as u64);
        assert_eq!(
            std::fs::read(root.join("dir/f3.txt")).unwrap(),
            b"file three payload"
        );

        // Item 4: empty file with mtime
        assert_eq!(resp.results[4].errno, 0);
        let attr4 = resp.results[4].attr.expect("item 4 must return StatAttr");
        assert_eq!(attr4.size, 0);
        assert_eq!(attr4.mtime_sec, 1_700_006_666);
        assert_eq!(std::fs::read(root.join("dir/f4_empty.txt")).unwrap(), b"");

        // Item 5: opened O_RDONLY, pwrite fails with EBADF, FD must still be closed!
        assert_eq!(resp.results[5].errno, os_errno_to_linux(libc::EBADF));
        assert!(resp.results[5].attr.is_none());

        assert_eq!(fs.pool.active_fds.len(), 0);
        // Clear dir_fd_cache and verify zero process FDs still point inside our test root.
        fs.pool.dir_fd_cache.clear();
        #[cfg(target_os = "linux")]
        {
            let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            let mut leaked = Vec::new();
            if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
                for entry in rd.flatten() {
                    if let Ok(target) = std::fs::read_link(entry.path()) {
                        if target.starts_with(&canon_root) || target.starts_with(&root) {
                            leaked.push(target);
                        }
                    }
                }
            }
            assert!(
                leaked.is_empty(),
                "FD leak detected under test root: {:?}",
                leaked
            );
        }

        // Read-only volume returns EROFS
        let (ro_root, ro_reg, ro_fs, ro_vol_id) = make_test_env("fs_ops_batch_cwc_ro", true);
        let ro_fs = Arc::new(ro_fs);
        let err = ro_fs
            .batch_create_write_close(
                &ro_reg,
                BatchCreateWriteCloseReq {
                    vol_id: ro_vol_id,
                    items: vec![BatchCreateWriteCloseItem {
                        rel_path: "ro.txt".into(),
                        mode: 0o644,
                        flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                        write_close_flags: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        data: Vec::new(),
                    }],
                },
            )
            .unwrap_err();
        assert_eq!(err, os_errno_to_linux(libc::EROFS));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&ro_root);
    }

    #[test]
    fn fs_state_sync_and_close_volume_ids_isolate_other_disks() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!(
                "fs_ops_vol_isolate_{}_{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
        let _ = std::fs::remove_dir_all(&base);
        let r1 = base.join("v1");
        let r2 = base.join("v2");
        std::fs::create_dir_all(r1.join("sub")).unwrap();
        std::fs::create_dir_all(r2.join("sub")).unwrap();
        std::fs::write(r1.join("sub/a.txt"), b"one").unwrap();
        std::fs::write(r2.join("sub/b.txt"), b"two").unwrap();

        let registry = MountRegistry::new();
        let v1 = registry.allocate_vol_id();
        let v2 = registry.allocate_vol_id();
        for (vol_id, disk_id, path) in [(v1, "disk1", &r1), (v2, "disk2", &r2)] {
            registry.register(ActiveMount {
                vol_id,
                disk_id: disk_id.into(),
                container_dev: None,
                dev_id: format!("{disk_id}s1"),
                name: disk_id.into(),
                uuid: format!("u-{vol_id}"),
                fs_type: "apfs".into(),
                role: "None".into(),
                mount_path: path.clone(),
                read_only: false,
                disk_ejectable: false,
            });
        }

        let fs = FsState::new();
        fs.sync_volumes(&registry);

        let o1 = fs
            .open(
                &registry,
                &OpenReq {
                    vol_id: v1,
                    rel_path: "sub/a.txt".into(),
                    flags: crate::fs_ops::PROTO_O_WRONLY,
                    mode: 0o644,
                },
            )
            .unwrap();
        let o2 = fs
            .open(
                &registry,
                &OpenReq {
                    vol_id: v2,
                    rel_path: "sub/b.txt".into(),
                    flags: crate::fs_ops::PROTO_O_WRONLY,
                    mode: 0o644,
                },
            )
            .unwrap();

        fs.write(
            &WriteHeader {
                vol_id: v1,
                fh: o1.fh,
                offset: 0,
                write_flags: 0,
            },
            b"ONE!",
        )
        .unwrap();
        fs.write(
            &WriteHeader {
                vol_id: v2,
                fh: o2.fh,
                offset: 0,
                write_flags: 0,
            },
            b"TWO!",
        )
        .unwrap();

        fs.sync_volume_ids(&[v1]).unwrap();
        assert!(!fs.pool.active_fds.get(v1, o1.fh).unwrap().is_dirty());
        assert!(fs.pool.active_fds.get(v2, o2.fh).unwrap().is_dirty());

        registry.remove_disk_mounts("disk1", &[v1]);
        fs.close_volume_ids(&[v1]).unwrap();

        assert!(fs.pool.active_fds.get(v1, o1.fh).is_err());
        assert!(fs.lookup(
            &registry,
            &LookupReq {
                vol_id: v1,
                rel_path: "sub/a.txt".into(),
            }
        )
        .is_err());

        // disk2 / v2 remains open, dirty, cached, and writable.
        assert!(fs.pool.active_fds.get(v2, o2.fh).unwrap().is_dirty());
        assert!(fs
            .lookup(
                &registry,
                &LookupReq {
                    vol_id: v2,
                    rel_path: "sub/b.txt".into(),
                }
            )
            .is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_larger_than_buffer_size_uses_heap_path_and_truncates_at_eof() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_large_read", false);
        let total_len = BUFFER_SIZE + 65_536;
        let payload: Vec<u8> = (0..total_len)
            .map(|i| ((i >> 10) as u8).wrapping_mul(31).wrapping_add(i as u8))
            .collect();
        std::fs::write(root.join("big.bin"), &payload).unwrap();

        let opened = fs
            .open(
                &reg,
                &OpenReq {
                    vol_id,
                    flags: PROTO_O_RDONLY,
                    mode: 0,
                    rel_path: "big.bin".into(),
                },
            )
            .unwrap();

        // Exact BUFFER_SIZE takes the pooled path.
        let pooled = fs
            .read(&ReadReq {
                vol_id,
                fh: opened.fh,
                offset: 0,
                size: BUFFER_SIZE as u32,
            })
            .unwrap();
        assert!(matches!(pooled, ReadData::Pooled { len, .. } if len == BUFFER_SIZE));
        assert_eq!(pooled.as_slice(), &payload[..BUFFER_SIZE]);

        // Request > BUFFER_SIZE takes the heap allocation path and returns all bytes.
        let heap_full = fs
            .read(&ReadReq {
                vol_id,
                fh: opened.fh,
                offset: 0,
                size: total_len as u32,
            })
            .unwrap();
        assert!(matches!(heap_full, ReadData::Heap(ref v) if v.len() == total_len));
        assert_eq!(heap_full.as_slice(), payload.as_slice());

        // Request > BUFFER_SIZE near EOF truncates the heap buffer cleanly to remaining bytes.
        let heap_tail = fs
            .read(&ReadReq {
                vol_id,
                fh: opened.fh,
                offset: BUFFER_SIZE as u64,
                size: total_len as u32,
            })
            .unwrap();
        assert!(matches!(heap_tail, ReadData::Heap(ref v) if v.len() == 65_536));
        assert_eq!(heap_tail.as_slice(), &payload[BUFFER_SIZE..]);

        fs.release(&ReleaseReq {
            vol_id,
            fh: opened.fh,
            flags: 0,
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mknod_fifo_creation_stat_and_errors() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_mknod_fifo", false);

        let attr = fs
            .mknod(
                &reg,
                &MknodReq {
                    vol_id,
                    rel_path: "pipe0".into(),
                    mode: 0o010666,
                    rdev: 0,
                    umask: 0o022,
                },
            )
            .unwrap();
        assert_eq!(attr.mode & 0o170000, 0o010000);
        assert_eq!(attr.mode & 0o777, 0o644);
        assert_eq!(FileKind::from_mode(attr.mode), Some(FileKind::Fifo));

        let looked = fs
            .lookup(
                &reg,
                &LookupReq {
                    vol_id,
                    rel_path: "pipe0".into(),
                },
            )
            .unwrap();
        assert_eq!(looked.ino, attr.ino);
        assert_eq!(looked.mode & 0o170000, 0o010000);

        let st = fs
            .getattr(
                &reg,
                &GetattrReq {
                    target: NodeTarget::Path(PathTarget::new(vol_id, "pipe0")),
                },
            )
            .unwrap();
        assert_eq!(st.ino, attr.ino);
        assert_eq!(FileKind::from_mode(st.mode), Some(FileKind::Fifo));

        // Duplicate FIFO name returns EEXIST.
        let dup_err = fs
            .mknod(
                &reg,
                &MknodReq {
                    vol_id,
                    rel_path: "pipe0".into(),
                    mode: 0o010644,
                    rdev: 0,
                    umask: 0,
                },
            )
            .unwrap_err();
        assert_eq!(dup_err, os_errno_to_linux(libc::EEXIST));

        // Read-only volume rejects mknod with EROFS.
        let (ro_root, ro_reg, ro_fs, ro_vol_id) = make_test_env("fs_ops_mknod_ro", true);
        let ro_err = ro_fs
            .mknod(
                &ro_reg,
                &MknodReq {
                    vol_id: ro_vol_id,
                    rel_path: "ro_fifo".into(),
                    mode: 0o010644,
                    rdev: 0,
                    umask: 0,
                },
            )
            .unwrap_err();
        assert_eq!(ro_err, os_errno_to_linux(libc::EROFS));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&ro_root);
    }

    #[test]
    fn unlink_and_rmdir_on_volume_root_return_ebusy_and_preserve_root() {
        let (root, reg, fs, vol_id) = make_test_env("fs_ops_root_protect", false);
        std::fs::write(root.join("keep.txt"), b"stay").unwrap();

        let ebusy = os_errno_to_linux(libc::EBUSY);
        let einval = os_errno_to_linux(libc::EINVAL);

        for root_alias in ["", "/", ".", "./", "a/.."] {
            let unlink_err = fs
                .unlink(&reg, &PathTarget::new(vol_id, root_alias))
                .unwrap_err();
            assert!(
                unlink_err == ebusy || unlink_err == einval,
                "unlink({root_alias:?}) expected EBUSY/EINVAL, got {unlink_err}"
            );

            let rmdir_err = fs
                .rmdir(&reg, &PathTarget::new(vol_id, root_alias))
                .unwrap_err();
            assert!(
                rmdir_err == ebusy || rmdir_err == einval,
                "rmdir({root_alias:?}) expected EBUSY/EINVAL, got {rmdir_err}"
            );
        }

        assert!(root.exists() && root.is_dir(), "volume root must not be removed");
        assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"stay");

        let _ = std::fs::remove_dir_all(&root);
    }
}
