use std::collections::{HashMap, HashSet};
use std::mem::{offset_of, size_of};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::fs::{
    linux_to_proto_open_flags, linux_to_proto_rename_flags, linux_to_proto_xattr_flags,
    FallocateReq, FlushReq, FsyncReq, GetattrReq, GetxattrReq, GetxattrResp, HandleTarget,
    LinkReq, ListxattrReq, ListxattrResp, MkdirReq, MknodReq, NodeTarget, OpenReq, OpenResp,
    PathTarget, PROTO_FALLOC_DEFAULT, PROTO_FALLOC_KEEP_SIZE, PROTO_O_APPEND, PROTO_O_CREAT,
    PROTO_O_RDWR, PROTO_O_TRUNC, PROTO_O_WRONLY, PROTO_RENAME_EXCHANGE, ReaddirPlusReq,
    ReaddirPlusResp, ReadReq, ReadlinkResp, ReleaseReq, ReleasedirReq, RemovexattrReq, RenameReq,
    SetattrReq, SetxattrReq, StatAttr, StatFsInfo, StatfsReq, SymlinkReq, WriteHeader, WriteResp,
    SETATTR_ATIME, SETATTR_ATIME_NOW, SETATTR_GID, SETATTR_MODE, SETATTR_MTIME,
    SETATTR_MTIME_NOW, SETATTR_SIZE, SETATTR_UID,
};
use anymacfs_proto::{read_frame_into, write_frame_vectored, FrameHeader, Opcode};
use tokio::io::AsyncWriteExt;

use crate::fuse::cache::{
    join_rel_path, ATTR_TTL, ENTRY_TTL, FUSE_ROOT_ID, InodeTable, MetadataCache, NodeIdentity,
};
use crate::fuse::{
    FuseCapabilitiesInfo, FuseCounters, FuseError, FuseMountConfig, MountedVolumeRoute,
};
use crate::net::pool::{AgentPool, PooledConn, RpcError};

// ============================================================================
// Linux Kernel FUSE ABI Constants & #[repr(C)] Structures (/usr/include/linux/fuse.h)
// ============================================================================

pub const FUSE_KERNEL_VERSION: u32 = 7;
pub const FUSE_KERNEL_MINOR_VERSION: u32 = 46;
#[allow(dead_code)]
pub const FUSE_MIN_KERNEL_MINOR: u32 = 31;

// FUSE opcodes
pub const FUSE_LOOKUP: u32 = 1;
pub const FUSE_FORGET: u32 = 2;
pub const FUSE_GETATTR: u32 = 3;
pub const FUSE_SETATTR: u32 = 4;
pub const FUSE_READLINK: u32 = 5;
pub const FUSE_SYMLINK: u32 = 6;
pub const FUSE_MKNOD: u32 = 8;
pub const FUSE_MKDIR: u32 = 9;
pub const FUSE_UNLINK: u32 = 10;
pub const FUSE_RMDIR: u32 = 11;
pub const FUSE_RENAME: u32 = 12;
pub const FUSE_LINK: u32 = 13;
pub const FUSE_OPEN: u32 = 14;
pub const FUSE_READ: u32 = 15;
pub const FUSE_WRITE: u32 = 16;
pub const FUSE_STATFS: u32 = 17;
pub const FUSE_RELEASE: u32 = 18;
pub const FUSE_FSYNC: u32 = 20;
pub const FUSE_SETXATTR: u32 = 21;
pub const FUSE_GETXATTR: u32 = 22;
pub const FUSE_LISTXATTR: u32 = 23;
pub const FUSE_REMOVEXATTR: u32 = 24;
pub const FUSE_FLUSH: u32 = 25;
pub const FUSE_INIT: u32 = 26;
pub const FUSE_OPENDIR: u32 = 27;
pub const FUSE_READDIR: u32 = 28;
pub const FUSE_RELEASEDIR: u32 = 29;
pub const FUSE_FSYNCDIR: u32 = 30;
pub const FUSE_GETLK: u32 = 31;
pub const FUSE_SETLK: u32 = 32;
pub const FUSE_SETLKW: u32 = 33;
pub const FUSE_ACCESS: u32 = 34;
pub const FUSE_CREATE: u32 = 35;
pub const FUSE_INTERRUPT: u32 = 36;
pub const FUSE_DESTROY: u32 = 38;
pub const FUSE_BATCH_FORGET: u32 = 42;
pub const FUSE_FALLOCATE: u32 = 43;
pub const FUSE_READDIRPLUS: u32 = 44;
pub const FUSE_RENAME2: u32 = 45;
pub const FUSE_LSEEK: u32 = 46;

// FUSE_INIT capability flags
pub const FUSE_ASYNC_READ: u32 = 1 << 0;
pub const FUSE_POSIX_LOCKS: u32 = 1 << 1;
pub const FUSE_ATOMIC_O_TRUNC: u32 = 1 << 3;
pub const FUSE_BIG_WRITES: u32 = 1 << 5;
pub const FUSE_SPLICE_WRITE: u32 = 1 << 7;
pub const FUSE_SPLICE_MOVE: u32 = 1 << 8;
pub const FUSE_SPLICE_READ: u32 = 1 << 9;
pub const FUSE_AUTO_INVAL_DATA: u32 = 1 << 12;
pub const FUSE_DO_READDIRPLUS: u32 = 1 << 13;
pub const FUSE_READDIRPLUS_AUTO: u32 = 1 << 14;
pub const FUSE_WRITEBACK_CACHE: u32 = 1 << 16;
pub const FUSE_NO_OPEN_SUPPORT: u32 = 1 << 17;
pub const FUSE_PARALLEL_DIROPS: u32 = 1 << 18;
pub const FUSE_HANDLE_KILLPRIV: u32 = 1 << 19;
pub const FUSE_MAX_PAGES: u32 = 1 << 22;
pub const FUSE_CACHE_SYMLINKS: u32 = 1 << 23;
pub const FUSE_NO_OPENDIR_SUPPORT: u32 = 1 << 24;
pub const FUSE_INIT_EXT: u32 = 1 << 30;

// FUSE_OPEN_OUT flags
pub const FOPEN_DIRECT_IO: u32 = 1 << 0;

// FUSE_GETATTR_IN flags
pub const FUSE_GETATTR_FH: u32 = 1 << 0;

// FUSE_FSYNC_IN flags
pub const FUSE_FSYNC_FDATASYNC: u32 = 1 << 0;

// FUSE_SETATTR_IN valid bitmask
pub const FATTR_MODE: u32 = 1 << 0;
pub const FATTR_UID: u32 = 1 << 1;
pub const FATTR_GID: u32 = 1 << 2;
pub const FATTR_SIZE: u32 = 1 << 3;
pub const FATTR_ATIME: u32 = 1 << 4;
pub const FATTR_MTIME: u32 = 1 << 5;
pub const FATTR_FH: u32 = 1 << 6;
pub const FATTR_ATIME_NOW: u32 = 1 << 7;
pub const FATTR_MTIME_NOW: u32 = 1 << 8;

