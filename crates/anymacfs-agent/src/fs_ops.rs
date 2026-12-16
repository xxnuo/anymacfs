use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::RwLock;

use anymacfs_proto::fs::{
    proto_to_darwin_rename_flags, proto_to_darwin_xattr_flags, DirEntryPlus, FallocateReq,
    FileKind, FlushReq, FsyncReq, GetattrReq, GetxattrReq, GetxattrResp, LinkReq, ListxattrReq,
    ListxattrResp, LookupReq, MkdirReq, MknodReq, NodeTarget, OpenReq, OpenResp, PathTarget,
    ReadReq, ReaddirPlusReq, ReaddirPlusResp, ReadlinkResp, ReleaseReq, ReleasedirReq,
    RemovexattrReq, RenameReq, SetattrReq, SetxattrReq, StatAttr, StatFsInfo, StatfsReq,
    SymlinkReq, WriteHeader, WriteResp, PROTO_FALLOC_DEFAULT, PROTO_FALLOC_KEEP_SIZE,
    PROTO_O_ACCMODE, PROTO_O_APPEND, PROTO_O_CREAT, PROTO_O_RDONLY, PROTO_O_TRUNC, PROTO_O_WRONLY,
    SETATTR_ATIME, SETATTR_ATIME_NOW, SETATTR_GID, SETATTR_MODE, SETATTR_MTIME,
    SETATTR_MTIME_NOW, SETATTR_SIZE, SETATTR_UID,
};
#[cfg(target_os = "macos")]
use anymacfs_proto::fs::{SETATTR_CRTIME, SETATTR_FLAGS};
#[cfg(not(target_os = "macos"))]
use anymacfs_proto::fs::{
    PROTO_O_DIRECTORY, PROTO_O_EXCL, PROTO_O_NOFOLLOW, PROTO_O_NONBLOCK, PROTO_O_RDWR,
    PROTO_O_SYNC,
};
#[cfg(any(not(target_os = "macos"), test))]
use anymacfs_proto::fs::{
    PROTO_RENAME_EXCHANGE, PROTO_RENAME_NOREPLACE, PROTO_XATTR_CREATE, PROTO_XATTR_REPLACE,
};
use anymacfs_proto::MAX_PAYLOAD_LEN;