// Size limits
pub const FUSE_MAX_WRITE: u32 = 1024 * 1024; // 1 MiB
pub const FUSE_MAX_READAHEAD: u32 = 2 * 1024 * 1024; // 2 MiB
pub const FUSE_MAX_PAGES_VAL: u16 = 256; // 256 * 4 KiB = 1 MiB
pub const FUSE_DEV_BUF_SIZE: usize = 1024 * 1024 + 4096;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseInHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub nodeid: u64,
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
    pub total_extlen: u16,
    pub padding: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseOutHeader {
    pub len: u32,
    pub error: i32,
    pub unique: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseEntryOut {
    pub nodeid: u64,
    pub generation: u64,
    pub entry_valid: u64,
    pub attr_valid: u64,
    pub entry_valid_nsec: u32,
    pub attr_valid_nsec: u32,
    pub attr: FuseAttr,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseAttrOut {
    pub attr_valid: u64,
    pub attr_valid_nsec: u32,
    pub dummy: u32,
    pub attr: FuseAttr,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseForgetIn {
    pub nlookup: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseBatchForgetIn {
    pub count: u32,
    pub dummy: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseForgetOne {
    pub nodeid: u64,
    pub nlookup: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseGetattrIn {
    pub getattr_flags: u32,
    pub dummy: u32,
    pub fh: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseSetattrIn {
    pub valid: u32,
    pub padding: u32,
    pub fh: u64,
    pub size: u64,
    pub lock_owner: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub unused4: u32,
    pub uid: u32,
    pub gid: u32,
    pub unused5: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseMknodIn {
    pub mode: u32,
    pub rdev: u32,
    pub umask: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseMkdirIn {
    pub mode: u32,
    pub umask: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseRenameIn {
    pub newdir: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseRename2In {
    pub newdir: u64,
    pub flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseLinkIn {
    pub oldnodeid: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseOpenIn {
    pub flags: u32,
    pub open_flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseCreateIn {
    pub flags: u32,
    pub mode: u32,
    pub umask: u32,
    pub open_flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseOpenOut {
    pub fh: u64,
    pub open_flags: u32,
    pub backing_id: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseReleaseIn {
    pub fh: u64,
    pub flags: u32,
    pub release_flags: u32,
    pub lock_owner: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseFlushIn {
    pub fh: u64,
    pub unused: u32,
    pub padding: u32,
    pub lock_owner: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseReadIn {
    pub fh: u64,
    pub offset: u64,
    pub size: u32,
    pub read_flags: u32,
    pub lock_owner: u64,
    pub flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseWriteIn {
    pub fh: u64,
    pub offset: u64,
    pub size: u32,
    pub write_flags: u32,
    pub lock_owner: u64,
    pub flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseWriteOut {
    pub size: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseKstatfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
    pub padding: u32,
    pub spare: [u32; 6],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseFsyncIn {
    pub fh: u64,
    pub fsync_flags: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseSetxattrInCompat {
    pub size: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseGetxattrIn {
    pub size: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseGetxattrOut {
    pub size: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseInitIn {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
    pub flags2: u32,
    pub unused: [u32; 11],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseInitOut {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub max_write: u32,
    pub time_gran: u32,
    pub max_pages: u16,
    pub map_alignment: u16,
    pub flags2: u32,
    pub max_stack_depth: u32,
    pub request_timeout: u16,
    pub unused: [u16; 11],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseFallocateIn {
    pub fh: u64,
    pub offset: u64,
    pub length: u64,
    pub mode: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseAccessIn {
    pub mask: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseDirent {
    pub ino: u64,
    pub off: u64,
    pub namelen: u32,
    pub typ: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseDirentplus {
    pub entry_out: FuseEntryOut,
    pub dirent: FuseDirent,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseLseekIn {
    pub fh: u64,
    pub offset: u64,
    pub whence: u32,
    pub padding: u32,
}

const _: () = {
    assert!(size_of::<FuseInHeader>() == 40);
    assert!(size_of::<FuseOutHeader>() == 16);
    assert!(size_of::<FuseAttr>() == 88);
    assert!(size_of::<FuseEntryOut>() == 128);
    assert!(size_of::<FuseAttrOut>() == 104);
    assert!(size_of::<FuseForgetIn>() == 8);
    assert!(size_of::<FuseBatchForgetIn>() == 8);
    assert!(size_of::<FuseForgetOne>() == 16);
    assert!(size_of::<FuseGetattrIn>() == 16);
    assert!(size_of::<FuseSetattrIn>() == 88);
    assert!(size_of::<FuseMknodIn>() == 16);
    assert!(size_of::<FuseMkdirIn>() == 8);
    assert!(size_of::<FuseRenameIn>() == 8);
    assert!(size_of::<FuseRename2In>() == 16);
    assert!(size_of::<FuseLinkIn>() == 8);
    assert!(size_of::<FuseOpenIn>() == 8);
    assert!(size_of::<FuseCreateIn>() == 16);
    assert!(size_of::<FuseOpenOut>() == 16);
    assert!(size_of::<FuseReleaseIn>() == 24);
    assert!(size_of::<FuseFlushIn>() == 24);
    assert!(size_of::<FuseReadIn>() == 40);
    assert!(size_of::<FuseWriteIn>() == 40);
    assert!(size_of::<FuseWriteOut>() == 8);
    assert!(size_of::<FuseKstatfs>() == 80);
    assert!(size_of::<FuseFsyncIn>() == 16);
    assert!(size_of::<FuseSetxattrInCompat>() == 8);
    assert!(size_of::<FuseGetxattrIn>() == 8);
    assert!(size_of::<FuseGetxattrOut>() == 8);
    assert!(size_of::<FuseInitIn>() == 64);
    assert!(size_of::<FuseInitOut>() == 64);
    assert!(size_of::<FuseFallocateIn>() == 32);
    assert!(size_of::<FuseDirent>() == 24);
    assert!(size_of::<FuseDirentplus>() == 152);
    assert!(offset_of!(FuseDirentplus, dirent) == 128);
};

// ============================================================================
// Pure-Rust POD byte casting helpers
// ============================================================================

#[inline]
pub fn read_pod<T: Copy>(src: &[u8]) -> Result<T, i32> {
    if src.len() < size_of::<T>() {
        return Err(libc::EINVAL);
    }
    let val = unsafe { std::ptr::read_unaligned(src.as_ptr().cast::<T>()) };
    Ok(val)
}

#[inline]
pub fn as_bytes<T: Copy>(val: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((val as *const T).cast::<u8>(), size_of::<T>()) }
}

#[inline]
pub fn push_pod<T: Copy>(dst: &mut Vec<u8>, val: &T) {
    dst.extend_from_slice(as_bytes(val));
}

#[inline]
const fn dirent_align(x: usize) -> usize {
    (x + 7) & !7
}

fn parse_cstr(bytes: &[u8]) -> Result<(&str, &[u8]), i32> {
    let nul = bytes.iter().position(|&b| b == 0).ok_or(libc::EINVAL)?;
    let s = std::str::from_utf8(&bytes[..nul]).map_err(|_| libc::EINVAL)?;
    Ok((s, &bytes[nul + 1..]))
}

// ============================================================================
// Response representation
// ============================================================================

/// Result of dispatching a single `/dev/fuse` request.
#[derive(Debug)]
pub enum FuseReply {
    /// No response should be written to `/dev/fuse` (used by `FUSE_FORGET` / `FUSE_BATCH_FORGET`).
    NoReply,
    /// Write `FuseOutHeader { error: 0, .. }` + payload bytes (already populated in `resp_buf`).
    Ok,
    /// Write `FuseOutHeader { error: -errno, len: 16, .. }` with no payload.
    Errno(i32),
}

// ============================================================================
// AnymacFs Core Filesystem Handler
// ============================================================================

pub struct AnymacFs {
    pool: Arc<AgentPool>,
    config: FuseMountConfig,
    inodes: RwLock<InodeTable>,
    cache: RwLock<MetadataCache>,
    counters: Arc<FuseCounters>,
    shutting_down: Arc<AtomicBool>,
    next_virtual_dh: AtomicU64,
    virtual_dirs: Mutex<HashMap<u64, ()>>,
    /// Tracks open file handles (`fh -> (vol_id, ino)`).
    open_files: Mutex<HashMap<u64, (u32, u64)>>,
    /// Tracks open guest directory handles (`dh -> (vol_id, ino)`).
    open_dirs: Mutex<HashMap<u64, (u32, u64)>>,
    /// Tracks TCP connections poisoned by mid-flight future cancellation or framing desync.
    poisoned_conns: Mutex<HashSet<RawFd>>,
}

impl AnymacFs {
    pub fn new(
        pool: Arc<AgentPool>,
        config: FuseMountConfig,
        volumes: &[MountedVolume],
        counters: Arc<FuseCounters>,
        shutting_down: Arc<AtomicBool>,
    ) -> Result<Self, FuseError> {
        let inodes = InodeTable::new(volumes)?;
        Ok(Self {
            pool,
            config,
            inodes: RwLock::new(inodes),
            cache: RwLock::new(MetadataCache::new()),
            counters,
            shutting_down,
            next_virtual_dh: AtomicU64::new(0x8000_0000_0000_0001),
            virtual_dirs: Mutex::new(HashMap::new()),
            open_files: Mutex::new(HashMap::new()),
            open_dirs: Mutex::new(HashMap::new()),
            poisoned_conns: Mutex::new(HashSet::new()),
        })
    }

    pub fn routed_volumes(&self) -> Vec<MountedVolumeRoute> {
        self.inodes.read().unwrap().routed_volumes()
    }

    #[allow(dead_code)]
    pub fn counters(&self) -> &Arc<FuseCounters> {
        &self.counters
    }

    #[allow(dead_code)]
    pub fn shutting_down_flag(&self) -> &Arc<AtomicBool> {
        &self.shutting_down
    }

    /// Negotiates `FUSE_INIT` parameters (protocol >= 7.31, `max_write = 1 MiB`,
    /// `WritebackCache` enabled unless `read_only = true`).
    pub fn negotiate_init(&self, init_in: &FuseInitIn) -> Result<(FuseInitOut, FuseCapabilitiesInfo), i32> {
        if init_in.major != FUSE_KERNEL_VERSION {
            return Err(libc::EPROTO);
        }

        let minor = init_in.minor.min(FUSE_KERNEL_MINOR_VERSION);
        let mut wanted: u32 = FUSE_ASYNC_READ
            | FUSE_POSIX_LOCKS
            | FUSE_BIG_WRITES
            | FUSE_PARALLEL_DIROPS
            | FUSE_HANDLE_KILLPRIV
            | FUSE_DO_READDIRPLUS
            | FUSE_READDIRPLUS_AUTO
            | FUSE_AUTO_INVAL_DATA
            | FUSE_MAX_PAGES
            | FUSE_CACHE_SYMLINKS
            | FUSE_SPLICE_READ
            | FUSE_SPLICE_WRITE
            | FUSE_SPLICE_MOVE
            | FUSE_ATOMIC_O_TRUNC;

        if !self.config.read_only {
            wanted |= FUSE_WRITEBACK_CACHE;
        }

        // Explicitly keep FUSE_NO_OPEN_SUPPORT / FUSE_NO_OPENDIR_SUPPORT false so we track fh/dh.
        let flags = (init_in.flags & wanted) & !(FUSE_NO_OPEN_SUPPORT | FUSE_NO_OPENDIR_SUPPORT);
        let max_readahead = init_in.max_readahead.min(FUSE_MAX_READAHEAD);

        let mut out = FuseInitOut::default();
        out.major = FUSE_KERNEL_VERSION;
        out.minor = minor;
        out.max_readahead = max_readahead;
        out.flags = flags;
        out.max_background = 64;
        out.congestion_threshold = 48;
        out.max_write = FUSE_MAX_WRITE;
        out.time_gran = 1;
        out.max_pages = FUSE_MAX_PAGES_VAL;
        if (init_in.flags & FUSE_INIT_EXT) != 0 {
            out.flags |= FUSE_INIT_EXT;
        }

        let caps = FuseCapabilitiesInfo {
            proto_major: FUSE_KERNEL_VERSION,
            proto_minor: minor,
            writeback_cache: (flags & FUSE_WRITEBACK_CACHE) != 0,
            async_read: (flags & FUSE_ASYNC_READ) != 0,
            parallel_dirops: (flags & FUSE_PARALLEL_DIROPS) != 0,
            readdirplus: (flags & FUSE_DO_READDIRPLUS) != 0,
            splice: (flags & (FUSE_SPLICE_READ | FUSE_SPLICE_WRITE | FUSE_SPLICE_MOVE)) != 0,
            max_write: out.max_write,
            max_readahead: out.max_readahead,
            io_uring_active: false,
        };

        Ok((out, caps))
    }

    /// Rewrites `StatAttr` according to `IGNORE_PERMISSIONS`, `PUID`/`PGID`, and FUSE `ino`.
    pub fn rewrite_attr(&self, mut attr: StatAttr, fuse_ino: u64) -> StatAttr {
        attr.ino = fuse_ino;
        if self.config.ignore_permissions {
            attr.uid = self.config.puid;
            attr.gid = self.config.pgid;
            let ftype = attr.mode & 0o170000;
            match ftype {
                0o040000 => {
                    // Directory: ensure owner rwx while preserving other bits.
                    attr.mode |= 0o700;
                }
                0o120000 => {
                    // Symlink: preserve symlink type and permissions.
                    attr.mode |= 0o777;
                }
                _ => {
                    // Regular / special files: ensure owner rw while preserving execute & group/other bits.
                    attr.mode |= 0o600;
                }
            }
        }
        attr
    }

    #[inline]
    fn to_fuse_attr(&self, attr: StatAttr, fuse_ino: u64) -> FuseAttr {
        let a = self.rewrite_attr(attr, fuse_ino);
        FuseAttr {
            ino: a.ino,
            size: a.size,
            blocks: a.blocks,
            atime: a.atime_sec.max(0) as u64,
            mtime: a.mtime_sec.max(0) as u64,
            ctime: a.ctime_sec.max(0) as u64,
            atimensec: a.atime_nsec,
            mtimensec: a.mtime_nsec,
            ctimensec: a.ctime_nsec,
            mode: a.mode,
            nlink: a.nlink.max(1),
            uid: a.uid,
            gid: a.gid,
            rdev: a.rdev,
            blksize: a.blksize.max(4096),
            flags: 0,
        }
    }

    #[inline]
    fn to_entry_out(&self, ino: u64, generation: u64, attr: StatAttr) -> FuseEntryOut {
        FuseEntryOut {
            nodeid: ino,
            generation,
            entry_valid: ENTRY_TTL.as_secs(),
            attr_valid: ATTR_TTL.as_secs(),
            entry_valid_nsec: 0,
            attr_valid_nsec: 0,
            attr: self.to_fuse_attr(attr, ino),
        }
    }

    #[inline]
    fn to_attr_out(&self, ino: u64, attr: StatAttr) -> FuseAttrOut {
        FuseAttrOut {
            attr_valid: ATTR_TTL.as_secs(),
            attr_valid_nsec: 0,
            dummy: 0,
            attr: self.to_fuse_attr(attr, ino),
        }
    }

    fn virtual_root_attr(&self) -> StatAttr {
        let vol_count = self.inodes.read().unwrap().synthetic_volumes().len() as u32;
        StatAttr {
            ino: FUSE_ROOT_ID,
            size: 0,
            blocks: 0,
            atime_sec: 0,
            atime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            ctime_sec: 0,
            ctime_nsec: 0,
            crtime_sec: 0,
            crtime_nsec: 0,
            mode: 0o040555,
            nlink: 2 + vol_count,
            uid: self.config.puid,
            gid: self.config.pgid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn synthetic_vol_root_attr(&self, ino: u64) -> StatAttr {
        StatAttr {
            ino,
            size: 0,
            blocks: 0,
            atime_sec: 0,
            atime_nsec: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            ctime_sec: 0,
            ctime_nsec: 0,
            crtime_sec: 0,
            crtime_nsec: 0,
            mode: 0o040755,
            nlink: 2,
            uid: self.config.puid,
            gid: self.config.pgid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    #[inline]
    fn check_writable(&self) -> Result<(), i32> {
        if self.config.read_only {
            return Err(libc::EROFS);
        }
        Ok(())
    }

    #[inline]
    fn check_not_shutting_down_mutation(&self) -> Result<(), i32> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(libc::EROFS);
        }
        Ok(())
    }

    fn resolve_node(&self, ino: u64) -> Result<NodeIdentity, i32> {
        self.inodes
            .read()
            .unwrap()
            .get(ino)
            .cloned()
            .ok_or(libc::ENOENT)
    }

    fn resolve_volume_path(&self, ino: u64) -> Result<(u32, String), i32> {
        match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => Err(libc::EROFS),
            NodeIdentity::VolumePath { vol_id, rel_path } => Ok((vol_id, rel_path)),
        }
    }

    fn resolve_child_volume_path(&self, parent_ino: u64, name: &str) -> Result<(u32, String), i32> {
        match self.resolve_node(parent_ino)? {
            NodeIdentity::VirtualRoot => Err(libc::EROFS),
            NodeIdentity::VolumePath { vol_id, rel_path } => {
                let child_rel = join_rel_path(&rel_path, name)?;
                Ok((vol_id, child_rel))
            }
        }
    }

    /// Dispatches a single Linux FUSE request and appends response payload (if any) into `resp_buf`.
    /// `resp_buf` is cleared at the start of every call and reused across requests.
    pub async fn dispatch(
        &self,
        hdr: &FuseInHeader,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> FuseReply {
        resp_buf.clear();
        self.counters.inc_ops();

        let res = match hdr.opcode {
            FUSE_FORGET => {
                if let Ok(fin) = read_pod::<FuseForgetIn>(body) {
                    self.inodes.write().unwrap().forget(hdr.nodeid, fin.nlookup);
                }
                return FuseReply::NoReply;
            }
            FUSE_BATCH_FORGET => {
                if let Ok(bf) = read_pod::<FuseBatchForgetIn>(body) {
                    let mut rest = &body[size_of::<FuseBatchForgetIn>()..];
                    let max_items = (rest.len() / size_of::<FuseForgetOne>()).min(bf.count as usize);
                    let mut inodes = self.inodes.write().unwrap();
                    for _ in 0..max_items {
                        if let Ok(item) = read_pod::<FuseForgetOne>(rest) {
                            inodes.forget(item.nodeid, item.nlookup);
                        }
                        rest = &rest[size_of::<FuseForgetOne>()..];
                    }
                }
                return FuseReply::NoReply;
            }
            FUSE_INIT => {
                match read_pod::<FuseInitIn>(body)
                    .or_else(|_| {
                        if body.len() >= 16 {
                            let mut init = FuseInitIn::default();
                            init.major = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                            init.minor = u32::from_ne_bytes(body[4..8].try_into().unwrap());
                            init.max_readahead = u32::from_ne_bytes(body[8..12].try_into().unwrap());
                            init.flags = u32::from_ne_bytes(body[12..16].try_into().unwrap());
                            Ok(init)
                        } else {
                            Err(libc::EINVAL)
                        }
                    })
                    .and_then(|init_in| self.negotiate_init(&init_in))
                {
                    Ok((out, _)) => {
                        push_pod(resp_buf, &out);
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            FUSE_DESTROY => {
                self.cache.write().unwrap().clear();
                Ok(())
            }
            FUSE_INTERRUPT => Err(libc::EAGAIN),
            FUSE_LOOKUP => self.op_lookup(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_GETATTR => self.op_getattr(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_SETATTR => self.op_setattr(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_READLINK => self.op_readlink(hdr.nodeid, resp_buf, rpc_scratch).await,
            FUSE_SYMLINK => self.op_symlink(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_MKNOD => self.op_mknod(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_MKDIR => self.op_mkdir(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_UNLINK => self.op_unlink(hdr.nodeid, body, rpc_scratch).await,
            FUSE_RMDIR => self.op_rmdir(hdr.nodeid, body, rpc_scratch).await,
            FUSE_RENAME => self.op_rename(hdr.nodeid, body, false, rpc_scratch).await,
            FUSE_RENAME2 => self.op_rename(hdr.nodeid, body, true, rpc_scratch).await,
            FUSE_LINK => self.op_link(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_OPEN => self.op_open(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_READ => self.op_read(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_WRITE => self.op_write(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_STATFS => self.op_statfs(hdr.nodeid, resp_buf, rpc_scratch).await,
            FUSE_RELEASE => self.op_release(body, rpc_scratch).await,
            FUSE_FSYNC => self.op_fsync(body, rpc_scratch).await,
            FUSE_SETXATTR => self.op_setxattr(hdr.nodeid, body, rpc_scratch).await,
            FUSE_GETXATTR => self.op_getxattr(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_LISTXATTR => self.op_listxattr(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_REMOVEXATTR => self.op_removexattr(hdr.nodeid, body, rpc_scratch).await,
            FUSE_FLUSH => self.op_flush(body, rpc_scratch).await,
            FUSE_OPENDIR => self.op_opendir(hdr.nodeid, resp_buf, rpc_scratch).await,
            FUSE_READDIR => self.op_readdir(hdr.nodeid, body, false, resp_buf, rpc_scratch).await,
            FUSE_READDIRPLUS => self.op_readdir(hdr.nodeid, body, true, resp_buf, rpc_scratch).await,
            FUSE_RELEASEDIR => self.op_releasedir(body, rpc_scratch).await,
            FUSE_FSYNCDIR => Ok(()),
            FUSE_ACCESS => self.op_access(hdr.nodeid, body, rpc_scratch).await,
            FUSE_CREATE => self.op_create(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_FALLOCATE => self.op_fallocate(hdr.nodeid, body, rpc_scratch).await,
            FUSE_GETLK | FUSE_SETLK | FUSE_SETLKW | FUSE_LSEEK => Err(libc::ENOSYS),
            _ => Err(libc::ENOSYS),
        };

        match res {
            Ok(()) => FuseReply::Ok,
            Err(errno) => {
                resp_buf.clear();
                FuseReply::Errno(errno)
            }
        }
    }

    // ========================================================================
    // Individual FUSE Handlers
    // ========================================================================

    async fn op_lookup(
        &self,
        parent_ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let (name, _) = parse_cstr(body)?;
        if name.is_empty() || name.contains('/') {
            return Err(libc::EINVAL);
        }

        let parent_id = self.resolve_node(parent_ino)?;
        if matches!(parent_id, NodeIdentity::VirtualRoot) {
            if name == "." || name == ".." {
                let entry = self.to_entry_out(FUSE_ROOT_ID, 1, self.virtual_root_attr());
                push_pod(resp_buf, &entry);
                return Ok(());
            }
            let (sv_ino, sv_vol) = {
                let inodes = self.inodes.read().unwrap();
                let Some(sv) = inodes.synthetic_by_name(name) else {
                    return Err(libc::ENOENT);
                };
                (sv.ino, sv.vol_id)
            };

            // Fetch real root attributes of the volume (cached if warm).
            let now = Instant::now();
            if let Some(attr) = self.cache.read().unwrap().get_attr(sv_ino, now) {
                self.counters.inc_cache_hits();
                let gen = self.inodes.write().unwrap().inc_lookup(sv_ino).unwrap_or(1);
                push_pod(resp_buf, &self.to_entry_out(sv_ino, gen, attr));
                return Ok(());
            }

            let req = GetattrReq {
                target: NodeTarget::Path(PathTarget::new(sv_vol, "")),
            }
            .encode()
            .map_err(|_| libc::EINVAL)?;
            let attr = match self
                .call_rpc(self.pool.meta_conn(), Opcode::Getattr, 0, &req, rpc_scratch)
                .await
            {
                Ok(_) => StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?,
                Err(_) => self.synthetic_vol_root_attr(sv_ino),
            };
            self.cache.write().unwrap().insert_attr(sv_ino, attr, Instant::now());
            let gen = self.inodes.write().unwrap().inc_lookup(sv_ino).unwrap_or(1);
            push_pod(resp_buf, &self.to_entry_out(sv_ino, gen, attr));
            return Ok(());
        }

        let NodeIdentity::VolumePath { vol_id, rel_path } = parent_id else {
            unreachable!();
        };

        let now = Instant::now();
        {
            let cache = self.cache.read().unwrap();
            if cache.is_negative(parent_ino, name, now) {
                self.counters.inc_cache_hits();
                return Err(libc::ENOENT);
            }
            if let Some((cached_ino, cached_attr)) = cache.get_dentry(parent_ino, name, now) {
                self.counters.inc_cache_hits();
                if let Some(gen) = self.inodes.write().unwrap().inc_lookup(cached_ino) {
                    push_pod(resp_buf, &self.to_entry_out(cached_ino, gen, cached_attr));
                    return Ok(());
                }
            }
        }

        let child_rel = join_rel_path(&rel_path, name)?;
        let req = PathTarget::new(vol_id, &child_rel)
            .encode()
            .map_err(|_| libc::EINVAL)?;

        match self.call_rpc(self.pool.meta_conn(), Opcode::Lookup, 0, &req, rpc_scratch)
            .await
        {
            Ok(()) => {
                let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
                let (child_ino, gen) =
                    self.inodes
                        .write()
                        .unwrap()
                        .lookup_or_insert_with_guest(vol_id, &child_rel, attr.ino, true);
                self.cache
                    .write()
                    .unwrap()
                    .insert_dentry(parent_ino, name, child_ino, attr, Instant::now());
                push_pod(resp_buf, &self.to_entry_out(child_ino, gen, attr));
                Ok(())
            }
            Err(libc::ENOENT) => {
                self.cache
                    .write()
                    .unwrap()
                    .insert_negative(parent_ino, name, Instant::now());
                Err(libc::ENOENT)
            }
            Err(e) => Err(e),
        }
    }

    async fn op_getattr(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let ga_in = if body.len() >= size_of::<FuseGetattrIn>() {
            read_pod::<FuseGetattrIn>(body)?
        } else {
            FuseGetattrIn::default()
        };

        let node = self.resolve_node(ino)?;
        if matches!(node, NodeIdentity::VirtualRoot) {
            push_pod(resp_buf, &self.to_attr_out(FUSE_ROOT_ID, self.virtual_root_attr()));
            return Ok(());
        }

        let now = Instant::now();
        if let Some(attr) = self.cache.read().unwrap().get_attr(ino, now) {
            self.counters.inc_cache_hits();
            push_pod(resp_buf, &self.to_attr_out(ino, attr));
            return Ok(());
        }

        let NodeIdentity::VolumePath { vol_id, rel_path } = node else {
            unreachable!();
        };

        let target = if (ga_in.getattr_flags & FUSE_GETATTR_FH) != 0 && ga_in.fh != 0 {
            NodeTarget::Handle(HandleTarget::new(vol_id, ga_in.fh))
        } else {
            NodeTarget::Path(PathTarget::new(vol_id, rel_path))
        };

        let req = GetattrReq { target }.encode().map_err(|_| libc::EINVAL)?;
        self.call_rpc(self.pool.meta_conn(), Opcode::Getattr, 0, &req, rpc_scratch)
            .await?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        self.cache.write().unwrap().insert_attr(ino, attr, Instant::now());
        push_pod(resp_buf, &self.to_attr_out(ino, attr));
        Ok(())
    }

    async fn op_setattr(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        let sa_in = read_pod::<FuseSetattrIn>(body)?;
        let (vol_id, rel_path) = self.resolve_volume_path(ino)?;

        let target = if (sa_in.valid & FATTR_FH) != 0 && sa_in.fh != 0 {
            NodeTarget::Handle(HandleTarget::new(vol_id, sa_in.fh))
        } else {
            NodeTarget::Path(PathTarget::new(vol_id, rel_path))
        };

        let mut valid = 0u32;
        if (sa_in.valid & FATTR_MODE) != 0 {
            valid |= SETATTR_MODE;
        }
        if (sa_in.valid & FATTR_UID) != 0 {
            valid |= SETATTR_UID;
        }
        if (sa_in.valid & FATTR_GID) != 0 {
            valid |= SETATTR_GID;
        }
        if (sa_in.valid & FATTR_SIZE) != 0 {
            valid |= SETATTR_SIZE;
        }
        if (sa_in.valid & FATTR_ATIME) != 0 {
            valid |= SETATTR_ATIME;
        }
        if (sa_in.valid & FATTR_MTIME) != 0 {
            valid |= SETATTR_MTIME;
        }
        if (sa_in.valid & FATTR_ATIME_NOW) != 0 {
            valid |= SETATTR_ATIME_NOW;
        }
        if (sa_in.valid & FATTR_MTIME_NOW) != 0 {
            valid |= SETATTR_MTIME_NOW;
        }

        let req = SetattrReq {
            target,
            valid,
            mode: sa_in.mode,
            uid: sa_in.uid,
            gid: sa_in.gid,
            size: sa_in.size,
            atime_sec: sa_in.atime as i64,
            atime_nsec: sa_in.atimensec,
            mtime_sec: sa_in.mtime as i64,
            mtime_nsec: sa_in.mtimensec,
            crtime_sec: 0,
            crtime_nsec: 0,
            flags: 0,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Setattr, 0, &req, rpc_scratch)
            .await?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;

        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_inode(ino);
            cache.insert_attr(ino, attr, Instant::now());
        }

        push_pod(resp_buf, &self.to_attr_out(ino, attr));
        Ok(())
    }

    async fn op_readlink(
        &self,
        ino: u64,
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let (vol_id, rel_path) = match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => return Err(libc::EINVAL),
            NodeIdentity::VolumePath { vol_id, rel_path } => (vol_id, rel_path),
        };
        let req = PathTarget::new(vol_id, rel_path)
            .encode()
            .map_err(|_| libc::EINVAL)?;
        self.call_rpc(self.pool.meta_conn(), Opcode::Readlink, 0, &req, rpc_scratch)
            .await?;
        let resp = ReadlinkResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        resp_buf.extend_from_slice(resp.target.as_bytes());
        Ok(())
    }

    async fn op_symlink(
        &self,
        parent_ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let (name, rest) = parse_cstr(body)?;
        let (target, _) = parse_cstr(rest)?;
        let (vol_id, link_rel) = self.resolve_child_volume_path(parent_ino, name)?;

        let req = SymlinkReq {
            vol_id,
            link_path: link_rel.clone(),
            target: target.to_string(),
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Symlink, 0, &req, rpc_scratch)
            .await?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        let (child_ino, gen) =
            self.inodes
                .write()
                .unwrap()
                .lookup_or_insert_with_guest(vol_id, &link_rel, attr.ino, true);
        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_dir_entry(parent_ino, name, Some(child_ino));
            cache.insert_dentry(parent_ino, name, child_ino, attr, Instant::now());
        }
        push_pod(resp_buf, &self.to_entry_out(child_ino, gen, attr));
        Ok(())
    }

    async fn op_mknod(
        &self,
        parent_ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let (mode, rdev, umask, name_bytes) = if body.len() >= size_of::<FuseMknodIn>() {
            let m = read_pod::<FuseMknodIn>(body)?;
            (m.mode, m.rdev, m.umask, &body[size_of::<FuseMknodIn>()..])
        } else if body.len() >= 8 {
            let mode = u32::from_ne_bytes(body[0..4].try_into().unwrap());
            let rdev = u32::from_ne_bytes(body[4..8].try_into().unwrap());
            (mode, rdev, 0, &body[8..])
        } else {
            return Err(libc::EINVAL);
        };
        let (name, _) = parse_cstr(name_bytes)?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;

        let req = MknodReq {
            vol_id,
            rel_path: child_rel.clone(),
            mode,
            rdev,
            umask,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Mknod, 0, &req, rpc_scratch)
            .await?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        let (child_ino, gen) =
            self.inodes
                .write()
                .unwrap()
                .lookup_or_insert_with_guest(vol_id, &child_rel, attr.ino, true);
        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_dir_entry(parent_ino, name, Some(child_ino));
            cache.insert_dentry(parent_ino, name, child_ino, attr, Instant::now());
        }
        push_pod(resp_buf, &self.to_entry_out(child_ino, gen, attr));
        Ok(())
    }

    async fn op_mkdir(
        &self,
        parent_ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let mk_in = read_pod::<FuseMkdirIn>(body)?;
        let (name, _) = parse_cstr(&body[size_of::<FuseMkdirIn>()..])?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;

        let req = MkdirReq {
            vol_id,
            rel_path: child_rel.clone(),
            mode: mk_in.mode,
            umask: mk_in.umask,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Mkdir, 0, &req, rpc_scratch)
            .await?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        let (child_ino, gen) =
            self.inodes
                .write()
                .unwrap()
                .lookup_or_insert_with_guest(vol_id, &child_rel, attr.ino, true);
        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_dir_entry(parent_ino, name, Some(child_ino));
            cache.insert_dentry(parent_ino, name, child_ino, attr, Instant::now());
        }
        push_pod(resp_buf, &self.to_entry_out(child_ino, gen, attr));
        Ok(())
    }

    async fn op_unlink(
        &self,
        parent_ino: u64,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let (name, _) = parse_cstr(body)?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;

        let req = PathTarget::new(vol_id, &child_rel)
            .encode()
            .map_err(|_| libc::EINVAL)?;
        self.call_rpc(self.pool.meta_conn(), Opcode::Unlink, 0, &req, rpc_scratch)
            .await?;

        let removed_ino = self.inodes.write().unwrap().unlink_path(vol_id, &child_rel);
        self.cache
            .write()
            .unwrap()
            .invalidate_dir_entry(parent_ino, name, removed_ino);
        Ok(())
    }

    async fn op_rmdir(
        &self,
        parent_ino: u64,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let (name, _) = parse_cstr(body)?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;

        let req = PathTarget::new(vol_id, &child_rel)
            .encode()
            .map_err(|_| libc::EINVAL)?;
        self.call_rpc(self.pool.meta_conn(), Opcode::Rmdir, 0, &req, rpc_scratch)
            .await?;

        let removed_ino = self.inodes.write().unwrap().unlink_path(vol_id, &child_rel);
        self.cache
            .write()
            .unwrap()
            .invalidate_dir_entry(parent_ino, name, removed_ino);
        Ok(())
    }

    async fn op_rename(
        &self,
        old_parent_ino: u64,
        body: &[u8],
        is_rename2: bool,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;

        let (newdir_ino, linux_flags, rest) = if is_rename2 {
            let r = read_pod::<FuseRename2In>(body)?;
            (r.newdir, r.flags, &body[size_of::<FuseRename2In>()..])
        } else {
            let r = read_pod::<FuseRenameIn>(body)?;
            (r.newdir, 0, &body[size_of::<FuseRenameIn>()..])
        };

        let proto_flags = linux_to_proto_rename_flags(linux_flags)?;
        let (old_name, rest2) = parse_cstr(rest)?;
        let (new_name, _) = parse_cstr(rest2)?;

        let (old_vol, old_rel) = self.resolve_child_volume_path(old_parent_ino, old_name)?;
        let (new_vol, new_rel) = self.resolve_child_volume_path(newdir_ino, new_name)?;
        if old_vol != new_vol {
            return Err(libc::EXDEV);
        }

        let req = RenameReq {
            vol_id: old_vol,
            old_path: old_rel.clone(),
            new_path: new_rel.clone(),
            flags: proto_flags,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Rename, 0, &req, rpc_scratch)
            .await?;

        let (moved_ino, replaced_ino) = {
            let mut inodes = self.inodes.write().unwrap();
            let moved = inodes.ino_for_path(old_vol, &old_rel);
            let replaced = inodes.ino_for_path(old_vol, &new_rel);
            if (proto_flags & PROTO_RENAME_EXCHANGE) != 0 {
                inodes.exchange_paths(old_vol, &old_rel, &new_rel);
            } else {
                inodes.rename_path(old_vol, &old_rel, &new_rel);
            }
            (moved, replaced)
        };

        self.cache.write().unwrap().invalidate_rename(
            old_parent_ino,
            old_name,
            newdir_ino,
            new_name,
            moved_ino,
            replaced_ino,
        );
        Ok(())
    }

    async fn op_link(
        &self,
        new_parent_ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let link_in = read_pod::<FuseLinkIn>(body)?;
        let (new_name, _) = parse_cstr(&body[size_of::<FuseLinkIn>()..])?;

        let (old_vol, old_rel) = self.resolve_volume_path(link_in.oldnodeid)?;
        let (new_vol, new_rel) = self.resolve_child_volume_path(new_parent_ino, new_name)?;
        if old_vol != new_vol {
            return Err(libc::EXDEV);
        }

        let req = LinkReq {
            vol_id: old_vol,
            existing_path: old_rel,
            new_path: new_rel.clone(),
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Link, 0, &req, rpc_scratch)
            .await?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        let (child_ino, gen) = self.inodes.write().unwrap().link_path(
            new_vol,
            &new_rel,
            link_in.oldnodeid,
            attr.ino,
            true,
        );
        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_dir_entry(new_parent_ino, new_name, Some(link_in.oldnodeid));
            cache.insert_dentry(new_parent_ino, new_name, child_ino, attr, Instant::now());
        }
        push_pod(resp_buf, &self.to_entry_out(child_ino, gen, attr));
        Ok(())
    }

    async fn op_open(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let open_in = read_pod::<FuseOpenIn>(body)?;
        let proto_flags = linux_to_proto_open_flags(open_in.flags as i32);
        let acc = proto_flags & 3;
        let is_mutating_open = acc == PROTO_O_WRONLY
            || acc == PROTO_O_RDWR
            || (proto_flags & (PROTO_O_CREAT | PROTO_O_TRUNC | PROTO_O_APPEND)) != 0;
        if is_mutating_open {
            self.check_writable()?;
        }

        let (vol_id, rel_path) = match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => return Err(libc::EISDIR),
            NodeIdentity::VolumePath { vol_id, rel_path } => (vol_id, rel_path),
        };

        let req = OpenReq {
            vol_id,
            rel_path,
            flags: proto_flags,
            mode: 0,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Open, 0, &req, rpc_scratch)
            .await?;
        let resp = OpenResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        self.open_files.lock().unwrap().insert(resp.fh, (vol_id, ino));

        if (proto_flags & PROTO_O_TRUNC) != 0 {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_inode(ino);
            cache.insert_attr(ino, resp.attr, Instant::now());
        }

        let out_flags = if (open_in.flags as i32 & libc::O_DIRECT) != 0 {
            FOPEN_DIRECT_IO
        } else {
            0
        };
        push_pod(
            resp_buf,
            &FuseOpenOut {
                fh: resp.fh,
                open_flags: out_flags,
                backing_id: 0,
            },
        );
        Ok(())
    }

    async fn op_create(
        &self,
        parent_ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let create_in = read_pod::<FuseCreateIn>(body)?;
        let (name, _) = parse_cstr(&body[size_of::<FuseCreateIn>()..])?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;

        let proto_flags = linux_to_proto_open_flags(create_in.flags as i32) | PROTO_O_CREAT;
        let req = OpenReq {
            vol_id,
            rel_path: child_rel.clone(),
            flags: proto_flags,
            mode: create_in.mode,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Open, 0, &req, rpc_scratch)
            .await?;
        let resp = OpenResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;

        let (child_ino, gen) =
            self.inodes
                .write()
                .unwrap()
                .lookup_or_insert_with_guest(vol_id, &child_rel, resp.attr.ino, true);
        self.open_files
            .lock()
            .unwrap()
            .insert(resp.fh, (vol_id, child_ino));
        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_dir_entry(parent_ino, name, Some(child_ino));
            cache.insert_dentry(parent_ino, name, child_ino, resp.attr, Instant::now());
        }

        let out_flags = if (create_in.flags as i32 & libc::O_DIRECT) != 0 {
            FOPEN_DIRECT_IO
        } else {
            0
        };
        push_pod(resp_buf, &self.to_entry_out(child_ino, gen, resp.attr));
        push_pod(
            resp_buf,
            &FuseOpenOut {
                fh: resp.fh,
                open_flags: out_flags,
                backing_id: 0,
            },
        );
        Ok(())
    }

    async fn op_read(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        _rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let rd_in = read_pod::<FuseReadIn>(body)?;
        let (vol_id, _) = self.resolve_volume_path(ino)?;

        let req = ReadReq {
            vol_id,
            fh: rd_in.fh,
            offset: rd_in.offset,
            size: rd_in.size,
        }
        .encode();

        // Zero-extra-copy: read response frame payload directly into `resp_buf`.
        self.call_rpc(self.pool.read_conn(), Opcode::Read, 0, &req, resp_buf)
            .await?;
        self.counters.add_read_bytes(resp_buf.len() as u64);
        Ok(())
    }

    async fn op_write(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        let wr_in = read_pod::<FuseWriteIn>(body)?;
        let data_off = size_of::<FuseWriteIn>();
        let write_len = wr_in.size as usize;
        if body.len() < data_off + write_len {
            return Err(libc::EINVAL);
        }
        let data = &body[data_off..data_off + write_len];
        let (vol_id, _) = self.resolve_volume_path(ino)?;

        let wr_hdr = WriteHeader {
            vol_id,
            fh: wr_in.fh,
            offset: wr_in.offset,
            write_flags: wr_in.write_flags,
        }
        .encode();

        self.call_rpc_vectored(
            self.pool.write_conn(),
            Opcode::Write,
            0,
            &[&wr_hdr, data],
            rpc_scratch,
        )
        .await?;

        let wr_resp = WriteResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        self.counters.add_write_bytes(wr_resp.written as u64);
        self.cache.write().unwrap().invalidate_inode(ino);

        push_pod(
            resp_buf,
            &FuseWriteOut {
                size: wr_resp.written,
                padding: 0,
            },
        );
        Ok(())
    }

    async fn op_flush(
        &self,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        if self.config.read_only {
            return Ok(());
        }
        let fl_in = read_pod::<FuseFlushIn>(body)?;
        let Some((vol_id, _)) = self.open_files.lock().unwrap().get(&fl_in.fh).copied() else {
            return Ok(());
        };
        let req = FlushReq {
            vol_id,
            fh: fl_in.fh,
            lock_owner: fl_in.lock_owner,
        }
        .encode();
        match self
            .call_rpc(self.pool.write_conn(), Opcode::Flush, 0, &req, rpc_scratch)
            .await
        {
            Ok(()) | Err(libc::ENOSYS) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn op_release(
        &self,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let rel_in = read_pod::<FuseReleaseIn>(body)?;
        let Some((vol_id, _)) = self.open_files.lock().unwrap().remove(&rel_in.fh) else {
            return Ok(());
        };
        let req = ReleaseReq {
            vol_id,
            fh: rel_in.fh,
            flags: rel_in.flags,
        }
        .encode();
        let _ = self
            .call_rpc(self.pool.meta_conn(), Opcode::Release, 0, &req, rpc_scratch)
            .await;
        Ok(())
    }

    async fn op_fsync(
        &self,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        if self.config.read_only {
            return Ok(());
        }
        let fs_in = read_pod::<FuseFsyncIn>(body)?;
        let Some((vol_id, _)) = self.open_files.lock().unwrap().get(&fs_in.fh).copied() else {
            return Ok(());
        };
        let req = FsyncReq {
            vol_id,
            fh: fs_in.fh,
            datasync: (fs_in.fsync_flags & FUSE_FSYNC_FDATASYNC) != 0,
        }
        .encode();
        self.call_rpc(self.pool.write_conn(), Opcode::Fsync, 0, &req, rpc_scratch)
            .await
    }

    async fn op_fallocate(
        &self,
        ino: u64,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let fa_in = read_pod::<FuseFallocateIn>(body)?;
        let proto_mode = match fa_in.mode {
            0 => PROTO_FALLOC_DEFAULT,
            1 => PROTO_FALLOC_KEEP_SIZE, // FALLOC_FL_KEEP_SIZE
            _ => return Err(libc::EOPNOTSUPP),
        };
        let (vol_id, _) = self.resolve_volume_path(ino)?;
        let req = FallocateReq {
            vol_id,
            fh: fa_in.fh,
            mode: proto_mode,
            offset: fa_in.offset,
            len: fa_in.length,
        }
        .encode();
        self.call_rpc(self.pool.write_conn(), Opcode::Fallocate, 0, &req, rpc_scratch)
            .await?;
        self.cache.write().unwrap().invalidate_inode(ino);
        Ok(())
    }

    async fn op_statfs(
        &self,
        ino: u64,
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let node = self
            .inodes
            .read()
            .unwrap()
            .get(ino)
            .cloned()
            .unwrap_or(NodeIdentity::VirtualRoot);

        match node {
            NodeIdentity::VirtualRoot => {
                let vol_ids: Vec<u32> = self
                    .inodes
                    .read()
                    .unwrap()
                    .synthetic_volumes()
                    .iter()
                    .map(|v| v.vol_id)
                    .collect();
                let mut total = StatFsInfo {
                    bsize: 4096,
                    frsize: 4096,
                    namelen: 255,
                    ..Default::default()
                };
                for vid in vol_ids {
                    let req = StatfsReq { vol_id: vid }.encode();
                    if self
                        .call_rpc(self.pool.meta_conn(), Opcode::Statfs, 0, &req, rpc_scratch)
                        .await
                        .is_ok()
                    {
                        if let Ok(sf) = StatFsInfo::decode(rpc_scratch) {
                            total.blocks = total.blocks.saturating_add(sf.blocks);
                            total.bfree = total.bfree.saturating_add(sf.bfree);
                            total.bavail = total.bavail.saturating_add(sf.bavail);
                            total.files = total.files.saturating_add(sf.files);
                            total.ffree = total.ffree.saturating_add(sf.ffree);
                            if sf.bsize > 0 {
                                total.bsize = sf.bsize;
                            }
                            if sf.frsize > 0 {
                                total.frsize = sf.frsize;
                            }
                        }
                    }
                }
                push_pod(resp_buf, &to_fuse_kstatfs(total));
                Ok(())
            }
            NodeIdentity::VolumePath { vol_id, .. } => {
                let req = StatfsReq { vol_id }.encode();
                self.call_rpc(self.pool.meta_conn(), Opcode::Statfs, 0, &req, rpc_scratch)
                    .await?;
                let sf = StatFsInfo::decode(rpc_scratch).map_err(|_| libc::EIO)?;
                push_pod(resp_buf, &to_fuse_kstatfs(sf));
                Ok(())
            }
        }
    }

    async fn op_opendir(
        &self,
        ino: u64,
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => {
                let dh = self.next_virtual_dh.fetch_add(1, Ordering::Relaxed);
                self.virtual_dirs.lock().unwrap().insert(dh, ());
                push_pod(
                    resp_buf,
                    &FuseOpenOut {
                        fh: dh,
                        open_flags: 0,
                        backing_id: 0,
                    },
                );
                Ok(())
            }
            NodeIdentity::VolumePath { vol_id, rel_path } => {
                let req = PathTarget::new(vol_id, rel_path)
                    .encode()
                    .map_err(|_| libc::EINVAL)?;
                self.call_rpc(self.pool.meta_conn(), Opcode::Opendir, 0, &req, rpc_scratch)
                    .await?;
                let resp =
                    anymacfs_proto::fs::OpendirResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;
                self.open_dirs
                    .lock()
                    .unwrap()
                    .insert(resp.dh, (vol_id, ino));
                push_pod(
                    resp_buf,
                    &FuseOpenOut {
                        fh: resp.dh,
                        open_flags: 0,
                        backing_id: 0,
                    },
                );
                Ok(())
            }
        }
    }

    async fn op_readdir(
        &self,
        dir_ino: u64,
        body: &[u8],
        plus: bool,
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let rd_in = read_pod::<FuseReadIn>(body)?;
        let max_out = (rd_in.size as usize).min(FUSE_MAX_WRITE as usize);
        if max_out == 0 {
            return Ok(());
        }

        let node = self.resolve_node(dir_ino)?;
        if matches!(node, NodeIdentity::VirtualRoot) {
            return self.serve_virtual_root_readdir(rd_in.offset, max_out, plus, resp_buf);
        }

        let NodeIdentity::VolumePath { vol_id, .. } = node else {
            unreachable!();
        };

        let mut offset = rd_in.offset;

        // Synthesize `.` (offset 0 -> next 1) and `..` (offset 1 -> next 2)
        if offset == 0 {
            let dot_attr = self.synth_dot_attr(dir_ino);
            if !self.append_dirent(
                resp_buf,
                max_out,
                plus,
                dir_ino,
                0,
                1,
                4, // DT_DIR
                ".",
                dot_attr,
                false,
            ) {
                return Ok(());
            }
            offset = 1;
        }
        if offset == 1 {
            let parent_ino = self.parent_ino_hint(dir_ino);
            let dotdot_attr = self.synth_dot_attr(parent_ino);
            if !self.append_dirent(
                resp_buf,
                max_out,
                plus,
                parent_ino,
                0,
                2,
                4, // DT_DIR
                "..",
                dotdot_attr,
                false,
            ) {
                return Ok(());
            }
            offset = 2;
        }

        let guest_offset = offset.saturating_sub(2);
        let req = ReaddirPlusReq {
            vol_id,
            dh: rd_in.fh,
            offset: guest_offset,
            max_bytes: (max_out as u32).clamp(4096, 512 * 1024),
        }
        .encode();

        self.call_rpc(
            self.pool.meta_conn(),
            Opcode::Readdirplus,
            0,
            &req,
            rpc_scratch,
        )
        .await?;
        let rdp = ReaddirPlusResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;

        let dir_rel = match self.resolve_node(dir_ino)? {
            NodeIdentity::VolumePath { rel_path, .. } => rel_path,
            NodeIdentity::VirtualRoot => String::new(),
        };

        let now = Instant::now();
        for entry in rdp.entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let Ok(child_rel) = join_rel_path(&dir_rel, &entry.name) else {
                continue;
            };
            let fuse_off = entry.off.saturating_add(2);
            let d_type = entry.kind.to_dirent_type();

            let (child_ino, child_gen, count_lookup) = if plus {
                // Only allocate + increment nlookup if the entry actually fits in `resp_buf`.
                let needed = direntplus_wire_size(entry.name.len());
                if resp_buf.len() + needed > max_out {
                    break;
                }
                let (c_ino, c_gen) =
                    self.inodes
                        .write()
                        .unwrap()
                        .lookup_or_insert_with_guest(vol_id, &child_rel, entry.attr.ino, true);
                self.cache.write().unwrap().insert_dentry(
                    dir_ino,
                    &entry.name,
                    c_ino,
                    entry.attr,
                    now,
                );
                (c_ino, c_gen, true)
            } else {
                let needed = dirent_wire_size(entry.name.len());
                if resp_buf.len() + needed > max_out {
                    break;
                }
                // FUSE_READDIR never sends FUSE_FORGET, so never insert nlookup=0 entries
                // into InodeTable. Reuse an already-tracked inode if present, otherwise emit
                // a deterministic non-zero synthetic d_ino outside the dynamic inode space.
                let d_ino = if let Some(existing) =
                    self.inodes.read().unwrap().ino_for_path(vol_id, &child_rel)
                {
                    existing
                } else {
                    synthetic_readdir_ino(vol_id, entry.attr.ino, &child_rel)
                };
                (d_ino, 0, false)
            };

            if !self.append_dirent(
                resp_buf,
                max_out,
                plus,
                child_ino,
                child_gen,
                fuse_off,
                d_type,
                &entry.name,
                entry.attr,
                count_lookup,
            ) {
                break;
            }
        }

        Ok(())
    }

    fn serve_virtual_root_readdir(
        &self,
        mut offset: u64,
        max_out: usize,
        plus: bool,
        resp_buf: &mut Vec<u8>,
    ) -> Result<(), i32> {
        if offset == 0 {
            if !self.append_dirent(
                resp_buf,
                max_out,
                plus,
                FUSE_ROOT_ID,
                0,
                1,
                4,
                ".",
                self.virtual_root_attr(),
                false,
            ) {
                return Ok(());
            }
            offset = 1;
        }
        if offset == 1 {
            if !self.append_dirent(
                resp_buf,
                max_out,
                plus,
                FUSE_ROOT_ID,
                0,
                2,
                4,
                "..",
                self.virtual_root_attr(),
                false,
            ) {
                return Ok(());
            }
            offset = 2;
        }

        let synth_vols = self.inodes.read().unwrap().synthetic_volumes().to_vec();
        let start_idx = (offset.saturating_sub(2)) as usize;
        for (i, sv) in synth_vols.iter().enumerate().skip(start_idx) {
            let next_off = (i + 3) as u64;
            let needed = if plus {
                direntplus_wire_size(sv.dir_name.len())
            } else {
                dirent_wire_size(sv.dir_name.len())
            };
            if resp_buf.len() + needed > max_out {
                break;
            }
            let attr = self.synthetic_vol_root_attr(sv.ino);
            if plus {
                let gen = self.inodes.write().unwrap().inc_lookup(sv.ino).unwrap_or(1);
                self.append_dirent(
                    resp_buf,
                    max_out,
                    true,
                    sv.ino,
                    gen,
                    next_off,
                    4,
                    &sv.dir_name,
                    attr,
                    true,
                );
            } else {
                self.append_dirent(
                    resp_buf,
                    max_out,
                    false,
                    sv.ino,
                    1,
                    next_off,
                    4,
                    &sv.dir_name,
                    attr,
                    false,
                );
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn append_dirent(
        &self,
        resp_buf: &mut Vec<u8>,
        max_out: usize,
        plus: bool,
        ino: u64,
        generation: u64,
        off: u64,
        typ: u32,
        name: &str,
        attr: StatAttr,
        set_entry_nodeid: bool,
    ) -> bool {
        let name_bytes = name.as_bytes();
        let wire_len = if plus {
            direntplus_wire_size(name_bytes.len())
        } else {
            dirent_wire_size(name_bytes.len())
        };
        if resp_buf.len() + wire_len > max_out {
            return false;
        }

        if plus {
            let mut entry_out = if set_entry_nodeid {
                self.to_entry_out(ino, generation, attr)
            } else {
                // For `.` and `..`, nodeid = 0 tells the kernel NOT to take a lookup ref.
                FuseEntryOut {
                    nodeid: 0,
                    generation: 0,
                    entry_valid: 0,
                    attr_valid: 0,
                    entry_valid_nsec: 0,
                    attr_valid_nsec: 0,
                    attr: self.to_fuse_attr(attr, ino),
                }
            };
            if !set_entry_nodeid {
                entry_out.nodeid = 0;
            }
            let dirent = FuseDirent {
                ino,
                off,
                namelen: name_bytes.len() as u32,
                typ,
            };
            push_pod(
                resp_buf,
                &FuseDirentplus {
                    entry_out,
                    dirent,
                },
            );
        } else {
            push_pod(
                resp_buf,
                &FuseDirent {
                    ino,
                    off,
                    namelen: name_bytes.len() as u32,
                    typ,
                },
            );
        }

        resp_buf.extend_from_slice(name_bytes);
        let pad = dirent_align(name_bytes.len()) - name_bytes.len();
        if pad > 0 {
            resp_buf.resize(resp_buf.len() + pad, 0);
        }
        true
    }

    fn synth_dot_attr(&self, ino: u64) -> StatAttr {
        self.cache
            .read()
            .unwrap()
            .get_attr(ino, Instant::now())
            .unwrap_or_else(|| self.synthetic_vol_root_attr(ino))
    }

    fn parent_ino_hint(&self, dir_ino: u64) -> u64 {
        let inodes = self.inodes.read().unwrap();
        match inodes.get(dir_ino) {
            Some(NodeIdentity::VolumePath { vol_id, rel_path }) => {
                if rel_path.is_empty() {
                    FUSE_ROOT_ID
                } else if let Some(pos) = rel_path.rfind('/') {
                    let parent_rel = &rel_path[..pos];
                    inodes.ino_for_path(*vol_id, parent_rel).unwrap_or(FUSE_ROOT_ID)
                } else {
                    inodes.ino_for_path(*vol_id, "").unwrap_or(FUSE_ROOT_ID)
                }
            }
            _ => FUSE_ROOT_ID,
        }
    }

    async fn op_releasedir(
        &self,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let rel_in = read_pod::<FuseReleaseIn>(body)?;
        if self.virtual_dirs.lock().unwrap().remove(&rel_in.fh).is_some() {
            return Ok(());
        }
        let Some((vol_id, _)) = self.open_dirs.lock().unwrap().remove(&rel_in.fh) else {
            return Ok(());
        };
        let req = ReleasedirReq {
            vol_id,
            dh: rel_in.fh,
        }
        .encode();
        let _ = self
            .call_rpc(
                self.pool.meta_conn(),
                Opcode::Releasedir,
                0,
                &req,
                rpc_scratch,
            )
            .await;
        Ok(())
    }

    async fn op_access(
        &self,
        ino: u64,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let acc_in = read_pod::<FuseAccessIn>(body)?;
        if (acc_in.mask & libc::W_OK as u32) != 0 && self.config.read_only {
            return Err(libc::EROFS);
        }
        if self.config.ignore_permissions {
            return Ok(());
        }
        let node = self.resolve_node(ino)?;
        if matches!(node, NodeIdentity::VirtualRoot) {
            if (acc_in.mask & libc::W_OK as u32) != 0 {
                return Err(libc::EROFS);
            }
            return Ok(());
        }
        let _ = rpc_scratch;
        Err(libc::ENOSYS)
    }

    async fn op_getxattr(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let gx_in = read_pod::<FuseGetxattrIn>(body)?;
        let (name, _) = parse_cstr(&body[size_of::<FuseGetxattrIn>()..])?;
        let (vol_id, rel_path) = match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => return Err(libc::ENODATA),
            NodeIdentity::VolumePath { vol_id, rel_path } => (vol_id, rel_path),
        };

        let req = GetxattrReq {
            vol_id,
            rel_path,
            name: name.to_string(),
            max_size: gx_in.size,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Getxattr, 0, &req, rpc_scratch)
            .await?;
        let resp = GetxattrResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;

        if gx_in.size == 0 {
            push_pod(
                resp_buf,
                &FuseGetxattrOut {
                    size: resp.total_size,
                    padding: 0,
                },
            );
        } else {
            if resp.data.len() > gx_in.size as usize {
                return Err(libc::ERANGE);
            }
            resp_buf.extend_from_slice(&resp.data);
        }
        Ok(())
    }

    async fn op_listxattr(
        &self,
        ino: u64,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let lx_in = read_pod::<FuseGetxattrIn>(body)?;
        let (vol_id, rel_path) = match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => {
                if lx_in.size == 0 {
                    push_pod(resp_buf, &FuseGetxattrOut { size: 0, padding: 0 });
                }
                return Ok(());
            }
            NodeIdentity::VolumePath { vol_id, rel_path } => (vol_id, rel_path),
        };

        let req = ListxattrReq {
            vol_id,
            rel_path,
            max_size: lx_in.size,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(
            self.pool.meta_conn(),
            Opcode::Listxattr,
            0,
            &req,
            rpc_scratch,
        )
        .await?;
        let resp = ListxattrResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;

        if lx_in.size == 0 {
            push_pod(
                resp_buf,
                &FuseGetxattrOut {
                    size: resp.total_size,
                    padding: 0,
                },
            );
        } else {
            if resp.data.len() > lx_in.size as usize {
                return Err(libc::ERANGE);
            }
            resp_buf.extend_from_slice(&resp.data);
        }
        Ok(())
    }

    async fn op_setxattr(
        &self,
        ino: u64,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;

        let sx_in = read_pod::<FuseSetxattrInCompat>(body)?;
        let rest = &body[size_of::<FuseSetxattrInCompat>()..];
        let (name, val_bytes) = parse_cstr(rest)?;
        let val_len = sx_in.size as usize;
        if val_bytes.len() < val_len {
            return Err(libc::EINVAL);
        }
        let value = val_bytes[..val_len].to_vec();
        let proto_flags = linux_to_proto_xattr_flags(sx_in.flags as i32)?;
        let (vol_id, rel_path) = self.resolve_volume_path(ino)?;

        let req = SetxattrReq {
            vol_id,
            rel_path,
            name: name.to_string(),
            value,
            flags: proto_flags,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(self.pool.meta_conn(), Opcode::Setxattr, 0, &req, rpc_scratch)
            .await?;
        self.cache.write().unwrap().invalidate_inode(ino);
        Ok(())
    }

    async fn op_removexattr(
        &self,
        ino: u64,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let (name, _) = parse_cstr(body)?;
        let (vol_id, rel_path) = self.resolve_volume_path(ino)?;

        let req = RemovexattrReq {
            vol_id,
            rel_path,
            name: name.to_string(),
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        self.call_rpc(
            self.pool.meta_conn(),
            Opcode::Removexattr,
            0,
            &req,
            rpc_scratch,
        )
        .await?;
        self.cache.write().unwrap().invalidate_inode(ino);
        Ok(())
    }

    // ========================================================================
    // Zero-allocation Pooled RPC Helpers
    // ========================================================================

    async fn call_rpc(
        &self,
        conn: &PooledConn,
        opcode: Opcode,
        aux: i32,
        payload: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.call_rpc_vectored(conn, opcode, aux, &[payload], out_buf)
            .await
    }

    async fn call_rpc_vectored(
        &self,
        conn: &PooledConn,
        opcode: Opcode,
        aux: i32,
        payload_slices: &[&[u8]],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), i32> {
        struct RpcInFlightGuard<'a> {
            fs: &'a AnymacFs,
            raw_fd: RawFd,
            armed: bool,
        }

        impl Drop for RpcInFlightGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.fs.poisoned_conns.lock().unwrap().insert(self.raw_fd);
                    unsafe {
                        libc::shutdown(self.raw_fd, libc::SHUT_RDWR);
                    }
                }
            }
        }

        if self.poisoned_conns.lock().unwrap().contains(&conn.raw_fd) {
            return Err(libc::EIO);
        }

        let total_len: usize = payload_slices.iter().map(|s| s.len()).sum();
        let payload_len = u32::try_from(total_len).map_err(|_| libc::E2BIG)?;

        let _rpc_guard = conn.rpc_lock.lock().await;
        if self.poisoned_conns.lock().unwrap().contains(&conn.raw_fd) {
            return Err(libc::EIO);
        }

        let req_id = conn.next_request_id();
        let req_hdr = FrameHeader::request(opcode, req_id, payload_len, aux);

        // Guard against mid-frame future cancellation while writing request or reading response:
        // if dropped while armed, mark the socket poisoned and shut it down so subsequent RPCs
        // never observe desynchronized framing bytes.
        let mut inflight_guard = RpcInFlightGuard {
            fs: self,
            raw_fd: conn.raw_fd,
            armed: true,
        };

        {
            let mut writer = conn.writer.lock().await;
            write_frame_vectored(&mut *writer, &req_hdr, payload_slices)
                .await
                .map_err(|_| libc::EIO)?;
            writer.flush().await.map_err(|_| libc::EIO)?;
        }

        let resp_hdr = {
            let mut reader = conn.reader.lock().await;
            read_frame_into(&mut *reader, out_buf)
                .await
                .map_err(proto_err_to_errno)?
        };

        if resp_hdr.request_id != req_id || resp_hdr.opcode != opcode {
            // Keep inflight_guard armed so this desynchronized connection is poisoned on return.
            return Err(libc::EIO);
        }

        inflight_guard.armed = false;

        if resp_hdr.is_error() {
            let err = if resp_hdr.status_or_aux > 0 {
                resp_hdr.status_or_aux
            } else {
                libc::EIO
            };
            return Err(err);
        }

        Ok(())
    }
}

#[inline]
fn synthetic_readdir_ino(vol_id: u32, guest_ino: u64, rel_path: &str) -> u64 {
    if guest_ino != 0 {
        (1u64 << 62) | (((vol_id as u64) & 0xFFFF) << 46) | (guest_ino & ((1u64 << 46) - 1))
    } else {
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ (vol_id as u64);
        for &b in rel_path.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        (1u64 << 62) | (h & ((1u64 << 62) - 1)).max(1)
    }
}

#[inline]
const fn dirent_wire_size(name_len: usize) -> usize {
    size_of::<FuseDirent>() + dirent_align(name_len)
}

#[inline]
const fn direntplus_wire_size(name_len: usize) -> usize {
    size_of::<FuseDirentplus>() + dirent_align(name_len)
}

fn to_fuse_kstatfs(sf: StatFsInfo) -> FuseKstatfs {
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

fn proto_err_to_errno(e: anymacfs_proto::ProtoError) -> i32 {
    match e {
        anymacfs_proto::ProtoError::Io(ioe) => ioe.raw_os_error().unwrap_or(libc::EIO),
        anymacfs_proto::ProtoError::PayloadTooLarge(_) => libc::E2BIG,
        _ => libc::EIO,
    }
}

#[allow(dead_code)]
fn rpc_err_to_errno(e: RpcError) -> i32 {
    match e {
        RpcError::RemoteErrno { errno, .. } => {
            if errno > 0 {
                errno
            } else {
                libc::EIO
            }
        }
        RpcError::Io(ioe) => ioe.raw_os_error().unwrap_or(libc::EIO),
        RpcError::Proto(pe) => proto_err_to_errno(pe),
        _ => libc::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    use anymacfs_proto::control::{encode_json, AuthRequest, AuthResponse, PingResponse};
    use anymacfs_proto::{read_frame, write_frame};
    use tokio::net::TcpListener;

    async fn spawn_dummy_agent() -> (std::net::SocketAddr, [u8; 32]) {
        let token = [0x5Au8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let expected = token;
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    while let Ok((hdr, payload)) = read_frame(&mut rd).await {
                        match hdr.opcode {
                            Opcode::Auth => {
                                let req = AuthRequest::decode(&payload).unwrap();
                                assert_eq!(req.token, expected);
                                let body = encode_json(&AuthResponse {
                                    accepted: true,
                                    role: req.role,
                                    message: None,
                                })
                                .unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::Auth,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::Ping => {
                                let body = encode_json(&PingResponse {
                                    cpu_cores: 2,
                                    ram_bytes: 1024,
                                    mtu: 1500,
                                    sysctls: Default::default(),
                                    agent_version: "0.1.0".into(),
                                    kernel_release: "23.0.0".into(),
                                    en0_ip: None,
                                })
                                .unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::Ping,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::Lookup => {
                                let pt = PathTarget::decode(&payload).unwrap();
                                let ino = if pt.rel_path == "hl_a.txt" || pt.rel_path == "hl_b.txt" {
                                    300
                                } else {
                                    99
                                };
                                let attr = StatAttr {
                                    ino,
                                    size: 4096,
                                    mode: 0o100640,
                                    nlink: if ino == 300 { 2 } else { 1 },
                                    uid: 501,
                                    gid: 20,
                                    blksize: 4096,
                                    ..Default::default()
                                };
                                let bytes = attr.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Getattr => {
                                let attr = StatAttr {
                                    ino: 300,
                                    size: 4096,
                                    mode: 0o100640,
                                    nlink: 1,
                                    uid: 501,
                                    gid: 20,
                                    blksize: 4096,
                                    ..Default::default()
                                };
                                let bytes = attr.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Link => {
                                let attr = StatAttr {
                                    ino: 300,
                                    size: 5,
                                    mode: 0o100644,
                                    nlink: 2,
                                    uid: 501,
                                    gid: 20,
                                    blksize: 4096,
                                    ..Default::default()
                                };
                                let bytes = attr.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Mkdir => {
                                let attr = StatAttr {
                                    ino: 200,
                                    size: 64,
                                    mode: 0o040755,
                                    nlink: 2,
                                    uid: 0,
                                    gid: 0,
                                    blksize: 4096,
                                    ..Default::default()
                                };
                                let bytes = attr.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Open => {
                                let resp = OpenResp {
                                    fh: 777,
                                    open_flags: 0,
                                    attr: StatAttr {
                                        ino: 300,
                                        size: 5,
                                        mode: 0o100644,
                                        nlink: 1,
                                        blksize: 4096,
                                        ..Default::default()
                                    },
                                };
                                let bytes = resp.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Write => {
                                let wh = WriteHeader::decode(&payload).unwrap();
                                let data_len = (payload.len() - WriteHeader::ENCODED_LEN) as u32;
                                assert_eq!(wh.fh, 777);
                                let bytes = WriteResp { written: data_len }.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Read => {
                                let rr = ReadReq::decode(&payload).unwrap();
                                assert_eq!(rr.fh, 777);
                                let data = b"hello";
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    data.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, data).await.unwrap();
                            }
                            Opcode::Unlink | Opcode::Rename | Opcode::Release | Opcode::Flush => {
                                let rh = FrameHeader::response(hdr.opcode, hdr.request_id, 0, 0);
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                            Opcode::Opendir => {
                                let bytes = anymacfs_proto::fs::OpendirResp { dh: 888 }.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Readdirplus => {
                                let req = ReaddirPlusReq::decode(&payload).unwrap();
                                let rdp = if req.offset == 0 {
                                    ReaddirPlusResp {
                                        eof: true,
                                        entries: vec![anymacfs_proto::fs::DirEntryPlus {
                                            ino: 500,
                                            off: 1,
                                            kind: anymacfs_proto::fs::FileKind::Regular,
                                            name: "doc.txt".into(),
                                            attr: StatAttr {
                                                ino: 500,
                                                size: 10,
                                                mode: 0o100644,
                                                nlink: 1,
                                                blksize: 4096,
                                                ..Default::default()
                                            },
                                        }],
                                    }
                                } else {
                                    ReaddirPlusResp {
                                        eof: true,
                                        entries: vec![],
                                    }
                                };
                                let bytes = rdp.encode().unwrap();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Releasedir => {
                                let rh = FrameHeader::response(hdr.opcode, hdr.request_id, 0, 0);
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                            Opcode::Getxattr => {
                                let gx = GetxattrReq::decode(&payload).unwrap();
                                let resp = if gx.max_size == 0 {
                                    GetxattrResp {
                                        total_size: 3,
                                        data: vec![],
                                    }
                                } else {
                                    GetxattrResp {
                                        total_size: 3,
                                        data: b"val".to_vec(),
                                    }
                                };
                                let bytes = resp.encode().unwrap();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::Statfs => {
                                let sf = StatFsInfo {
                                    blocks: 1000,
                                    bfree: 500,
                                    bavail: 500,
                                    files: 100,
                                    ffree: 90,
                                    bsize: 4096,
                                    frsize: 4096,
                                    namelen: 255,
                                    flags: 0,
                                };
                                let bytes = sf.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            _ => {
                                let rh =
                                    FrameHeader::error(hdr.opcode, hdr.request_id, libc::ENOSYS);
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                        }
                        let _ = wr.flush().await;
                    }
                });
            }
        });

        (addr, token)
    }

    fn test_volume() -> MountedVolume {
        MountedVolume {
            vol_id: 1,
            name: "TestPlain".into(),
            uuid: "11111111-2222-3333".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            dev_id: "disk3s1".into(),
            guest_mount_path: "/Volumes/TestPlain".into(),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: false,
        }
    }

    #[test]
    fn linux_fuse_abi_struct_sizes() {
        assert_eq!(size_of::<FuseInHeader>(), 40);
        assert_eq!(size_of::<FuseOutHeader>(), 16);
        assert_eq!(size_of::<FuseAttr>(), 88);
        assert_eq!(size_of::<FuseEntryOut>(), 128);
        assert_eq!(size_of::<FuseAttrOut>(), 104);
        assert_eq!(size_of::<FuseInitIn>(), 64);
        assert_eq!(size_of::<FuseInitOut>(), 64);
        assert_eq!(size_of::<FuseDirentplus>(), 152);
        assert_eq!(offset_of!(FuseDirentplus, dirent), 128);
    }

    #[tokio::test]
    async fn ignore_permissions_rewrites_uid_gid_and_mode() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: false,
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                worker_count: 2,
            },
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let reg = StatAttr {
            ino: 55,
            mode: 0o100440,
            uid: 501,
            gid: 20,
            ..Default::default()
        };
        let rw_reg = fs.rewrite_attr(reg, 1024);
        assert_eq!(rw_reg.ino, 1024);
        assert_eq!(rw_reg.uid, 1000);
        assert_eq!(rw_reg.gid, 1000);
        assert_eq!(rw_reg.mode, 0o100640);

        // Execute bit is preserved cleanly.
        let exec = StatAttr {
            ino: 56,
            mode: 0o100555,
            uid: 0,
            gid: 0,
            ..Default::default()
        };
        let rw_exec = fs.rewrite_attr(exec, 1025);
        assert_eq!(rw_exec.mode, 0o100755);

        // Directory gets owner rwx.
        let dir = StatAttr {
            ino: 57,
            mode: 0o040555,
            uid: 501,
            gid: 20,
            ..Default::default()
        };
        let rw_dir = fs.rewrite_attr(dir, 1026);
        assert_eq!(rw_dir.mode, 0o040755);

        // Symlink preserves symlink type.
        let sym = StatAttr {
            ino: 58,
            mode: 0o120755,
            uid: 501,
            gid: 20,
            ..Default::default()
        };
        let rw_sym = fs.rewrite_attr(sym, 1027);
        assert_eq!(rw_sym.mode, 0o120777);
    }

    #[tokio::test]
    async fn read_only_enforces_erofs_and_disables_writeback_cache() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: true,
                ignore_permissions: false,
                puid: 0,
                pgid: 0,
                worker_count: 2,
            },
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        // FUSE_INIT must disable FUSE_WRITEBACK_CACHE when read_only = true.
        let mut init_in = FuseInitIn::default();
        init_in.major = FUSE_KERNEL_VERSION;
        init_in.minor = 38;
        init_in.max_readahead = FUSE_MAX_READAHEAD;
        init_in.flags = FUSE_ASYNC_READ | FUSE_WRITEBACK_CACHE | FUSE_DO_READDIRPLUS | FUSE_MAX_PAGES;
        let (init_out, caps) = fs.negotiate_init(&init_in).unwrap();
        assert_eq!(init_out.flags & FUSE_WRITEBACK_CACHE, 0);
        assert!(!caps.writeback_cache);
        assert_eq!(init_out.max_write, FUSE_MAX_WRITE);

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Mutating ops must immediately reject with EROFS before touching RPC.
        let mut hdr = FuseInHeader::default();
        hdr.nodeid = FUSE_ROOT_ID;

        for (opcode, body) in [
            (FUSE_MKDIR, [as_bytes(&FuseMkdirIn { mode: 0o755, umask: 0 }), b"dir\0"].concat()),
            (FUSE_UNLINK, b"file\0".to_vec()),
            (FUSE_RMDIR, b"dir\0".to_vec()),
            (FUSE_SYMLINK, b"lnk\0target\0".to_vec()),
            (FUSE_CREATE, [as_bytes(&FuseCreateIn::default()), b"f\0"].concat()),
            (FUSE_WRITE, [as_bytes(&FuseWriteIn::default()), b"abc"].concat()),
            (FUSE_SETATTR, as_bytes(&FuseSetattrIn::default()).to_vec()),
            (FUSE_FALLOCATE, as_bytes(&FuseFallocateIn::default()).to_vec()),
            (
                FUSE_SETXATTR,
                [as_bytes(&FuseSetxattrInCompat { size: 1, flags: 0 }), b"user.a\0v"].concat(),
            ),
            (FUSE_REMOVEXATTR, b"user.a\0".to_vec()),
        ] {
            hdr.opcode = opcode;
            let reply = fs.dispatch(&hdr, &body, &mut resp, &mut scratch).await;
            assert!(
                matches!(reply, FuseReply::Errno(e) if e == libc::EROFS),
                "expected EROFS for opcode {opcode}, got {reply:?}"
            );
        }

        // Open with O_WRONLY or O_RDWR or O_CREAT must also reject with EROFS.
        hdr.opcode = FUSE_OPEN;
        let reply = fs
            .dispatch(
                &hdr,
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDWR as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await;
        assert!(matches!(reply, FuseReply::Errno(e) if e == libc::EROFS));
    }

    #[tokio::test]
    async fn lookup_hits_cache_after_first_rpc() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: false,
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                worker_count: 2,
            },
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut hdr = FuseInHeader::default();
        hdr.opcode = FUSE_LOOKUP;
        hdr.nodeid = FUSE_ROOT_ID;

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // First lookup hits agent RPC.
        let r1 = fs.dispatch(&hdr, b"hello.txt\0", &mut resp, &mut scratch).await;
        assert!(matches!(r1, FuseReply::Ok));
        assert_eq!(counters.snapshot().cache_hits, 0);

        // Second lookup hits local MetadataCache.
        let r2 = fs.dispatch(&hdr, b"hello.txt\0", &mut resp, &mut scratch).await;
        assert!(matches!(r2, FuseReply::Ok));
        assert_eq!(counters.snapshot().cache_hits, 1);
    }

    #[tokio::test]
    async fn create_write_read_unlink_forget_and_readdirplus_roundtrip() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: false,
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                worker_count: 2,
            },
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // 1. CREATE /file.txt
        let mut hdr = FuseInHeader::default();
        hdr.opcode = FUSE_CREATE;
        hdr.nodeid = FUSE_ROOT_ID;
        let create_body = [
            as_bytes(&FuseCreateIn {
                flags: (libc::O_CREAT | libc::O_RDWR) as u32,
                mode: 0o100644,
                umask: 0o022,
                open_flags: 0,
            }),
            b"file.txt\0",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &create_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(
            resp.len(),
            size_of::<FuseEntryOut>() + size_of::<FuseOpenOut>()
        );
        let entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        let open_out = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap();
        assert_eq!(open_out.fh, 777);
        let file_ino = entry.nodeid;
        assert!(file_ino >= crate::fuse::cache::FIRST_DYNAMIC_INO);

        // 2. GETATTR hits cache created by CREATE.
        hdr.opcode = FUSE_GETATTR;
        hdr.nodeid = file_ino;
        assert!(matches!(
            fs.dispatch(&hdr, as_bytes(&FuseGetattrIn::default()), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(counters.snapshot().cache_hits, 1);

        // 3. WRITE invalidates cache and increments write_bytes.
        hdr.opcode = FUSE_WRITE;
        hdr.nodeid = file_ino;
        let write_body = [
            as_bytes(&FuseWriteIn {
                fh: open_out.fh,
                offset: 0,
                size: 5,
                ..Default::default()
            }),
            b"hello",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &write_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let wr_out = read_pod::<FuseWriteOut>(&resp).unwrap();
        assert_eq!(wr_out.size, 5);
        assert_eq!(counters.snapshot().write_bytes, 5);

        // Next GETATTR misses cache because WRITE actively invalidated it.
        hdr.opcode = FUSE_GETATTR;
        assert!(matches!(
            fs.dispatch(&hdr, as_bytes(&FuseGetattrIn::default()), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(counters.snapshot().cache_hits, 1);

        // 4. READ increments read_bytes and returns payload.
        hdr.opcode = FUSE_READ;
        let read_req = FuseReadIn {
            fh: open_out.fh,
            offset: 0,
            size: 64,
            ..Default::default()
        };
        let read_body = as_bytes(&read_req);
        assert!(matches!(
            fs.dispatch(&hdr, read_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), b"hello");
        assert_eq!(counters.snapshot().read_bytes, 5);

        // 5. OPENDIR + READDIRPLUS + RELEASEDIR
        hdr.opcode = FUSE_OPENDIR;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, &[], &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let dh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        assert_eq!(dh, 888);

        hdr.opcode = FUSE_READDIRPLUS;
        let rdp_req = FuseReadIn {
            fh: dh,
            offset: 0,
            size: 4096,
            ..Default::default()
        };
        let rdp_in = as_bytes(&rdp_req);
        assert!(matches!(
            fs.dispatch(&hdr, rdp_in, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        // Should contain `.`, `..`, and `doc.txt`.
        assert!(!resp.is_empty());

        hdr.opcode = FUSE_RELEASEDIR;
        assert!(matches!(
            fs.dispatch(
                &hdr,
                as_bytes(&FuseReleaseIn {
                    fh: dh,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));

        // 6. UNLINK + FORGET returns NoReply and cleans up InodeTable.
        hdr.opcode = FUSE_UNLINK;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, b"file.txt\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        hdr.opcode = FUSE_FORGET;
        hdr.nodeid = file_ino;
        assert!(matches!(
            fs.dispatch(
                &hdr,
                as_bytes(&FuseForgetIn { nlookup: 1 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::NoReply
        ));
    }

    #[tokio::test]
    async fn multivolume_virtual_root_routing_and_erofs() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let mut v1 = test_volume();
        v1.vol_id = 1;
        v1.name = "Alpha".into();
        let mut v2 = test_volume();
        v2.vol_id = 2;
        v2.name = "Beta".into();
        v2.uuid = "22222222-3333-4444".into();

        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: false,
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                worker_count: 2,
            },
            &[v1, v2],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let mut hdr = FuseInHeader::default();
        hdr.nodeid = FUSE_ROOT_ID;

        // Mutating virtual `/` must fail with EROFS even when mount is RW.
        hdr.opcode = FUSE_MKDIR;
        let mk_body = [as_bytes(&FuseMkdirIn { mode: 0o755, umask: 0 }), b"bad\0"].concat();
        assert!(matches!(
            fs.dispatch(&hdr, &mk_body, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));

        // Lookup synthetic volume /Alpha and /Beta succeeds.
        hdr.opcode = FUSE_LOOKUP;
        assert!(matches!(
            fs.dispatch(&hdr, b"Alpha\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let alpha_entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(alpha_entry.nodeid, 2);

        assert!(matches!(
            fs.dispatch(&hdr, b"Beta\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let beta_entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(beta_entry.nodeid, 3);

        // Unknown volume at virtual root returns ENOENT.
        assert!(matches!(
            fs.dispatch(&hdr, b"Gamma\0", &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::ENOENT
        ));
    }

    #[tokio::test]
    async fn hardlink_shares_fuse_ino_and_survives_primary_unlink() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: false,
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                worker_count: 2,
            },
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let mut hdr = FuseInHeader::default();

        // 1. CREATE hl_a.txt (guest_ino = 300)
        hdr.opcode = FUSE_CREATE;
        hdr.nodeid = FUSE_ROOT_ID;
        let create_body = [
            as_bytes(&FuseCreateIn {
                flags: (libc::O_CREAT | libc::O_RDWR) as u32,
                mode: 0o100644,
                umask: 0o022,
                open_flags: 0,
            }),
            b"hl_a.txt\0",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &create_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let a_entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        let a_ino = a_entry.nodeid;
        assert_eq!(a_entry.attr.ino, a_ino);

        // 2. LINK hl_a.txt -> hl_b.txt must return the exact same fuse_ino.
        hdr.opcode = FUSE_LINK;
        hdr.nodeid = FUSE_ROOT_ID;
        let link_body = [as_bytes(&FuseLinkIn { oldnodeid: a_ino }), b"hl_b.txt\0"].concat();
        assert!(matches!(
            fs.dispatch(&hdr, &link_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let b_entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(b_entry.nodeid, a_ino);
        assert_eq!(b_entry.attr.ino, a_ino);

        // 3. UNLINK hl_a.txt leaves hl_b.txt accessible by the shared fuse_ino.
        hdr.opcode = FUSE_UNLINK;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, b"hl_a.txt\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));

        // 4. GETATTR on shared a_ino still succeeds via surviving hardlink path hl_b.txt.
        hdr.opcode = FUSE_GETATTR;
        hdr.nodeid = a_ino;
        assert!(matches!(
            fs.dispatch(&hdr, as_bytes(&FuseGetattrIn::default()), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ga_out = read_pod::<FuseAttrOut>(&resp).unwrap();
        assert_eq!(ga_out.attr.ino, a_ino);

        // 5. LOOKUP on hl_b.txt returns the exact same fuse_ino even after cache invalidation.
        hdr.opcode = FUSE_LOOKUP;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, b"hl_b.txt\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let b_lookup = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(b_lookup.nodeid, a_ino);
    }

    #[tokio::test]
    async fn separate_file_dir_handles_and_readdir_no_inode_leak() {
        let (addr, token) = spawn_dummy_agent().await;
        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig {
                mount_point: PathBuf::from("/tmp/unused"),
                read_only: false,
                ignore_permissions: true,
                puid: 1000,
                pgid: 1000,
                worker_count: 2,
            },
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let mut hdr = FuseInHeader::default();

        // Insert a colliding numeric handle id into both open_files and open_dirs.
        fs.open_files.lock().unwrap().insert(777, (1, FUSE_ROOT_ID));
        fs.open_dirs.lock().unwrap().insert(777, (1, FUSE_ROOT_ID));

        // Releasing dir handle 777 must NOT remove file handle 777.
        hdr.opcode = FUSE_RELEASEDIR;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(
                &hdr,
                as_bytes(&FuseReleaseIn {
                    fh: 777,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert!(fs.open_dirs.lock().unwrap().get(&777).is_none());
        assert!(fs.open_files.lock().unwrap().get(&777).is_some());

        // Releasing file handle 777 removes it cleanly.
        hdr.opcode = FUSE_RELEASE;
        assert!(matches!(
            fs.dispatch(
                &hdr,
                as_bytes(&FuseReleaseIn {
                    fh: 777,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert!(fs.open_files.lock().unwrap().get(&777).is_none());

        // Plain FUSE_READDIR must NOT insert nlookup=0 entries into InodeTable.
        let initial_inodes = fs.inodes.read().unwrap().len();
        hdr.opcode = FUSE_OPENDIR;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, &[], &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let dh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        hdr.opcode = FUSE_READDIR;
        let rd_req = FuseReadIn {
            fh: dh,
            offset: 0,
            size: 4096,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&hdr, as_bytes(&rd_req), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert!(!resp.is_empty());
        assert_eq!(fs.inodes.read().unwrap().len(), initial_inodes);
    }
}