use crate::diskutil::MountRegistry;
use crate::fd_pool::{last_os_errno_linux, os_errno_to_linux, FdPool, PooledBuf, BUFFER_SIZE};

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
        let mut guard = self.volumes.write().expect("volumes lock poisoned");
        guard.clear();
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
        let link_c = resolve_host_cstr(&vol.path, &norm)?;
        let target_c = CString::new(req.target.as_str())
            .map_err(|_| os_errno_to_linux(libc::EINVAL))?;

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
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        let perms = (req.mode & 0o7777) & !(req.umask & 0o777);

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
        let norm = normalize_nonempty_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        self.pool.lru_pool.invalidate_path(req.vol_id, &norm);

        let rc = unsafe { libc::unlink(c_path.as_ptr()) };
        if rc != 0 {
            return Err(last_os_errno_linux());
        }
        Ok(())
    }

    pub fn rmdir(&self, registry: &MountRegistry, req: &PathTarget) -> Result<(), i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        if vol.read_only {
            return Err(os_errno_to_linux(libc::EROFS));
        }
        let norm = normalize_nonempty_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;
        self.pool.lru_pool.invalidate_path(req.vol_id, &norm);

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
        let c_path = resolve_host_cstr(&vol.path, &norm)?;

        let acc = req.flags & PROTO_O_ACCMODE;
        let is_mutating = acc != PROTO_O_RDONLY
            || (req.flags & (PROTO_O_CREAT | PROTO_O_TRUNC)) != 0;

        if vol.read_only && is_mutating {
            return Err(os_errno_to_linux(libc::EROFS));
        }

        if (req.flags & (PROTO_O_CREAT | PROTO_O_TRUNC)) != 0 {
            self.pool.lru_pool.invalidate_path(req.vol_id, &norm);
        }

        let os_flags = proto_to_os_open_flags(req.flags, true) | libc::O_CLOEXEC;
        let mut fd = unsafe {
            libc::open(c_path.as_ptr(), os_flags, (req.mode & 0o7777) as libc::c_uint)
        };

        // Fallback if write-only file permissions forbid O_RDWR upgrade on non-root tests.
        if fd < 0 && acc == PROTO_O_WRONLY && (req.flags & PROTO_O_CREAT) == 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EACCES {
                let raw_flags = proto_to_os_open_flags(req.flags, false) | libc::O_CLOEXEC;
                fd = unsafe {
                    libc::open(
                        c_path.as_ptr(),
                        raw_flags,
                        (req.mode & 0o7777) as libc::c_uint,
                    )
                };
            }
        }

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
            Ok(ReadData::Pooled { buf, len: n })
        } else {
            let mut vec_buf = vec![0u8; req_size];
            let n = pread_loop(file.fd, &mut vec_buf, req.offset)?;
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

        let written = pwrite_loop(file.fd, data, hdr.offset)?;
        if written > 0 {
            file.mark_dirty();
        }
        let written_u32 = u32::try_from(written)
            .map_err(|_| os_errno_to_linux(libc::EOVERFLOW))?;
        Ok(WriteResp {
            written: written_u32,
        })
    }

    pub fn flush(&self, req: &FlushReq) -> Result<(), i32> {
        let file = self.pool.active_fds.get(req.vol_id, req.fh)?;
        if file.dirty.swap(false, Ordering::AcqRel) {
            if let Err(e) = file.sync_fd(false) {
                file.dirty.store(true, Ordering::Release);
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn release(&self, req: &ReleaseReq) -> Result<(), i32> {
        let file = self.pool.active_fds.remove(req.vol_id, req.fh)?;
        let mut sync_res = Ok(());
        if file.dirty.swap(false, Ordering::AcqRel) {
            sync_res = file.sync_fd(false);
        }
        drop(file);
        sync_res
    }

    pub fn fsync(&self, req: &FsyncReq) -> Result<(), i32> {
        let file = self.pool.active_fds.get(req.vol_id, req.fh)?;
        if !file.writable && !file.is_dirty() {
            return Ok(());
        }
        file.sync_fd(!req.datasync)?;
        file.dirty.store(false, Ordering::Release);
        Ok(())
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

    // ========================================================================
    // Directory Opcodes (0x40..=0x42)
    // ========================================================================

    pub fn opendir(&self, registry: &MountRegistry, req: &PathTarget) -> Result<u64, i32> {
        let vol = self.resolve_volume(registry, req.vol_id)?;
        let norm = normalize_rel_path(&req.rel_path)?;
        let c_path = resolve_host_cstr(&vol.path, &norm)?;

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

        Ok(self.pool.open_dirs.insert(req.vol_id, entries))
    }

    pub fn readdirplus(&self, req: &ReaddirPlusReq) -> Result<ReaddirPlusResp, i32> {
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

    fn stat_path(&self, vol_id: u32, vol_root: &Path, rel_path: &str) -> Result<StatAttr, i32> {
        let norm = normalize_rel_path(rel_path)?;
        if let Some(cached) = self.pool.lru_pool.get(vol_id, &norm) {
            if let Ok(attr) = fstat_fd(cached.fd) {
                return Ok(attr);
            }
            self.pool.lru_pool.invalidate_path(vol_id, &norm);
        }

        let c_path = resolve_host_cstr(vol_root, &norm)?;
        let attr = lstat_cstr(&c_path)?;

        // Opportunistically cache an O_RDONLY path FD for regular files/dirs to speed up future lookups.
        if matches!(
            FileKind::from_mode(attr.mode),
            Some(FileKind::Regular | FileKind::Directory)
        ) {
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                if let Ok(fd_attr) = fstat_fd(fd) {
                    if fd_attr.ino == attr.ino {
                        self.pool.lru_pool.insert(vol_id, norm, fd);
                        return Ok(fd_attr);
                    }
                }
                unsafe {
                    libc::close(fd);
                }
            }
        }

        Ok(attr)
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

fn resolve_host_cstr(vol_root: &Path, norm_rel: &str) -> Result<CString, i32> {
    let full = if norm_rel.is_empty() {
        vol_root.to_path_buf()
    } else {
        vol_root.join(norm_rel)
    };
    CString::new(full.as_os_str().as_bytes()).map_err(|_| os_errno_to_linux(libc::EINVAL))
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

fn lstat_cstr(path: &CStr) -> Result<StatAttr, i32> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(libc::AT_FDCWD, path.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(last_os_errno_linux());
    }
    Ok(stat_to_attr(&st))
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
}
