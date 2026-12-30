use std::collections::{HashMap, HashSet};
use std::mem::{offset_of, size_of};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::fs::{
    linux_to_proto_open_flags, linux_to_proto_rename_flags, linux_to_proto_xattr_flags,
    BatchCreateWriteCloseReq, BatchCreateWriteCloseResp, BatchCreateWriteCloseSlice,
    BatchOpendirReq, BatchOpendirResp, BatchReleaseReq, BatchUnlinkReq, BatchUnlinkResp,
    BatchWriteCloseReq,
    CopyFileRangeReq, CopyFileRangeResp, FallocateReq, FileKind, FsyncReq, GetattrReq,
    GetxattrReq, GetxattrResp, HandleTarget, LinkReq, ListxattrReq, ListxattrResp, MkdirReq,
    MknodReq, NodeTarget, OpenReq, OpenResp, PathTarget, ReadReq, ReaddirPlusReq, ReaddirPlusResp,
    ReadlinkResp, ReleaseReq, ReleasedirReq, RemovexattrReq, RenameReq, SetattrReq, SetxattrReq,
    StatAttr, StatFsInfo, StatfsReq, SymlinkReq, WriteCloseHeader, WriteHeader, WriteResp,
    BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS, BATCH_RELEASE_MAX_HANDLES, BATCH_UNLINK_MAX_PATHS,
    BATCH_WRITE_CLOSE_MAX_ITEMS, PROTO_FALLOC_DEFAULT, PROTO_FALLOC_KEEP_SIZE, PROTO_O_APPEND,
    PROTO_O_CREAT, PROTO_O_RDWR, PROTO_O_TRUNC, PROTO_O_WRONLY, PROTO_RENAME_EXCHANGE,
    SETATTR_ATIME, SETATTR_ATIME_NOW, SETATTR_GID, SETATTR_MODE, SETATTR_MTIME, SETATTR_MTIME_NOW,
    SETATTR_SIZE, SETATTR_UID, STATELESS_EOF_DH_FLAG, WRITE_CLOSE_HAS_DATA, WRITE_CLOSE_SET_MTIME,
};
use anymacfs_proto::Opcode;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{Notify, Semaphore};

use crate::fuse::cache::{
    join_rel_path, DirPrefetch, HandleReadPrefetch, HitSlice, InodeTable, MetadataCache,
    NodeIdentity, PrefetchBufPool, PrefetchLookup, ATTR_TTL, ENTRY_TTL, FUSE_ROOT_ID, NEGATIVE_TTL,
    READ_PREFETCH_WINDOW,
};
use crate::fuse::session::{ActiveTasks, BdiReadAheadTuner};
use crate::fuse::{
    FuseCapabilitiesInfo, FuseCounters, FuseError, FuseMountConfig, MountedVolumeRoute,
    VolumeAccessTable,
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
pub const FUSE_COPY_FILE_RANGE: u32 = 47;
pub const FUSE_COPY_FILE_RANGE_64: u32 = 53;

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
pub const FATTR_CTIME: u32 = 1 << 10;

// Size limits
/// Minimum `max_write` (always granted: the kernel default `fs.fuse.max_pages_limit` is 256 pages).
pub const FUSE_MAX_WRITE: u32 = 1024 * 1024; // 1 MiB
/// `max_readahead` we ask for on single-queue USB BOT disks (2 MiB keeps sequential readahead
/// pipelined without flooding macOS's QD=1 USB BOT target disk with out-of-order readahead storms).
pub const FUSE_MAX_READAHEAD: u32 = 2 * 1024 * 1024; // 2 MiB
/// `max_readahead` we ask for on multi-queue `virtio-blk` / `nvme` target disks (2 MiB avoids
/// 4K buffered random-read amplification while staying pipelined with 8-slot 1 MiB prefetch).
pub const FUSE_MAX_READAHEAD_FAST: u32 = 2 * 1024 * 1024; // 2 MiB
/// Threshold above which `FUSE_READ` / `FUSE_WRITE` requests share the FIFO bulk semaphores so
/// sequential streams (including 128 KiB non-root kernel readahead chunks and 1 MiB root/writeback
/// chunks) stay ordered and pipelined without thrashing QD=1 disks, while 4K random I/O and
/// metadata run unthrottled at full queue depth.
const BULK_IO_THRESHOLD: usize = 64 * 1024;
const DEFAULT_BULK_READ_QD: usize = 1;
const DEFAULT_BULK_WRITE_QD: usize = 1;
/// Multi-queue bulk read overlap (`virtio-blk` / `nvme`) matching proactive `N+1..N+6` prefetching.
const FAST_BUS_BULK_READ_QD: usize = 8;
/// Per-inode sharded bulk write pipeline depth (`virtio-blk` / `nvme`), overlapping 8 in-flight
/// 1 MiB vsock writes with the guest's per-handle ordered `pwrite` gate.
const FAST_BUS_BULK_WRITE_QD: usize = 8;
/// Number of independent per-inode `OrderedBulkGate` write shards (`(ino as usize) & 15`).
const BULK_WRITE_GATE_SHARDS: usize = 16;
/// Number of independent `RwLock` shards for `ShardedOpenFiles` (`(fh as usize) & 15`).
const OPEN_FILES_SHARDS: usize = 16;
const INODE_EPOCH_BUCKETS: usize = 256;
/// High-bit flag marking host-allocated virtual file handles for deferred `op_create`.
const VIRTUAL_CREATE_FH_FLAG: u64 = 1u64 << 62;
/// Minimum cached free space (`64 MiB`) required to allow deferred `op_create`.
const DEFERRED_CREATE_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;
/// Back-pressure cap on queued deferred creates in `CreateWriteCloseBatcher`.
const DEFERRED_CREATE_MAX_PENDING: usize = 4096;
/// Flush item threshold for `CreateWriteCloseBatcher` (`OP_BATCH_CREATE_WRITE_CLOSE`).
const CREATE_WRITE_CLOSE_BATCH_MAX_ITEMS: usize = 32;
/// Flush byte threshold for `CreateWriteCloseBatcher` (`512 KiB`).
const CREATE_WRITE_CLOSE_BATCH_MAX_BYTES: usize = 512 * 1024;
/// Max coalescing delay for `CreateWriteCloseBatcher`.
const CREATE_WRITE_CLOSE_BATCH_FLUSH_INTERVAL: Duration = Duration::from_micros(1500);
/// Back-pressure cap on queued deferred unlinks in `UnlinkBatcher`.
const DEFERRED_UNLINK_MAX_PENDING: usize = 4096;
/// Flush path threshold for `UnlinkBatcher` (`OP_BATCH_UNLINK`).
const UNLINK_BATCH_MAX_PATHS: usize = BATCH_UNLINK_MAX_PATHS;
/// Max coalescing delay for `UnlinkBatcher`.
const UNLINK_BATCH_FLUSH_INTERVAL: Duration = Duration::from_micros(1500);
/// Max length passed to guest on partial (non-clone) `copy_file_range` calls (`16 MiB`).
const COPY_FILE_RANGE_PARTIAL_MAX: u64 = 16 * 1024 * 1024;
/// Max length passed on `FUSE_COPY_FILE_RANGE` (32-bit `FuseWriteOut.size`) for whole-file
/// `off_in == 0 && off_out == 0` clonefile attempts (~4 GiB, page-aligned).
const COPY_FILE_RANGE_32_MAX: u64 = (u32::MAX as u64) & !4095;
/// Read-only virtual xattr exposing APFS/HFS+ birth time (`crtime`) in decimal nanoseconds.
const VIRTUAL_XATTR_CRTIME_NS: &str = "user.apple.crtime_ns";
/// Read-only virtual xattr exposing macOS BSD `st_flags` as lowercase hex (`0x...`).
const VIRTUAL_XATTR_BSD_FLAGS: &str = "user.apple.bsd_flags";
pub const FUSE_MAX_PAGES_VAL: u16 = 256; // 256 * 4 KiB = 1 MiB
/// Largest request size (in pages) we are willing to negotiate when the host raised
/// `/proc/sys/fs/fuse/max_pages_limit` (4 MiB).
pub const FUSE_DESIRED_MAX_PAGES: u32 = 1024;
pub const FUSE_DEV_BUF_SIZE: usize = 1024 * 1024 + 4096;
/// `max_background` / `congestion_threshold` advertised to the kernel.
pub const FUSE_MAX_BACKGROUND: u16 = 128;
pub const FUSE_CONGESTION_THRESHOLD: u16 = 96;
/// Upper bound of concurrently pending asynchronous guest `RELEASE` / `RELEASEDIR` calls.
const MAX_ASYNC_CLOSES: usize = 256;
/// Max contiguous small-write bytes buffered in host RAM per newly-created handle (`64 KiB`).
const MAX_SMALL_WRITE_BUF_PER_HANDLE: usize = 64 * 1024;
/// Global cap on host-RAM buffered small-write bytes across all open handles (`32 MiB`).
const MAX_ACTIVE_WRITE_BUF_BYTES: usize = 32 * 1024 * 1024;
/// Flush threshold for `ReleaseBatcher` (`OP_BATCH_RELEASE`).
const RELEASE_BATCH_MAX: usize = 32;
/// Max coalescing delay for `ReleaseBatcher` before sending `OP_BATCH_RELEASE`.
const RELEASE_BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(2);
/// Max payload per item eligible for `WriteCloseBatcher` (`OP_BATCH_WRITE_CLOSE`, `16 KiB`).
const WRITE_CLOSE_BATCH_MAX_ITEM_BYTES: usize = 16 * 1024;
/// Flush item threshold for `WriteCloseBatcher`.
const WRITE_CLOSE_BATCH_MAX_ITEMS: usize = 32;
/// Flush byte threshold for `WriteCloseBatcher` (`256 KiB`).
const WRITE_CLOSE_BATCH_MAX_BYTES: usize = 256 * 1024;
/// Max coalescing delay for `WriteCloseBatcher` before sending `OP_BATCH_WRITE_CLOSE`.
const WRITE_CLOSE_BATCH_FLUSH_INTERVAL: Duration = Duration::from_micros(1500);
/// Max uncached sibling subdirectories prefetched per speculative `OP_BATCH_OPENDIR` wave.
const DIR_LOOKAHEAD_BATCH: usize = 16;
/// Max initial readdirplus bytes per directory in `OP_BATCH_OPENDIR`.
const DIR_LOOKAHEAD_MAX_ENTRY_BYTES: u32 = 128 * 1024;
/// Concurrent fallback `OP_OPENDIR` calls when guest returns `ENOSYS`/`EINVAL` for `OP_BATCH_OPENDIR`.
const SIBLING_LOOKAHEAD_QD: usize = 4;
/// Cap on tracked parent directories in `dir_lookahead`.
const MAX_LOOKAHEAD_PARENTS: usize = 512;
// FUSE_OPEN_OUT flags used for directories
pub const FOPEN_KEEP_CACHE: u32 = 1 << 1;
pub const FOPEN_CACHE_DIR: u32 = 1 << 3;
pub const FUSE_ASYNC_DIO: u32 = 1 << 15;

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

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseCopyFileRangeIn {
    pub fh_in: u64,
    pub off_in: u64,
    pub nodeid_out: u64,
    pub fh_out: u64,
    pub off_out: u64,
    pub len: u64,
    pub flags: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseCopyFileRangeOut {
    pub bytes_copied: u64,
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
    assert!(size_of::<FuseCopyFileRangeIn>() == 56);
    assert!(size_of::<FuseCopyFileRangeOut>() == 8);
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
pub(crate) const fn dirent_align(x: usize) -> usize {
    (x + 7) & !7
}

pub(crate) fn parse_cstr(bytes: &[u8]) -> Result<(&str, &[u8]), i32> {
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

/// Zero-extra-copy reply used by `/dev/fuse` worker loops (both inline sync hits and async dispatch).
#[derive(Debug)]
pub enum InlineFuseReply {
    NoReply,
    Ok,
    Errno(i32),
    /// Write `FuseOutHeader { error: 0, .. }` + `&slice.buf[slice.offset..slice.offset + slice.len]`
    /// directly via `writev` without copying into `resp_buf`.
    Slice(HitSlice),
}

/// Per-handle small-write buffer coalesced into a single `OP_WRITE_CLOSE` RPC on `RELEASE`
/// (or synchronously flushed on any read/stat/fsync/overflow barrier).
struct PendingSmallWrite {
    offset: u64,
    data: Vec<u8>,
    pending_mtime: Option<(i64, u32)>,
    active_bytes: Arc<AtomicUsize>,
    reserved: usize,
}

impl Drop for PendingSmallWrite {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.active_bytes.fetch_sub(self.reserved, Ordering::Relaxed);
            self.reserved = 0;
        }
    }
}

// ============================================================================
// AnymacFs Core Filesystem Handler
// ============================================================================

/// Specification for a host-deferred `op_create` that has not yet been materialized on the guest.
struct DeferredCreateSpec {
    vol_id: u32,
    parent_ino: u64,
    child_ino: u64,
    rel_path: String,
    mode: u32,
    proto_flags: u32,
}

/// 16-shard `RwLock`-backed open file table (`fh -> Arc<OpenFile>`).
struct ShardedOpenFiles {
    shards: [RwLock<HashMap<u64, Arc<OpenFile>>>; OPEN_FILES_SHARDS],
}

impl ShardedOpenFiles {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(HashMap::new())),
        }
    }

    #[inline]
    fn shard_idx(fh: u64) -> usize {
        (fh as usize) & (OPEN_FILES_SHARDS - 1)
    }

    #[inline]
    fn get(&self, fh: u64) -> Option<Arc<OpenFile>> {
        self.shards[Self::shard_idx(fh)]
            .read()
            .unwrap()
            .get(&fh)
            .cloned()
    }

    #[inline]
    fn insert(&self, fh: u64, file: Arc<OpenFile>) -> Option<Arc<OpenFile>> {
        self.shards[Self::shard_idx(fh)]
            .write()
            .unwrap()
            .insert(fh, file)
    }

    #[inline]
    fn remove(&self, fh: u64) -> Option<Arc<OpenFile>> {
        self.shards[Self::shard_idx(fh)]
            .write()
            .unwrap()
            .remove(&fh)
    }

    fn collect_matching<F, T>(&self, mut pred: F) -> Vec<T>
    where
        F: FnMut(u64, &Arc<OpenFile>) -> Option<T>,
    {
        let mut out = Vec::new();
        for shard in &self.shards {
            let g = shard.read().unwrap();
            for (&fh, f) in g.iter() {
                if let Some(v) = pred(fh, f) {
                    out.push(v);
                }
            }
        }
        out
    }

    fn any_matching<F>(&self, mut pred: F) -> bool
    where
        F: FnMut(u64, &Arc<OpenFile>) -> bool,
    {
        for shard in &self.shards {
            let g = shard.read().unwrap();
            if g.iter().any(|(&fh, f)| pred(fh, f)) {
                return true;
            }
        }
        false
    }
}

/// Per-open-file state (`fh`).
struct OpenFile {
    vol_id: u32,
    ino: u64,
    /// Real guest file handle (`== fh` for normal opens; `0` until materialized for virtual creates).
    guest_fh: AtomicU64,
    /// `true` if opened with `O_DIRECT` (never use or populate host-RAM sequential read prefetch).
    direct_io: bool,
    /// `true` for newly created (`op_create`) non-O_DIRECT writable handles eligible for
    /// host-RAM small-write buffering + `OP_WRITE_CLOSE` / `OP_BATCH_CREATE_WRITE_CLOSE`.
    small_write_eligible: bool,
    /// Fast lock-free flag indicating whether `pending_write` currently holds buffered data/mtime.
    has_pending_write: AtomicBool,
    /// Per-handle small-write buffer + flush serialization lock.
    pending_write: tokio::sync::Mutex<Option<PendingSmallWrite>>,
    /// Fast lock-free flag indicating whether `deferred_create` is still `Some(...)`.
    has_deferred_create: AtomicBool,
    /// Parent directory inode for a deferred create (`0` for normal handles).
    deferred_parent_ino: u64,
    /// Unmaterialized host-deferred `op_create` spec (`None` once materialized or normal open).
    deferred_create: tokio::sync::Mutex<Option<DeferredCreateSpec>>,
    /// Set to `true` after `op_write` invalidates the parent `DirSnapshotCache` once on this
    /// handle (reset on `op_flush`/`op_fsync`) so repeated writes skip redundant write-locks.
    dir_snap_invalidated: AtomicBool,
    /// Last read end offset on this handle for lock-free sequential vs random BDI classification
    /// (`u64::MAX` means no read has occurred yet on this handle).
    last_read_end: AtomicU64,
    /// Last `1 MiB` stripe index for which proactive ahead prefetch was triggered in inline `FUSE_READ`
    /// (`u64::MAX` initially and after invalidation).
    last_prefetched_stripe: AtomicU64,
    /// Set to `true` by `FUSE_RELEASE` so in-flight background prefetch tasks bail out promptly.
    released: AtomicBool,
    /// Sticky errno of a failed `WRITE` on this handle, surfaced (once) by `FLUSH`/`FSYNC`.
    write_err: AtomicI32,
    /// Write-behind time updates (`SETATTR` mtime via this handle) still in flight.
    attr_pending: AtomicUsize,
    attr_notify: Notify,
    /// Proactive background read prefetch tasks currently running for this handle.
    prefetch_pending: AtomicUsize,
    prefetch_notify: Notify,
    /// Per-handle host-RAM sequential read prefetch buffer (`None` for `O_WRONLY`, `O_DIRECT`,
    /// or when read prefetch is disabled).
    read_prefetch: Option<HandleReadPrefetch>,
}

impl OpenFile {
    fn new(
        vol_id: u32,
        ino: u64,
        guest_fh: u64,
        direct_io: bool,
        small_write_eligible: bool,
        deferred_create: Option<DeferredCreateSpec>,
        enable_read_prefetch: bool,
        active_prefetch_buffers: Arc<AtomicUsize>,
        prefetch_buf_pool: Arc<PrefetchBufPool>,
    ) -> Arc<Self> {
        let read_prefetch = if enable_read_prefetch && !direct_io {
            Some(HandleReadPrefetch::new(
                active_prefetch_buffers,
                prefetch_buf_pool,
            ))
        } else {
            None
        };
        let has_deferred_create = deferred_create.is_some();
        let deferred_parent_ino = deferred_create.as_ref().map_or(0, |s| s.parent_ino);
        Arc::new(Self {
            vol_id,
            ino,
            guest_fh: AtomicU64::new(guest_fh),
            direct_io,
            small_write_eligible,
            has_pending_write: AtomicBool::new(false),
            pending_write: tokio::sync::Mutex::new(None),
            has_deferred_create: AtomicBool::new(has_deferred_create),
            deferred_parent_ino,
            deferred_create: tokio::sync::Mutex::new(deferred_create),
            dir_snap_invalidated: AtomicBool::new(false),
            last_read_end: AtomicU64::new(u64::MAX),
            last_prefetched_stripe: AtomicU64::new(u64::MAX),
            released: AtomicBool::new(false),
            write_err: AtomicI32::new(0),
            attr_pending: AtomicUsize::new(0),
            attr_notify: Notify::new(),
            prefetch_pending: AtomicUsize::new(0),
            prefetch_notify: Notify::new(),
            read_prefetch,
        })
    }

    #[inline]
    fn guest_fh(&self) -> u64 {
        self.guest_fh.load(Ordering::Acquire)
    }

    /// Waits until every write-behind time update of this handle reached the guest.
    async fn wait_attr_idle(&self) {
        loop {
            let notified = self.attr_notify.notified();
            if self.attr_pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Waits until all background prefetch tasks on this handle have finished so guest
    /// `RELEASE` never races ahead of an in-flight background `READ` on the same `fh`.
    async fn wait_prefetch_idle(&self) {
        loop {
            let notified = self.prefetch_notify.notified();
            if self.prefetch_pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Per-open-directory state (`dh`), also used to detect a fully enumerated directory.
struct OpenDir {
    vol_id: u32,
    ino: u64,
    /// Guest-side directory handle (`0` for host-only `DirSnapshotCache` handles).
    guest_dh: u64,
    /// `MetadataCache::listing_token()` taken before the guest `OPENDIR`.
    token: u64,
    /// Names seen so far by a contiguous listing starting at offset 0.
    names: HashSet<String>,
    /// Guest cookie the next `READDIR` of a contiguous listing must start at.
    next_guest_off: u64,
    /// `false` once the listing was seeked / interrupted (completeness can no longer be proven).
    contiguous: bool,
    /// FUSE offset after the last entry once the guest reported EOF (further reads are empty).
    eof_fuse_off: Option<u64>,
    /// Large guest batch fetched ahead: the kernel asks for one page of dirents per
    /// `READDIR(PLUS)`, so most requests are served from this buffer without any RPC.
    prefetch: Option<Arc<DirPrefetch>>,
    /// `false` when served from host `DirSnapshotCache` or when guest returned
    /// `STATELESS_EOF_DH_FLAG` (0 cross-VM RPC on `FUSE_RELEASEDIR`).
    needs_guest_release: bool,
}

/// Tracks sequential child-directory opens under a cached parent directory to arm speculative
/// sibling subdirectory lookahead.
struct DirLookaheadState {
    token: u64,
    opened_children: u32,
    last_child_idx: Option<usize>,
    scheduled: HashSet<String>,
}

/// Per-mount background batcher for clean file handle closes (`OP_BATCH_RELEASE`).
///
/// Coalesces up to `32` handles or `2 ms` (or flushes immediately on `drain_closes`) into a
/// single `Opcode::BatchRelease` RPC on `meta_conn`.
struct ReleaseBatcher {
    pending: Mutex<Vec<HandleTarget>>,
    timer_armed: AtomicBool,
    pool: Arc<AgentPool>,
    closes: Arc<CloseTracker>,
}

impl ReleaseBatcher {
    fn new(pool: Arc<AgentPool>, closes: Arc<CloseTracker>) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(Vec::with_capacity(RELEASE_BATCH_MAX)),
            timer_armed: AtomicBool::new(false),
            pool,
            closes,
        })
    }

    fn is_empty(&self) -> bool {
        self.pending.lock().unwrap().is_empty()
    }

    fn enqueue(self: &Arc<Self>, target: HandleTarget) {
        let full_batch = {
            let mut g = self.pending.lock().unwrap();
            g.push(target);
            if g.len() >= RELEASE_BATCH_MAX {
                self.closes.pending.fetch_add(1, Ordering::AcqRel);
                Some(std::mem::take(&mut *g))
            } else {
                None
            }
        };
        if let Some(batch) = full_batch {
            self.dispatch_batch(batch);
            return;
        }
        if !self.timer_armed.swap(true, Ordering::AcqRel) {
            let batcher = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(RELEASE_BATCH_FLUSH_INTERVAL).await;
                batcher.timer_armed.store(false, Ordering::Release);
                let batch = {
                    let mut g = batcher.pending.lock().unwrap();
                    if g.is_empty() {
                        return;
                    }
                    batcher.closes.pending.fetch_add(1, Ordering::AcqRel);
                    std::mem::take(&mut *g)
                };
                batcher.dispatch_batch(batch);
            });
        }
    }

    fn dispatch_batch(&self, batch: Vec<HandleTarget>) {
        for chunk in batch.chunks(BATCH_RELEASE_MAX_HANDLES) {
            let Ok(req) = (BatchReleaseReq {
                handles: chunk.to_vec(),
            })
            .encode() else {
                continue;
            };
            let conn = Arc::clone(self.pool.meta_conn());
            let tracker = Arc::clone(&self.closes);
            tracker.pending.fetch_add(1, Ordering::AcqRel);
            tokio::spawn(async move {
                let permit = Arc::clone(&tracker.permits).acquire_owned().await.ok();
                let mut out = Vec::new();
                if let Err(e) = call_conn(&conn, Opcode::BatchRelease, 0, &[&req], &mut out).await {
                    tracing::warn!(errno = e, "asynchronous guest BATCH_RELEASE failed");
                }
                drop(permit);
                if tracker.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                    tracker.notify.notify_waiters();
                }
            });
        }
        if self.closes.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.closes.notify.notify_waiters();
        }
    }

    async fn flush_now(&self) {
        let batch = {
            let mut g = self.pending.lock().unwrap();
            if g.is_empty() {
                return;
            }
            std::mem::take(&mut *g)
        };
        for chunk in batch.chunks(BATCH_RELEASE_MAX_HANDLES) {
            let Ok(req) = (BatchReleaseReq {
                handles: chunk.to_vec(),
            })
            .encode() else {
                continue;
            };
            let mut out = Vec::new();
            if let Err(e) =
                call_conn(self.pool.meta_conn(), Opcode::BatchRelease, 0, &[&req], &mut out).await
            {
                tracing::warn!(errno = e, "flush guest BATCH_RELEASE failed");
            }
        }
    }
}

#[inline]
fn inode_bucket(ino: u64) -> usize {
    (ino as usize) & (INODE_EPOCH_BUCKETS - 1)
}

/// Tracks in-flight async per-inode operations (`OP_WRITE_CLOSE`, `OP_BATCH_WRITE_CLOSE`,
/// `OP_BATCH_CREATE_WRITE_CLOSE`, `OP_BATCH_UNLINK`) so subsequent operations on the same inode or
/// parent directory wait for them to land on the guest first (strict POSIX coherence).
struct InflightWriteCloses {
    total_inflight: AtomicUsize,
    inflight_by_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    counts: Mutex<HashMap<u64, usize>>,
    notify: Notify,
}

struct InflightWriteCloseGuard {
    tracker: Arc<InflightWriteCloses>,
    ino: u64,
}

impl Drop for InflightWriteCloseGuard {
    fn drop(&mut self) {
        let mut g = self.tracker.counts.lock().unwrap();
        if let Some(cnt) = g.get_mut(&self.ino) {
            if *cnt <= 1 {
                g.remove(&self.ino);
            } else {
                *cnt -= 1;
            }
        }
        self.tracker.inflight_by_bucket[inode_bucket(self.ino)].fetch_sub(1, Ordering::AcqRel);
        self.tracker.total_inflight.fetch_sub(1, Ordering::AcqRel);
        drop(g);
        self.tracker.notify.notify_waiters();
    }
}

impl InflightWriteCloses {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            total_inflight: AtomicUsize::new(0),
            inflight_by_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            counts: Mutex::new(HashMap::new()),
            notify: Notify::new(),
        })
    }

    fn enter(self: &Arc<Self>, ino: u64) -> InflightWriteCloseGuard {
        let mut g = self.counts.lock().unwrap();
        *g.entry(ino).or_insert(0) += 1;
        self.inflight_by_bucket[inode_bucket(ino)].fetch_add(1, Ordering::AcqRel);
        self.total_inflight.fetch_add(1, Ordering::AcqRel);
        InflightWriteCloseGuard {
            tracker: Arc::clone(self),
            ino,
        }
    }

    fn has_bucket(&self, bucket: usize) -> bool {
        self.inflight_by_bucket[bucket].load(Ordering::Acquire) != 0
    }

    fn has_inode(&self, ino: u64) -> bool {
        let bucket = inode_bucket(ino);
        if self.inflight_by_bucket[bucket].load(Ordering::Acquire) == 0 {
            return false;
        }
        self.counts.lock().unwrap().contains_key(&ino)
    }

    async fn wait_inode(&self, ino: u64) {
        let bucket = inode_bucket(ino);
        if self.inflight_by_bucket[bucket].load(Ordering::Acquire) == 0 {
            return;
        }
        loop {
            let notified = self.notify.notified();
            if self.inflight_by_bucket[bucket].load(Ordering::Acquire) == 0 {
                return;
            }
            {
                let g = self.counts.lock().unwrap();
                if !g.contains_key(&ino) {
                    return;
                }
            }
            notified.await;
        }
    }

    async fn wait_all(&self) {
        if self.total_inflight.load(Ordering::Acquire) == 0 {
            return;
        }
        loop {
            let notified = self.notify.notified();
            if self.total_inflight.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct PendingWriteCloseItem {
    ino: u64,
    header: WriteCloseHeader,
    pw: PendingSmallWrite,
    _wc_guard: InflightWriteCloseGuard,
}

struct WriteCloseBatchState {
    items: Vec<PendingWriteCloseItem>,
    queued_bytes: usize,
}

/// Per-mount background batcher for small (`<= 16 KiB`) `OP_WRITE_CLOSE` handles
/// (`OP_BATCH_WRITE_CLOSE`).
///
/// Coalesces up to `32` items, `256 KiB` queued payload, or `1.5 ms` timer expiration into one
/// `Opcode::BatchWriteClose` RPC while holding each item's `InflightWriteCloseGuard`. Any
/// per-inode barrier calls `flush_inode_now(ino)` to dispatch and await immediately without
/// waiting for the timer.
struct WriteCloseBatcher {
    state: Mutex<WriteCloseBatchState>,
    queued_by_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    timer_armed: AtomicBool,
    pool: Arc<AgentPool>,
    closes: Arc<CloseTracker>,
}

impl WriteCloseBatcher {
    fn new(pool: Arc<AgentPool>, closes: Arc<CloseTracker>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WriteCloseBatchState {
                items: Vec::with_capacity(WRITE_CLOSE_BATCH_MAX_ITEMS),
                queued_bytes: 0,
            }),
            queued_by_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            timer_armed: AtomicBool::new(false),
            pool,
            closes,
        })
    }

    fn is_empty(&self) -> bool {
        self.state.lock().unwrap().items.is_empty()
    }

    fn take_all_locked(&self, g: &mut WriteCloseBatchState) -> Vec<PendingWriteCloseItem> {
        let batch = std::mem::take(&mut g.items);
        g.queued_bytes = 0;
        for it in &batch {
            self.queued_by_bucket[inode_bucket(it.ino)].fetch_sub(1, Ordering::AcqRel);
        }
        batch
    }

    fn enqueue(self: &Arc<Self>, item: PendingWriteCloseItem) {
        let full_batch = {
            let mut g = self.state.lock().unwrap();
            self.queued_by_bucket[inode_bucket(item.ino)].fetch_add(1, Ordering::AcqRel);
            g.queued_bytes = g.queued_bytes.saturating_add(item.pw.data.len());
            g.items.push(item);
            if g.items.len() >= WRITE_CLOSE_BATCH_MAX_ITEMS
                || g.queued_bytes >= WRITE_CLOSE_BATCH_MAX_BYTES
            {
                self.closes.pending.fetch_add(1, Ordering::AcqRel);
                Some(self.take_all_locked(&mut g))
            } else {
                None
            }
        };
        if let Some(batch) = full_batch {
            self.dispatch_batch(batch);
            return;
        }
        if !self.timer_armed.swap(true, Ordering::AcqRel) {
            let batcher = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(WRITE_CLOSE_BATCH_FLUSH_INTERVAL).await;
                batcher.timer_armed.store(false, Ordering::Release);
                let batch = {
                    let mut g = batcher.state.lock().unwrap();
                    if g.items.is_empty() {
                        return;
                    }
                    batcher.closes.pending.fetch_add(1, Ordering::AcqRel);
                    batcher.take_all_locked(&mut g)
                };
                batcher.dispatch_batch(batch);
            });
        }
    }

    async fn send_batch(pool: &AgentPool, batch: Vec<PendingWriteCloseItem>) {
        if batch.is_empty() {
            return;
        }
        for chunk in batch.chunks(BATCH_WRITE_CLOSE_MAX_ITEMS) {
            let first_fh = chunk[0].header.fh;
            let slices: Vec<(WriteCloseHeader, &[u8])> = chunk
                .iter()
                .map(|it| (it.header, it.pw.data.as_slice()))
                .collect();
            let Ok(req) = BatchWriteCloseReq::encode_slices(&slices) else {
                continue;
            };
            let mut out = Vec::new();
            match call_conn(
                pool.write_conn_for_fh(first_fh),
                Opcode::BatchWriteClose,
                0,
                &[&req],
                &mut out,
            )
            .await
            {
                Ok(()) => {}
                Err(e) if e == libc::ENOSYS || e == libc::EINVAL => {
                    for it in chunk {
                        let hdr = it.header.encode();
                        let mut fb_out = Vec::new();
                        let res = if it.pw.data.is_empty() {
                            call_conn(
                                pool.write_conn_for_fh(it.header.fh),
                                Opcode::WriteClose,
                                0,
                                &[&hdr],
                                &mut fb_out,
                            )
                            .await
                        } else {
                            call_conn(
                                pool.write_conn_for_fh(it.header.fh),
                                Opcode::WriteClose,
                                0,
                                &[&hdr, &it.pw.data],
                                &mut fb_out,
                            )
                            .await
                        };
                        if let Err(fe) = res {
                            tracing::warn!(
                                errno = fe,
                                "fallback guest WRITE_CLOSE failed after BATCH_WRITE_CLOSE ENOSYS/EINVAL"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(errno = e, "asynchronous guest BATCH_WRITE_CLOSE failed");
                }
            }
        }
        // `batch` (including every item's `_wc_guard` and `pw`) drops here after the RPC completes.
    }

    fn dispatch_batch(&self, batch: Vec<PendingWriteCloseItem>) {
        if batch.is_empty() {
            if self.closes.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.closes.notify.notify_waiters();
            }
            return;
        }
        let pool = Arc::clone(&self.pool);
        let tracker = Arc::clone(&self.closes);
        tokio::spawn(async move {
            let permit = Arc::clone(&tracker.permits).acquire_owned().await.ok();
            Self::send_batch(&pool, batch).await;
            drop(permit);
            if tracker.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                tracker.notify.notify_waiters();
            }
        });
    }

    /// Immediately dispatches and awaits any queued `WriteClose` batch containing `ino`.
    async fn flush_inode_now(&self, ino: u64) {
        if self.queued_by_bucket[inode_bucket(ino)].load(Ordering::Acquire) == 0 {
            return;
        }
        let batch = {
            let mut g = self.state.lock().unwrap();
            if !g.items.iter().any(|it| it.ino == ino) {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(&self.pool, batch).await;
    }

    async fn flush_all_now(&self) {
        let batch = {
            let mut g = self.state.lock().unwrap();
            if g.items.is_empty() {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(&self.pool, batch).await;
    }
}

struct PendingCreateWriteCloseItem {
    vol_id: u32,
    parent_ino: u64,
    child_ino: u64,
    rel_path: String,
    mode: u32,
    proto_flags: u32,
    write_close_flags: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    pw: Option<PendingSmallWrite>,
    enqueue_epoch: u64,
    _wc_guard: InflightWriteCloseGuard,
    _parent_guard: InflightWriteCloseGuard,
}

struct CreateWriteCloseBatchState {
    items: Vec<PendingCreateWriteCloseItem>,
    queued_bytes: usize,
}

/// Per-mount background batcher for coalesced deferred `Create -> Write -> Close`
/// (`OP_BATCH_CREATE_WRITE_CLOSE = 0x3B`).
///
/// Coalesces up to `32` items, `512 KiB` queued payload, or `1.5 ms` timer expiration into one
/// `Opcode::BatchCreateWriteClose` RPC while holding both per-inode and per-parent inflight
/// guards. On completion, binds the authentic guest inode in `InodeTable` and refreshes
/// `MetadataCache` if the inode's mutation epoch is unchanged.
struct CreateWriteCloseBatcher {
    state: Mutex<CreateWriteCloseBatchState>,
    pending_count: AtomicUsize,
    queued_by_inode_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    queued_by_parent_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    timer_armed: AtomicBool,
    pool: Arc<AgentPool>,
    closes: Arc<CloseTracker>,
    inodes: Arc<RwLock<InodeTable>>,
    cache: Arc<RwLock<MetadataCache>>,
    inode_mutation_epochs: Arc<[AtomicU64; INODE_EPOCH_BUCKETS]>,
}

impl CreateWriteCloseBatcher {
    fn new(
        pool: Arc<AgentPool>,
        closes: Arc<CloseTracker>,
        inodes: Arc<RwLock<InodeTable>>,
        cache: Arc<RwLock<MetadataCache>>,
        inode_mutation_epochs: Arc<[AtomicU64; INODE_EPOCH_BUCKETS]>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CreateWriteCloseBatchState {
                items: Vec::with_capacity(CREATE_WRITE_CLOSE_BATCH_MAX_ITEMS),
                queued_bytes: 0,
            }),
            pending_count: AtomicUsize::new(0),
            queued_by_inode_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            queued_by_parent_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            timer_armed: AtomicBool::new(false),
            pool,
            closes,
            inodes,
            cache,
            inode_mutation_epochs,
        })
    }

    #[inline]
    fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::Relaxed)
    }

    fn is_empty(&self) -> bool {
        self.pending_count.load(Ordering::Acquire) == 0
    }

    fn take_all_locked(
        &self,
        g: &mut CreateWriteCloseBatchState,
    ) -> Vec<PendingCreateWriteCloseItem> {
        let batch = std::mem::take(&mut g.items);
        g.queued_bytes = 0;
        self.pending_count.fetch_sub(batch.len(), Ordering::AcqRel);
        for it in &batch {
            self.queued_by_inode_bucket[inode_bucket(it.child_ino)].fetch_sub(1, Ordering::AcqRel);
            self.queued_by_parent_bucket[inode_bucket(it.parent_ino)]
                .fetch_sub(1, Ordering::AcqRel);
        }
        batch
    }

    fn enqueue(self: &Arc<Self>, item: PendingCreateWriteCloseItem) {
        let data_len = item.pw.as_ref().map_or(0, |p| p.data.len());
        let full_batch = {
            let mut g = self.state.lock().unwrap();
            self.pending_count.fetch_add(1, Ordering::AcqRel);
            self.queued_by_inode_bucket[inode_bucket(item.child_ino)]
                .fetch_add(1, Ordering::AcqRel);
            self.queued_by_parent_bucket[inode_bucket(item.parent_ino)]
                .fetch_add(1, Ordering::AcqRel);
            g.queued_bytes = g.queued_bytes.saturating_add(data_len);
            g.items.push(item);
            if g.items.len() >= CREATE_WRITE_CLOSE_BATCH_MAX_ITEMS
                || g.queued_bytes >= CREATE_WRITE_CLOSE_BATCH_MAX_BYTES
            {
                self.closes.pending.fetch_add(1, Ordering::AcqRel);
                Some(self.take_all_locked(&mut g))
            } else {
                None
            }
        };
        if let Some(batch) = full_batch {
            self.dispatch_batch(batch);
            return;
        }
        if !self.timer_armed.swap(true, Ordering::AcqRel) {
            let batcher = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(CREATE_WRITE_CLOSE_BATCH_FLUSH_INTERVAL).await;
                batcher.timer_armed.store(false, Ordering::Release);
                let batch = {
                    let mut g = batcher.state.lock().unwrap();
                    if g.items.is_empty() {
                        return;
                    }
                    batcher.closes.pending.fetch_add(1, Ordering::AcqRel);
                    batcher.take_all_locked(&mut g)
                };
                batcher.dispatch_batch(batch);
            });
        }
    }

    fn apply_created_attr(
        inodes: &RwLock<InodeTable>,
        cache: &RwLock<MetadataCache>,
        inode_mutation_epochs: &[AtomicU64; INODE_EPOCH_BUCKETS],
        item: &PendingCreateWriteCloseItem,
        attr: StatAttr,
    ) {
        if attr.ino != 0 {
            let mut ino_tbl = inodes.write().unwrap();
            if ino_tbl.ino_for_path(item.vol_id, &item.rel_path) == Some(item.child_ino) {
                ino_tbl.lookup_or_insert_with_guest(item.vol_id, &item.rel_path, attr.ino, false);
            }
        }
        if inode_mutation_epochs[inode_bucket(item.child_ino)].load(Ordering::Acquire)
            == item.enqueue_epoch
        {
            cache
                .write()
                .unwrap()
                .insert_attr(item.child_ino, attr, Instant::now());
        }
    }

    fn invalidate_failed_item(
        inodes: &RwLock<InodeTable>,
        cache: &RwLock<MetadataCache>,
        item: &PendingCreateWriteCloseItem,
    ) {
        {
            let mut ino_tbl = inodes.write().unwrap();
            if ino_tbl.ino_for_path(item.vol_id, &item.rel_path) == Some(item.child_ino) {
                let _ = ino_tbl.unlink_path(item.vol_id, &item.rel_path);
            }
        }
        let name = item
            .rel_path
            .rsplit('/')
            .next()
            .unwrap_or(&item.rel_path);
        let mut c = cache.write().unwrap();
        c.invalidate_dir_entry(item.parent_ino, name, Some(item.child_ino));
        c.invalidate_dir_listing(item.parent_ino);
    }

    async fn send_batch(
        pool: &AgentPool,
        inodes: &RwLock<InodeTable>,
        cache: &RwLock<MetadataCache>,
        inode_mutation_epochs: &[AtomicU64; INODE_EPOCH_BUCKETS],
        batch: Vec<PendingCreateWriteCloseItem>,
    ) {
        if batch.is_empty() {
            return;
        }
        let mut idx = 0usize;
        while idx < batch.len() {
            let vol_id = batch[idx].vol_id;
            let mut end = idx + 1;
            while end < batch.len()
                && end - idx < BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS
                && batch[end].vol_id == vol_id
            {
                end += 1;
            }
            let chunk = &batch[idx..end];
            idx = end;

            let total_bytes: usize = chunk
                .iter()
                .map(|it| it.pw.as_ref().map_or(0, |p| p.data.len()))
                .sum();
            let slices: Vec<BatchCreateWriteCloseSlice<'_>> = chunk
                .iter()
                .map(|it| BatchCreateWriteCloseSlice {
                    rel_path: &it.rel_path,
                    mode: it.mode,
                    flags: it.proto_flags,
                    write_close_flags: it.write_close_flags,
                    mtime_sec: it.mtime_sec,
                    mtime_nsec: it.mtime_nsec,
                    data: it.pw.as_ref().map_or(&[], |p| p.data.as_slice()),
                })
                .collect();
            let Ok(req) = BatchCreateWriteCloseReq::encode_slices(vol_id, &slices) else {
                for it in chunk {
                    Self::invalidate_failed_item(inodes, cache, it);
                }
                continue;
            };
            let mut out = Vec::new();
            match call_conn(
                pool.write_conn_for_size(total_bytes),
                Opcode::BatchCreateWriteClose,
                0,
                &[&req],
                &mut out,
            )
            .await
            {
                Ok(()) => match BatchCreateWriteCloseResp::decode(&out) {
                    Ok(resp) => {
                        let mut processed = 0usize;
                        for (it, res) in chunk.iter().zip(resp.results.into_iter()) {
                            processed += 1;
                            if res.errno == 0 {
                                if let Some(attr) = res.attr {
                                    Self::apply_created_attr(
                                        inodes,
                                        cache,
                                        inode_mutation_epochs,
                                        it,
                                        attr,
                                    );
                                }
                            } else {
                                tracing::warn!(
                                    path = %it.rel_path,
                                    errno = res.errno,
                                    "deferred BATCH_CREATE_WRITE_CLOSE item failed"
                                );
                                Self::invalidate_failed_item(inodes, cache, it);
                            }
                        }
                        for it in &chunk[processed..] {
                            tracing::warn!(
                                path = %it.rel_path,
                                "deferred BATCH_CREATE_WRITE_CLOSE response missing item result"
                            );
                            Self::invalidate_failed_item(inodes, cache, it);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "failed to decode guest BATCH_CREATE_WRITE_CLOSE response"
                        );
                        for it in chunk {
                            Self::invalidate_failed_item(inodes, cache, it);
                        }
                    }
                },
                Err(e) if e == libc::ENOSYS || e == libc::EINVAL => {
                    for it in chunk {
                        let Ok(open_req) = (OpenReq {
                            vol_id: it.vol_id,
                            rel_path: it.rel_path.clone(),
                            flags: it.proto_flags | PROTO_O_CREAT,
                            mode: it.mode,
                        })
                        .encode() else {
                            Self::invalidate_failed_item(inodes, cache, it);
                            continue;
                        };
                        let mut open_out = Vec::new();
                        let Ok(()) = call_conn(
                            pool.meta_conn(),
                            Opcode::Open,
                            0,
                            &[&open_req],
                            &mut open_out,
                        )
                        .await
                        else {
                            tracing::warn!(
                                path = %it.rel_path,
                                "fallback OPEN failed after BATCH_CREATE_WRITE_CLOSE ENOSYS/EINVAL"
                            );
                            Self::invalidate_failed_item(inodes, cache, it);
                            continue;
                        };
                        let Ok(open_resp) = OpenResp::decode(&open_out) else {
                            Self::invalidate_failed_item(inodes, cache, it);
                            continue;
                        };
                        let data: &[u8] = it.pw.as_ref().map_or(&[], |p| p.data.as_slice());
                        if !data.is_empty() || (it.write_close_flags & WRITE_CLOSE_SET_MTIME) != 0 {
                            let wc_hdr = WriteCloseHeader {
                                vol_id: it.vol_id,
                                fh: open_resp.fh,
                                offset: 0,
                                flags: it.write_close_flags,
                                mtime_sec: it.mtime_sec,
                                mtime_nsec: it.mtime_nsec,
                            }
                            .encode();
                            let mut wc_out = Vec::new();
                            let res = if data.is_empty() {
                                call_conn(
                                    pool.write_conn_for_fh(open_resp.fh),
                                    Opcode::WriteClose,
                                    0,
                                    &[&wc_hdr],
                                    &mut wc_out,
                                )
                                .await
                            } else {
                                call_conn(
                                    pool.write_conn_for_fh(open_resp.fh),
                                    Opcode::WriteClose,
                                    0,
                                    &[&wc_hdr, data],
                                    &mut wc_out,
                                )
                                .await
                            };
                            if let Err(fe) = res {
                                tracing::warn!(
                                    errno = fe,
                                    "fallback WRITE_CLOSE failed after BATCH_CREATE_WRITE_CLOSE ENOSYS/EINVAL"
                                );
                                Self::invalidate_failed_item(inodes, cache, it);
                                continue;
                            }
                        } else {
                            let rel_req = ReleaseReq {
                                vol_id: it.vol_id,
                                fh: open_resp.fh,
                                flags: 0,
                            }
                            .encode();
                            let mut rel_out = Vec::new();
                            let _ = call_conn(
                                pool.meta_conn(),
                                Opcode::Release,
                                0,
                                &[&rel_req],
                                &mut rel_out,
                            )
                            .await;
                        }
                        let mut attr = open_resp.attr;
                        if !data.is_empty() {
                            attr.size = data.len() as u64;
                            attr.blocks = (data.len() as u64).div_ceil(512);
                        }
                        Self::apply_created_attr(inodes, cache, inode_mutation_epochs, it, attr);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        errno = e,
                        "asynchronous guest BATCH_CREATE_WRITE_CLOSE failed"
                    );
                    for it in chunk {
                        Self::invalidate_failed_item(inodes, cache, it);
                    }
                }
            }
        }
        // `batch` (including every item's `_wc_guard`, `_parent_guard`, and `pw`) drops here.
    }

    fn dispatch_batch(&self, batch: Vec<PendingCreateWriteCloseItem>) {
        if batch.is_empty() {
            if self.closes.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.closes.notify.notify_waiters();
            }
            return;
        }
        let pool = Arc::clone(&self.pool);
        let inodes = Arc::clone(&self.inodes);
        let cache = Arc::clone(&self.cache);
        let epochs = Arc::clone(&self.inode_mutation_epochs);
        let tracker = Arc::clone(&self.closes);
        tokio::spawn(async move {
            let permit = Arc::clone(&tracker.permits).acquire_owned().await.ok();
            Self::send_batch(&pool, &inodes, &cache, &epochs, batch).await;
            drop(permit);
            if tracker.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                tracker.notify.notify_waiters();
            }
        });
    }

    async fn flush_inode_now(&self, ino: u64) {
        if self.queued_by_inode_bucket[inode_bucket(ino)].load(Ordering::Acquire) == 0 {
            return;
        }
        let batch = {
            let mut g = self.state.lock().unwrap();
            if !g.items.iter().any(|it| it.child_ino == ino) {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(
            &self.pool,
            &self.inodes,
            &self.cache,
            &self.inode_mutation_epochs,
            batch,
        )
        .await;
    }

    async fn flush_parent_now(&self, parent_ino: u64) {
        if self.queued_by_parent_bucket[inode_bucket(parent_ino)].load(Ordering::Acquire) == 0 {
            return;
        }
        let batch = {
            let mut g = self.state.lock().unwrap();
            if !g.items.iter().any(|it| it.parent_ino == parent_ino) {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(
            &self.pool,
            &self.inodes,
            &self.cache,
            &self.inode_mutation_epochs,
            batch,
        )
        .await;
    }

    async fn flush_all_now(&self) {
        if self.pending_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let batch = {
            let mut g = self.state.lock().unwrap();
            if g.items.is_empty() {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(
            &self.pool,
            &self.inodes,
            &self.cache,
            &self.inode_mutation_epochs,
            batch,
        )
        .await;
    }
}

struct PendingUnlinkItem {
    vol_id: u32,
    parent_ino: u64,
    rel_path: String,
    _parent_guard: InflightWriteCloseGuard,
}

/// Per-mount background batcher for coalesced deferred `op_unlink` (`OP_BATCH_UNLINK = 0x2C`).
///
/// Coalesces up to `64` paths or `1.5 ms` timer expiration into one `Opcode::BatchUnlink` RPC on
/// `meta_conn` while holding each item's per-parent inflight guard.
struct UnlinkBatcher {
    items: Mutex<Vec<PendingUnlinkItem>>,
    pending_count: AtomicUsize,
    queued_by_parent_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    timer_armed: AtomicBool,
    pool: Arc<AgentPool>,
    closes: Arc<CloseTracker>,
    cache: Arc<RwLock<MetadataCache>>,
}

impl UnlinkBatcher {
    fn new(
        pool: Arc<AgentPool>,
        closes: Arc<CloseTracker>,
        cache: Arc<RwLock<MetadataCache>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            items: Mutex::new(Vec::with_capacity(UNLINK_BATCH_MAX_PATHS)),
            pending_count: AtomicUsize::new(0),
            queued_by_parent_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            timer_armed: AtomicBool::new(false),
            pool,
            closes,
            cache,
        })
    }

    #[inline]
    fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::Relaxed)
    }

    fn is_empty(&self) -> bool {
        self.pending_count.load(Ordering::Acquire) == 0
    }

    fn take_all_locked(&self, g: &mut Vec<PendingUnlinkItem>) -> Vec<PendingUnlinkItem> {
        let batch = std::mem::take(g);
        self.pending_count.fetch_sub(batch.len(), Ordering::AcqRel);
        for it in &batch {
            self.queued_by_parent_bucket[inode_bucket(it.parent_ino)]
                .fetch_sub(1, Ordering::AcqRel);
        }
        batch
    }

    fn enqueue(self: &Arc<Self>, item: PendingUnlinkItem) {
        let full_batch = {
            let mut g = self.items.lock().unwrap();
            self.pending_count.fetch_add(1, Ordering::AcqRel);
            self.queued_by_parent_bucket[inode_bucket(item.parent_ino)]
                .fetch_add(1, Ordering::AcqRel);
            g.push(item);
            if g.len() >= UNLINK_BATCH_MAX_PATHS {
                self.closes.pending.fetch_add(1, Ordering::AcqRel);
                Some(self.take_all_locked(&mut g))
            } else {
                None
            }
        };
        if let Some(batch) = full_batch {
            self.dispatch_batch(batch);
            return;
        }
        if !self.timer_armed.swap(true, Ordering::AcqRel) {
            let batcher = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(UNLINK_BATCH_FLUSH_INTERVAL).await;
                batcher.timer_armed.store(false, Ordering::Release);
                let batch = {
                    let mut g = batcher.items.lock().unwrap();
                    if g.is_empty() {
                        return;
                    }
                    batcher.closes.pending.fetch_add(1, Ordering::AcqRel);
                    batcher.take_all_locked(&mut g)
                };
                batcher.dispatch_batch(batch);
            });
        }
    }

    fn invalidate_failed_item(cache: &RwLock<MetadataCache>, item: &PendingUnlinkItem) {
        let name = item
            .rel_path
            .rsplit('/')
            .next()
            .unwrap_or(&item.rel_path);
        let mut c = cache.write().unwrap();
        c.invalidate_dir_entry(item.parent_ino, name, None);
        c.invalidate_dir_listing(item.parent_ino);
    }

    async fn send_batch(
        pool: &AgentPool,
        cache: &RwLock<MetadataCache>,
        batch: Vec<PendingUnlinkItem>,
    ) {
        if batch.is_empty() {
            return;
        }
        let mut idx = 0usize;
        while idx < batch.len() {
            let vol_id = batch[idx].vol_id;
            let mut end = idx + 1;
            while end < batch.len()
                && end - idx < BATCH_UNLINK_MAX_PATHS
                && batch[end].vol_id == vol_id
            {
                end += 1;
            }
            let chunk = &batch[idx..end];
            idx = end;

            let req = match (BatchUnlinkReq {
                vol_id,
                rel_paths: chunk.iter().map(|it| it.rel_path.clone()).collect(),
            })
            .encode()
            {
                Ok(b) => b,
                Err(_) => {
                    for it in chunk {
                        Self::invalidate_failed_item(cache, it);
                    }
                    continue;
                }
            };
            let mut out = Vec::new();
            match call_conn(pool.meta_conn(), Opcode::BatchUnlink, 0, &[&req], &mut out).await {
                Ok(()) => match BatchUnlinkResp::decode(&out) {
                    Ok(resp) => {
                        if resp.first_errno != 0 && resp.first_errno != libc::ENOENT {
                            tracing::warn!(
                                first_errno = resp.first_errno,
                                unlinked = resp.unlinked,
                                total = chunk.len(),
                                "asynchronous guest BATCH_UNLINK reported item failure; invalidating caches"
                            );
                            for it in chunk {
                                Self::invalidate_failed_item(cache, it);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "failed to decode guest BATCH_UNLINK response; invalidating caches"
                        );
                        for it in chunk {
                            Self::invalidate_failed_item(cache, it);
                        }
                    }
                },
                Err(e) if e == libc::ENOSYS || e == libc::EINVAL => {
                    for it in chunk {
                        let Ok(fb_req) = PathTarget::new(it.vol_id, &it.rel_path).encode() else {
                            Self::invalidate_failed_item(cache, it);
                            continue;
                        };
                        let mut fb_out = Vec::new();
                        if let Err(fe) = call_conn(
                            pool.meta_conn(),
                            Opcode::Unlink,
                            0,
                            &[&fb_req],
                            &mut fb_out,
                        )
                        .await
                        {
                            if fe != libc::ENOENT {
                                tracing::warn!(
                                    path = %it.rel_path,
                                    errno = fe,
                                    "fallback UNLINK failed after BATCH_UNLINK ENOSYS/EINVAL"
                                );
                                Self::invalidate_failed_item(cache, it);
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(errno = e, "asynchronous guest BATCH_UNLINK failed");
                    for it in chunk {
                        Self::invalidate_failed_item(cache, it);
                    }
                }
            }
        }
        // `batch` (including every item's `_parent_guard`) drops here after the RPC completes.
    }

    fn dispatch_batch(&self, batch: Vec<PendingUnlinkItem>) {
        if batch.is_empty() {
            if self.closes.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.closes.notify.notify_waiters();
            }
            return;
        }
        let pool = Arc::clone(&self.pool);
        let cache = Arc::clone(&self.cache);
        let tracker = Arc::clone(&self.closes);
        tokio::spawn(async move {
            let permit = Arc::clone(&tracker.permits).acquire_owned().await.ok();
            Self::send_batch(&pool, &cache, batch).await;
            drop(permit);
            if tracker.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                tracker.notify.notify_waiters();
            }
        });
    }

    async fn flush_parent_now(&self, parent_ino: u64) {
        if self.queued_by_parent_bucket[inode_bucket(parent_ino)].load(Ordering::Acquire) == 0 {
            return;
        }
        let batch = {
            let mut g = self.items.lock().unwrap();
            if !g.iter().any(|it| it.parent_ino == parent_ino) {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(&self.pool, &self.cache, batch).await;
    }

    async fn flush_all_now(&self) {
        if self.pending_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let batch = {
            let mut g = self.items.lock().unwrap();
            if g.is_empty() {
                return;
            }
            self.take_all_locked(&mut g)
        };
        Self::send_batch(&self.pool, &self.cache, batch).await;
    }
}

/// RAII counter tracking in-flight directory mutations so speculative `OP_BATCH_OPENDIR`
/// never populates stale `DirSnapshotCache` / `InodeTable` / `MetadataCache` entries.
struct InflightDirMutationGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for InflightDirMutationGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Bounded asynchronous completion of guest `RELEASE` / `RELEASEDIR` calls.
struct CloseTracker {
    pending: AtomicUsize,
    notify: Notify,
    permits: Arc<Semaphore>,
}

impl CloseTracker {
    fn new() -> Self {
        Self {
            pending: AtomicUsize::new(0),
            notify: Notify::new(),
            permits: Arc::new(Semaphore::new(MAX_ASYNC_CLOSES)),
        }
    }
}

/// Pure-Rust FUSE3 filesystem state machine backed by `AgentPool`.
///
/// # Lock Ordering Invariants (Deadlock Prevention — see `docs/engineering-history.md` §3.7)
/// - Synchronous locks: `dir_lookahead -> inodes -> cache`. Never acquire `inodes` while holding
///   `cache`, and never re-acquire `cache.read()` on a thread already holding `cache.read()`
///   (Linux `std::sync::RwLock` is writer-preferring, so re-entrant `read()` self-deadlocks as
///   soon as a concurrent `write()` waits).
/// - Async per-file locks: `file.deferred_create -> file.pending_write` (then `inodes -> cache`).
/// - Temporary guard hazard (Rust Edition 2021): never write `if let ... = self.cache.read()...`
///   when the body acquires another lock or calls `self.*`; bind to a `let` first so the guard
///   drops before the block executes.
pub struct AnymacFs {
    pool: Arc<AgentPool>,
    config: FuseMountConfig,
    vol_access: Arc<VolumeAccessTable>,
    inodes: Arc<RwLock<InodeTable>>,
    cache: Arc<RwLock<MetadataCache>>,
    counters: Arc<FuseCounters>,
    shutting_down: Arc<AtomicBool>,
    next_virtual_dh: AtomicU64,
    next_local_dh: AtomicU64,
    next_virtual_fh: AtomicU64,
    virtual_dirs: Mutex<HashMap<u64, ()>>,
    /// Inodes whose page-cache writes were rejected with `EROFS` after a live volume RO toggle;
    /// cleared on next `op_open` by omitting `FOPEN_KEEP_CACHE` so stale kernel pages are dropped.
    ro_rejected_write_inodes: Mutex<HashSet<u64>>,
    /// 16-shard `RwLock`-backed open file table (`fh -> OpenFile`).
    open_files: ShardedOpenFiles,
    /// Striped count of all open file handles per inode bucket.
    open_handles_by_inode_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    /// Striped count of open handles with `read_prefetch.is_some()` per inode bucket.
    prefetch_handles_by_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    /// Striped count of open handles currently holding a buffered `PendingSmallWrite`.
    pending_small_writes_by_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    /// Striped count of open handles currently holding an unmaterialized `DeferredCreateSpec`.
    deferred_creates_by_bucket: [AtomicU32; INODE_EPOCH_BUCKETS],
    /// Striped count of open deferred-create handles indexed by parent directory inode bucket.
    open_deferred_creates_by_parent_bucket: Arc<[AtomicU32; INODE_EPOCH_BUCKETS]>,
    /// Total open handles currently holding an unmaterialized `DeferredCreateSpec`.
    total_open_deferred_creates: AtomicUsize,
    /// Cached free bytes on the target volume (`u64::MAX` until first `op_statfs`).
    cached_free_bytes: AtomicU64,
    /// Tracks open guest directory handles (`dh -> OpenDir`).
    open_dirs: Mutex<HashMap<u64, OpenDir>>,
    closes: Arc<CloseTracker>,
    /// Coalesces clean `FUSE_RELEASE` calls into `OP_BATCH_RELEASE`.
    release_batcher: Arc<ReleaseBatcher>,
    /// Coalesces small (`<= 16 KiB`) `FUSE_RELEASE` write-closes into `OP_BATCH_WRITE_CLOSE`.
    write_close_batcher: Arc<WriteCloseBatcher>,
    /// Coalesces deferred `Create -> Write -> Close` into `OP_BATCH_CREATE_WRITE_CLOSE`.
    create_write_close_batcher: Arc<CreateWriteCloseBatcher>,
    /// Coalesces deferred `op_unlink` calls into `OP_BATCH_UNLINK`.
    unlink_batcher: Arc<UnlinkBatcher>,
    /// Count of in-flight directory mutations (checked before speculative `OP_BATCH_OPENDIR` commits).
    inflight_dir_mutations: Arc<AtomicUsize>,
    /// Lock-free adaptive BDI `read_ahead_kb` tuner shared with `FuseSessionHandle`.
    bdi_tuner: Arc<BdiReadAheadTuner>,
    /// Negotiated `max_write` (bytes) after `FUSE_INIT`.
    max_write: AtomicU32,
    /// Per-inode bitmask negative cache for Linux kernel/VFS system xattrs (`security.capability`,
    /// `security.selinux`, `security.ima`, `security.evm`, `system.posix_acl_*`). Pre-existing
    /// on-disk inodes are probed once so persisted system xattrs remain visible across mounts,
    /// while newly created inodes and `ENODATA` probe results are cached locally.
    linux_xattr_neg_cache: Mutex<HashMap<u64, u8>>,
    /// Offset-ordered concurrency limit for bulk (`>= 64 KiB`) reads (keeps APFS/USB BOT
    /// sequential readahead intact without throttling 4K random reads).
    bulk_read_gate: Arc<OrderedBulkGate>,
    /// 16-way per-inode sharded offset-ordered concurrency gates for bulk (`>= 64 KiB`) writes
    /// (indexed by `(ino as usize) & 15`, overlapping up to `QD=8` vsock writes per file on fast
    /// buses while keeping 4K random writes unthrottled).
    bulk_write_gates: [Arc<OrderedBulkGate>; BULK_WRITE_GATE_SHARDS],
    /// Enables per-handle host-RAM sequential read prefetch (opt-out via `ANYMACFS_FUSE_PREFETCH=0`).
    read_prefetch_enabled: bool,
    /// Enables speculative sibling subdirectory lookahead (opt-out via `ANYMACFS_DIR_PREFETCH=0`).
    dir_prefetch_enabled: bool,
    /// Per-parent-dir sequential child-dir open tracker for sibling lookahead.
    dir_lookahead: Mutex<HashMap<u64, DirLookaheadState>>,
    /// Enables host-RAM small-write buffering + `OP_WRITE_CLOSE` (opt-out via `ANYMACFS_SMALL_WRITE_BUF=0`).
    small_write_buf_enabled: bool,
    /// Enables coalesced deferred `op_create` (opt-out via `ANYMACFS_DEFERRED_CREATE=0`).
    deferred_create_enabled: bool,
    /// Enables coalesced deferred `op_unlink` (opt-out via `ANYMACFS_DEFERRED_UNLINK=0`).
    deferred_unlink_enabled: bool,
    /// Active host-RAM bytes buffered across all `PendingSmallWrite` handles (capped at 32 MiB).
    active_write_buf_bytes: Arc<AtomicUsize>,
    /// In-flight async `OP_WRITE_CLOSE` / `OP_BATCH_CREATE_WRITE_CLOSE` tracker per child inode.
    inflight_write_closes: Arc<InflightWriteCloses>,
    /// In-flight async `OP_BATCH_CREATE_WRITE_CLOSE` tracker per parent directory inode.
    inflight_parent_creates: Arc<InflightWriteCloses>,
    /// In-flight async `OP_BATCH_UNLINK` tracker per parent directory inode.
    inflight_parent_unlinks: Arc<InflightWriteCloses>,
    /// Active count of allocated per-handle prefetch buffers across this mount.
    active_prefetch_buffers: Arc<AtomicUsize>,
    /// Recycled `1 MiB` buffer pool shared across all open handles on this mount.
    prefetch_buf_pool: Arc<PrefetchBufPool>,
    /// Lock-free per-inode-bucket mutation epochs bumped on every `WRITE`, `SETATTR(SIZE)`,
    /// `FALLOCATE`, `COPY_FILE_RANGE`, and `OPEN(O_TRUNC)` so an in-flight prefetch RPC can never
    /// commit stale bytes.
    inode_mutation_epochs: Arc<[AtomicU64; INODE_EPOCH_BUCKETS]>,
    /// Shared task tracker awaited by `FuseSessionHandle::drain_pending()` on unmount.
    active_tasks: Arc<ActiveTasks>,
}

impl AnymacFs {
    #[allow(dead_code)]
    pub fn new(
        pool: Arc<AgentPool>,
        config: FuseMountConfig,
        volumes: &[MountedVolume],
        counters: Arc<FuseCounters>,
        shutting_down: Arc<AtomicBool>,
    ) -> Result<Self, FuseError> {
        Self::new_with_tasks(
            pool,
            config,
            volumes,
            counters,
            shutting_down,
            Arc::new(ActiveTasks::new()),
        )
    }

    pub(crate) fn new_with_tasks(
        pool: Arc<AgentPool>,
        config: FuseMountConfig,
        volumes: &[MountedVolume],
        counters: Arc<FuseCounters>,
        shutting_down: Arc<AtomicBool>,
        active_tasks: Arc<ActiveTasks>,
    ) -> Result<Self, FuseError> {
        let vol_access = VolumeAccessTable::from_volumes(
            config.read_only,
            volumes,
            &config.initial_ro_vol_ids,
        );
        let inodes = Arc::new(RwLock::new(InodeTable::new(volumes)?));
        let cache = Arc::new(RwLock::new(MetadataCache::new()));
        let inode_mutation_epochs: Arc<[AtomicU64; INODE_EPOCH_BUCKETS]> =
            Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let default_read_qd = if config.fast_disk_bus {
            FAST_BUS_BULK_READ_QD
        } else {
            DEFAULT_BULK_READ_QD
        };
        let default_write_qd = if config.fast_disk_bus {
            FAST_BUS_BULK_WRITE_QD
        } else {
            DEFAULT_BULK_WRITE_QD
        };
        let bulk_read_gate =
            OrderedBulkGate::new(bulk_io_qd("ANYMACFS_BULK_READ_QD", default_read_qd));
        let write_qd = bulk_io_qd("ANYMACFS_BULK_WRITE_QD", default_write_qd);
        let bulk_write_gates = std::array::from_fn(|_| OrderedBulkGate::new(write_qd));
        let closes = Arc::new(CloseTracker::new());
        let release_batcher = ReleaseBatcher::new(Arc::clone(&pool), Arc::clone(&closes));
        let write_close_batcher = WriteCloseBatcher::new(Arc::clone(&pool), Arc::clone(&closes));
        let create_write_close_batcher = CreateWriteCloseBatcher::new(
            Arc::clone(&pool),
            Arc::clone(&closes),
            Arc::clone(&inodes),
            Arc::clone(&cache),
            Arc::clone(&inode_mutation_epochs),
        );
        let unlink_batcher =
            UnlinkBatcher::new(Arc::clone(&pool), Arc::clone(&closes), Arc::clone(&cache));
        Ok(Self {
            pool,
            config,
            vol_access,
            inodes,
            cache,
            counters,
            shutting_down,
            next_virtual_dh: AtomicU64::new(0x8000_0000_0000_0001),
            next_local_dh: AtomicU64::new(0x2000_0000_0000_0001),
            next_virtual_fh: AtomicU64::new(1),
            virtual_dirs: Mutex::new(HashMap::new()),
            ro_rejected_write_inodes: Mutex::new(HashSet::new()),
            open_files: ShardedOpenFiles::new(),
            open_handles_by_inode_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            prefetch_handles_by_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            pending_small_writes_by_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            deferred_creates_by_bucket: std::array::from_fn(|_| AtomicU32::new(0)),
            open_deferred_creates_by_parent_bucket: Arc::new(std::array::from_fn(|_| {
                AtomicU32::new(0)
            })),
            total_open_deferred_creates: AtomicUsize::new(0),
            cached_free_bytes: AtomicU64::new(u64::MAX),
            open_dirs: Mutex::new(HashMap::new()),
            closes,
            release_batcher,
            write_close_batcher,
            create_write_close_batcher,
            unlink_batcher,
            inflight_dir_mutations: Arc::new(AtomicUsize::new(0)),
            bdi_tuner: BdiReadAheadTuner::new_inactive(),
            max_write: AtomicU32::new(FUSE_MAX_WRITE),
            linux_xattr_neg_cache: Mutex::new(HashMap::new()),
            bulk_read_gate,
            bulk_write_gates,
            read_prefetch_enabled: read_prefetch_enabled_from_env(),
            dir_prefetch_enabled: dir_prefetch_enabled_from_env(),
            dir_lookahead: Mutex::new(HashMap::new()),
            small_write_buf_enabled: small_write_buf_enabled_from_env(),
            deferred_create_enabled: deferred_create_enabled_from_env(),
            deferred_unlink_enabled: deferred_unlink_enabled_from_env(),
            active_write_buf_bytes: Arc::new(AtomicUsize::new(0)),
            inflight_write_closes: InflightWriteCloses::new(),
            inflight_parent_creates: InflightWriteCloses::new(),
            inflight_parent_unlinks: InflightWriteCloses::new(),
            active_prefetch_buffers: Arc::new(AtomicUsize::new(0)),
            prefetch_buf_pool: Arc::new(PrefetchBufPool::new()),
            inode_mutation_epochs,
            active_tasks,
        })
    }

    pub(crate) fn bdi_tuner(&self) -> &Arc<BdiReadAheadTuner> {
        &self.bdi_tuner
    }

    fn enter_dir_mutation(&self) -> InflightDirMutationGuard {
        self.inflight_dir_mutations.fetch_add(1, Ordering::AcqRel);
        InflightDirMutationGuard {
            counter: Arc::clone(&self.inflight_dir_mutations),
        }
    }

    fn insert_open_file(&self, fh: u64, file: Arc<OpenFile>) {
        let has_pf = file.read_prefetch.is_some();
        let ino = file.ino;
        let bucket = inode_bucket(ino);
        self.open_handles_by_inode_bucket[bucket].fetch_add(1, Ordering::AcqRel);
        if has_pf {
            self.prefetch_handles_by_bucket[bucket].fetch_add(1, Ordering::AcqRel);
        }
        if file.has_deferred_create.load(Ordering::Acquire) {
            self.deferred_creates_by_bucket[bucket].fetch_add(1, Ordering::AcqRel);
            self.open_deferred_creates_by_parent_bucket[inode_bucket(file.deferred_parent_ino)]
                .fetch_add(1, Ordering::AcqRel);
            self.total_open_deferred_creates
                .fetch_add(1, Ordering::AcqRel);
        }
        let prev = self.open_files.insert(fh, file);
        if let Some(old) = prev {
            let old_bucket = inode_bucket(old.ino);
            self.open_handles_by_inode_bucket[old_bucket].fetch_sub(1, Ordering::AcqRel);
            if old.read_prefetch.is_some() {
                self.prefetch_handles_by_bucket[old_bucket].fetch_sub(1, Ordering::AcqRel);
            }
            if old.has_pending_write.swap(false, Ordering::AcqRel) {
                self.pending_small_writes_by_bucket[old_bucket].fetch_sub(1, Ordering::AcqRel);
            }
            self.clear_handle_deferred_create_flag(&old);
        }
    }

    fn remove_open_file(&self, fh: u64) -> Option<Arc<OpenFile>> {
        let file = self.open_files.remove(fh)?;
        let bucket = inode_bucket(file.ino);
        self.open_handles_by_inode_bucket[bucket].fetch_sub(1, Ordering::AcqRel);
        if file.read_prefetch.is_some() {
            self.prefetch_handles_by_bucket[bucket].fetch_sub(1, Ordering::AcqRel);
        }
        Some(file)
    }

    #[inline]
    fn has_open_handle_for_inode(&self, ino: u64) -> bool {
        if self.open_handles_by_inode_bucket[inode_bucket(ino)].load(Ordering::Acquire) == 0 {
            return false;
        }
        self.open_files.any_matching(|_, f| f.ino == ino)
    }

    #[inline]
    fn clear_handle_deferred_create_flag(&self, file: &OpenFile) {
        if file.has_deferred_create.swap(false, Ordering::AcqRel) {
            self.deferred_creates_by_bucket[inode_bucket(file.ino)].fetch_sub(1, Ordering::AcqRel);
            self.open_deferred_creates_by_parent_bucket[inode_bucket(file.deferred_parent_ino)]
                .fetch_sub(1, Ordering::AcqRel);
            self.total_open_deferred_creates
                .fetch_sub(1, Ordering::AcqRel);
        }
    }

    #[inline]
    fn note_written_bytes_for_free_space(&self, n: u64) {
        if n == 0 {
            return;
        }
        let mut cur = self.cached_free_bytes.load(Ordering::Relaxed);
        while cur != u64::MAX && cur > 0 {
            let next = cur.saturating_sub(n);
            match self.cached_free_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    fn set_handle_pending_write_flag(&self, file: &OpenFile) {
        if !file.has_pending_write.swap(true, Ordering::AcqRel) {
            self.pending_small_writes_by_bucket[inode_bucket(file.ino)]
                .fetch_add(1, Ordering::AcqRel);
        }
    }

    #[inline]
    fn clear_handle_pending_write_flag(&self, file: &OpenFile) {
        if file.has_pending_write.swap(false, Ordering::AcqRel) {
            self.pending_small_writes_by_bucket[inode_bucket(file.ino)]
                .fetch_sub(1, Ordering::AcqRel);
        }
    }

    #[inline]
    fn inode_mutation_epoch(&self, ino: u64) -> u64 {
        self.inode_mutation_epochs[inode_bucket(ino)].load(Ordering::Acquire)
    }

    /// Bumps `ino`'s mutation epoch and immediately invalidates the sequential read prefetch
    /// buffer of every open handle referencing `ino`. Short-circuits with zero `open_files`
    /// locking when no open handle in `ino`'s bucket has read prefetch enabled.
    fn invalidate_read_prefetch(&self, ino: u64) {
        let bucket = inode_bucket(ino);
        self.inode_mutation_epochs[bucket].fetch_add(1, Ordering::AcqRel);
        if self.prefetch_handles_by_bucket[bucket].load(Ordering::Acquire) == 0 {
            return;
        }
        let handles: Vec<Arc<OpenFile>> = self
            .open_files
            .collect_matching(|_, f| (f.ino == ino && f.read_prefetch.is_some()).then(|| Arc::clone(f)));
        for f in handles {
            f.last_prefetched_stripe.store(u64::MAX, Ordering::Relaxed);
            if let Some(ref pf) = f.read_prefetch {
                pf.invalidate();
            }
        }
    }

    /// Spawns tracked background tasks to proactively read-ahead stripes `N+1` (or `N+1 ..= N+6`
    /// on `fast_disk_bus` once `completed_stripes >= 2`) into recycled `1 MiB` buffers.
    fn maybe_spawn_next_stripe_prefetch(
        &self,
        ino: u64,
        vol_id: u32,
        fh: u64,
        file: &Arc<OpenFile>,
        current_stripe: u64,
        known_file_size: Option<u64>,
    ) {
        if self.shutting_down.load(Ordering::Acquire) || file.released.load(Ordering::Acquire) {
            return;
        }
        let Some(ref pf) = file.read_prefetch else {
            return;
        };
        let reserved = pf.reserve_ahead_stripes(
            current_stripe,
            self.config.fast_disk_bus,
            known_file_size,
        );
        if reserved.is_empty() {
            return;
        }

        let epoch_bucket = inode_bucket(ino);
        let epoch_before = self.inode_mutation_epochs[epoch_bucket].load(Ordering::Acquire);

        for (next_off, next_len) in reserved {
            let pool = Arc::clone(&self.pool);
            let bulk_read_gate = Arc::clone(&self.bulk_read_gate);
            let buf_pool = Arc::clone(&self.prefetch_buf_pool);
            let epochs = Arc::clone(&self.inode_mutation_epochs);
            let shutting_down = Arc::clone(&self.shutting_down);
            let file = Arc::clone(file);
            let task_guard = self.active_tasks.enter();
            file.prefetch_pending.fetch_add(1, Ordering::AcqRel);

            tokio::spawn(async move {
                struct BgPrefetchGuard {
                    file: Arc<OpenFile>,
                    buf_pool: Arc<PrefetchBufPool>,
                    fetch_off: u64,
                    buf: Option<Vec<u8>>,
                    armed: bool,
                    _task_guard: crate::fuse::session::ActiveTaskGuard,
                }
                impl Drop for BgPrefetchGuard {
                    fn drop(&mut self) {
                        if let Some(buf) = self.buf.take() {
                            self.buf_pool.put(buf);
                        }
                        if self.armed {
                            if let Some(ref pf) = self.file.read_prefetch {
                                pf.abort_prefetch(self.fetch_off);
                            }
                        }
                        if self.file.prefetch_pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                            self.file.prefetch_notify.notify_waiters();
                        }
                    }
                }

                let mut guard = BgPrefetchGuard {
                    file: Arc::clone(&file),
                    buf_pool: Arc::clone(&buf_pool),
                    fetch_off: next_off,
                    buf: None,
                    armed: true,
                    _task_guard: task_guard,
                };

                if shutting_down.load(Ordering::Acquire)
                    || file.released.load(Ordering::Acquire)
                    || epochs[epoch_bucket].load(Ordering::Acquire) != epoch_before
                {
                    return;
                }

                let _bulk_permit = bulk_read_gate.acquire(next_off, next_len as u64).await;

                if shutting_down.load(Ordering::Acquire)
                    || file.released.load(Ordering::Acquire)
                    || epochs[epoch_bucket].load(Ordering::Acquire) != epoch_before
                {
                    return;
                }

                let req = ReadReq {
                    vol_id,
                    fh,
                    offset: next_off,
                    size: next_len as u32,
                }
                .encode();
                guard.buf = Some(buf_pool.take());
                let rpc_res = call_conn(
                    pool.read_conn_for_size(next_len),
                    Opcode::Read,
                    0,
                    &[&req],
                    guard.buf.as_mut().unwrap(),
                )
                .await;

                if rpc_res.is_ok() {
                    if let Some(buf) = guard.buf.take() {
                        let epoch_matched = epochs[epoch_bucket].load(Ordering::Acquire)
                            == epoch_before
                            && !file.released.load(Ordering::Acquire);
                        guard.armed = false;
                        if let Some(ref pf) = file.read_prefetch {
                            pf.complete_prefetch(next_off, next_len, buf, epoch_matched);
                        } else {
                            buf_pool.put(buf);
                        }
                    }
                }
            });
        }
    }

    /// Invalidates the `DirSnapshotCache` entry of `child_ino`'s parent directory (e.g. after a
    /// child's size/mtime changes via `WRITE`, `SETATTR`, `FALLOCATE`, or `COPY_FILE_RANGE`).
    fn invalidate_dir_snapshot_for_child(&self, child_ino: u64) {
        let parent_ino = self.parent_ino_hint(child_ino);
        let mut cache = self.cache.write().unwrap();
        cache.invalidate_dir_snapshot(parent_ino);
        cache.invalidate_dir_snapshot(child_ino);
    }

    /// Attempts to reserve `delta` bytes from the global 32 MiB small-write buffer cap.
    fn try_reserve_write_buf(&self, delta: usize) -> bool {
        if delta == 0 {
            return true;
        }
        let mut cur = self.active_write_buf_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(delta) else {
                return false;
            };
            if next > MAX_ACTIVE_WRITE_BUF_BYTES {
                return false;
            }
            match self.active_write_buf_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Materializes a host-deferred `op_create` handle on the guest via `Opcode::Open` (`O_CREAT`),
    /// stores the real `guest_fh`, binds `resp.attr.ino` in `InodeTable`, and clears `deferred_create`.
    /// Returns `Ok(0)` if `op_release` concurrently took ownership of the deferred create and
    /// enqueued it into `CreateWriteCloseBatcher` (callers flushing by inode then flush/await the
    /// batcher and `inflight_write_closes`).
    async fn materialize_deferred_create(&self, file: &OpenFile) -> Result<u64, i32> {
        let gfh = file.guest_fh();
        if gfh != 0 {
            return Ok(gfh);
        }
        let mut dc_guard = file.deferred_create.lock().await;
        let gfh = file.guest_fh();
        if gfh != 0 {
            return Ok(gfh);
        }
        let Some(ref spec) = *dc_guard else {
            if file.released.load(Ordering::Acquire) {
                return Ok(0);
            }
            return Err(libc::EBADF);
        };
        let req = OpenReq {
            vol_id: spec.vol_id,
            rel_path: spec.rel_path.clone(),
            flags: spec.proto_flags | PROTO_O_CREAT,
            mode: spec.mode,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;
        let mut scratch = Vec::new();
        self.call_rpc(self.pool.meta_conn(), Opcode::Open, 0, &req, &mut scratch)
            .await?;
        let resp = OpenResp::decode(&scratch).map_err(|_| libc::EIO)?;
        file.guest_fh.store(resp.fh, Ordering::Release);
        if resp.attr.ino != 0 {
            let mut inodes = self.inodes.write().unwrap();
            if inodes.ino_for_path(spec.vol_id, &spec.rel_path) == Some(spec.child_ino) {
                inodes.lookup_or_insert_with_guest(
                    spec.vol_id,
                    &spec.rel_path,
                    resp.attr.ino,
                    false,
                );
            }
        }
        *dc_guard = None;
        self.clear_handle_deferred_create_flag(file);
        drop(dc_guard);
        Ok(resp.fh)
    }

    /// Resolves a FUSE file handle (`fh`) to its real guest handle, materializing a virtual
    /// deferred-create handle first if necessary.
    #[inline]
    async fn resolve_guest_fh(&self, fh: u64) -> Result<u64, i32> {
        if (fh & VIRTUAL_CREATE_FH_FLAG) == 0 {
            return Ok(fh);
        }
        let file = self.open_files.get(fh).ok_or(libc::EBADF)?;
        let gfh = self.materialize_deferred_create(&file).await?;
        if gfh == 0 {
            return Err(libc::EBADF);
        }
        Ok(gfh)
    }

    /// Synchronously materializes any deferred create and flushes any buffered small write (and
    /// pending mtime) on `file` via `Opcode::Write` (+ `Opcode::Setattr`), propagating any errno.
    ///
    /// Lock ordering invariant: `file.deferred_create` MUST always be acquired before
    /// `file.pending_write` (matching `op_release`). We therefore materialize any deferred create
    /// before taking `file.pending_write`.
    async fn flush_pending_write_for_handle(&self, file: &OpenFile) -> Result<(), i32> {
        let mut guest_fh = file.guest_fh();
        if guest_fh == 0 {
            guest_fh = self.materialize_deferred_create(file).await?;
        }
        if guest_fh == 0 {
            // `op_release` already took ownership of `deferred_create` + `pending_write` and
            // enqueued them into `CreateWriteCloseBatcher` under `inflight_write_closes`.
            return Ok(());
        }
        if !file.has_pending_write.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut pw_guard = file.pending_write.lock().await;
        let Some(pw) = pw_guard.take() else {
            self.clear_handle_pending_write_flag(file);
            return Ok(());
        };

        struct ClearPendingFlagGuard<'a> {
            fs: &'a AnymacFs,
            file: &'a OpenFile,
        }
        impl Drop for ClearPendingFlagGuard<'_> {
            fn drop(&mut self) {
                self.fs.clear_handle_pending_write_flag(self.file);
            }
        }
        let _clear_guard = ClearPendingFlagGuard { fs: self, file };

        let mut scratch = Vec::new();
        if !pw.data.is_empty() {
            let wr_hdr = WriteHeader {
                vol_id: file.vol_id,
                fh: guest_fh,
                offset: pw.offset,
                write_flags: 0,
            }
            .encode();
            let outcome = match self
                .call_rpc_vectored(
                    self.pool.write_conn_for_size(pw.data.len()),
                    Opcode::Write,
                    0,
                    &[&wr_hdr, &pw.data],
                    &mut scratch,
                )
                .await
            {
                Ok(()) => WriteResp::decode(&scratch)
                    .map(|_| ())
                    .map_err(|_| libc::EIO),
                Err(e) => Err(e),
            };
            self.invalidate_read_prefetch(file.ino);
            if let Err(e) = outcome {
                file.write_err.store(e, Ordering::Release);
                self.invalidate_attr_if_cached(file.ino);
                return Err(e);
            }
        }
        if let Some((mtime_sec, mtime_nsec)) = pw.pending_mtime {
            let req = SetattrReq {
                target: NodeTarget::Handle(HandleTarget::new(file.vol_id, guest_fh)),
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
            }
            .encode()
            .map_err(|_| libc::EINVAL)?;
            scratch.clear();
            if let Err(e) = self
                .call_rpc(self.pool.meta_conn(), Opcode::Setattr, 0, &req, &mut scratch)
                .await
            {
                file.write_err.store(e, Ordering::Release);
                return Err(e);
            }
        }
        drop(pw);
        drop(_clear_guard);
        drop(pw_guard);
        Ok(())
    }

    /// Materializes/flushes any open deferred creates or pending small writes referencing `ino`,
    /// immediately dispatches any queued `CreateWriteCloseBatcher` / `WriteCloseBatcher` entries
    /// for `ino`, and waits for any in-flight async write-close / create-write-close on `ino`.
    async fn flush_pending_writes_for_inode(&self, ino: u64) -> Result<(), i32> {
        let bucket = inode_bucket(ino);
        loop {
            if self.pending_small_writes_by_bucket[bucket].load(Ordering::Acquire) != 0
                || self.deferred_creates_by_bucket[bucket].load(Ordering::Acquire) != 0
            {
                let handles: Vec<Arc<OpenFile>> = self.open_files.collect_matching(|_, f| {
                    (f.ino == ino
                        && (f.has_pending_write.load(Ordering::Acquire)
                            || f.has_deferred_create.load(Ordering::Acquire)))
                    .then(|| Arc::clone(f))
                });
                for file in handles {
                    self.flush_pending_write_for_handle(&file).await?;
                }
            }
            self.create_write_close_batcher.flush_inode_now(ino).await;
            self.write_close_batcher.flush_inode_now(ino).await;
            if self.inflight_write_closes.has_inode(ino) {
                self.inflight_write_closes.wait_inode(ino).await;
                continue;
            }
            let still_open = (self.pending_small_writes_by_bucket[bucket].load(Ordering::Acquire)
                != 0
                || self.deferred_creates_by_bucket[bucket].load(Ordering::Acquire) != 0)
                && !self
                    .open_files
                    .collect_matching(|_, f| {
                        (f.ino == ino
                            && (f.has_pending_write.load(Ordering::Acquire)
                                || f.has_deferred_create.load(Ordering::Acquire)))
                        .then_some(())
                    })
                    .is_empty();
            if !still_open {
                break;
            }
        }
        Ok(())
    }

    /// Returns `true` if `dir_ino`'s hash bucket has any open deferred creates, queued
    /// deferred creates/unlinks, or in-flight deferred parent create/unlink RPCs.
    fn has_pending_deferred_dir_bucket(&self, dir_ino: u64) -> bool {
        let b = inode_bucket(dir_ino);
        self.open_deferred_creates_by_parent_bucket[b].load(Ordering::Acquire) != 0
            || self.create_write_close_batcher.queued_by_parent_bucket[b].load(Ordering::Acquire)
                != 0
            || self.unlink_batcher.queued_by_parent_bucket[b].load(Ordering::Acquire) != 0
            || self.inflight_parent_creates.has_bucket(b)
            || self.inflight_parent_unlinks.has_bucket(b)
    }

    /// Flushes all pending deferred creates (including open unmaterialized handles in `dir_ino`)
    /// and deferred unlinks for parent directory `dir_ino` and awaits their in-flight completions.
    async fn flush_pending_dir_ops(&self, dir_ino: u64) {
        let bucket = inode_bucket(dir_ino);
        loop {
            if self.open_deferred_creates_by_parent_bucket[bucket].load(Ordering::Acquire) != 0 {
                let handles: Vec<Arc<OpenFile>> = self.open_files.collect_matching(|_, f| {
                    (f.deferred_parent_ino == dir_ino
                        && f.has_deferred_create.load(Ordering::Acquire))
                    .then(|| Arc::clone(f))
                });
                for file in handles {
                    let _ = self.materialize_deferred_create(&file).await;
                }
            }
            self.create_write_close_batcher
                .flush_parent_now(dir_ino)
                .await;
            self.unlink_batcher.flush_parent_now(dir_ino).await;
            let has_inflight_creates = self.inflight_parent_creates.has_inode(dir_ino);
            let has_inflight_unlinks = self.inflight_parent_unlinks.has_inode(dir_ino);
            if has_inflight_creates || has_inflight_unlinks {
                if has_inflight_creates {
                    self.inflight_parent_creates.wait_inode(dir_ino).await;
                }
                if has_inflight_unlinks {
                    self.inflight_parent_unlinks.wait_inode(dir_ino).await;
                }
                continue;
            }
            let still_open = self.open_deferred_creates_by_parent_bucket[bucket]
                .load(Ordering::Acquire)
                != 0
                && !self
                    .open_files
                    .collect_matching(|_, f| {
                        (f.deferred_parent_ino == dir_ino
                            && f.has_deferred_create.load(Ordering::Acquire))
                        .then_some(())
                    })
                    .is_empty();
            if !still_open {
                break;
            }
        }
    }

    /// Flushes ALL open deferred creates, queued `CreateWriteCloseBatcher`, `WriteCloseBatcher`,
    /// and `UnlinkBatcher` items and awaits all in-flight completions.
    async fn flush_all_deferred_meta(&self) {
        if self.total_open_deferred_creates.load(Ordering::Acquire) != 0 {
            let handles: Vec<Arc<OpenFile>> = self.open_files.collect_matching(|_, f| {
                f.has_deferred_create
                    .load(Ordering::Acquire)
                    .then(|| Arc::clone(f))
            });
            for file in handles {
                let _ = self.materialize_deferred_create(&file).await;
            }
        }
        self.create_write_close_batcher.flush_all_now().await;
        self.write_close_batcher.flush_all_now().await;
        self.unlink_batcher.flush_all_now().await;
        self.inflight_parent_creates.wait_all().await;
        self.inflight_parent_unlinks.wait_all().await;
        self.inflight_write_closes.wait_all().await;
    }

    /// Bidirectional (`+/-1` stride) speculative sibling subdirectory lookahead: when `op_opendir`
    /// opens a child directory under a parent whose snapshot is cached in `DirSnapshotCache`,
    /// detects forward vs reverse traversal (`child_idx < prev`) and prefetches up to `16`
    /// uncached sibling subdirectories in 1 `Opcode::BatchOpendir` RPC (falling back to individual
    /// `Opcode::Opendir` on `ENOSYS`/`EINVAL`).
    fn maybe_spawn_sibling_dir_lookahead(
        &self,
        vol_id: u32,
        rel_path: &str,
        now: Instant,
    ) {
        if !dir_cache_enabled()
            || !self.dir_prefetch_enabled
            || self.shutting_down.load(Ordering::Acquire)
            || rel_path.is_empty()
        {
            return;
        }
        let (parent_rel, child_name) = match rel_path.rfind('/') {
            Some(pos) => (&rel_path[..pos], &rel_path[pos + 1..]),
            None => ("", rel_path),
        };
        let parent_ino = {
            let inodes = self.inodes.read().unwrap();
            let Some(p_ino) = inodes.ino_for_path(vol_id, parent_rel) else {
                return;
            };
            p_ino
        };

        let (parent_pf, token) = {
            let cache = self.cache.read().unwrap();
            let Some(hit) = cache.get_dir_snapshot(parent_ino, now) else {
                return;
            };
            hit
        };

        let Some(child_idx) = parent_pf
            .entries
            .iter()
            .position(|e| e.name == child_name && e.kind == FileKind::Directory)
        else {
            return;
        };

        // Track child-dir opens on `parent_ino`, detect direction, and pick up to 16 uncached siblings.
        let targets: Vec<(u64, String)> = {
            let mut lh = self.dir_lookahead.lock().unwrap();
            if lh.len() >= MAX_LOOKAHEAD_PARENTS && !lh.contains_key(&parent_ino) {
                lh.clear();
            }
            let state = lh.entry(parent_ino).or_insert_with(|| DirLookaheadState {
                token,
                opened_children: 0,
                last_child_idx: None,
                scheduled: HashSet::new(),
            });
            if state.token != token {
                state.token = token;
                state.opened_children = 0;
                state.last_child_idx = None;
                state.scheduled.clear();
            }
            let prev_idx = state.last_child_idx;
            state.last_child_idx = Some(child_idx);
            state.opened_children = state.opened_children.saturating_add(1);
            state.scheduled.insert(child_name.to_string());

            let n = parent_pf.entries.len();
            let min_opens = if n >= 4 { 1 } else { 2 };
            if state.opened_children < min_opens {
                return;
            }

            let reverse = prev_idx.is_some_and(|prev| child_idx < prev);
            let mut candidates: Vec<(String, u64)> = Vec::with_capacity(DIR_LOOKAHEAD_BATCH);
            {
                let inodes = self.inodes.read().unwrap();
                let cache = self.cache.read().unwrap();
                if cache.listing_token() != token {
                    return;
                }
                let pick_entry = |entry: &anymacfs_proto::fs::DirEntryPlus,
                                  state: &mut DirLookaheadState,
                                  picked: &mut Vec<(u64, String)>,
                                  missing_ino: &mut Vec<(String, u64)>| {
                    if picked.len() + missing_ino.len() >= DIR_LOOKAHEAD_BATCH {
                        return;
                    }
                    if entry.kind != FileKind::Directory
                        || entry.name == "."
                        || entry.name == ".."
                        || state.scheduled.contains(&entry.name)
                    {
                        return;
                    }
                    let Ok(sib_rel) = join_rel_path(parent_rel, &entry.name) else {
                        return;
                    };
                    if let Some(sib_ino) = inodes.ino_for_path(vol_id, &sib_rel) {
                        if cache.get_dir_snapshot(sib_ino, now).is_some()
                            || self.has_pending_deferred_dir_bucket(sib_ino)
                        {
                            state.scheduled.insert(entry.name.clone());
                            return;
                        }
                        state.scheduled.insert(entry.name.clone());
                        picked.push((sib_ino, sib_rel));
                    } else {
                        state.scheduled.insert(entry.name.clone());
                        missing_ino.push((sib_rel, entry.attr.ino));
                    }
                };

                let mut picked = Vec::with_capacity(DIR_LOOKAHEAD_BATCH);
                if reverse {
                    for entry in parent_pf.entries[..child_idx]
                        .iter()
                        .rev()
                        .chain(parent_pf.entries[child_idx + 1..n].iter().rev())
                    {
                        pick_entry(entry, state, &mut picked, &mut candidates);
                        if picked.len() + candidates.len() >= DIR_LOOKAHEAD_BATCH {
                            break;
                        }
                    }
                } else {
                    for entry in parent_pf.entries[child_idx + 1..n]
                        .iter()
                        .chain(parent_pf.entries[..child_idx].iter())
                    {
                        pick_entry(entry, state, &mut picked, &mut candidates);
                        if picked.len() + candidates.len() >= DIR_LOOKAHEAD_BATCH {
                            break;
                        }
                    }
                }
                drop(cache);
                drop(inodes);
                if !candidates.is_empty() {
                    let mut inodes = self.inodes.write().unwrap();
                    for (sib_rel, guest_ino) in candidates {
                        let (sib_ino, _) =
                            inodes.lookup_or_insert_with_guest(vol_id, &sib_rel, guest_ino, false);
                        if !self.has_pending_deferred_dir_bucket(sib_ino) {
                            picked.push((sib_ino, sib_rel));
                        }
                    }
                }
                picked
            }
        };

        if targets.is_empty() {
            return;
        }

        let pool = Arc::clone(&self.pool);
        let shutting_down = Arc::clone(&self.shutting_down);
        let inflight_dir_mutations = Arc::clone(&self.inflight_dir_mutations);
        let inodes = Arc::clone(&self.inodes);
        let cache = Arc::clone(&self.cache);
        let open_deferred_creates_by_parent_bucket =
            Arc::clone(&self.open_deferred_creates_by_parent_bucket);
        let create_write_close_batcher = Arc::clone(&self.create_write_close_batcher);
        let unlink_batcher = Arc::clone(&self.unlink_batcher);
        let inflight_parent_creates = Arc::clone(&self.inflight_parent_creates);
        let inflight_parent_unlinks = Arc::clone(&self.inflight_parent_unlinks);
        let task_guard = self.active_tasks.enter();

        tokio::spawn(async move {
            let _task_guard = task_guard;
            let sib_has_pending_deferred = |dir_ino: u64| -> bool {
                let b = inode_bucket(dir_ino);
                open_deferred_creates_by_parent_bucket[b].load(Ordering::Acquire) != 0
                    || create_write_close_batcher.queued_by_parent_bucket[b]
                        .load(Ordering::Acquire)
                        != 0
                    || unlink_batcher.queued_by_parent_bucket[b].load(Ordering::Acquire) != 0
                    || inflight_parent_creates.has_bucket(b)
                    || inflight_parent_unlinks.has_bucket(b)
            };
            let batch_attr_ver = {
                let c = cache.read().unwrap();
                if c.listing_token() != token {
                    return;
                }
                c.attr_version()
            };
            if shutting_down.load(Ordering::Acquire)
                || inflight_dir_mutations.load(Ordering::Acquire) != 0
            {
                return;
            }

            let rel_paths: Vec<String> = targets.iter().map(|(_, p)| p.clone()).collect();
            let req = match (BatchOpendirReq {
                vol_id,
                max_entry_bytes_per_dir: DIR_LOOKAHEAD_MAX_ENTRY_BYTES,
                rel_paths,
            })
            .encode()
            {
                Ok(b) => b,
                Err(_) => return,
            };

            let mut out = Vec::new();
            match call_conn(
                pool.next_read_conn(),
                Opcode::BatchOpendir,
                0,
                &[&req],
                &mut out,
            )
            .await
            {
                Ok(()) => {
                    let Ok(resp) = BatchOpendirResp::decode(&out) else {
                        return;
                    };
                    let path_to_ino: HashMap<&str, u64> =
                        targets.iter().map(|(ino, p)| (p.as_str(), *ino)).collect();
                    let now = Instant::now();

                    for item in resp.dirs {
                        if item.errno != 0 {
                            continue;
                        }
                        if !item.listing.eof
                            && (item.dh & STATELESS_EOF_DH_FLAG) == 0
                            && item.dh != 0
                        {
                            let pool_rel = Arc::clone(&pool);
                            let dh = item.dh;
                            tokio::spawn(async move {
                                let rel_req = ReleasedirReq { vol_id, dh }.encode();
                                let mut rel_out = Vec::new();
                                let _ = call_conn(
                                    pool_rel.meta_conn(),
                                    Opcode::Releasedir,
                                    0,
                                    &[&rel_req],
                                    &mut rel_out,
                                )
                                .await;
                            });
                        }
                        if !item.listing.eof
                            || shutting_down.load(Ordering::Acquire)
                            || inflight_dir_mutations.load(Ordering::Acquire) != 0
                        {
                            continue;
                        }
                        let Some(&sib_ino) = path_to_ino.get(item.rel_path.as_str()) else {
                            continue;
                        };
                        let pf = Arc::new(DirPrefetch {
                            start: 0,
                            entries: item.listing.entries,
                            eof: true,
                            fetched_at: now,
                            attr_version: batch_attr_ver,
                        });

                        let mut child_rels: Vec<(usize, String)> =
                            Vec::with_capacity(pf.entries.len());
                        for (idx, entry) in pf.entries.iter().enumerate() {
                            if entry.name == "." || entry.name == ".." {
                                continue;
                            }
                            if let Ok(child_rel) = join_rel_path(&item.rel_path, &entry.name) {
                                child_rels.push((idx, child_rel));
                            }
                        }

                        let mut resolved: Vec<(usize, u64)> = Vec::with_capacity(child_rels.len());
                        if !child_rels.is_empty() {
                            let mut inodes_w = inodes.write().unwrap();
                            for (idx, child_rel) in &child_rels {
                                let entry = &pf.entries[*idx];
                                let (c_ino, _) = inodes_w.lookup_or_insert_with_guest(
                                    vol_id,
                                    child_rel,
                                    entry.attr.ino,
                                    false,
                                );
                                resolved.push((*idx, c_ino));
                            }
                        }

                        if shutting_down.load(Ordering::Acquire)
                            || inflight_dir_mutations.load(Ordering::Acquire) != 0
                            || sib_has_pending_deferred(sib_ino)
                        {
                            continue;
                        }
                        let mut cache_w = cache.write().unwrap();
                        if inflight_dir_mutations.load(Ordering::Acquire) == 0
                            && !sib_has_pending_deferred(sib_ino)
                            && cache_w.listing_token() == token
                        {
                            cache_w.insert_dir_snapshot(sib_ino, Arc::clone(&pf), token, now);
                            if cache_w.attr_version() == pf.attr_version {
                                for (idx, c_ino) in resolved {
                                    let entry = &pf.entries[idx];
                                    cache_w.insert_dentry(
                                        sib_ino,
                                        &entry.name,
                                        c_ino,
                                        entry.attr,
                                        now,
                                    );
                                }
                            }
                        }
                    }
                    return;
                }
                Err(e) if e == libc::ENOSYS || e == libc::EINVAL => {
                    // Fallback to individual `Opcode::Opendir` for older guest agents.
                }
                Err(_) => return,
            }

            let mut futs = FuturesUnordered::new();
            for (sib_ino, sib_rel) in targets {
                if shutting_down.load(Ordering::Acquire)
                    || inflight_dir_mutations.load(Ordering::Acquire) != 0
                    || cache.read().unwrap().listing_token() != token
                {
                    break;
                }
                if futs.len() >= SIBLING_LOOKAHEAD_QD {
                    let _ = futs.next().await;
                }
                if sib_has_pending_deferred(sib_ino) {
                    continue;
                }
                let pool = Arc::clone(&pool);
                let shutting_down = Arc::clone(&shutting_down);
                let inflight_dir_mutations = Arc::clone(&inflight_dir_mutations);
                let cache = Arc::clone(&cache);
                let open_deferred = Arc::clone(&open_deferred_creates_by_parent_bucket);
                let create_batcher = Arc::clone(&create_write_close_batcher);
                let unlink_b = Arc::clone(&unlink_batcher);
                let inflight_creates = Arc::clone(&inflight_parent_creates);
                let inflight_unlinks = Arc::clone(&inflight_parent_unlinks);
                futs.push(async move {
                    let sib_pending = || -> bool {
                        let b = inode_bucket(sib_ino);
                        open_deferred[b].load(Ordering::Acquire) != 0
                            || create_batcher.queued_by_parent_bucket[b].load(Ordering::Acquire)
                                != 0
                            || unlink_b.queued_by_parent_bucket[b].load(Ordering::Acquire) != 0
                            || inflight_creates.has_bucket(b)
                            || inflight_unlinks.has_bucket(b)
                    };
                    let single_attr_ver = {
                        let c = cache.read().unwrap();
                        if c.listing_token() != token {
                            return;
                        }
                        c.attr_version()
                    };
                    if shutting_down.load(Ordering::Acquire)
                        || inflight_dir_mutations.load(Ordering::Acquire) != 0
                        || sib_pending()
                    {
                        return;
                    }
                    let Ok(req) = PathTarget::new(vol_id, &sib_rel).encode() else {
                        return;
                    };
                    let mut out = Vec::new();
                    if call_conn(pool.meta_conn(), Opcode::Opendir, 0, &[&req], &mut out)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let Ok((dh, initial)) = anymacfs_proto::fs::OpendirResp::decode_ext(&out)
                    else {
                        return;
                    };
                    if (dh & STATELESS_EOF_DH_FLAG) == 0 && dh != 0 {
                        let rel_req = ReleasedirReq { vol_id, dh }.encode();
                        let mut rel_out = Vec::new();
                        let _ = call_conn(
                            pool.meta_conn(),
                            Opcode::Releasedir,
                            0,
                            &[&rel_req],
                            &mut rel_out,
                        )
                        .await;
                    }
                    if let Some(batch) = initial {
                        if batch.eof
                            && !shutting_down.load(Ordering::Acquire)
                            && inflight_dir_mutations.load(Ordering::Acquire) == 0
                            && !sib_pending()
                        {
                            let now = Instant::now();
                            let pf = Arc::new(DirPrefetch {
                                start: 0,
                                entries: batch.entries,
                                eof: true,
                                fetched_at: now,
                                attr_version: single_attr_ver,
                            });
                            let mut cache_w = cache.write().unwrap();
                            if inflight_dir_mutations.load(Ordering::Acquire) == 0
                                && !sib_pending()
                                && cache_w.listing_token() == token
                            {
                                cache_w.insert_dir_snapshot(sib_ino, pf, token, now);
                            }
                        }
                    }
                });
            }

            while futs.next().await.is_some() {}
        });
    }

    /// Returns `(bulk_read_qd, bulk_write_qd)` configured for this mount.
    #[cfg(test)]
    pub(crate) fn bulk_gate_limits(&self) -> (usize, usize) {
        (self.bulk_read_gate.limit, self.bulk_write_gates[0].limit)
    }

    /// Negotiated `max_write` in bytes (valid after `FUSE_INIT`).
    pub fn max_write(&self) -> usize {
        self.max_write.load(Ordering::Relaxed) as usize
    }

    /// Waits until every asynchronous guest `RELEASE` / `RELEASEDIR` / `WRITE_CLOSE` /
    /// `BATCH_WRITE_CLOSE` / `BATCH_CREATE_WRITE_CLOSE` / `BATCH_UNLINK` / `BATCH_RELEASE`
    /// has completed (or `timeout` elapsed). Returns the number of closes still pending.
    pub async fn drain_closes(&self, timeout: std::time::Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !self.create_write_close_batcher.is_empty()
                || !self.write_close_batcher.is_empty()
                || !self.unlink_batcher.is_empty()
                || self.total_open_deferred_creates.load(Ordering::Acquire) != 0
            {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return self.closes.pending.load(Ordering::Acquire) + 1;
                }
                let _ = tokio::time::timeout(remaining, self.flush_all_deferred_meta()).await;
            }
            if !self.release_batcher.is_empty() {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return self.closes.pending.load(Ordering::Acquire) + 1;
                }
                let _ = tokio::time::timeout(remaining, self.release_batcher.flush_now()).await;
            }
            let notified = self.closes.notify.notified();
            let pending = self.closes.pending.load(Ordering::Acquire);
            if pending == 0
                && self.create_write_close_batcher.is_empty()
                && self.write_close_batcher.is_empty()
                && self.unlink_batcher.is_empty()
                && self.release_batcher.is_empty()
            {
                return 0;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.closes.pending.load(Ordering::Acquire);
            }
        }
    }

    /// Spawns `fut` as a bounded background close; runs it inline when the bound is reached
    /// (back-pressure) so pending closes never grow without limit.
    async fn spawn_close<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        match Arc::clone(&self.closes.permits).try_acquire_owned() {
            Ok(permit) => {
                self.closes.pending.fetch_add(1, Ordering::AcqRel);
                let tracker = Arc::clone(&self.closes);
                tokio::spawn(async move {
                    fut.await;
                    drop(permit);
                    if tracker.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                        tracker.notify.notify_waiters();
                    }
                });
            }
            Err(_) => fut.await,
        }
    }

    pub fn routed_volumes(&self) -> Vec<MountedVolumeRoute> {
        let mut vols = self.inodes.read().unwrap().routed_volumes();
        for rv in &mut vols {
            rv.read_only = self.is_vol_read_only(rv.vol_id);
        }
        vols
    }

    pub fn vol_access(&self) -> &Arc<VolumeAccessTable> {
        &self.vol_access
    }

    #[inline]
    fn is_vol_read_only(&self, vol_id: u32) -> bool {
        self.config.read_only || self.vol_access.is_vol_read_only(vol_id)
    }

    #[inline]
    fn check_vol_writable(&self, vol_id: u32) -> Result<(), i32> {
        if self.is_vol_read_only(vol_id) {
            return Err(libc::EROFS);
        }
        Ok(())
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
            self.flush_all_deferred_meta().await;
            let inos: Vec<u64> = self
                .open_files
                .collect_matching(|_, f| (f.vol_id == vol_id).then_some(f.ino));
            let mut seen = HashSet::new();
            for ino in inos {
                if seen.insert(ino) {
                    let _ = self.flush_pending_writes_for_inode(ino).await;
                }
            }
        }
        let new_ro = self.vol_access.set_vol_read_only(vol_id, read_only)?;
        self.cache.read().unwrap().bump_attr_version();
        Ok(new_ro)
    }

    #[allow(dead_code)]
    pub fn counters(&self) -> &Arc<FuseCounters> {
        &self.counters
    }

    #[allow(dead_code)]
    pub fn shutting_down_flag(&self) -> &Arc<AtomicBool> {
        &self.shutting_down
    }

    /// Negotiates `FUSE_INIT` parameters (protocol >= 7.31, `max_write` up to the kernel's
    /// `fs.fuse.max_pages_limit`, `WritebackCache` enabled unless `read_only = true`).
    pub fn negotiate_init(&self, init_in: &FuseInitIn) -> Result<(FuseInitOut, FuseCapabilitiesInfo), i32> {
        let (out, caps) = self.negotiate_init_with_limit(init_in, kernel_max_pages_limit())?;
        self.max_write.store(out.max_write, Ordering::Relaxed);
        Ok((out, caps))
    }

    pub fn negotiate_init_with_limit(
        &self,
        init_in: &FuseInitIn,
        max_pages_limit: u32,
    ) -> Result<(FuseInitOut, FuseCapabilitiesInfo), i32> {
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
            | FUSE_ASYNC_DIO
            | FUSE_SPLICE_READ
            | FUSE_SPLICE_WRITE
            | FUSE_SPLICE_MOVE
            | FUSE_ATOMIC_O_TRUNC;

        if !self.config.read_only {
            wanted |= FUSE_WRITEBACK_CACHE;
        }

        // Explicitly keep FUSE_NO_OPEN_SUPPORT / FUSE_NO_OPENDIR_SUPPORT false so we track fh/dh.
        let flags = (init_in.flags & wanted) & !(FUSE_NO_OPEN_SUPPORT | FUSE_NO_OPENDIR_SUPPORT);
        // The kernel can only lower this value; it is capped by the bdi `read_ahead_kb`.
        let target_readahead = if self.config.fast_disk_bus {
            FUSE_MAX_READAHEAD_FAST
        } else {
            FUSE_MAX_READAHEAD
        };
        let max_readahead = init_in.max_readahead.min(target_readahead);

        // Request size: honour a raised kernel limit (up to 4 MiB), never go below 1 MiB.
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
        out.max_write = pages * 4096;
        out.time_gran = 1;
        out.max_pages = pages as u16;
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

    /// Applies kernel forgets and drops cache state of inodes that disappeared from the table.
    fn forget_inodes(&self, items: &[(u64, u64)]) {
        let mut gone: Vec<u64> = Vec::new();
        {
            let mut inodes = self.inodes.write().unwrap();
            for &(ino, n) in items {
                inodes.forget(ino, n);
                if inodes.get(ino).is_none() {
                    gone.push(ino);
                }
            }
        }
        if !gone.is_empty() {
            {
                let mut cache = self.cache.write().unwrap();
                for &ino in &gone {
                    cache.forget_inode(ino);
                }
            }
            self.forget_linux_xattr_neg(&gone);
            let mut ro_rej = self.ro_rejected_write_inodes.lock().unwrap();
            for &ino in &gone {
                ro_rej.remove(&ino);
            }
        }
    }

    #[inline]
    fn resolve_vol_id(&self, ino: u64) -> Result<u32, i32> {
        match self.inodes.read().unwrap().get(ino) {
            Some(NodeIdentity::VolumePath { vol_id, .. }) => Ok(*vol_id),
            Some(NodeIdentity::VirtualRoot) => Err(libc::EROFS),
            None => Err(libc::ENOENT),
        }
    }

    /// Replies a kernel-cacheable negative dentry (`nodeid == 0` with a valid timeout).
    fn push_negative_entry(&self, resp_buf: &mut Vec<u8>) {
        let entry = FuseEntryOut {
            entry_valid: NEGATIVE_TTL.as_secs(),
            ..FuseEntryOut::default()
        };
        push_pod(resp_buf, &entry);
    }

    /// Replies an uncached negative dentry (`nodeid == 0, entry_valid == 0`) for case-variant
    /// collisions on case-insensitive volumes so Linux `vfs_rename` dispatches `FUSE_RENAME` for
    /// case-only renames without pinning a long-lived negative dentry in kernel dcache.
    fn push_uncached_negative_entry(&self, resp_buf: &mut Vec<u8>) {
        push_pod(resp_buf, &FuseEntryOut::default());
    }

    /// Pure synchronous in-memory fast-path used by `/dev/fuse` workers to avoid `tokio::spawn`
    /// overhead on hot cache hits and local-only operations.
    ///
    /// Returns `Some(reply)` if the request was completely handled without any cross-VM RPC
    /// (caller writes `reply` directly to `/dev/fuse` and recycles the context immediately),
    /// or `None` if the request must be dispatched asynchronously via [`Self::dispatch_zero_copy`].
    pub fn try_dispatch_inline(
        &self,
        hdr: &FuseInHeader,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
    ) -> Option<InlineFuseReply> {
        resp_buf.clear();
        match hdr.opcode {
            FUSE_FORGET => {
                self.counters.inc_ops();
                if let Ok(fin) = read_pod::<FuseForgetIn>(body) {
                    self.forget_inodes(&[(hdr.nodeid, fin.nlookup)]);
                }
                Some(InlineFuseReply::NoReply)
            }
            FUSE_BATCH_FORGET => {
                self.counters.inc_ops();
                if let Ok(bf) = read_pod::<FuseBatchForgetIn>(body) {
                    let mut rest = &body[size_of::<FuseBatchForgetIn>()..];
                    let max_items = (rest.len() / size_of::<FuseForgetOne>()).min(bf.count as usize);
                    let mut items = Vec::with_capacity(max_items);
                    for _ in 0..max_items {
                        if let Ok(item) = read_pod::<FuseForgetOne>(rest) {
                            items.push((item.nodeid, item.nlookup));
                        }
                        rest = &rest[size_of::<FuseForgetOne>()..];
                    }
                    self.forget_inodes(&items);
                }
                Some(InlineFuseReply::NoReply)
            }
            FUSE_FSYNCDIR => {
                self.counters.inc_ops();
                Some(InlineFuseReply::Ok)
            }
            FUSE_FLUSH => {
                self.counters.inc_ops();
                match self.op_flush_sync(body) {
                    Ok(()) => Some(InlineFuseReply::Ok),
                    Err(e) => Some(InlineFuseReply::Errno(e)),
                }
            }
            FUSE_LOOKUP => {
                let Ok((name, _)) = parse_cstr(body) else {
                    self.counters.inc_ops();
                    return Some(InlineFuseReply::Errno(libc::EINVAL));
                };
                if name.is_empty() || name.contains('/') {
                    self.counters.inc_ops();
                    return Some(InlineFuseReply::Errno(libc::EINVAL));
                }
                let parent_id = match self.resolve_node(hdr.nodeid) {
                    Ok(id) => id,
                    Err(e) => {
                        self.counters.inc_ops();
                        return Some(InlineFuseReply::Errno(e));
                    }
                };
                if matches!(parent_id, NodeIdentity::VirtualRoot) {
                    if name == "." || name == ".." {
                        self.counters.inc_ops();
                        let entry = self.to_entry_out(FUSE_ROOT_ID, 1, self.virtual_root_attr());
                        push_pod(resp_buf, &entry);
                        return Some(InlineFuseReply::Ok);
                    }
                    let sv_ino = {
                        let inodes = self.inodes.read().unwrap();
                        let Some(sv) = inodes.synthetic_by_name(name) else {
                            self.counters.inc_ops();
                            return Some(InlineFuseReply::Errno(libc::ENOENT));
                        };
                        sv.ino
                    };
                    let now = Instant::now();
                    // Drop `cache` read guard before acquiring `inodes` write lock
                    // (strict lock order: `dir_lookahead -> inodes -> cache`).
                    let cached_attr = self.cache.read().unwrap().get_attr(sv_ino, now);
                    if let Some(attr) = cached_attr {
                        self.counters.inc_ops();
                        self.counters.inc_cache_hits();
                        let gen = self.inodes.write().unwrap().inc_lookup(sv_ino).unwrap_or(1);
                        push_pod(resp_buf, &self.to_entry_out(sv_ino, gen, attr));
                        return Some(InlineFuseReply::Ok);
                    }
                    return None;
                }
                let now = Instant::now();
                // Drop `cache` read guard before acquiring `inodes` write lock
                // (strict lock order: `dir_lookahead -> inodes -> cache`).
                let (dentry_hit, is_negative_hit, is_case_miss_in_complete) = {
                    let cache = self.cache.read().unwrap();
                    let hit = cache.get_dentry(hdr.nodeid, name, now);
                    let neg = hit.is_none()
                        && (cache.dir_lacks(hdr.nodeid, name, now)
                            || cache.is_negative(hdr.nodeid, name, now));
                    let case_miss = hit.is_none()
                        && !neg
                        && cache.complete_dir_lacks_exact(hdr.nodeid, name, now);
                    (hit, neg, case_miss)
                };
                if let Some((cached_ino, cached_attr)) = dentry_hit {
                    if let Some(gen) = self.inodes.write().unwrap().inc_lookup(cached_ino) {
                        self.counters.inc_ops();
                        self.counters.inc_cache_hits();
                        push_pod(resp_buf, &self.to_entry_out(cached_ino, gen, cached_attr));
                        return Some(InlineFuseReply::Ok);
                    }
                }
                if is_negative_hit {
                    self.counters.inc_ops();
                    self.counters.inc_cache_hits();
                    self.push_negative_entry(resp_buf);
                    return Some(InlineFuseReply::Ok);
                }
                if is_case_miss_in_complete {
                    self.counters.inc_ops();
                    self.counters.inc_cache_hits();
                    self.push_uncached_negative_entry(resp_buf);
                    return Some(InlineFuseReply::Ok);
                }
                None
            }
            FUSE_GETATTR => {
                let node = match self.resolve_node(hdr.nodeid) {
                    Ok(n) => n,
                    Err(e) => {
                        self.counters.inc_ops();
                        return Some(InlineFuseReply::Errno(e));
                    }
                };
                if matches!(node, NodeIdentity::VirtualRoot) {
                    self.counters.inc_ops();
                    push_pod(
                        resp_buf,
                        &self.to_attr_out(FUSE_ROOT_ID, self.virtual_root_attr()),
                    );
                    return Some(InlineFuseReply::Ok);
                }
                let now = Instant::now();
                let cached_attr = self.cache.read().unwrap().get_attr(hdr.nodeid, now);
                if let Some(attr) = cached_attr {
                    self.counters.inc_ops();
                    self.counters.inc_cache_hits();
                    push_pod(resp_buf, &self.to_attr_out(hdr.nodeid, attr));
                    return Some(InlineFuseReply::Ok);
                }
                None
            }
            FUSE_OPENDIR => {
                let node = match self.resolve_node(hdr.nodeid) {
                    Ok(n) => n,
                    Err(e) => {
                        self.counters.inc_ops();
                        return Some(InlineFuseReply::Errno(e));
                    }
                };
                match node {
                    NodeIdentity::VirtualRoot => {
                        self.counters.inc_ops();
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
                        Some(InlineFuseReply::Ok)
                    }
                    NodeIdentity::VolumePath { vol_id, rel_path } => {
                        if !dir_cache_enabled() {
                            return None;
                        }
                        let now = Instant::now();
                        let (pf, token) = self.cache.read().unwrap().get_dir_snapshot(hdr.nodeid, now)?;
                        self.counters.inc_ops();
                        self.counters.inc_cache_hits();
                        let dh = self.next_local_dh.fetch_add(1, Ordering::Relaxed);
                        self.open_dirs.lock().unwrap().insert(
                            dh,
                            OpenDir {
                                vol_id,
                                ino: hdr.nodeid,
                                guest_dh: 0,
                                token,
                                names: HashSet::new(),
                                next_guest_off: 0,
                                contiguous: true,
                                eof_fuse_off: None,
                                prefetch: Some(pf),
                                needs_guest_release: false,
                            },
                        );
                        self.maybe_spawn_sibling_dir_lookahead(vol_id, &rel_path, now);
                        push_pod(
                            resp_buf,
                            &FuseOpenOut {
                                fh: dh,
                                open_flags: FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR,
                                backing_id: 0,
                            },
                        );
                        Some(InlineFuseReply::Ok)
                    }
                }
            }
            FUSE_READDIR | FUSE_READDIRPLUS => {
                let plus = hdr.opcode == FUSE_READDIRPLUS;
                let Ok(rd_in) = read_pod::<FuseReadIn>(body) else {
                    self.counters.inc_ops();
                    return Some(InlineFuseReply::Errno(libc::EINVAL));
                };
                let max_out = (rd_in.size as usize).min(self.max_write());
                if max_out == 0 {
                    self.counters.inc_ops();
                    return Some(InlineFuseReply::Ok);
                }
                let node = match self.resolve_node(hdr.nodeid) {
                    Ok(n) => n,
                    Err(e) => {
                        self.counters.inc_ops();
                        return Some(InlineFuseReply::Errno(e));
                    }
                };
                if matches!(node, NodeIdentity::VirtualRoot) {
                    self.counters.inc_ops();
                    return match self.serve_virtual_root_readdir(rd_in.offset, max_out, plus, resp_buf)
                    {
                        Ok(()) => Some(InlineFuseReply::Ok),
                        Err(e) => {
                            resp_buf.clear();
                            Some(InlineFuseReply::Errno(e))
                        }
                    };
                }
                let NodeIdentity::VolumePath { vol_id, rel_path } = node else {
                    unreachable!();
                };
                let offset_after_dots = rd_in.offset.max(2);
                let guest_offset = offset_after_dots.saturating_sub(2);
                // When starting a directory read at offset 0 (serialized by VFS inode_lock),
                // reject stale snapshots if any mutation occurred after FUSE_OPENDIR so we
                // never poison Linux's FOPEN_CACHE_DIR page cache.
                let current_token = if rd_in.offset == 0 {
                    Some(self.cache.read().unwrap().listing_token())
                } else {
                    None
                };
                // Check EOF hit or prefetched batch hit without mutating open_dirs if miss.
                let hit = {
                    let guard = self.open_dirs.lock().unwrap();
                    let d = guard.get(&rd_in.fh)?;
                    if let Some(cur_tok) = current_token {
                        if d.token != cur_tok {
                            return None;
                        }
                    }
                    if rd_in.offset != 0 && d.eof_fuse_off == Some(offset_after_dots) {
                        Some(None)
                    } else {
                        let pf = d.prefetch.as_ref()?;
                        let idx = pf
                            .index_for(guest_offset)
                            .filter(|&i| i < pf.entries.len() || pf.eof)?;
                        Some(Some((Arc::clone(pf), idx, d.token)))
                    }
                };
                let Some(hit_kind) = hit else {
                    return None;
                };
                self.counters.inc_ops();
                match hit_kind {
                    None => Some(InlineFuseReply::Ok),
                    Some((pf, first_idx, dir_token)) => {
                        match self.serve_readdir_from_prefetch(
                            hdr.nodeid,
                            vol_id,
                            &rel_path,
                            &rd_in,
                            max_out,
                            plus,
                            pf,
                            first_idx,
                            Some(dir_token),
                            resp_buf,
                        ) {
                            Ok(()) => Some(InlineFuseReply::Ok),
                            Err(e) => {
                                resp_buf.clear();
                                Some(InlineFuseReply::Errno(e))
                            }
                        }
                    }
                }
            }
            FUSE_RELEASEDIR => {
                let Ok(rel_in) = read_pod::<FuseReleaseIn>(body) else {
                    self.counters.inc_ops();
                    return Some(InlineFuseReply::Errno(libc::EINVAL));
                };
                if self.virtual_dirs.lock().unwrap().remove(&rel_in.fh).is_some() {
                    self.counters.inc_ops();
                    return Some(InlineFuseReply::Ok);
                }
                let mut open_dirs = self.open_dirs.lock().unwrap();
                match open_dirs.get(&rel_in.fh) {
                    None => {
                        self.counters.inc_ops();
                        Some(InlineFuseReply::Ok)
                    }
                    Some(d) if !d.needs_guest_release => {
                        open_dirs.remove(&rel_in.fh);
                        self.counters.inc_ops();
                        Some(InlineFuseReply::Ok)
                    }
                    Some(_) => None,
                }
            }
            FUSE_READ => {
                if !self.read_prefetch_enabled {
                    return None;
                }
                let Ok(rd_in) = read_pod::<FuseReadIn>(body) else {
                    return None;
                };
                if (rd_in.flags as i32 & libc::O_DIRECT) != 0 {
                    return None;
                }
                let file = self.open_files.get(rd_in.fh).filter(|f| {
                    !f.direct_io
                        && f.read_prefetch.is_some()
                        && !f.has_pending_write.load(Ordering::Acquire)
                        && !f.has_deferred_create.load(Ordering::Acquire)
                })?;
                let slice = file
                    .read_prefetch
                    .as_ref()?
                    .try_lookup_hit(rd_in.offset, rd_in.size as usize)?;
                file.last_read_end.store(
                    rd_in.offset.saturating_add(slice.len as u64),
                    Ordering::Relaxed,
                );
                self.bdi_tuner.record_read(slice.len, true);
                self.counters.inc_ops();
                self.counters.inc_cache_hits();
                self.counters.add_read_bytes(slice.len as u64);
                let cur_stripe = rd_in.offset / READ_PREFETCH_WINDOW as u64;
                if file
                    .last_prefetched_stripe
                    .swap(cur_stripe, Ordering::Relaxed)
                    != cur_stripe
                {
                    let guest_fh = file.guest_fh();
                    if guest_fh != 0 {
                        let known_size = self
                            .cache
                            .read()
                            .unwrap()
                            .peek_attr_any(hdr.nodeid)
                            .map(|a| a.size);
                        self.maybe_spawn_next_stripe_prefetch(
                            hdr.nodeid,
                            file.vol_id,
                            guest_fh,
                            &file,
                            cur_stripe,
                            known_size,
                        );
                    }
                }
                Some(InlineFuseReply::Slice(slice))
            }
            _ => None,
        }
    }

    /// Dispatches a single Linux FUSE request and appends response payload (if any) into `resp_buf`,
    /// returning `InlineFuseReply::Slice` on prefetched `FUSE_READ` responses to avoid copying
    /// payload bytes into `resp_buf`.
    pub async fn dispatch_zero_copy(
        &self,
        hdr: &FuseInHeader,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> InlineFuseReply {
        resp_buf.clear();
        self.counters.inc_ops();

        if hdr.opcode == FUSE_READ {
            return match self.op_read(hdr.nodeid, body, resp_buf, rpc_scratch).await {
                Ok(Some(slice)) => InlineFuseReply::Slice(slice),
                Ok(None) => InlineFuseReply::Ok,
                Err(errno) => {
                    resp_buf.clear();
                    InlineFuseReply::Errno(errno)
                }
            };
        }

        let res = match hdr.opcode {
            FUSE_FORGET => {
                if let Ok(fin) = read_pod::<FuseForgetIn>(body) {
                    self.forget_inodes(&[(hdr.nodeid, fin.nlookup)]);
                }
                return InlineFuseReply::NoReply;
            }
            FUSE_BATCH_FORGET => {
                if let Ok(bf) = read_pod::<FuseBatchForgetIn>(body) {
                    let mut rest = &body[size_of::<FuseBatchForgetIn>()..];
                    let max_items = (rest.len() / size_of::<FuseForgetOne>()).min(bf.count as usize);
                    let mut items = Vec::with_capacity(max_items);
                    for _ in 0..max_items {
                        if let Ok(item) = read_pod::<FuseForgetOne>(rest) {
                            items.push((item.nodeid, item.nlookup));
                        }
                        rest = &rest[size_of::<FuseForgetOne>()..];
                    }
                    self.forget_inodes(&items);
                }
                return InlineFuseReply::NoReply;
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
            FUSE_UNLINK => self.op_unlink(hdr.nodeid, hdr.uid, body, rpc_scratch).await,
            FUSE_RMDIR => self.op_rmdir(hdr.nodeid, body, rpc_scratch).await,
            FUSE_RENAME => self.op_rename(hdr.nodeid, body, false, rpc_scratch).await,
            FUSE_RENAME2 => self.op_rename(hdr.nodeid, body, true, rpc_scratch).await,
            FUSE_LINK => self.op_link(hdr.nodeid, body, resp_buf, rpc_scratch).await,
            FUSE_OPEN => self.op_open(hdr.nodeid, body, resp_buf, rpc_scratch).await,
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
            FUSE_FSYNCDIR => {
                self.flush_all_deferred_meta().await;
                Ok(())
            }
            FUSE_ACCESS => self.op_access(hdr.nodeid, body, rpc_scratch).await,
            FUSE_CREATE => {
                self.op_create(hdr.nodeid, hdr.uid, hdr.gid, body, resp_buf, rpc_scratch)
                    .await
            }
            FUSE_FALLOCATE => self.op_fallocate(hdr.nodeid, body, rpc_scratch).await,
            FUSE_COPY_FILE_RANGE => {
                self.op_copy_file_range(hdr.nodeid, body, false, resp_buf, rpc_scratch)
                    .await
            }
            FUSE_COPY_FILE_RANGE_64 => {
                self.op_copy_file_range(hdr.nodeid, body, true, resp_buf, rpc_scratch)
                    .await
            }
            FUSE_GETLK | FUSE_SETLK | FUSE_SETLKW | FUSE_LSEEK => Err(libc::ENOSYS),
            _ => Err(libc::ENOSYS),
        };

        match res {
            Ok(()) => InlineFuseReply::Ok,
            Err(errno) => {
                resp_buf.clear();
                InlineFuseReply::Errno(errno)
            }
        }
    }

    /// Dispatches a single Linux FUSE request and appends response payload (if any) into `resp_buf`.
    /// `resp_buf` is cleared at the start of every call and reused across requests.
    /// (Fallback helper for io_uring and test callers that expect bytes materialized in `resp_buf`.)
    pub async fn dispatch(
        &self,
        hdr: &FuseInHeader,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> FuseReply {
        match self.dispatch_zero_copy(hdr, body, resp_buf, rpc_scratch).await {
            InlineFuseReply::NoReply => FuseReply::NoReply,
            InlineFuseReply::Ok => FuseReply::Ok,
            InlineFuseReply::Errno(e) => FuseReply::Errno(e),
            InlineFuseReply::Slice(slice) => {
                resp_buf.clear();
                resp_buf.extend_from_slice(slice.as_slice());
                FuseReply::Ok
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
            // Drop `cache` read guard before acquiring `inodes` write lock
            // (strict lock order: `dir_lookahead -> inodes -> cache`).
            let cached_attr = self.cache.read().unwrap().get_attr(sv_ino, now);
            if let Some(attr) = cached_attr {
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
        // Drop `cache` read guard before acquiring `inodes` write lock
        // (strict lock order: `dir_lookahead -> inodes -> cache`).
        let (dentry_hit, is_negative_hit, is_case_miss_in_complete) = {
            let cache = self.cache.read().unwrap();
            let hit = cache.get_dentry(parent_ino, name, now);
            let neg = hit.is_none()
                && (cache.dir_lacks(parent_ino, name, now)
                    || cache.is_negative(parent_ino, name, now));
            let case_miss = hit.is_none()
                && !neg
                && cache.complete_dir_lacks_exact(parent_ino, name, now);
            (hit, neg, case_miss)
        };
        if let Some((cached_ino, cached_attr)) = dentry_hit {
            self.counters.inc_cache_hits();
            if let Some(gen) = self.inodes.write().unwrap().inc_lookup(cached_ino) {
                push_pod(resp_buf, &self.to_entry_out(cached_ino, gen, cached_attr));
                return Ok(());
            }
        }
        if is_negative_hit {
            self.counters.inc_cache_hits();
            self.push_negative_entry(resp_buf);
            return Ok(());
        }
        if is_case_miss_in_complete {
            self.counters.inc_cache_hits();
            self.push_uncached_negative_entry(resp_buf);
            return Ok(());
        }

        self.flush_pending_dir_ops(parent_ino).await;
        let child_rel = join_rel_path(&rel_path, name)?;
        let req = PathTarget::new(vol_id, &child_rel)
            .encode()
            .map_err(|_| libc::EINVAL)?;

        match self.call_rpc(self.pool.meta_conn(), Opcode::Lookup, 0, &req, rpc_scratch)
            .await
        {
            Ok(()) => {
                let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
                let is_dir = (attr.mode & libc::S_IFMT) == libc::S_IFDIR;
                if self
                    .cache
                    .read()
                    .unwrap()
                    .complete_dir_lacks_exact(parent_ino, name, Instant::now())
                    || self.inodes.read().unwrap().has_different_case_sibling(
                        vol_id,
                        &rel_path,
                        name,
                        attr.ino,
                        attr.nlink,
                        is_dir,
                    )
                {
                    self.push_uncached_negative_entry(resp_buf);
                    return Ok(());
                }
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
                self.push_negative_entry(resp_buf);
                Ok(())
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
        let cached_attr = self.cache.read().unwrap().get_attr(ino, now);
        if let Some(attr) = cached_attr {
            self.counters.inc_cache_hits();
            push_pod(resp_buf, &self.to_attr_out(ino, attr));
            return Ok(());
        }

        let NodeIdentity::VolumePath { vol_id, rel_path } = node else {
            unreachable!();
        };

        // Strict flush barrier: ensure any buffered small writes on this inode hit the guest
        // before querying authoritative guest attributes.
        self.flush_pending_writes_for_inode(ino).await?;

        let target = if (ga_in.getattr_flags & FUSE_GETATTR_FH) != 0 && ga_in.fh != 0 {
            let guest_fh = self.resolve_guest_fh(ga_in.fh).await?;
            NodeTarget::Handle(HandleTarget::new(vol_id, guest_fh))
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
        if self.is_vol_read_only(vol_id) {
            // If `FUSE_WRITEBACK_CACHE` is active and this volume was dynamically toggled to RO,
            // Linux may emit an internal `fuse_flush_times` (`MTIME|CTIME|FH`) during subsequent
            // read-only `open("rb")` or close cleanup. Absorb it without mutating the guest and
            // reply with the authoritative guest attributes (`attr_valid = 0`) so read-only opens
            // succeed and any rejected page-cache `i_size` extension is rolled back cleanly.
            if sa_in.valid == (FATTR_MTIME | FATTR_CTIME | FATTR_FH) && sa_in.fh != 0 {
                let req = GetattrReq {
                    target: NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
                }
                .encode()
                .map_err(|_| libc::EINVAL)?;
                let attr = match self
                    .call_rpc(self.pool.meta_conn(), Opcode::Getattr, 0, &req, rpc_scratch)
                    .await
                {
                    Ok(_) => StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?,
                    Err(_) => self
                        .cache
                        .read()
                        .unwrap()
                        .peek_attr_any(ino)
                        .ok_or(libc::EROFS)?,
                };
                self.cache
                    .write()
                    .unwrap()
                    .insert_attr(ino, attr, Instant::now());
                push_pod(
                    resp_buf,
                    &FuseAttrOut {
                        attr_valid: 0,
                        attr_valid_nsec: 0,
                        dummy: 0,
                        attr: self.to_fuse_attr(attr, ino),
                    },
                );
                return Ok(());
            }
            return Err(libc::EROFS);
        }

        // Write-behind of the kernel's writeback-cache time flush (`fuse_flush_times`: exactly
        // MTIME|CTIME|FH): the kernel owns mtime/ctime of a file it wrote, so the update is
        // applied to the guest asynchronously. It is ordered before the handle's FSYNC/RELEASE
        // and drained before unmount; a failure is reported by the handle's next FLUSH/FSYNC.
        if sa_in.valid == (FATTR_MTIME | FATTR_CTIME | FATTR_FH)
            && sa_in.fh != 0
            && !self.shutting_down.load(Ordering::Acquire)
        {
            let file = self.open_files.get(sa_in.fh);
            let last = self.cache.read().unwrap().peek_attr_any(ino);
            if let (Some(file), Some(mut attr)) = (file, last) {
                // If this handle has a PendingSmallWrite buffer or is a deferred create, fold
                // mtime into it (0 OP_SETATTR RPC; OP_WRITE_CLOSE / OP_BATCH_CREATE_WRITE_CLOSE
                // will apply data + mtime + close in a single frame).
                if file.has_pending_write.load(Ordering::Acquire)
                    || file.has_deferred_create.load(Ordering::Acquire)
                {
                    let mut pw_guard = file.pending_write.lock().await;
                    if let Some(ref mut pw) = *pw_guard {
                        pw.pending_mtime = Some((sa_in.mtime as i64, sa_in.mtimensec));
                        drop(pw_guard);
                        self.cache.read().unwrap().bump_attr_version();
                        self.invalidate_dir_snapshot_for_child(ino);
                        attr.mtime_sec = sa_in.mtime as i64;
                        attr.mtime_nsec = sa_in.mtimensec;
                        attr.ctime_sec = sa_in.ctime as i64;
                        attr.ctime_nsec = sa_in.ctimensec;
                        push_pod(
                            resp_buf,
                            &FuseAttrOut {
                                attr_valid: 0,
                                attr_valid_nsec: 0,
                                dummy: 0,
                                attr: self.to_fuse_attr(attr, ino),
                            },
                        );
                        return Ok(());
                    } else if file.has_deferred_create.load(Ordering::Acquire) {
                        *pw_guard = Some(PendingSmallWrite {
                            offset: 0,
                            data: Vec::new(),
                            pending_mtime: Some((sa_in.mtime as i64, sa_in.mtimensec)),
                            active_bytes: Arc::clone(&self.active_write_buf_bytes),
                            reserved: 0,
                        });
                        self.set_handle_pending_write_flag(&file);
                        drop(pw_guard);
                        self.cache.read().unwrap().bump_attr_version();
                        self.invalidate_dir_snapshot_for_child(ino);
                        attr.mtime_sec = sa_in.mtime as i64;
                        attr.mtime_nsec = sa_in.mtimensec;
                        attr.ctime_sec = sa_in.ctime as i64;
                        attr.ctime_nsec = sa_in.ctimensec;
                        push_pod(
                            resp_buf,
                            &FuseAttrOut {
                                attr_valid: 0,
                                attr_valid_nsec: 0,
                                dummy: 0,
                                attr: self.to_fuse_attr(attr, ino),
                            },
                        );
                        return Ok(());
                    }
                }
                let guest_fh = file.guest_fh();
                if guest_fh != 0 {
                    let req = SetattrReq {
                        target: NodeTarget::Handle(HandleTarget::new(vol_id, guest_fh)),
                        valid: SETATTR_MTIME,
                        mode: 0,
                        uid: 0,
                        gid: 0,
                        size: 0,
                        atime_sec: 0,
                        atime_nsec: 0,
                        mtime_sec: sa_in.mtime as i64,
                        mtime_nsec: sa_in.mtimensec,
                        crtime_sec: 0,
                        crtime_nsec: 0,
                        flags: 0,
                    }
                    .encode()
                    .map_err(|_| libc::EINVAL)?;
                    file.attr_pending.fetch_add(1, Ordering::AcqRel);
                    let conn = Arc::clone(self.pool.meta_conn());
                    let f = Arc::clone(&file);
                    self.spawn_close(async move {
                        let mut out = Vec::new();
                        if let Err(e) = call_conn(&conn, Opcode::Setattr, 0, &[&req], &mut out).await
                        {
                            f.write_err.store(e, Ordering::Release);
                        }
                        if f.attr_pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                            f.attr_notify.notify_waiters();
                        }
                    })
                    .await;
                    self.invalidate_attr_if_cached(ino);
                    attr.mtime_sec = sa_in.mtime as i64;
                    attr.mtime_nsec = sa_in.mtimensec;
                    attr.ctime_sec = sa_in.ctime as i64;
                    attr.ctime_nsec = sa_in.ctimensec;
                    // `fuse_flush_times` ignores the returned attributes, and setting `attr_valid = 0`
                    // ensures no caller caches synthetic `blocks`/timestamps from this fast path.
                    push_pod(
                        resp_buf,
                        &FuseAttrOut {
                            attr_valid: 0,
                            attr_valid_nsec: 0,
                            dummy: 0,
                            attr: self.to_fuse_attr(attr, ino),
                        },
                    );
                    return Ok(());
                }
            }
        }

        // Strict flush barrier for any non-mtime-only SETATTR (e.g. truncate, chmod, chown).
        self.flush_pending_writes_for_inode(ino).await?;

        let target = if (sa_in.valid & FATTR_FH) != 0 && sa_in.fh != 0 {
            let guest_fh = self.resolve_guest_fh(sa_in.fh).await?;
            NodeTarget::Handle(HandleTarget::new(vol_id, guest_fh))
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

        let size_change = (sa_in.valid & FATTR_SIZE) != 0;
        if size_change {
            self.invalidate_read_prefetch(ino);
        }

        let rpc_res = self
            .call_rpc(self.pool.meta_conn(), Opcode::Setattr, 0, &req, rpc_scratch)
            .await;
        if size_change {
            self.invalidate_read_prefetch(ino);
        }
        rpc_res?;
        let attr = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;

        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_inode(ino);
            cache.insert_attr(ino, attr, Instant::now());
        }
        self.invalidate_dir_snapshot_for_child(ino);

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
        let _dir_mut_guard = self.enter_dir_mutation();
        let (name, rest) = parse_cstr(body)?;
        let (target, _) = parse_cstr(rest)?;
        let (vol_id, link_rel) = self.resolve_child_volume_path(parent_ino, name)?;
        self.check_vol_writable(vol_id)?;
        self.flush_pending_dir_ops(parent_ino).await;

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
            cache.record_created(parent_ino, name, child_ino, attr, Instant::now());
        }
        self.mark_new_inode_no_linux_xattrs(child_ino);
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
        let _dir_mut_guard = self.enter_dir_mutation();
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
        self.check_vol_writable(vol_id)?;
        self.flush_pending_dir_ops(parent_ino).await;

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
            cache.record_created(parent_ino, name, child_ino, attr, Instant::now());
        }
        self.mark_new_inode_no_linux_xattrs(child_ino);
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
        let _dir_mut_guard = self.enter_dir_mutation();
        let mk_in = read_pod::<FuseMkdirIn>(body)?;
        let (name, _) = parse_cstr(&body[size_of::<FuseMkdirIn>()..])?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;
        self.check_vol_writable(vol_id)?;
        self.flush_pending_dir_ops(parent_ino).await;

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
            cache.record_created(parent_ino, name, child_ino, attr, Instant::now());
            cache.mark_new_dir_empty(child_ino, Instant::now());
        }
        self.mark_new_inode_no_linux_xattrs(child_ino);
        push_pod(resp_buf, &self.to_entry_out(child_ino, gen, attr));
        Ok(())
    }

    async fn op_unlink(
        &self,
        parent_ino: u64,
        caller_uid: u32,
        body: &[u8],
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let _dir_mut_guard = self.enter_dir_mutation();
        let (name, _) = parse_cstr(body)?;
        if is_virtual_apple_xattr(name) {
            return Err(libc::EOPNOTSUPP);
        }
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;
        self.check_vol_writable(vol_id)?;

        // Default-ON coalesced deferred unlink (`UnlinkBatcher`, `OP_BATCH_UNLINK = 0x2C`).
        if self.deferred_unlink_enabled
            && !self.is_vol_read_only(vol_id)
            && !self.shutting_down.load(Ordering::Acquire)
            && self.unlink_batcher.pending_count() < DEFERRED_UNLINK_MAX_PENDING
        {
            let now = Instant::now();
            let candidate_child = {
                let cache = self.cache.read().unwrap();
                let perm_ok = self.config.ignore_permissions
                    || caller_uid == 0
                    || cache.get_parent_perm_attr(parent_ino, now).is_some_and(|pa| {
                        pa.uid == caller_uid
                            && (pa.mode & 0o300) == 0o300
                            && (pa.mode & 0o1000) == 0
                            && pa.flags == 0
                    });
                if perm_ok {
                    cache.get_dentry(parent_ino, name, now).and_then(|(c_ino, c_attr)| {
                        let is_dir = (c_attr.mode & (libc::S_IFMT as u32)) == (libc::S_IFDIR as u32);
                        if !is_dir && c_attr.nlink == 1 && c_attr.flags == 0 {
                            Some(c_ino)
                        } else {
                            None
                        }
                    })
                } else {
                    None
                }
            };
            if let Some(child_ino) = candidate_child {
                if !self.has_open_handle_for_inode(child_ino) {
                    self.flush_pending_writes_for_inode(child_ino).await?;
                    if !self.has_open_handle_for_inode(child_ino) {
                        let parent_guard = self.inflight_parent_unlinks.enter(parent_ino);
                        let removed_ino = {
                            let mut inodes = self.inodes.write().unwrap();
                            let mut cache = self.cache.write().unwrap();
                            let rem = inodes.unlink_path(vol_id, &child_rel);
                            cache.record_removed(parent_ino, name, rem.or(Some(child_ino)), false);
                            cache.insert_negative(parent_ino, name, Instant::now());
                            rem
                        };
                        let _ = removed_ino;
                        self.unlink_batcher.enqueue(PendingUnlinkItem {
                            vol_id,
                            parent_ino,
                            rel_path: child_rel,
                            _parent_guard: parent_guard,
                        });
                        return Ok(());
                    }
                }
            }
        }

        self.flush_pending_dir_ops(parent_ino).await;
        let child_ino = self.inodes.read().unwrap().ino_for_path(vol_id, &child_rel);
        if let Some(child_ino) = child_ino {
            self.flush_pending_writes_for_inode(child_ino).await?;
        }

        let req = PathTarget::new(vol_id, &child_rel)
            .encode()
            .map_err(|_| libc::EINVAL)?;
        self.call_rpc(self.pool.meta_conn(), Opcode::Unlink, 0, &req, rpc_scratch)
            .await?;

        let removed_ino = self.inodes.write().unwrap().unlink_path(vol_id, &child_rel);
        {
            let mut cache = self.cache.write().unwrap();
            cache.record_removed(parent_ino, name, removed_ino, false);
            cache.insert_negative(parent_ino, name, Instant::now());
        }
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
        let _dir_mut_guard = self.enter_dir_mutation();
        let (name, _) = parse_cstr(body)?;
        if is_virtual_apple_xattr(name) {
            return Err(libc::EOPNOTSUPP);
        }
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;
        self.check_vol_writable(vol_id)?;
        self.flush_all_deferred_meta().await;

        let req = PathTarget::new(vol_id, &child_rel)
            .encode()
            .map_err(|_| libc::EINVAL)?;
        self.call_rpc(self.pool.meta_conn(), Opcode::Rmdir, 0, &req, rpc_scratch)
            .await?;

        let removed_ino = self.inodes.write().unwrap().unlink_path(vol_id, &child_rel);
        {
            let mut cache = self.cache.write().unwrap();
            cache.record_removed(parent_ino, name, removed_ino, true);
            cache.insert_negative(parent_ino, name, Instant::now());
        }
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
        let _dir_mut_guard = self.enter_dir_mutation();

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
        self.check_vol_writable(old_vol)?;
        self.check_vol_writable(new_vol)?;
        if old_vol != new_vol {
            return Err(libc::EXDEV);
        }
        self.flush_all_deferred_meta().await;

        let (old_ino, new_ino) = {
            let inodes = self.inodes.read().unwrap();
            (
                inodes.ino_for_path(old_vol, &old_rel),
                inodes.ino_for_path(old_vol, &new_rel),
            )
        };
        if let Some(ino) = old_ino {
            self.flush_pending_writes_for_inode(ino).await?;
        }
        if let Some(ino) = new_ino {
            if Some(ino) != old_ino {
                self.flush_pending_writes_for_inode(ino).await?;
            }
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

        self.cache.write().unwrap().record_renamed(
            old_parent_ino,
            old_name,
            newdir_ino,
            new_name,
            moved_ino,
            replaced_ino,
            (proto_flags & PROTO_RENAME_EXCHANGE) != 0,
            Instant::now(),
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
        let _dir_mut_guard = self.enter_dir_mutation();
        let link_in = read_pod::<FuseLinkIn>(body)?;
        let (new_name, _) = parse_cstr(&body[size_of::<FuseLinkIn>()..])?;

        let (old_vol, old_rel) = self.resolve_volume_path(link_in.oldnodeid)?;
        let (new_vol, new_rel) = self.resolve_child_volume_path(new_parent_ino, new_name)?;
        self.check_vol_writable(old_vol)?;
        self.check_vol_writable(new_vol)?;
        if old_vol != new_vol {
            return Err(libc::EXDEV);
        }
        self.flush_pending_dir_ops(new_parent_ino).await;
        self.flush_pending_writes_for_inode(link_in.oldnodeid).await?;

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
            cache.record_created(new_parent_ino, new_name, child_ino, attr, Instant::now());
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
        let (vol_id, rel_path) = match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => {
                return Err(if is_mutating_open {
                    libc::EROFS
                } else {
                    libc::EISDIR
                });
            }
            NodeIdentity::VolumePath { vol_id, rel_path } => (vol_id, rel_path),
        };
        if is_mutating_open {
            self.check_vol_writable(vol_id)?;
        }
        // Ensure any queued/in-flight `OP_WRITE_CLOSE` or buffered small write on this inode has
        // landed before re-open.
        self.flush_pending_writes_for_inode(ino).await?;

        let req = OpenReq {
            vol_id,
            rel_path,
            flags: proto_flags,
            mode: 0,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        let is_trunc = (proto_flags & PROTO_O_TRUNC) != 0;
        if is_trunc {
            self.invalidate_read_prefetch(ino);
        }

        let rpc_res = self
            .call_rpc(self.pool.meta_conn(), Opcode::Open, 0, &req, rpc_scratch)
            .await;
        if is_trunc {
            self.invalidate_read_prefetch(ino);
        }
        rpc_res?;
        let resp = OpenResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        let direct_io = (open_in.flags as i32 & libc::O_DIRECT) != 0;
        let enable_read_prefetch = self.read_prefetch_enabled && acc != PROTO_O_WRONLY;
        self.insert_open_file(
            resp.fh,
            OpenFile::new(
                vol_id,
                ino,
                resp.fh,
                direct_io,
                false,
                None,
                enable_read_prefetch,
                Arc::clone(&self.active_prefetch_buffers),
                Arc::clone(&self.prefetch_buf_pool),
            ),
        );

        if is_trunc {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_inode(ino);
            cache.insert_attr(ino, resp.attr, Instant::now());
            drop(cache);
            self.invalidate_dir_snapshot_for_child(ino);
        }

        let had_ro_rejected_write = self
            .ro_rejected_write_inodes
            .lock()
            .unwrap()
            .contains(&ino);
        if had_ro_rejected_write {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_inode(ino);
            cache.insert_attr(ino, resp.attr, Instant::now());
        }

        let out_flags = if direct_io || had_ro_rejected_write {
            FOPEN_DIRECT_IO
        } else if is_trunc {
            0
        } else {
            // Exclusive mount: retain clean page cache across re-opens of unchanged files.
            FOPEN_KEEP_CACHE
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
        caller_uid: u32,
        caller_gid: u32,
        body: &[u8],
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let _dir_mut_guard = self.enter_dir_mutation();
        let create_in = read_pod::<FuseCreateIn>(body)?;
        let (name, _) = parse_cstr(&body[size_of::<FuseCreateIn>()..])?;
        let (vol_id, child_rel) = self.resolve_child_volume_path(parent_ino, name)?;
        self.check_vol_writable(vol_id)?;

        let proto_flags = linux_to_proto_open_flags(create_in.flags as i32) | PROTO_O_CREAT;
        let direct_io = (create_in.flags as i32 & libc::O_DIRECT) != 0;

        // Default-ON coalesced deferred create (`CreateWriteCloseBatcher`,
        // `OP_BATCH_CREATE_WRITE_CLOSE = 0x3B`): 0 foreground RPCs when parent dir is provably
        // complete and lacks `name` (case-insensitively).
        let eligible_basic = self.deferred_create_enabled
            && !self.is_vol_read_only(vol_id)
            && !self.shutting_down.load(Ordering::Acquire)
            && (create_in.flags as i32 & (libc::O_DIRECT | libc::O_DIRECTORY)) == 0
            && !is_virtual_apple_xattr(name)
            && name.is_ascii()
            && !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && name.len() <= 255
            && self.cached_free_bytes.load(Ordering::Relaxed) >= DEFERRED_CREATE_MIN_FREE_BYTES
            && self.create_write_close_batcher.pending_count() < DEFERRED_CREATE_MAX_PENDING;

        if eligible_basic {
            self.unlink_batcher.flush_parent_now(parent_ino).await;
            self.inflight_parent_unlinks.wait_inode(parent_ino).await;

            let now = Instant::now();
            let perm_ok = self.config.ignore_permissions
                || caller_uid == 0
                || self
                    .cache
                    .read()
                    .unwrap()
                    .get_parent_perm_attr(parent_ino, now)
                    .is_some_and(|pa| {
                        pa.uid == caller_uid && (pa.mode & 0o300) == 0o300 && pa.flags == 0
                    });

            if perm_ok {
                let effective_mode = (libc::S_IFREG as u32)
                    | ((create_in.mode & 0o7777) & !(create_in.umask & 0o777));
                let (now_sec, now_nsec) = wall_clock_now();
                let creating_guard = self.inflight_parent_creates.enter(parent_ino);
                let deferred_alloc = {
                    let mut inodes = self.inodes.write().unwrap();
                    let mut cache = self.cache.write().unwrap();
                    if cache.dir_lacks(parent_ino, name, now) {
                        let (child_ino, gen) = inodes.lookup_or_insert(vol_id, &child_rel, true);
                        let synth_attr = StatAttr {
                            ino: child_ino,
                            size: 0,
                            blocks: 0,
                            atime_sec: now_sec,
                            atime_nsec: now_nsec,
                            mtime_sec: now_sec,
                            mtime_nsec: now_nsec,
                            ctime_sec: now_sec,
                            ctime_nsec: now_nsec,
                            crtime_sec: now_sec,
                            crtime_nsec: now_nsec,
                            mode: effective_mode,
                            nlink: 1,
                            uid: caller_uid,
                            gid: caller_gid,
                            rdev: 0,
                            blksize: 4096,
                            flags: 0,
                        };
                        cache.record_created(parent_ino, name, child_ino, synth_attr, now);
                        Some((child_ino, gen, synth_attr))
                    } else {
                        None
                    }
                };

                if let Some((child_ino, gen, synth_attr)) = deferred_alloc {
                    self.mark_new_inode_no_linux_xattrs(child_ino);
                    let vh = VIRTUAL_CREATE_FH_FLAG
                        | self.next_virtual_fh.fetch_add(1, Ordering::Relaxed);
                    let enable_read_prefetch =
                        self.read_prefetch_enabled && (proto_flags & 3) != PROTO_O_WRONLY;
                    self.insert_open_file(
                        vh,
                        OpenFile::new(
                            vol_id,
                            child_ino,
                            0,
                            false,
                            true,
                            Some(DeferredCreateSpec {
                                vol_id,
                                parent_ino,
                                child_ino,
                                rel_path: child_rel,
                                mode: effective_mode & 0o7777,
                                proto_flags,
                            }),
                            enable_read_prefetch,
                            Arc::clone(&self.active_prefetch_buffers),
                            Arc::clone(&self.prefetch_buf_pool),
                        ),
                    );
                    drop(creating_guard);
                    push_pod(resp_buf, &self.to_entry_out(child_ino, gen, synth_attr));
                    push_pod(
                        resp_buf,
                        &FuseOpenOut {
                            fh: vh,
                            open_flags: FOPEN_KEEP_CACHE,
                            backing_id: 0,
                        },
                    );
                    return Ok(());
                }
                drop(creating_guard);
            }
        }

        self.flush_pending_dir_ops(parent_ino).await;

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
        let small_write_eligible =
            !direct_io && !self.is_vol_read_only(vol_id) && self.small_write_buf_enabled;
        let enable_read_prefetch =
            self.read_prefetch_enabled && (proto_flags & 3) != PROTO_O_WRONLY;
        if (proto_flags & PROTO_O_TRUNC) != 0 {
            self.invalidate_read_prefetch(child_ino);
        }
        self.insert_open_file(
            resp.fh,
            OpenFile::new(
                vol_id,
                child_ino,
                resp.fh,
                direct_io,
                small_write_eligible,
                None,
                enable_read_prefetch,
                Arc::clone(&self.active_prefetch_buffers),
                Arc::clone(&self.prefetch_buf_pool),
            ),
        );
        {
            let mut cache = self.cache.write().unwrap();
            cache.record_created(parent_ino, name, child_ino, resp.attr, Instant::now());
        }
        if (create_in.flags as i32 & libc::O_EXCL) != 0 {
            self.mark_new_inode_no_linux_xattrs(child_ino);
        }

        let out_flags = if direct_io {
            FOPEN_DIRECT_IO
        } else {
            FOPEN_KEEP_CACHE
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
    ) -> Result<Option<HitSlice>, i32> {
        let rd_in = read_pod::<FuseReadIn>(body)?;
        let vol_id = self.resolve_vol_id(ino)?;
        let size = rd_in.size as usize;

        // Strict flush barrier: read-after-write coherence for any buffered small writes or
        // unmaterialized deferred creates on `ino`.
        self.flush_pending_writes_for_inode(ino).await?;
        let guest_fh = self.resolve_guest_fh(rd_in.fh).await?;

        let read_direct = (rd_in.flags as i32 & libc::O_DIRECT) != 0;
        let open_file = if !read_direct {
            self.open_files.get(rd_in.fh).filter(|f| !f.direct_io)
        } else {
            None
        };
        let mut known_size_cached: Option<Option<u64>> = None;

        if let Some(ref file) = open_file {
            if self.read_prefetch_enabled {
                if let Some(ref pf) = file.read_prefetch {
                    let known_size = self.cache.read().unwrap().peek_attr_any(ino).map(|a| a.size);
                    known_size_cached = Some(known_size);
                    loop {
                        // Register waiter before locking `prefetch` so no inflight completion can be missed.
                        let notified = pf.inflight_notify().notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();

                        match pf.lookup_or_plan(rd_in.offset, size, known_size) {
                            PrefetchLookup::Hit(slice) => {
                                file.last_read_end.store(
                                    rd_in.offset.saturating_add(slice.len as u64),
                                    Ordering::Relaxed,
                                );
                                self.bdi_tuner.record_read(slice.len, true);
                                self.counters.inc_cache_hits();
                                self.counters.add_read_bytes(slice.len as u64);
                                let cur_stripe = rd_in.offset / READ_PREFETCH_WINDOW as u64;
                                self.maybe_spawn_next_stripe_prefetch(
                                    ino,
                                    vol_id,
                                    guest_fh,
                                    file,
                                    cur_stripe,
                                    known_size,
                                );
                                return Ok(Some(slice));
                            }
                            PrefetchLookup::WaitInflight => {
                                notified.await;
                                continue;
                            }
                            PrefetchLookup::FetchPrefetch {
                                offset: fetch_off,
                                len: fetch_len,
                            } => {
                                struct PrefetchAbortGuard<'a> {
                                    pf: &'a HandleReadPrefetch,
                                    buf_pool: &'a PrefetchBufPool,
                                    fetch_off: u64,
                                    buf: Option<Vec<u8>>,
                                    armed: bool,
                                }
                                impl Drop for PrefetchAbortGuard<'_> {
                                    fn drop(&mut self) {
                                        if let Some(buf) = self.buf.take() {
                                            self.buf_pool.put(buf);
                                        }
                                        if self.armed {
                                            self.pf.abort_prefetch(self.fetch_off);
                                        }
                                    }
                                }
                                let mut abort_guard = PrefetchAbortGuard {
                                    pf,
                                    buf_pool: &self.prefetch_buf_pool,
                                    fetch_off,
                                    buf: None,
                                    armed: true,
                                };
                                let epoch_before = self.inode_mutation_epoch(ino);
                                let _bulk_permit = self
                                    .bulk_read_gate
                                    .acquire(fetch_off, fetch_len as u64)
                                    .await;
                                // Spawn proactive N+1 (or N+1..N+6) background prefetch AFTER acquiring
                                // the foreground bulk permit so QD=1 buses prioritize stripe N while QD=8
                                // buses overlap stripe N and ahead stripes concurrently.
                                let cur_stripe = fetch_off / READ_PREFETCH_WINDOW as u64;
                                self.maybe_spawn_next_stripe_prefetch(
                                    ino,
                                    vol_id,
                                    guest_fh,
                                    file,
                                    cur_stripe,
                                    known_size,
                                );
                                let req = ReadReq {
                                    vol_id,
                                    fh: guest_fh,
                                    offset: fetch_off,
                                    size: fetch_len as u32,
                                }
                                .encode();
                                abort_guard.buf = Some(self.prefetch_buf_pool.take());
                                self.call_rpc(
                                    self.pool.read_conn_for_size(fetch_len),
                                    Opcode::Read,
                                    0,
                                    &req,
                                    abort_guard.buf.as_mut().unwrap(),
                                )
                                .await?;
                                let prefetch_buf = abort_guard.buf.take().unwrap();
                                let take = prefetch_buf.len().min(size);
                                let arc_buf = Arc::new(prefetch_buf);
                                let epoch_matched = self.inode_mutation_epoch(ino) == epoch_before;
                                abort_guard.armed = false;
                                pf.complete_prefetch_arc(
                                    fetch_off,
                                    fetch_len,
                                    Arc::clone(&arc_buf),
                                    epoch_matched,
                                );
                                file.last_read_end.store(
                                    rd_in.offset.saturating_add(take as u64),
                                    Ordering::Relaxed,
                                );
                                self.bdi_tuner.record_read(take, true);
                                self.counters.add_read_bytes(take as u64);
                                return Ok(Some(HitSlice {
                                    buf: arc_buf,
                                    offset: 0,
                                    len: take,
                                }));
                            }
                            PrefetchLookup::PassThrough => break,
                        }
                    }
                }
            }
        }

        // Order and bound concurrent bulk (>= 64 KiB) reads by offset so sequential streams
        // stay monotonic on APFS/USB BOT; 4K random reads stay completely unthrottled.
        let _bulk_permit = if size >= BULK_IO_THRESHOLD {
            Some(self.bulk_read_gate.acquire(rd_in.offset, size as u64).await)
        } else {
            None
        };

        // Sequential aligned 1 MiB kernel reads arm `HandleReadPrefetch` on miss and trigger
        // proactive `N+1..=N+6` ahead stripes ONLY when `prev_end == rd_in.offset` (2nd or later
        // contiguous stripe; never on a lone single-shot `offset == 0` read or random 1 MiB jump).
        if self.read_prefetch_enabled
            && size == READ_PREFETCH_WINDOW
            && (rd_in.offset & (READ_PREFETCH_WINDOW as u64 - 1)) == 0
        {
            if let Some(ref file) = open_file {
                if file.read_prefetch.is_some()
                    && file.last_read_end.load(Ordering::Relaxed) == rd_in.offset
                {
                    let known_size = known_size_cached.unwrap_or_else(|| {
                        self.cache.read().unwrap().peek_attr_any(ino).map(|a| a.size)
                    });
                    let cur_stripe = rd_in.offset / READ_PREFETCH_WINDOW as u64;
                    self.maybe_spawn_next_stripe_prefetch(
                        ino,
                        vol_id,
                        guest_fh,
                        file,
                        cur_stripe,
                        known_size,
                    );
                }
            }
        }

        let req = ReadReq {
            vol_id,
            fh: guest_fh,
            offset: rd_in.offset,
            size: rd_in.size,
        }
        .encode();
        // Zero-extra-copy: read response frame payload directly into `resp_buf`.
        self.call_rpc(
            self.pool.read_conn_for_size(size),
            Opcode::Read,
            0,
            &req,
            resp_buf,
        )
        .await?;
        let got = resp_buf.len();
        if let Some(ref file) = open_file {
            let prev_end = file.last_read_end.swap(
                rd_in.offset.saturating_add(got as u64),
                Ordering::Relaxed,
            );
            let is_sequential = if prev_end == u64::MAX {
                rd_in.offset == 0
            } else {
                prev_end == rd_in.offset
            };
            self.bdi_tuner.record_read(got, is_sequential);
        }
        self.counters.add_read_bytes(got as u64);
        Ok(None)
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
        let vol_id = self.resolve_vol_id(ino)?;
        if self.is_vol_read_only(vol_id) {
            self.ro_rejected_write_inodes.lock().unwrap().insert(ino);
            self.cache.write().unwrap().invalidate_inode(ino);
            return Err(libc::EROFS);
        }
        self.ro_rejected_write_inodes.lock().unwrap().remove(&ino);
        // Immediately invalidate any host-RAM read prefetch buffers for this inode before and
        // after the write RPC so concurrent or subsequent reads never observe stale bytes.
        self.invalidate_read_prefetch(ino);

        // Bounded host-RAM small-write buffer for newly created (`op_create`) non-O_DIRECT
        // handles: contiguous writes up to 64 KiB (within 32 MiB global cap) reply immediately
        // with 0 foreground RPC and are flushed in one `OP_WRITE_CLOSE` on `RELEASE`.
        let handle_file = self.open_files.get(wr_in.fh);
        if let Some(ref file) = handle_file {
            if file.small_write_eligible && !self.shutting_down.load(Ordering::Acquire) {
                let mut pw_guard = file.pending_write.lock().await;
                let is_deferred_create = file.has_deferred_create.load(Ordering::Acquire);
                let can_buffer = match pw_guard.as_ref() {
                    None => {
                        (!is_deferred_create || wr_in.offset == 0)
                            && data.len() <= MAX_SMALL_WRITE_BUF_PER_HANDLE
                    }
                    Some(pw) => {
                        let contiguous = if pw.data.is_empty() {
                            !is_deferred_create || wr_in.offset == 0
                        } else {
                            wr_in.offset == pw.offset.saturating_add(pw.data.len() as u64)
                        };
                        contiguous
                            && pw.data.len().saturating_add(data.len())
                                <= MAX_SMALL_WRITE_BUF_PER_HANDLE
                    }
                };
                if can_buffer && self.try_reserve_write_buf(data.len()) {
                    match pw_guard.as_mut() {
                        Some(pw) => {
                            if pw.data.is_empty() {
                                pw.offset = wr_in.offset;
                            }
                            pw.data.extend_from_slice(data);
                            pw.reserved += data.len();
                        }
                        None => {
                            *pw_guard = Some(PendingSmallWrite {
                                offset: wr_in.offset,
                                data: data.to_vec(),
                                pending_mtime: None,
                                active_bytes: Arc::clone(&self.active_write_buf_bytes),
                                reserved: data.len(),
                            });
                        }
                    }
                    self.set_handle_pending_write_flag(file);
                    drop(pw_guard);
                    self.note_written_bytes_for_free_space(data.len() as u64);
                    self.counters.add_write_bytes(data.len() as u64);
                    self.record_write_attr_update(
                        ino,
                        wr_in.offset.saturating_add(data.len() as u64),
                    );
                    if !file.dir_snap_invalidated.swap(true, Ordering::Relaxed) {
                        self.invalidate_dir_snapshot_for_child(ino);
                    }
                    push_pod(
                        resp_buf,
                        &FuseWriteOut {
                            size: data.len() as u32,
                            padding: 0,
                        },
                    );
                    return Ok(());
                }
                drop(pw_guard);
            }
        }

        // Strict flush barrier: non-contiguous, >64 KiB, cap-limited, or non-buffered writes flush
        // any pending small writes / deferred creates on `ino` before sending `Opcode::Write`.
        self.flush_pending_writes_for_inode(ino).await?;
        let guest_fh = self.resolve_guest_fh(wr_in.fh).await?;

        // Order and bound concurrent bulk (>= 64 KiB) writes per-inode shard by offset so
        // sequential writes pipeline cleanly without blocking unrelated inodes; 4K random writes
        // stay unthrottled.
        let _bulk_permit = if data.len() >= BULK_IO_THRESHOLD {
            Some(
                self.bulk_write_gates[(ino as usize) & (BULK_WRITE_GATE_SHARDS - 1)]
                    .acquire(wr_in.offset, data.len() as u64)
                    .await,
            )
        } else {
            None
        };

        let wr_hdr = WriteHeader {
            vol_id,
            fh: guest_fh,
            offset: wr_in.offset,
            write_flags: wr_in.write_flags,
        }
        .encode();

        let outcome: Result<u32, i32> = match self
            .call_rpc_vectored(
                self.pool.write_conn_for_size(data.len()),
                Opcode::Write,
                0,
                &[&wr_hdr, data],
                rpc_scratch,
            )
            .await
        {
            Ok(()) => WriteResp::decode(rpc_scratch)
                .map(|r| r.written)
                .map_err(|_| libc::EIO),
            Err(e) => Err(e),
        };
        self.invalidate_read_prefetch(ino);
        let written = match outcome {
            Ok(w) => w,
            Err(e) => {
                // Remember the failure on the handle so FLUSH/FSYNC can still surface it.
                if let Some(f) = self.open_files.get(wr_in.fh) {
                    f.write_err.store(e, Ordering::Release);
                }
                // Guest state of the range is unknown now.
                self.invalidate_attr_if_cached(ino);
                return Err(e);
            }
        };
        self.note_written_bytes_for_free_space(written as u64);
        self.counters.add_write_bytes(written as u64);
        self.record_write_attr_update(ino, wr_in.offset.saturating_add(written as u64));
        if let Some(ref file) = handle_file {
            if !file.dir_snap_invalidated.swap(true, Ordering::Relaxed) {
                self.invalidate_dir_snapshot_for_child(ino);
            }
        } else {
            self.invalidate_dir_snapshot_for_child(ino);
        }

        push_pod(
            resp_buf,
            &FuseWriteOut {
                size: written,
                padding: 0,
            },
        );
        Ok(())
    }

    fn op_flush_sync(&self, body: &[u8]) -> Result<(), i32> {
        if self.config.read_only {
            return Ok(());
        }
        let fl_in = read_pod::<FuseFlushIn>(body)?;
        let file = self.open_files.get(fl_in.fh);
        match file {
            Some(f) => {
                if f.dir_snap_invalidated.swap(false, Ordering::AcqRel)
                    || f.has_pending_write.load(Ordering::Acquire)
                {
                    self.cache.read().unwrap().bump_attr_version();
                }
                match f.write_err.swap(0, Ordering::AcqRel) {
                    0 => Ok(()),
                    e => Err(e),
                }
            }
            None => Ok(()),
        }
    }

    /// `FUSE_FLUSH` (every `close(2)`): durability stays with `FSYNC`, the asynchronous `RELEASE`
    /// / `WRITE_CLOSE` and the unmount-time full sync. A recorded failed write on the handle is
    /// reported once.
    async fn op_flush(
        &self,
        body: &[u8],
        _rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.op_flush_sync(body)
    }

    async fn op_release(
        &self,
        body: &[u8],
        _rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let rel_in = read_pod::<FuseReleaseIn>(body)?;
        // If this handle has a deferred create or pending small write, enter inflight trackers
        // BEFORE removing from `open_files` so no concurrent barrier can slip between removal
        // and batcher enqueue.
        let (early_wc_guard, early_parent_guard) = match self.open_files.get(rel_in.fh) {
            Some(f) => {
                let is_dc = f.has_deferred_create.load(Ordering::Acquire);
                let has_pw = f.has_pending_write.load(Ordering::Acquire);
                let wc = if is_dc || has_pw {
                    Some(self.inflight_write_closes.enter(f.ino))
                } else {
                    None
                };
                let parent = if is_dc {
                    Some(self.inflight_parent_creates.enter(f.deferred_parent_ino))
                } else {
                    None
                };
                (wc, parent)
            }
            None => (None, None),
        };
        let Some(file) = self.remove_open_file(rel_in.fh) else {
            return Ok(());
        };
        // Signal any in-flight background prefetch task to bail out and recycle cached
        // stripe buffers immediately rather than waiting for the async RELEASE task to drop `file`.
        file.released.store(true, Ordering::Release);
        if let Some(ref pf) = file.read_prefetch {
            pf.invalidate();
        }

        // Coalesced deferred create (`CreateWriteCloseBatcher`, `OP_BATCH_CREATE_WRITE_CLOSE`):
        // if `deferred_create` is still `Some(spec)`, enqueue create + optional small write + close
        // in ONE batched RPC with 0 foreground latency. Hold `dc_guard` across `enqueue` so any
        // concurrent `materialize_deferred_create` sees the item already in the batcher.
        if file.has_deferred_create.load(Ordering::Acquire) {
            let mut dc_guard = file.deferred_create.lock().await;
            let spec_opt = dc_guard.take();
            self.clear_handle_deferred_create_flag(&file);
            if let Some(spec) = spec_opt {
                let pending = if file.has_pending_write.load(Ordering::Acquire) {
                    let pw = file.pending_write.lock().await.take();
                    self.clear_handle_pending_write_flag(&file);
                    pw
                } else {
                    None
                };
                let mut write_close_flags = 0u32;
                if pending.as_ref().is_some_and(|p| !p.data.is_empty()) {
                    write_close_flags |= WRITE_CLOSE_HAS_DATA;
                }
                let (mtime_sec, mtime_nsec) = match pending.as_ref().and_then(|p| p.pending_mtime) {
                    Some((s, ns)) => {
                        write_close_flags |= WRITE_CLOSE_SET_MTIME;
                        (s, ns)
                    }
                    None => (0, 0),
                };
                let wc_guard = early_wc_guard
                    .unwrap_or_else(|| self.inflight_write_closes.enter(spec.child_ino));
                let parent_guard = early_parent_guard
                    .unwrap_or_else(|| self.inflight_parent_creates.enter(spec.parent_ino));
                let enqueue_epoch = self.inode_mutation_epoch(spec.child_ino);
                self.create_write_close_batcher
                    .enqueue(PendingCreateWriteCloseItem {
                        vol_id: spec.vol_id,
                        parent_ino: spec.parent_ino,
                        child_ino: spec.child_ino,
                        rel_path: spec.rel_path,
                        mode: spec.mode,
                        proto_flags: spec.proto_flags,
                        write_close_flags,
                        mtime_sec,
                        mtime_nsec,
                        pw: pending,
                        enqueue_epoch,
                        _wc_guard: wc_guard,
                        _parent_guard: parent_guard,
                    });
                drop(dc_guard);
                return Ok(());
            }
            drop(dc_guard);
        }
        drop(early_parent_guard);

        let guest_fh = file.guest_fh();
        if guest_fh == 0 {
            self.clear_handle_pending_write_flag(&file);
            return Ok(());
        }

        // Compound `OP_WRITE_CLOSE` / `OP_BATCH_WRITE_CLOSE` fast-path: if this handle has a
        // buffered small write (or folded pending mtime), flush data + mtime + close in ONE RPC!
        if file.has_pending_write.load(Ordering::Acquire) {
            let pending = file.pending_write.lock().await.take();
            if let Some(pw) = pending {
                if !pw.data.is_empty() || pw.pending_mtime.is_some() {
                    let mut flags = 0u32;
                    if !pw.data.is_empty() {
                        flags |= WRITE_CLOSE_HAS_DATA;
                    }
                    let (mtime_sec, mtime_nsec) = match pw.pending_mtime {
                        Some((s, ns)) => {
                            flags |= WRITE_CLOSE_SET_MTIME;
                            (s, ns)
                        }
                        None => (0, 0),
                    };
                    let header = WriteCloseHeader {
                        vol_id: file.vol_id,
                        fh: guest_fh,
                        offset: pw.offset,
                        flags,
                        mtime_sec,
                        mtime_nsec,
                    };
                    let wc_guard = early_wc_guard
                        .unwrap_or_else(|| self.inflight_write_closes.enter(file.ino));
                    self.clear_handle_pending_write_flag(&file);

                    if pw.data.len() <= WRITE_CLOSE_BATCH_MAX_ITEM_BYTES
                        && file.attr_pending.load(Ordering::Acquire) == 0
                        && file.prefetch_pending.load(Ordering::Acquire) == 0
                    {
                        self.write_close_batcher.enqueue(PendingWriteCloseItem {
                            ino: file.ino,
                            header,
                            pw,
                            _wc_guard: wc_guard,
                        });
                        return Ok(());
                    }

                    let hdr = header.encode();
                    let conn = Arc::clone(self.pool.write_conn_for_fh(guest_fh));
                    self.spawn_close(async move {
                        let _wc_guard = wc_guard;
                        file.wait_attr_idle().await;
                        file.wait_prefetch_idle().await;
                        let mut out = Vec::new();
                        let res = if pw.data.is_empty() {
                            call_conn(&conn, Opcode::WriteClose, 0, &[&hdr], &mut out).await
                        } else {
                            call_conn(&conn, Opcode::WriteClose, 0, &[&hdr, &pw.data], &mut out)
                                .await
                        };
                        if let Err(e) = res {
                            tracing::warn!(errno = e, "asynchronous guest WRITE_CLOSE failed");
                        }
                        drop(pw);
                    })
                    .await;
                    return Ok(());
                }
            }
            self.clear_handle_pending_write_flag(&file);
        }
        drop(early_wc_guard);

        // Clean handle close: coalesce into per-mount `ReleaseBatcher` (`OP_BATCH_RELEASE`) when
        // no background attr/prefetch tasks are still referencing `fh`.
        if file.attr_pending.load(Ordering::Acquire) == 0
            && file.prefetch_pending.load(Ordering::Acquire) == 0
        {
            self.release_batcher
                .enqueue(HandleTarget::new(file.vol_id, guest_fh));
            return Ok(());
        }

        // Otherwise wait for in-flight attr/prefetch tasks to finish, then release directly
        // inside a tracked `spawn_close` task.
        let req = ReleaseReq {
            vol_id: file.vol_id,
            fh: guest_fh,
            flags: rel_in.flags,
        }
        .encode();
        let conn = Arc::clone(self.pool.meta_conn());
        self.spawn_close(async move {
            file.wait_attr_idle().await;
            file.wait_prefetch_idle().await;
            let mut out = Vec::new();
            if let Err(e) = call_conn(&conn, Opcode::Release, 0, &[&req], &mut out).await {
                tracing::warn!(errno = e, "asynchronous guest RELEASE failed");
            }
        })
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
        let Some(file) = self.open_files.get(fs_in.fh) else {
            return Ok(());
        };
        // Strict flush barrier: materialize deferred create, push any buffered small write (and
        // mtime) and any batched WriteClose/CreateWriteClose on this inode before fsync!
        self.flush_pending_write_for_handle(&file).await?;
        self.create_write_close_batcher
            .flush_inode_now(file.ino)
            .await;
        self.write_close_batcher.flush_inode_now(file.ino).await;
        self.inflight_write_closes.wait_inode(file.ino).await;
        file.dir_snap_invalidated.store(false, Ordering::Relaxed);
        file.wait_attr_idle().await;
        let pending_err = file.write_err.swap(0, Ordering::AcqRel);
        if pending_err != 0 {
            return Err(pending_err);
        }
        let guest_fh = file.guest_fh();
        if guest_fh == 0 {
            return Ok(());
        }
        let req = FsyncReq {
            vol_id: file.vol_id,
            fh: guest_fh,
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
        self.check_vol_writable(vol_id)?;
        // Strict flush barrier before fallocate.
        self.flush_pending_writes_for_inode(ino).await?;
        let guest_fh = self.resolve_guest_fh(fa_in.fh).await?;
        self.invalidate_read_prefetch(ino);
        let req = FallocateReq {
            vol_id,
            fh: guest_fh,
            mode: proto_mode,
            offset: fa_in.offset,
            len: fa_in.length,
        }
        .encode();
        let rpc_res = self
            .call_rpc(self.pool.write_conn(), Opcode::Fallocate, 0, &req, rpc_scratch)
            .await;
        self.invalidate_read_prefetch(ino);
        rpc_res?;
        self.cache.write().unwrap().invalidate_inode(ino);
        self.invalidate_dir_snapshot_for_child(ino);
        Ok(())
    }

    async fn op_copy_file_range(
        &self,
        src_ino: u64,
        body: &[u8],
        is_64: bool,
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.check_writable()?;
        self.check_not_shutting_down_mutation()?;
        let cfr_in = read_pod::<FuseCopyFileRangeIn>(body)?;
        if cfr_in.len == 0 {
            if is_64 {
                push_pod(resp_buf, &FuseCopyFileRangeOut { bytes_copied: 0 });
            } else {
                push_pod(resp_buf, &FuseWriteOut { size: 0, padding: 0 });
            }
            return Ok(());
        }

        let (src_vol_id, src_rel_path) = self.resolve_volume_path(src_ino)?;
        let (dst_vol_id, dst_rel_path) = self.resolve_volume_path(cfr_in.nodeid_out)?;
        self.check_vol_writable(dst_vol_id)?;
        if src_vol_id != dst_vol_id {
            return Err(libc::EXDEV);
        }

        // For whole-file `off_in == 0 && off_out == 0`, allow a single call large enough to
        // trigger O(1) APFS `clonefile(2)` in one shot (clamped to `COPY_FILE_RANGE_32_MAX` on
        // 32-bit `FUSE_COPY_FILE_RANGE` so `FuseWriteOut.size` never truncates, or full `u64` on
        // `FUSE_COPY_FILE_RANGE_64`). Non-clone partial ranges are capped at 16 MiB.
        let clamped_len = if cfr_in.off_in == 0 && cfr_in.off_out == 0 {
            if is_64 {
                cfr_in.len
            } else {
                cfr_in.len.min(COPY_FILE_RANGE_32_MAX)
            }
        } else {
            cfr_in.len.min(COPY_FILE_RANGE_PARTIAL_MAX)
        };

        // Strict flush barrier: flush any pending small writes / deferred creates on src and dst.
        self.flush_pending_writes_for_inode(src_ino).await?;
        if cfr_in.nodeid_out != src_ino {
            self.flush_pending_writes_for_inode(cfr_in.nodeid_out).await?;
        }
        let src_guest_fh = self.resolve_guest_fh(cfr_in.fh_in).await?;
        let dst_guest_fh = self.resolve_guest_fh(cfr_in.fh_out).await?;

        self.invalidate_read_prefetch(cfr_in.nodeid_out);
        let req = CopyFileRangeReq {
            src_vol_id,
            src_fh: src_guest_fh,
            src_off: cfr_in.off_in,
            dst_vol_id,
            dst_fh: dst_guest_fh,
            dst_off: cfr_in.off_out,
            len: clamped_len,
            flags: cfr_in.flags,
            src_rel_path,
            dst_rel_path,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        let rpc_res = self
            .call_rpc(
                self.pool.write_conn(),
                Opcode::CopyFileRange,
                0,
                &req,
                rpc_scratch,
            )
            .await;
        self.invalidate_read_prefetch(cfr_in.nodeid_out);
        rpc_res?;

        let resp = CopyFileRangeResp::decode(rpc_scratch).map_err(|_| libc::EIO)?;
        if resp.cloned && resp.dst_attr.ino != 0 {
            self.inodes
                .write()
                .unwrap()
                .update_guest_ino(cfr_in.nodeid_out, resp.dst_attr.ino);
        }
        {
            let mut cache = self.cache.write().unwrap();
            cache.invalidate_inode(cfr_in.nodeid_out);
            cache.insert_attr(cfr_in.nodeid_out, resp.dst_attr, Instant::now());
        }
        self.invalidate_dir_snapshot_for_child(cfr_in.nodeid_out);
        self.counters.add_write_bytes(resp.copied);

        if is_64 {
            push_pod(
                resp_buf,
                &FuseCopyFileRangeOut {
                    bytes_copied: resp.copied,
                },
            );
        } else {
            let size = u32::try_from(resp.copied).unwrap_or(u32::MAX);
            push_pod(resp_buf, &FuseWriteOut { size, padding: 0 });
        }
        Ok(())
    }

    async fn op_statfs(
        &self,
        ino: u64,
        resp_buf: &mut Vec<u8>,
        rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        self.flush_all_deferred_meta().await;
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
                let unit = if total.frsize > 0 {
                    total.frsize
                } else {
                    total.bsize
                }
                .max(4096) as u64;
                self.cached_free_bytes
                    .store(total.bavail.saturating_mul(unit), Ordering::Relaxed);
                push_pod(resp_buf, &to_fuse_kstatfs(total));
                Ok(())
            }
            NodeIdentity::VolumePath { vol_id, .. } => {
                let req = StatfsReq { vol_id }.encode();
                self.call_rpc(self.pool.meta_conn(), Opcode::Statfs, 0, &req, rpc_scratch)
                    .await?;
                let sf = StatFsInfo::decode(rpc_scratch).map_err(|_| libc::EIO)?;
                let unit = if sf.frsize > 0 { sf.frsize } else { sf.bsize }.max(4096) as u64;
                self.cached_free_bytes
                    .store(sf.bavail.saturating_mul(unit), Ordering::Relaxed);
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
                // Zero-RPC hot OPENDIR fast-path when `DirSnapshotCache` has a valid complete snapshot.
                let cache_enabled = dir_cache_enabled();
                let now = Instant::now();
                // Extract the snapshot and drop `cache` read guard BEFORE taking `open_dirs` or
                // calling `maybe_spawn_sibling_dir_lookahead` (which re-locks `inodes` and `cache`;
                // holding `cache.read()` in an `if let` scrutinee causes a re-entrant RwLock
                // self-deadlock under Linux's writer-preferring `std::sync::RwLock`).
                let cached_snap = if cache_enabled {
                    self.cache.read().unwrap().get_dir_snapshot(ino, now)
                } else {
                    None
                };
                if let Some((pf, token)) = cached_snap {
                    self.counters.inc_cache_hits();
                    let dh = self.next_local_dh.fetch_add(1, Ordering::Relaxed);
                    self.open_dirs.lock().unwrap().insert(
                        dh,
                        OpenDir {
                            vol_id,
                            ino,
                            guest_dh: 0,
                            token,
                            names: HashSet::new(),
                            next_guest_off: 0,
                            contiguous: true,
                            eof_fuse_off: None,
                            prefetch: Some(pf),
                            needs_guest_release: false,
                        },
                    );
                    self.maybe_spawn_sibling_dir_lookahead(vol_id, &rel_path, now);
                    push_pod(
                        resp_buf,
                        &FuseOpenOut {
                            fh: dh,
                            open_flags: FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR,
                            backing_id: 0,
                        },
                    );
                    return Ok(());
                }

                self.flush_pending_dir_ops(ino).await;
                let req = PathTarget::new(vol_id, &rel_path)
                    .encode()
                    .map_err(|_| libc::EINVAL)?;
                // Taken before the guest snapshots the directory (see `listing_token`).
                let (token, attr_ver) = {
                    let c = self.cache.read().unwrap();
                    (c.listing_token(), c.attr_version())
                };
                self.call_rpc(self.pool.meta_conn(), Opcode::Opendir, 0, &req, rpc_scratch)
                    .await?;
                let (dh, initial) = anymacfs_proto::fs::OpendirResp::decode_ext(rpc_scratch)
                    .map_err(|_| libc::EIO)?;
                let needs_guest_release = (dh & STATELESS_EOF_DH_FLAG) == 0;
                let fetched_at = Instant::now();
                let prefetch = initial.map(|batch| {
                    Arc::new(DirPrefetch {
                        start: 0,
                        entries: batch.entries,
                        eof: batch.eof,
                        fetched_at,
                        attr_version: attr_ver,
                    })
                });
                if cache_enabled {
                    if let Some(ref pf) = prefetch {
                        if pf.start == 0 && pf.eof {
                            self.cache.write().unwrap().insert_dir_snapshot(
                                ino,
                                Arc::clone(pf),
                                token,
                                fetched_at,
                            );
                        }
                    }
                }
                self.open_dirs.lock().unwrap().insert(
                    dh,
                    OpenDir {
                        vol_id,
                        ino,
                        guest_dh: dh,
                        token,
                        names: HashSet::new(),
                        next_guest_off: 0,
                        contiguous: true,
                        eof_fuse_off: None,
                        prefetch,
                        needs_guest_release,
                    },
                );
                self.maybe_spawn_sibling_dir_lookahead(vol_id, &rel_path, fetched_at);
                // Exclusive mount: every mutation goes through this kernel, which invalidates
                // its own directory cache, so repeated listings need no RPC at all.
                let open_flags = if cache_enabled {
                    FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR
                } else {
                    0
                };
                push_pod(
                    resp_buf,
                    &FuseOpenOut {
                        fh: dh,
                        open_flags,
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
        let max_out = (rd_in.size as usize).min(self.max_write());
        if max_out == 0 {
            return Ok(());
        }

        let node = self.resolve_node(dir_ino)?;
        if matches!(node, NodeIdentity::VirtualRoot) {
            return self.serve_virtual_root_readdir(rd_in.offset, max_out, plus, resp_buf);
        }

        let NodeIdentity::VolumePath { vol_id, rel_path } = node else {
            unreachable!();
        };

        let offset_after_dots = rd_in.offset.max(2);
        let guest_offset = offset_after_dots.saturating_sub(2);

        // A previous call already hit EOF of this handle's snapshot: answer locally.
        if rd_in.offset != 0
            && self
                .open_dirs
                .lock()
                .unwrap()
                .get(&rd_in.fh)
                .is_some_and(|d| d.eof_fuse_off == Some(offset_after_dots))
        {
            return Ok(());
        }

        // When starting at offset 0 (serialized by VFS `inode_lock`), verify the handle's
        // snapshot token is still current. In Linux VFS, `FUSE_OPENDIR` runs without
        // `inode_lock(dir)`, so a concurrent `RENAME`/`CREATE`/`UNLINK` can complete between
        // `FUSE_OPENDIR` and the first `FUSE_READDIR(offset=0)`. Serving a pre-mutation
        // snapshot would poison Linux's `FOPEN_CACHE_DIR` page cache.
        if rd_in.offset == 0 {
            let current_token = self.cache.read().unwrap().listing_token();
            let is_stale = self
                .open_dirs
                .lock()
                .unwrap()
                .get(&rd_in.fh)
                .is_some_and(|d| d.token != current_token);
            if is_stale {
                let cache_enabled = dir_cache_enabled();
                let cached_snap = if cache_enabled {
                    self.cache
                        .read()
                        .unwrap()
                        .get_dir_snapshot(dir_ino, Instant::now())
                } else {
                    None
                };
                if let Some((pf, snap_token)) = cached_snap {
                    if let Some(d) = self.open_dirs.lock().unwrap().get_mut(&rd_in.fh) {
                        d.token = snap_token;
                        d.prefetch = Some(pf);
                        d.eof_fuse_off = None;
                        d.names.clear();
                        d.next_guest_off = 0;
                        d.contiguous = true;
                    }
                } else {
                    self.flush_pending_dir_ops(dir_ino).await;
                    let req = PathTarget::new(vol_id, &rel_path)
                        .encode()
                        .map_err(|_| libc::EINVAL)?;
                    let (fresh_token, fresh_attr_ver) = {
                        let c = self.cache.read().unwrap();
                        (c.listing_token(), c.attr_version())
                    };
                    self.call_rpc(
                        self.pool.meta_conn(),
                        Opcode::Opendir,
                        0,
                        &req,
                        rpc_scratch,
                    )
                    .await?;
                    let (new_dh, initial) = anymacfs_proto::fs::OpendirResp::decode_ext(rpc_scratch)
                        .map_err(|_| libc::EIO)?;
                    let new_needs_guest_release = (new_dh & STATELESS_EOF_DH_FLAG) == 0;
                    let fetched_at = Instant::now();
                    let new_prefetch = initial.map(|batch| {
                        Arc::new(DirPrefetch {
                            start: 0,
                            entries: batch.entries,
                            eof: batch.eof,
                            fetched_at,
                            attr_version: fresh_attr_ver,
                        })
                    });
                    if cache_enabled {
                        if let Some(ref pf) = new_prefetch {
                            if pf.start == 0 && pf.eof {
                                self.cache.write().unwrap().insert_dir_snapshot(
                                    dir_ino,
                                    Arc::clone(pf),
                                    fresh_token,
                                    fetched_at,
                                );
                            }
                        }
                    }
                    let old_guest_to_release = {
                        let mut guard = self.open_dirs.lock().unwrap();
                        if let Some(d) = guard.get_mut(&rd_in.fh) {
                            let old = if d.needs_guest_release {
                                Some((d.vol_id, d.guest_dh))
                            } else {
                                None
                            };
                            d.guest_dh = new_dh;
                            d.needs_guest_release = new_needs_guest_release;
                            d.token = fresh_token;
                            d.prefetch = new_prefetch;
                            d.eof_fuse_off = None;
                            d.names.clear();
                            d.next_guest_off = 0;
                            d.contiguous = true;
                            old
                        } else if new_needs_guest_release {
                            Some((vol_id, new_dh))
                        } else {
                            None
                        }
                    };
                    if let Some((old_vol, old_dh)) = old_guest_to_release {
                        let rel_req = ReleasedirReq {
                            vol_id: old_vol,
                            dh: old_dh,
                        }
                        .encode();
                        let conn = Arc::clone(self.pool.meta_conn());
                        self.spawn_close(async move {
                            let mut out = Vec::new();
                            let _ = call_conn(&conn, Opcode::Releasedir, 0, &[&rel_req], &mut out)
                                .await;
                        })
                        .await;
                    }
                }
            }
        }

        // Serve from the prefetched batch when it covers `guest_offset`.
        let (cached, dir_token, guest_dh) = {
            let guard = self.open_dirs.lock().unwrap();
            let d = guard.get(&rd_in.fh);
            let token = d.map(|d| d.token);
            let gdh = d.map(|d| d.guest_dh).unwrap_or(rd_in.fh);
            let hit = d.and_then(|d| d.prefetch.clone()).and_then(|pf| {
                pf.index_for(guest_offset)
                    .filter(|&i| i < pf.entries.len() || pf.eof)
                    .map(|i| (pf, i))
            });
            (hit, token, gdh)
        };
        let (pf, first_idx) = match cached {
            Some(hit) => hit,
            None => {
                if guest_offset == 0 {
                    self.flush_pending_dir_ops(dir_ino).await;
                }
                let rdp_attr_ver = self.cache.read().unwrap().attr_version();
                let req = ReaddirPlusReq {
                    vol_id,
                    dh: guest_dh,
                    offset: guest_offset,
                    max_bytes: DIR_PREFETCH_BYTES,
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
                let pf = Arc::new(DirPrefetch {
                    start: guest_offset,
                    entries: rdp.entries,
                    eof: rdp.eof,
                    fetched_at: Instant::now(),
                    attr_version: rdp_attr_ver,
                });
                if let Some(d) = self.open_dirs.lock().unwrap().get_mut(&rd_in.fh) {
                    d.prefetch = Some(Arc::clone(&pf));
                }
                (pf, 0)
            }
        };

        self.serve_readdir_from_prefetch(
            dir_ino,
            vol_id,
            &rel_path,
            &rd_in,
            max_out,
            plus,
            pf,
            first_idx,
            dir_token,
            resp_buf,
        )
    }

    /// Formats one `READDIR`/`READDIRPLUS` page from a prefetched `DirPrefetch` batch,
    /// acquiring `self.inodes` ONCE and `self.cache` ONCE per page instead of per entry.
    #[allow(clippy::too_many_arguments)]
    fn serve_readdir_from_prefetch(
        &self,
        dir_ino: u64,
        vol_id: u32,
        dir_rel: &str,
        rd_in: &FuseReadIn,
        max_out: usize,
        plus: bool,
        pf: Arc<DirPrefetch>,
        first_idx: usize,
        dir_token: Option<u64>,
        resp_buf: &mut Vec<u8>,
    ) -> Result<(), i32> {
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

        if rd_in.offset == 0 {
            if let Some(d) = self.open_dirs.lock().unwrap().get_mut(&rd_in.fh) {
                let is_rewind =
                    d.next_guest_off != 0 || d.eof_fuse_off.is_some() || !d.names.is_empty();
                if is_rewind {
                    d.names.clear();
                    d.next_guest_off = 0;
                    d.contiguous = true;
                    d.eof_fuse_off = None;
                    if d.prefetch.as_ref().is_some_and(|p| p.start != 0) {
                        d.prefetch = None;
                    }
                }
            }
        }

        // Pass 1 (no locks): collect all entries that fit inside `max_out`.
        struct FittingEntry {
            idx: usize,
            child_rel: String,
            fuse_off: u64,
            d_type: u32,
            ino: u64,
            gen: u64,
            attr: StatAttr,
        }

        let mut running_bytes = resp_buf.len();
        let mut consumed_all = true;
        let mut fitting: Vec<FittingEntry> = Vec::new();
        for (rel_i, entry) in pf.entries[first_idx..].iter().enumerate() {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let Ok(child_rel) = join_rel_path(dir_rel, &entry.name) else {
                continue;
            };
            let needed = if plus {
                direntplus_wire_size(entry.name.len())
            } else {
                dirent_wire_size(entry.name.len())
            };
            if running_bytes + needed > max_out {
                consumed_all = false;
                break;
            }
            running_bytes += needed;
            fitting.push(FittingEntry {
                idx: first_idx + rel_i,
                child_rel,
                fuse_off: entry.off.saturating_add(2),
                d_type: entry.kind.to_dirent_type(),
                ino: 0,
                gen: 0,
                attr: entry.attr,
            });
        }

        // Pass 2 (ONE lock on `self.inodes`): resolve/insert all fitting entries in one batch.
        if !fitting.is_empty() {
            if plus {
                let mut inodes = self.inodes.write().unwrap();
                for item in &mut fitting {
                    let entry = &pf.entries[item.idx];
                    let (c_ino, c_gen) = inodes.lookup_or_insert_with_guest(
                        vol_id,
                        &item.child_rel,
                        entry.attr.ino,
                        true,
                    );
                    item.ino = c_ino;
                    item.gen = c_gen;
                }
            } else {
                let inodes = self.inodes.read().unwrap();
                for item in &mut fitting {
                    let entry = &pf.entries[item.idx];
                    item.ino = match inodes.ino_for_path(vol_id, &item.child_rel) {
                        Some(existing) => existing,
                        None => synthetic_readdir_ino(vol_id, entry.attr.ino, &item.child_rel),
                    };
                }
            }
        }

        // Pass 3 (ONE lock on `self.cache`): populate dentries for `READDIRPLUS` when fresh.
        // Guard with both `listing_token` (namespace mutations) and `attr_version` (attribute
        // mutations like WRITE/SETATTR/FALLOCATE/FLUSH) so a prefetched snapshot can never
        // overwrite newer cached inode attributes.
        let batch_ts = pf.fetched_at;
        if plus && !fitting.is_empty() && batch_ts.elapsed() < ENTRY_TTL {
            if let Some(t) = dir_token {
                let mut cache = self.cache.write().unwrap();
                if cache.listing_token() == t && cache.attr_version() == pf.attr_version {
                    for item in &fitting {
                        let entry = &pf.entries[item.idx];
                        cache.insert_dentry(dir_ino, &entry.name, item.ino, entry.attr, batch_ts);
                    }
                } else {
                    let now = Instant::now();
                    for item in &mut fitting {
                        if let Some(newer) = cache.get_attr(item.ino, now) {
                            item.attr = newer;
                        }
                    }
                }
            }
        }

        // Pass 4 (no locks): serialize dirents into `resp_buf`.
        let eof = pf.eof;
        let mut last_off = guest_offset;
        let mut seen_names: Vec<String> = Vec::with_capacity(fitting.len());
        for item in &fitting {
            let entry = &pf.entries[item.idx];
            if !self.append_dirent(
                resp_buf,
                max_out,
                plus,
                item.ino,
                item.gen,
                item.fuse_off,
                item.d_type,
                &entry.name,
                item.attr,
                plus,
            ) {
                consumed_all = false;
                break;
            }
            last_off = entry.off;
            seen_names.push(entry.name.clone());
        }

        // Track contiguous enumeration; a fully listed, unmodified directory becomes
        // "known complete" so absent names are answered without any RPC.
        let mut promote: Option<(u64, HashSet<String>, u64)> = None;
        if let Some(d) = self.open_dirs.lock().unwrap().get_mut(&rd_in.fh) {
            if guest_offset != d.next_guest_off {
                d.contiguous = false;
            }
            if d.contiguous {
                d.names.extend(seen_names);
                if d.names.len() > MAX_TRACKED_LISTING_NAMES {
                    d.contiguous = false;
                    d.names = HashSet::new();
                }
            }
            d.next_guest_off = last_off;
            if consumed_all && eof {
                d.eof_fuse_off = Some(last_off.saturating_add(2));
                if d.contiguous {
                    promote = Some((d.ino, std::mem::take(&mut d.names), d.token));
                }
            }
        }
        if let Some((ino, names, token)) = promote {
            self.cache
                .write()
                .unwrap()
                .mark_dir_complete(ino, names, token, Instant::now());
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
        _rpc_scratch: &mut Vec<u8>,
    ) -> Result<(), i32> {
        let rel_in = read_pod::<FuseReleaseIn>(body)?;
        if self.virtual_dirs.lock().unwrap().remove(&rel_in.fh).is_some() {
            return Ok(());
        }
        let Some(dir) = self.open_dirs.lock().unwrap().remove(&rel_in.fh) else {
            return Ok(());
        };
        if !dir.needs_guest_release {
            return Ok(());
        }
        let req = ReleasedirReq {
            vol_id: dir.vol_id,
            dh: dir.guest_dh,
        }
        .encode();
        let conn = Arc::clone(self.pool.meta_conn());
        self.spawn_close(async move {
            let mut out = Vec::new();
            if let Err(e) = call_conn(&conn, Opcode::Releasedir, 0, &[&req], &mut out).await {
                tracing::warn!(errno = e, "asynchronous guest RELEASEDIR failed");
            }
        })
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
        if (acc_in.mask & libc::W_OK as u32) != 0 {
            if self.config.read_only {
                return Err(libc::EROFS);
            }
            match self.resolve_node(ino)? {
                NodeIdentity::VirtualRoot => return Err(libc::EROFS),
                NodeIdentity::VolumePath { vol_id, .. } => self.check_vol_writable(vol_id)?,
            }
        }
        if self.config.ignore_permissions {
            return Ok(());
        }
        let node = self.resolve_node(ino)?;
        if matches!(node, NodeIdentity::VirtualRoot) {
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
        let linux_xattr_bit = linux_kernel_xattr_bit(name);
        if let Some(bit) = linux_xattr_bit {
            if self.has_neg_linux_xattr(ino, bit) {
                self.counters.inc_cache_hits();
                return Err(libc::ENODATA);
            }
        }
        let (vol_id, rel_path) = match self.resolve_node(ino)? {
            NodeIdentity::VirtualRoot => return Err(libc::ENODATA),
            NodeIdentity::VolumePath { vol_id, rel_path } => (vol_id, rel_path),
        };

        // Read-only virtual xattrs exposing macOS APFS/HFS+ creation time and BSD flags.
        if name == VIRTUAL_XATTR_CRTIME_NS || name == VIRTUAL_XATTR_BSD_FLAGS {
            let now = Instant::now();
            let cached = self.cache.read().unwrap().get_attr(ino, now);
            let attr = if let Some(cached) = cached {
                self.counters.inc_cache_hits();
                cached
            } else {
                self.flush_pending_writes_for_inode(ino).await?;
                let req = GetattrReq {
                    target: NodeTarget::Path(PathTarget::new(vol_id, rel_path)),
                }
                .encode()
                .map_err(|_| libc::EINVAL)?;
                self.call_rpc(self.pool.meta_conn(), Opcode::Getattr, 0, &req, rpc_scratch)
                    .await?;
                let fetched = StatAttr::decode(rpc_scratch).map_err(|_| libc::EIO)?;
                self.cache
                    .write()
                    .unwrap()
                    .insert_attr(ino, fetched, Instant::now());
                fetched
            };

            let value = if name == VIRTUAL_XATTR_CRTIME_NS {
                let ns: i128 = (attr.crtime_sec as i128) * 1_000_000_000 + (attr.crtime_nsec as i128);
                ns.to_string()
            } else {
                format!("0x{:x}", attr.flags)
            };
            let val_bytes = value.as_bytes();
            if gx_in.size == 0 {
                push_pod(
                    resp_buf,
                    &FuseGetxattrOut {
                        size: val_bytes.len() as u32,
                        padding: 0,
                    },
                );
            } else {
                if val_bytes.len() > gx_in.size as usize {
                    return Err(libc::ERANGE);
                }
                resp_buf.extend_from_slice(val_bytes);
            }
            return Ok(());
        }

        self.flush_pending_writes_for_inode(ino).await?;
        let req = GetxattrReq {
            vol_id,
            rel_path,
            name: name.to_string(),
            max_size: gx_in.size,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        if let Err(e) = self
            .call_rpc(self.pool.meta_conn(), Opcode::Getxattr, 0, &req, rpc_scratch)
            .await
        {
            if let Some(bit) = linux_xattr_bit {
                if e == libc::ENODATA || e == libc::EOPNOTSUPP {
                    self.record_neg_linux_xattr(ino, bit);
                }
            }
            return Err(e);
        }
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

        self.flush_pending_writes_for_inode(ino).await?;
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
        let (vol_id, rel_path) = self.resolve_volume_path(ino)?;
        self.check_vol_writable(vol_id)?;

        let sx_in = read_pod::<FuseSetxattrInCompat>(body)?;
        let rest = &body[size_of::<FuseSetxattrInCompat>()..];
        let (name, val_bytes) = parse_cstr(rest)?;
        if is_virtual_apple_xattr(name) {
            return Err(libc::EOPNOTSUPP);
        }
        let val_len = sx_in.size as usize;
        if val_bytes.len() < val_len {
            return Err(libc::EINVAL);
        }
        let value = val_bytes[..val_len].to_vec();
        let proto_flags = linux_to_proto_xattr_flags(sx_in.flags as i32)?;
        self.flush_pending_writes_for_inode(ino).await?;

        let req = SetxattrReq {
            vol_id,
            rel_path,
            name: name.to_string(),
            value,
            flags: proto_flags,
        }
        .encode()
        .map_err(|_| libc::EINVAL)?;

        if let Some(bit) = linux_kernel_xattr_bit(name) {
            self.clear_neg_linux_xattr(ino, bit);
        }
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
        let (vol_id, rel_path) = self.resolve_volume_path(ino)?;
        self.check_vol_writable(vol_id)?;
        let (name, _) = parse_cstr(body)?;
        if is_virtual_apple_xattr(name) {
            return Err(libc::EOPNOTSUPP);
        }
        self.flush_pending_writes_for_inode(ino).await?;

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
        if let Some(bit) = linux_kernel_xattr_bit(name) {
            self.record_neg_linux_xattr(ino, bit);
        }
        self.cache.write().unwrap().invalidate_inode(ino);
        Ok(())
    }

    #[inline]
    fn mark_new_inode_no_linux_xattrs(&self, ino: u64) {
        let mut neg = self.linux_xattr_neg_cache.lock().unwrap();
        if neg.len() >= MAX_LINUX_XATTR_NEG_CACHE && !neg.contains_key(&ino) {
            neg.clear();
        }
        neg.insert(ino, LINUX_KERNEL_XATTR_ALL_MASK);
    }

    #[inline]
    fn has_neg_linux_xattr(&self, ino: u64, bit: u8) -> bool {
        self.linux_xattr_neg_cache
            .lock()
            .unwrap()
            .get(&ino)
            .is_some_and(|mask| (mask & bit) != 0)
    }

    #[inline]
    fn record_neg_linux_xattr(&self, ino: u64, bit: u8) {
        let mut neg = self.linux_xattr_neg_cache.lock().unwrap();
        if neg.len() >= MAX_LINUX_XATTR_NEG_CACHE && !neg.contains_key(&ino) {
            neg.clear();
        }
        *neg.entry(ino).or_insert(0) |= bit;
    }

    #[inline]
    fn clear_neg_linux_xattr(&self, ino: u64, bit: u8) {
        let mut neg = self.linux_xattr_neg_cache.lock().unwrap();
        if let Some(mask) = neg.get_mut(&ino) {
            *mask &= !bit;
            if *mask == 0 {
                neg.remove(&ino);
            }
        }
    }

    #[inline]
    fn forget_linux_xattr_neg(&self, inos: &[u64]) {
        let mut neg = self.linux_xattr_neg_cache.lock().unwrap();
        for ino in inos {
            neg.remove(ino);
        }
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
        call_conn(conn, opcode, aux, payload_slices, out_buf).await
    }

    /// Drops cached attributes of `ino` without taking the write lock when nothing is cached
    /// (the common case during streaming writes), while always bumping `attr_version`.
    #[inline]
    fn invalidate_attr_if_cached(&self, ino: u64) {
        let cached = {
            let cache = self.cache.read().unwrap();
            cache.bump_attr_version();
            cache.has_attr(ino)
        };
        if cached {
            self.cache.write().unwrap().invalidate_inode(ino);
        }
    }

    /// Marks `ino` stale and bumps its remembered size for write-behind `SETATTR`, taking the
    /// write lock only when needed, while always bumping `attr_version`.
    #[inline]
    fn record_write_attr_update(&self, ino: u64, end_offset: u64) {
        let needs = {
            let cache = self.cache.read().unwrap();
            cache.bump_attr_version();
            cache.needs_write_update(ino, end_offset)
        };
        if needs {
            self.cache.write().unwrap().record_write_size(ino, end_offset);
        }
    }
}

/// Read-only virtual xattrs synthesized on the host from `StatAttr`.
#[inline]
fn is_virtual_apple_xattr(name: &str) -> bool {
    matches!(name, VIRTUAL_XATTR_CRTIME_NS | VIRTUAL_XATTR_BSD_FLAGS)
}

const MAX_LINUX_XATTR_NEG_CACHE: usize = 16_384;
const LINUX_KERNEL_XATTR_ALL_MASK: u8 = 0b0011_1111;

/// Maps Linux-only kernel/VFS xattrs probed automatically on writes (`security.capability`),
/// `ls -l`/`cp` (`security.selinux`, `system.posix_acl_*`) to a compact per-inode bitmask bit.
#[inline]
fn linux_kernel_xattr_bit(name: &str) -> Option<u8> {
    match name {
        "security.capability" => Some(1 << 0),
        "security.selinux" => Some(1 << 1),
        "security.ima" => Some(1 << 2),
        "security.evm" => Some(1 << 3),
        "system.posix_acl_access" => Some(1 << 4),
        "system.posix_acl_default" => Some(1 << 5),
        _ => None,
    }
}

/// Issues one multiplexed RPC on `conn` and maps every failure to a Linux errno.
async fn call_conn(
    conn: &PooledConn,
    opcode: Opcode,
    aux: i32,
    payload_slices: &[&[u8]],
    out_buf: &mut Vec<u8>,
) -> Result<(), i32> {
    conn.call_vectored_into(opcode, aux, payload_slices, out_buf)
        .await
        .map_err(rpc_err_to_errno)
}

/// Offset-ordered concurrency gate for bulk (`>= 64 KiB`) I/O.
///
/// With many `/dev/fuse` worker tasks spawning per-request Tokio tasks, sequential kernel reads
/// and writes can race and arrive out of offset order at the guest, breaking macOS XNU sequential
/// readahead and fragmenting APFS extents on QD=1 `usb-storage` BOT disks. This gate bounds
/// concurrent bulk ops to `limit` and dispatches the lowest waiting `offset` first (`pop_first`),
/// keeping ascending sequential streams strictly ordered without ever starving a slightly late
/// lower offset. Cancel-safe.
struct OrderedBulkGate {
    limit: usize,
    state: Mutex<BulkGateState>,
}

struct BulkGateState {
    inflight: usize,
    next_seq: u64,
    waiters: std::collections::BTreeMap<
        (u64, u64),
        (tokio::sync::oneshot::Sender<()>, Arc<AtomicBool>),
    >,
}

struct BulkGatePermit {
    gate: Arc<OrderedBulkGate>,
}

impl Drop for BulkGatePermit {
    fn drop(&mut self) {
        self.gate.release_one();
    }
}

impl OrderedBulkGate {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: limit.max(1),
            state: Mutex::new(BulkGateState {
                inflight: 0,
                next_seq: 0,
                waiters: std::collections::BTreeMap::new(),
            }),
        })
    }

    async fn acquire(self: &Arc<Self>, offset: u64, _len: u64) -> BulkGatePermit {
        let maybe_wait = {
            let mut st = self.state.lock().unwrap();
            if st.inflight < self.limit && st.waiters.is_empty() {
                st.inflight += 1;
                None
            } else {
                let seq = st.next_seq;
                st.next_seq = st.next_seq.wrapping_add(1);
                let key = (offset, seq);
                let (tx, rx) = tokio::sync::oneshot::channel();
                let granted = Arc::new(AtomicBool::new(false));
                st.waiters.insert(key, (tx, Arc::clone(&granted)));
                Some((key, rx, granted))
            }
        };

        if let Some((key, rx, granted)) = maybe_wait {
            struct CancelGuard {
                gate: Arc<OrderedBulkGate>,
                key: (u64, u64),
                granted: Arc<AtomicBool>,
                disarmed: bool,
            }
            impl Drop for CancelGuard {
                fn drop(&mut self) {
                    if !self.disarmed {
                        let mut st = self.gate.state.lock().unwrap();
                        if st.waiters.remove(&self.key).is_none()
                            && self.granted.load(Ordering::Acquire)
                        {
                            // A slot was genuinely handed off to us before cancellation; pass it on.
                            OrderedBulkGate::release_locked(&mut st);
                        }
                    }
                }
            }

            let mut guard = CancelGuard {
                gate: Arc::clone(self),
                key,
                granted,
                disarmed: false,
            };
            let _ = rx.await;
            guard.disarmed = true;
        }

        BulkGatePermit {
            gate: Arc::clone(self),
        }
    }

    fn release_one(&self) {
        let mut st = self.state.lock().unwrap();
        Self::release_locked(&mut st);
    }

    fn release_locked(st: &mut BulkGateState) {
        while let Some((_, (tx, granted))) = st.waiters.pop_first() {
            if tx.send(()).is_ok() {
                granted.store(true, Ordering::Release);
                return;
            }
            // Waiter dropped its receiver before receiving; `granted` stays `false`, so its
            // `CancelGuard::drop` will not double-release. Try the next waiter.
        }
        st.inflight = st.inflight.saturating_sub(1);
    }
}

/// Reads an optional bulk-I/O concurrency limit override (clamped to `1..=64`).
fn bulk_io_qd(env_key: &str, default: usize) -> usize {
    std::env::var(env_key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 64))
        .unwrap_or(default)
}

/// Host-RAM sequential read prefetch cache (`ANYMACFS_FUSE_PREFETCH=0` disables it).
fn read_prefetch_enabled_from_env() -> bool {
    !matches!(
        std::env::var("ANYMACFS_FUSE_PREFETCH")
            .as_deref()
            .map(str::trim),
        Ok("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

/// Speculative sibling subdirectory lookahead (`ANYMACFS_DIR_PREFETCH=0` disables it).
fn dir_prefetch_enabled_from_env() -> bool {
    !matches!(
        std::env::var("ANYMACFS_DIR_PREFETCH")
            .as_deref()
            .map(str::trim),
        Ok("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

/// Bounded host-RAM small-write buffer + `OP_WRITE_CLOSE` (`ANYMACFS_SMALL_WRITE_BUF=0` disables it).
fn small_write_buf_enabled_from_env() -> bool {
    !matches!(
        std::env::var("ANYMACFS_SMALL_WRITE_BUF")
            .as_deref()
            .map(str::trim),
        Ok("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

fn deferred_create_enabled_from_env() -> bool {
    !matches!(
        std::env::var("ANYMACFS_DEFERRED_CREATE")
            .as_deref()
            .map(str::trim),
        Ok("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

fn deferred_unlink_enabled_from_env() -> bool {
    !matches!(
        std::env::var("ANYMACFS_DEFERRED_UNLINK")
            .as_deref()
            .map(str::trim),
        Ok("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

#[inline]
fn wall_clock_now() -> (i64, u32) {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

/// Bytes requested from the guest per directory batch (the agent caps it at 16 MiB).
/// 1 MiB holds ~7,000 entries, so a 5,000-file directory is fetched in a single RPC.
const DIR_PREFETCH_BYTES: u32 = 1024 * 1024;

/// Upper bound of names remembered per in-progress directory listing.
const MAX_TRACKED_LISTING_NAMES: usize = 262_144;

/// Kernel directory-listing cache (`FOPEN_CACHE_DIR`); disable with `ANYMACFS_FUSE_DIR_CACHE=0`.
fn dir_cache_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("ANYMACFS_FUSE_DIR_CACHE").as_deref(),
            Ok("0" | "false" | "off" | "no")
        )
    })
}

/// Reads the kernel's `fs.fuse.max_pages_limit` (default 256 pages = 1 MiB per request).
pub(crate) fn kernel_max_pages_limit() -> u32 {
    std::fs::read_to_string("/proc/sys/fs/fuse/max_pages_limit")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(256)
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
    use anymacfs_proto::{read_frame, write_frame, FrameHeader};
    use tokio::io::AsyncWriteExt;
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
                            Opcode::WriteClose => {
                                let wch = WriteCloseHeader::decode(&payload).unwrap();
                                let data = &payload[WriteCloseHeader::ENCODED_LEN..];
                                let written = if (wch.flags & WRITE_CLOSE_HAS_DATA) != 0 {
                                    data.len() as u32
                                } else {
                                    0
                                };
                                let bytes =
                                    anymacfs_proto::fs::WriteCloseResp { written }.encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
                            }
                            Opcode::BatchRelease => {
                                let req = BatchReleaseReq::decode(&payload).unwrap();
                                let bytes = anymacfs_proto::fs::BatchReleaseResp {
                                    closed: req.handles.len() as u16,
                                    first_errno: 0,
                                }
                                .encode();
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    bytes.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &bytes).await.unwrap();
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
            (FUSE_COPY_FILE_RANGE, as_bytes(&FuseCopyFileRangeIn::default()).to_vec()),
            (FUSE_COPY_FILE_RANGE_64, as_bytes(&FuseCopyFileRangeIn::default()).to_vec()),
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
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
        fs.insert_open_file(
            777,
            OpenFile::new(
                1,
                FUSE_ROOT_ID,
                777,
                false,
                false,
                None,
                true,
                Arc::clone(&fs.active_prefetch_buffers),
                Arc::clone(&fs.prefetch_buf_pool),
            ),
        );
        fs.open_dirs.lock().unwrap().insert(
            777,
            OpenDir {
                vol_id: 1,
                ino: FUSE_ROOT_ID,
                guest_dh: 777,
                token: 0,
                names: HashSet::new(),
                next_guest_off: 0,
                contiguous: true,
                eof_fuse_off: None,
                prefetch: None,
                needs_guest_release: true,
            },
        );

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
        assert!(fs.open_files.get(777).is_some());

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
        assert!(fs.open_files.get(777).is_none());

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

    #[tokio::test]
    async fn flush_surfaces_deferred_write_error_once_and_xattr_short_circuits_linux_probes() {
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
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
            },
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Inject a handle with a deferred write error; first FLUSH returns it, second returns Ok.
        let fh_entry = OpenFile::new(
            1,
            FUSE_ROOT_ID,
            999,
            false,
            false,
            None,
            true,
            Arc::clone(&fs.active_prefetch_buffers),
            Arc::clone(&fs.prefetch_buf_pool),
        );
        fh_entry.write_err.store(libc::ENOSPC, Ordering::Release);
        fs.insert_open_file(999, fh_entry);

        let mut hdr = FuseInHeader::default();
        hdr.opcode = FUSE_FLUSH;
        hdr.nodeid = FUSE_ROOT_ID;
        let fl_body = as_bytes(&FuseFlushIn {
            fh: 999,
            unused: 0,
            padding: 0,
            lock_owner: 0,
        });
        assert!(matches!(
            fs.dispatch(&hdr, fl_body, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::ENOSPC
        ));
        assert!(matches!(
            fs.dispatch(&hdr, fl_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));

        // Pre-existing on-disk inodes probe the guest for Linux system xattrs instead of
        // masking persisted attributes across mounts.
        hdr.opcode = FUSE_GETXATTR;
        let gx_hdr = FuseGetxattrIn { size: 0, padding: 0 };
        let cap_body = [as_bytes(&gx_hdr), b"security.capability\0"].concat();
        assert!(matches!(
            fs.dispatch(&hdr, &cap_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let cap_out = read_pod::<FuseGetxattrOut>(&resp).unwrap();
        assert_eq!(cap_out.size, 3);

        // Once an inode is negatively cached (e.g. newly created or after guest ENODATA),
        // subsequent security.capability probes short-circuit locally (cache hit, 0 RPC).
        fs.mark_new_inode_no_linux_xattrs(FUSE_ROOT_ID);
        let hits_before = counters.snapshot().cache_hits;
        assert!(matches!(
            fs.dispatch(&hdr, &cap_body, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));
        assert_eq!(counters.snapshot().cache_hits, hits_before + 1);

        // User xattrs still forward to the guest agent normally.
        let user_body = [as_bytes(&gx_hdr), b"user.custom\0"].concat();
        assert!(matches!(
            fs.dispatch(&hdr, &user_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let out = read_pod::<FuseGetxattrOut>(&resp).unwrap();
        assert_eq!(out.size, 3);
    }

    #[tokio::test]
    async fn init_negotiation_tunes_concurrency_and_honours_max_pages_limit() {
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
                worker_count: 0,
                fast_disk_bus: false,
                initial_ro_vol_ids: HashSet::new(),
            },
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut init_in = FuseInitIn::default();
        init_in.major = FUSE_KERNEL_VERSION;
        init_in.minor = 40;
        init_in.max_readahead = 8 * 1024 * 1024;
        init_in.flags = FUSE_ASYNC_READ
            | FUSE_ASYNC_DIO
            | FUSE_WRITEBACK_CACHE
            | FUSE_PARALLEL_DIROPS
            | FUSE_DO_READDIRPLUS
            | FUSE_READDIRPLUS_AUTO
            | FUSE_MAX_PAGES;

        // Default kernel limit (256 pages = 1 MiB)
        let (out_256, caps_256) = fs.negotiate_init_with_limit(&init_in, 256).unwrap();
        assert_eq!(out_256.max_pages, 256);
        assert_eq!(out_256.max_write, 1024 * 1024);
        assert_eq!(out_256.max_readahead, FUSE_MAX_READAHEAD);
        assert_eq!(out_256.max_background, FUSE_MAX_BACKGROUND);
        assert_eq!(out_256.congestion_threshold, FUSE_CONGESTION_THRESHOLD);
        assert!(caps_256.writeback_cache && caps_256.async_read && caps_256.parallel_dirops);
        assert_ne!(out_256.flags & FUSE_ASYNC_DIO, 0);

        // Raised kernel limit (1024 pages = 4 MiB)
        let (out_1024, _) = fs.negotiate_init_with_limit(&init_in, 1024).unwrap();
        assert_eq!(out_1024.max_pages, 1024);
        assert_eq!(out_1024.max_write, 4 * 1024 * 1024);
    }

    #[tokio::test]
    async fn ordered_bulk_gate_dispatches_lowest_offset_first_and_is_cancel_safe() {
        let gate = OrderedBulkGate::new(1);
        let first = gate.acquire(0, 128 * 1024).await;

        let order = Arc::new(Mutex::new(Vec::<u64>::new()));
        let mut handles = Vec::new();
        // Queue out-of-order offsets while the single slot is held.
        for off in [512 * 1024, 128 * 1024, 384 * 1024, 256 * 1024] {
            let g = Arc::clone(&gate);
            let ord = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                let _p = g.acquire(off, 128 * 1024).await;
                ord.lock().unwrap().push(off);
            }));
        }

        // Also queue a waiter and cancel it before release to verify no slot leak.
        let cancelled = {
            let g = Arc::clone(&gate);
            tokio::spawn(async move {
                let _p = g.acquire(64 * 1024, 128 * 1024).await;
            })
        };
        tokio::task::yield_now().await;
        // Wait until all 5 waiters are registered.
        while gate.state.lock().unwrap().waiters.len() < 5 {
            tokio::task::yield_now().await;
        }
        cancelled.abort();
        let _ = cancelled.await;

        // Release the initial slot; all remaining waiters must execute strictly in ascending order.
        drop(first);
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            vec![128 * 1024, 256 * 1024, 384 * 1024, 512 * 1024]
        );
        assert_eq!(gate.state.lock().unwrap().inflight, 0);
        assert!(gate.state.lock().unwrap().waiters.is_empty());

        // Gate remains reusable after cancellation and drain.
        let _again = gate.acquire(1024 * 1024, 128 * 1024).await;
        assert_eq!(gate.state.lock().unwrap().inflight, 1);
    }

    #[tokio::test]
    async fn bus_aware_bulk_gate_and_readahead_distinguish_fast_and_usb_bot() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let pool = Arc::new(pool);

        // USB BOT fallback (`fast_disk_bus = false`): QD=1 ordered gate, 2 MiB readahead.
        let usb_fs = AnymacFs::new(
            Arc::clone(&pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(usb_fs.bulk_gate_limits(), (1, 1));
        let mut init_in = FuseInitIn::default();
        init_in.major = FUSE_KERNEL_VERSION;
        init_in.minor = FUSE_KERNEL_MINOR_VERSION;
        init_in.max_readahead = 8 * 1024 * 1024;
        init_in.flags = FUSE_ASYNC_READ | FUSE_MAX_PAGES | FUSE_WRITEBACK_CACHE;
        let (usb_out, usb_caps) = usb_fs.negotiate_init_with_limit(&init_in, 256).unwrap();
        assert_eq!(usb_out.max_readahead, FUSE_MAX_READAHEAD);
        assert_eq!(usb_caps.max_readahead, 2 * 1024 * 1024);

        // Multi-queue fast bus (`virtio-blk`/`nvme`): QD=8 read / QD=8 sharded write, 2 MiB readahead.
        let fast_cfg = FuseMountConfig::default().with_fast_disk_bus(true);
        let fast_fs = AnymacFs::new(
            pool,
            fast_cfg,
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(fast_fs.bulk_gate_limits(), (8, 8));
        let (fast_out, fast_caps) = fast_fs.negotiate_init_with_limit(&init_in, 256).unwrap();
        assert_eq!(fast_out.max_readahead, FUSE_MAX_READAHEAD_FAST);
        assert_eq!(fast_caps.max_readahead, 2 * 1024 * 1024);
    }

    #[tokio::test]
    async fn read_prefetch_hits_eof_invalidates_on_write_truncate_fallocate_and_skips_odirect() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let orig: Vec<u8> = (0..(2 * 1024 * 1024 + 32 * 1024))
            .map(|i| ((i / 4096) ^ (i & 0xff)) as u8)
            .collect();
        agent.seed("seq.bin", &orig);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        // Lookup seq.bin to populate inode + cached file size.
        let reply = fs
            .dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"seq.bin\0", &mut resp, &mut scratch)
            .await;
        assert!(matches!(reply, FuseReply::Ok));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        // Open buffered handle.
        let open_in = FuseOpenIn {
            flags: libc::O_RDWR as u32,
            open_flags: 0,
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPEN, ino, 2), as_bytes(&open_in), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        // Read 17 consecutive 128 KiB chunks (2 MiB + 32 KiB) + trailing EOF probe sequentially.
        // Without prefetch: 18 Opcode::Read RPCs. With 1 MiB stripe-aligned prefetch + proactive
        // N+1 read-ahead: 1 (0..128K) + 1 (128K..1M) + 1 (1M..2M) + 1 (2M..2M+32K w/ EOF) = 4 RPCs!
        agent.reset_counts();
        let mut collected = Vec::new();
        let mut off = 0u64;
        for seq in 0..18u64 {
            let rd = FuseReadIn {
                fh,
                offset: off,
                size: 128 * 1024,
                ..Default::default()
            };
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_READ, ino, 10 + seq), as_bytes(&rd), &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
            if resp.is_empty() {
                break;
            }
            collected.extend_from_slice(&resp);
            off += resp.len() as u64;
        }
        assert_eq!(collected, orig);
        assert!(
            agent.count(Opcode::Read) <= 5,
            "17 sequential 128 KiB reads + EOF probe must coalesce into <= 5 guest Read RPCs (got {})",
            agent.count(Opcode::Read)
        );
        assert!(counters.snapshot().cache_hits >= 13);

        // Re-arm prefetch at [128K..1152K], then overwrite at 256K -> must invalidate immediately.
        let rd0 = FuseReadIn { fh, offset: 0, size: 128 * 1024, ..Default::default() };
        let rd1 = FuseReadIn { fh, offset: 128 * 1024, size: 128 * 1024, ..Default::default() };
        assert!(matches!(fs.dispatch(&make_hdr(FUSE_READ, ino, 40), as_bytes(&rd0), &mut resp, &mut scratch).await, FuseReply::Ok));
        assert!(matches!(fs.dispatch(&make_hdr(FUSE_READ, ino, 41), as_bytes(&rd1), &mut resp, &mut scratch).await, FuseReply::Ok));

        let patch = vec![0xEEu8; 4096];
        let mut wr_body = Vec::with_capacity(size_of::<FuseWriteIn>() + patch.len());
        push_pod(
            &mut wr_body,
            &FuseWriteIn {
                fh,
                offset: 256 * 1024,
                size: patch.len() as u32,
                ..Default::default()
            },
        );
        wr_body.extend_from_slice(&patch);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, ino, 42), &wr_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let rd_patch = FuseReadIn { fh, offset: 256 * 1024, size: 4096, ..Default::default() };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READ, ino, 43), as_bytes(&rd_patch), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp, patch, "write must invalidate read prefetch buffer");

        // Re-arm prefetch, then truncate via FUSE_SETATTR(FATTR_SIZE) -> must invalidate!
        assert!(matches!(fs.dispatch(&make_hdr(FUSE_READ, ino, 50), as_bytes(&rd0), &mut resp, &mut scratch).await, FuseReply::Ok));
        assert!(matches!(fs.dispatch(&make_hdr(FUSE_READ, ino, 51), as_bytes(&rd1), &mut resp, &mut scratch).await, FuseReply::Ok));
        let sa = FuseSetattrIn {
            valid: FATTR_SIZE | FATTR_FH,
            fh,
            size: 192 * 1024,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_SETATTR, ino, 52), as_bytes(&sa), &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let rd_post_trunc = FuseReadIn { fh, offset: 128 * 1024, size: 128 * 1024, ..Default::default() };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READ, ino, 53), as_bytes(&rd_post_trunc), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.len(), 64 * 1024, "truncate must invalidate cached prefetch tail");

        // Re-arm prefetch, then grow via FUSE_FALLOCATE -> must invalidate!
        let fa = FuseFallocateIn {
            fh,
            offset: 192 * 1024,
            length: 256 * 1024,
            mode: 0,
            padding: 0,
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_FALLOCATE, ino, 60), as_bytes(&fa), &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let rd_post_falloc = FuseReadIn { fh, offset: 192 * 1024, size: 64 * 1024, ..Default::default() };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READ, ino, 61), as_bytes(&rd_post_falloc), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp, vec![0u8; 64 * 1024], "fallocate must invalidate prefetch EOF");

        // Release frees the prefetch slot immediately (and drains any in-flight bg prefetch).
        let rel = FuseReleaseIn { fh, ..Default::default() };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RELEASE, ino, 70), as_bytes(&rel), &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(fs.active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        assert_eq!(fs.active_prefetch_buffers.load(Ordering::Relaxed), 0);
        assert!(
            fs.prefetch_buf_pool.pooled_len() >= 1,
            "released prefetch buffers must be recycled into PrefetchBufPool"
        );

        // O_DIRECT handle must NEVER prefetch.
        let direct_open = FuseOpenIn {
            flags: (libc::O_RDONLY | libc::O_DIRECT) as u32,
            open_flags: 0,
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPEN, ino, 80), as_bytes(&direct_open), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dfh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        agent.reset_counts();
        for i in 0..3u64 {
            let rd = FuseReadIn {
                fh: dfh,
                offset: i * 128 * 1024,
                size: 128 * 1024,
                ..Default::default()
            };
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_READ, ino, 81 + i), as_bytes(&rd), &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
        }
        assert_eq!(agent.count(Opcode::Read), 3, "O_DIRECT reads must never use prefetch");
        assert_eq!(fs.active_prefetch_buffers.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn copy_file_range_clone_partial_and_prefetch_invalidation() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let src_data: Vec<u8> = (0..(2 * 1024 * 1024 + 4096))
            .map(|i| ((i * 13) ^ (i >> 8)) as u8)
            .collect();
        agent.seed("src.bin", &src_data);
        agent.seed("dst_clone.bin", b"");
        agent.seed("dst_partial.bin", &vec![0xAAu8; 2 * 1024 * 1024]);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        // Lookup + open src, dst_clone, dst_partial.
        let lookup_open = |name: &[u8], flags: i32| -> (Vec<u8>, FuseOpenIn) {
            (
                name.to_vec(),
                FuseOpenIn {
                    flags: flags as u32,
                    open_flags: 0,
                },
            )
        };
        let (n_src, o_src) = lookup_open(b"src.bin\0", libc::O_RDONLY);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), &n_src, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let src_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPEN, src_ino, 2), as_bytes(&o_src), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let src_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        let (n_clone, o_rw) = lookup_open(b"dst_clone.bin\0", libc::O_RDWR);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 3), &n_clone, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let clone_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let old_guest_ino = agent.guest_ino_of("dst_clone.bin").unwrap();
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPEN, clone_ino, 4), as_bytes(&o_rw), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let clone_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        // 1. Whole-file clone via FUSE_COPY_FILE_RANGE (47) updates guest_ino and attr cache.
        let cfr_clone = FuseCopyFileRangeIn {
            fh_in: src_fh,
            off_in: 0,
            nodeid_out: clone_ino,
            fh_out: clone_fh,
            off_out: 0,
            len: src_data.len() as u64,
            flags: 0,
        };
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_COPY_FILE_RANGE, src_ino, 5),
                as_bytes(&cfr_clone),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let wr_out = read_pod::<FuseWriteOut>(&resp).unwrap();
        assert_eq!(wr_out.size as usize, src_data.len());
        assert_eq!(agent.file_data("dst_clone.bin").unwrap(), src_data);
        let new_guest_ino = agent.guest_ino_of("dst_clone.bin").unwrap();
        assert_ne!(new_guest_ino, old_guest_ino, "clone fast-path replaces guest_ino");
        // Verify InodeTable updated guest_ino so lookup with new_guest_ino coalesces to clone_ino.
        let (coalesced, _) = fs
            .inodes
            .write()
            .unwrap()
            .lookup_or_insert_with_guest(1, "dst_clone_hardlink_probe.bin", new_guest_ino, false);
        assert_eq!(coalesced, clone_ino);
        // Cached dst_attr reflects cloned size immediately.
        assert_eq!(
            fs.cache
                .read()
                .unwrap()
                .get_attr(clone_ino, Instant::now())
                .unwrap()
                .size as usize,
            src_data.len()
        );

        // 2. Arm read prefetch on dst_partial.bin, then partial FUSE_COPY_FILE_RANGE_64 (53)
        // must invalidate prefetch so subsequent read sees freshly copied bytes.
        let (n_part, o_part) = lookup_open(b"dst_partial.bin\0", libc::O_RDWR);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 6), &n_part, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let part_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPEN, part_ino, 7), as_bytes(&o_part), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let part_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        let rd0 = FuseReadIn { fh: part_fh, offset: 0, size: 128 * 1024, ..Default::default() };
        let rd1 = FuseReadIn { fh: part_fh, offset: 128 * 1024, size: 128 * 1024, ..Default::default() };
        assert!(matches!(fs.dispatch(&make_hdr(FUSE_READ, part_ino, 8), as_bytes(&rd0), &mut resp, &mut scratch).await, FuseReply::Ok));
        assert!(matches!(fs.dispatch(&make_hdr(FUSE_READ, part_ino, 9), as_bytes(&rd1), &mut resp, &mut scratch).await, FuseReply::Ok));
        assert_eq!(fs.active_tasks.wait_idle(Duration::from_secs(2)).await, 0);

        let cfr_part = FuseCopyFileRangeIn {
            fh_in: src_fh,
            off_in: 12_345,
            nodeid_out: part_ino,
            fh_out: part_fh,
            off_out: 256 * 1024,
            len: 64 * 1024,
            flags: 0,
        };
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_COPY_FILE_RANGE_64, src_ino, 10),
                as_bytes(&cfr_part),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let out64 = read_pod::<FuseCopyFileRangeOut>(&resp).unwrap();
        assert_eq!(out64.bytes_copied, 64 * 1024);

        let rd_check = FuseReadIn { fh: part_fh, offset: 256 * 1024, size: 64 * 1024, ..Default::default() };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READ, part_ino, 11), as_bytes(&rd_check), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(
            resp.as_slice(),
            &src_data[12_345..12_345 + 64 * 1024],
            "copy_file_range must invalidate destination read prefetch"
        );
    }

    #[tokio::test]
    async fn opendir_piggybacked_initial_batch_serves_small_dir_with_zero_readdirplus_rpcs() {
        let agent = crate::fuse::mock_agent::spawn().await;
        for i in 0..32 {
            agent.seed(&format!("smalldir/item_{i:02}.txt"), b"x");
        }
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let mut hdr = FuseInHeader::default();
        hdr.opcode = FUSE_LOOKUP;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, b"smalldir\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let dir_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        agent.reset_counts();
        hdr.opcode = FUSE_OPENDIR;
        hdr.nodeid = dir_ino;
        assert!(matches!(
            fs.dispatch(&hdr, &[], &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let dh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        // Read all entries in small 4 KiB kernel-sized chunks until empty EOF.
        let mut off = 0u64;
        let mut total_bytes = 0usize;
        for _ in 0..32 {
            hdr.opcode = FUSE_READDIRPLUS;
            let rd = FuseReadIn {
                fh: dh,
                offset: off,
                size: 4096,
                ..Default::default()
            };
            assert!(matches!(
                fs.dispatch(&hdr, as_bytes(&rd), &mut resp, &mut scratch).await,
                FuseReply::Ok
            ));
            if resp.is_empty() {
                break;
            }
            total_bytes += resp.len();
            // Advance offset to the last dirent's `off`.
            let mut pos = 0usize;
            while pos + size_of::<FuseDirentplus>() <= resp.len() {
                let dp = read_pod::<FuseDirentplus>(&resp[pos..]).unwrap();
                off = dp.dirent.off;
                pos += direntplus_wire_size(dp.dirent.namelen as usize);
            }
        }
        assert!(total_bytes > 0);
        assert_eq!(agent.count(Opcode::Opendir), 1);
        assert_eq!(
            agent.count(Opcode::Readdirplus),
            0,
            "piggybacked OP_OPENDIR initial batch must eliminate OP_READDIRPLUS RPCs for <= 256 KiB dirs"
        );
    }

    #[tokio::test]
    async fn virtual_apple_xattrs_expose_crtime_ns_and_bsd_flags_readonly() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("meta.txt", b"hello");
        agent.set_apple_meta("meta.txt", 1_710_000_123, 456_789_012, 0x8020);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let mut hdr = FuseInHeader::default();
        hdr.opcode = FUSE_LOOKUP;
        hdr.nodeid = FUSE_ROOT_ID;
        assert!(matches!(
            fs.dispatch(&hdr, b"meta.txt\0", &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        agent.reset_counts();
        hdr.opcode = FUSE_GETXATTR;
        hdr.nodeid = ino;

        // 1. Size probe + fetch for user.apple.crtime_ns (served from attr cache, 0 RPCs).
        let expected_crtime = "1710000123456789012";
        let probe_cr = [
            as_bytes(&FuseGetxattrIn { size: 0, padding: 0 }),
            b"user.apple.crtime_ns\0",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &probe_cr, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(
            read_pod::<FuseGetxattrOut>(&resp).unwrap().size as usize,
            expected_crtime.len()
        );

        let get_cr = [
            as_bytes(&FuseGetxattrIn { size: 64, padding: 0 }),
            b"user.apple.crtime_ns\0",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &get_cr, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(std::str::from_utf8(&resp).unwrap(), expected_crtime);

        // Undersized buffer returns ERANGE.
        let small_cr = [
            as_bytes(&FuseGetxattrIn { size: 4, padding: 0 }),
            b"user.apple.crtime_ns\0",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &small_cr, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::ERANGE
        ));

        // 2. Fetch user.apple.bsd_flags (hex format).
        let get_flags = [
            as_bytes(&FuseGetxattrIn { size: 32, padding: 0 }),
            b"user.apple.bsd_flags\0",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &get_flags, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(std::str::from_utf8(&resp).unwrap(), "0x8020");
        assert_eq!(agent.count(Opcode::Getxattr), 0);
        assert_eq!(agent.count(Opcode::Getattr), 0);

        // 3. Cache miss falls back to Opcode::Getattr transparently.
        fs.cache.write().unwrap().invalidate_inode(ino);
        assert!(matches!(
            fs.dispatch(&hdr, &get_flags, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(std::str::from_utf8(&resp).unwrap(), "0x8020");
        assert_eq!(agent.count(Opcode::Getattr), 1);
        assert_eq!(agent.count(Opcode::Getxattr), 0);

        // 4. Virtual xattrs are strictly read-only.
        hdr.opcode = FUSE_SETXATTR;
        let set_cr = [
            as_bytes(&FuseSetxattrInCompat { size: 1, flags: 0 }),
            b"user.apple.crtime_ns\00",
        ]
        .concat();
        assert!(matches!(
            fs.dispatch(&hdr, &set_cr, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::EOPNOTSUPP
        ));
        hdr.opcode = FUSE_REMOVEXATTR;
        assert!(matches!(
            fs.dispatch(&hdr, b"user.apple.bsd_flags\0", &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::EOPNOTSUPP
        ));
    }

    #[tokio::test]
    async fn proactive_next_stripe_prefetch_runs_in_background_and_drains_via_active_tasks() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let orig: Vec<u8> = (0..(3 * 1024 * 1024))
            .map(|i| ((i >> 10) as u8).wrapping_mul(29).wrapping_add(i as u8))
            .collect();
        agent.seed("ahead.bin", &orig);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"ahead.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, ino, 2),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDONLY as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        agent.reset_counts();
        // Two contiguous 128 KiB reads on stripe 0 arm prefetch and proactively spawn stripe 1!
        for seq in 0..2u64 {
            let rd = FuseReadIn {
                fh,
                offset: seq * 128 * 1024,
                size: 128 * 1024,
                ..Default::default()
            };
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_READ, ino, 10 + seq), as_bytes(&rd), &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
        }

        // Wait for background N+1 (stripe 1) task via ActiveTasks.
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        // Stripe 0 (0..128K + 128K..1M) + background stripe 1 (1M..2M) = 3 Read RPCs already done!
        assert_eq!(agent.count(Opcode::Read), 3);

        // Reading start of stripe 1 (1 MiB) MUST now be an immediate RAM hit (0 extra Read RPC
        // for stripe 1, while spawning stripe 2 in background).
        let hits_before = counters.snapshot().cache_hits;
        let rd_s1 = FuseReadIn {
            fh,
            offset: 1024 * 1024,
            size: 128 * 1024,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READ, ino, 20), as_bytes(&rd_s1), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), &orig[1024 * 1024..1024 * 1024 + 128 * 1024]);
        assert_eq!(
            counters.snapshot().cache_hits,
            hits_before + 1,
            "stripe 1 must be served directly from proactive N+1 background prefetch RAM"
        );
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        // Background stripe 2 (2M..3M) was also proactively fetched on stripe 1 hit!
        assert_eq!(agent.count(Opcode::Read), 4);
    }

    #[tokio::test]
    async fn round4_hot_opendir_zero_rpc_inline_fast_path_and_mutation_invalidation() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("hotdir/a.txt", b"aaa");
        agent.seed("hotdir/b.txt", b"bbb");

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"hotdir\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dir_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        agent.reset_counts();
        // Cold OPENDIR: 1 RPC, guest returns STATELESS_EOF_DH_FLAG.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, dir_ino, 2), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dh1 = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        assert_eq!(agent.count(Opcode::Opendir), 1);

        // Stateless RELEASEDIR runs inline with 0 RPCs!
        let rel1 = FuseReleaseIn {
            fh: dh1,
            ..Default::default()
        };
        assert!(matches!(
            fs.try_dispatch_inline(&make_hdr(FUSE_RELEASEDIR, dir_ino, 3), as_bytes(&rel1), &mut resp),
            Some(InlineFuseReply::Ok)
        ));
        assert_eq!(agent.count(Opcode::Releasedir), 0);

        // Hot OPENDIR hits DirSnapshotCache inline with 0 RPCs!
        assert!(matches!(
            fs.try_dispatch_inline(&make_hdr(FUSE_OPENDIR, dir_ino, 4), &[], &mut resp),
            Some(InlineFuseReply::Ok)
        ));
        let dh2 = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        assert_eq!(agent.count(Opcode::Opendir), 1);

        // READDIRPLUS hits OpenDir.prefetch inline with 0 RPCs!
        let rd = FuseReadIn {
            fh: dh2,
            offset: 0,
            size: 65536,
            ..Default::default()
        };
        assert!(matches!(
            fs.try_dispatch_inline(&make_hdr(FUSE_READDIRPLUS, dir_ino, 5), as_bytes(&rd), &mut resp),
            Some(InlineFuseReply::Ok)
        ));
        assert_eq!(agent.count(Opcode::Readdirplus), 0);
        assert!(resp.windows(5).any(|w| w == b"a.txt"));
        assert!(resp.windows(5).any(|w| w == b"b.txt"));

        // Local host-only RELEASEDIR runs inline with 0 RPCs!
        let rel2 = FuseReleaseIn {
            fh: dh2,
            ..Default::default()
        };
        assert!(matches!(
            fs.try_dispatch_inline(&make_hdr(FUSE_RELEASEDIR, dir_ino, 6), as_bytes(&rel2), &mut resp),
            Some(InlineFuseReply::Ok)
        ));
        assert_eq!(agent.count(Opcode::Releasedir), 0);

        // Mutation (CREATE) inside hotdir must invalidate DirSnapshotCache.
        let mut create_body = Vec::new();
        push_pod(
            &mut create_body,
            &FuseCreateIn {
                flags: (libc::O_CREAT | libc::O_WRONLY) as u32,
                mode: 0o644,
                umask: 0,
                open_flags: 0,
            },
        );
        create_body.extend_from_slice(b"c.txt\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, dir_ino, 7), &create_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));

        // Next inline OPENDIR must miss (returns None), and async OPENDIR sees `c.txt`!
        assert!(fs
            .try_dispatch_inline(&make_hdr(FUSE_OPENDIR, dir_ino, 8), &[], &mut resp)
            .is_none());
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, dir_ino, 8), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.count(Opcode::Opendir), 2);
        let dh3 = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        let rd3 = FuseReadIn {
            fh: dh3,
            offset: 0,
            size: 65536,
            ..Default::default()
        };
        assert!(matches!(
            fs.try_dispatch_inline(&make_hdr(FUSE_READDIRPLUS, dir_ino, 9), as_bytes(&rd3), &mut resp),
            Some(InlineFuseReply::Ok)
        ));
        assert!(resp.windows(5).any(|w| w == b"c.txt"));
    }

    #[tokio::test]
    async fn round4_sibling_lookahead_prefetches_next_eight_dirs_into_snapshot_cache() {
        let agent = crate::fuse::mock_agent::spawn().await;
        for i in 0..10 {
            agent.seed(&format!("tree/d{i:02}/f.txt"), b"x");
        }

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        // Lookup + OPENDIR + READDIRPLUS on `tree` to populate parent snapshot and child inodes.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"tree\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let tree_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, tree_ino, 2), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let tree_dh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        let rd = FuseReadIn {
            fh: tree_dh,
            offset: 0,
            size: 65536,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READDIRPLUS, tree_ino, 3), as_bytes(&rd), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));

        let mut child_inos = Vec::new();
        for i in 0..10 {
            let rel = format!("tree/d{i:02}");
            child_inos.push(fs.inodes.read().unwrap().ino_for_path(1, &rel).unwrap());
        }

        agent.reset_counts();
        // Open d00 (1st child) -> no lookahead yet.
        // Open d00 (1st child; parent has 10 >= 4 entries) -> triggers 1 OP_BATCH_OPENDIR for d01..=d09!
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, child_inos[0], 10), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::Opendir), 1);
        assert_eq!(
            agent.count(Opcode::BatchOpendir),
            1,
            "all remaining 9 siblings must be prefetched in 1 OP_BATCH_OPENDIR RPC"
        );

        // Now d01..=d09 must ALL hit DirSnapshotCache inline with 0 additional RPCs!
        for (idx, &c_ino) in child_inos.iter().enumerate().skip(1) {
            assert!(
                matches!(
                    fs.try_dispatch_inline(&make_hdr(FUSE_OPENDIR, c_ino, 20 + idx as u64), &[], &mut resp),
                    Some(InlineFuseReply::Ok)
                ),
                "sibling d{idx:02} must hit DirSnapshotCache inline"
            );
        }
        assert_eq!(agent.count(Opcode::Opendir), 1);
        assert_eq!(agent.count(Opcode::BatchOpendir), 1);
        assert_eq!(agent.count(Opcode::Releasedir), 0);
    }

    #[tokio::test]
    async fn round4_multi_stripe_n_plus_4_prefetch_and_inline_zero_copy_slice() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let orig: Vec<u8> = (0..(7 * 1024 * 1024))
            .map(|i| ((i >> 12) as u8).wrapping_mul(13).wrapping_add(i as u8))
            .collect();
        agent.seed("multi.bin", &orig);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"multi.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, ino, 2),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDONLY as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        agent.reset_counts();
        // Arm stripe 0 (0..128K + 128K..1M) -> spawns background stripe 1 (depth=1).
        for seq in 0..2u64 {
            let rd = FuseReadIn {
                fh,
                offset: seq * 128 * 1024,
                size: 128 * 1024,
                ..Default::default()
            };
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_READ, ino, 10 + seq), as_bytes(&rd), &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
        }
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::Read), 3);

        // Now completed_stripes == 2. Reading stripe 1 via inline fast-path returns zero-copy
        // Slice AND spawns stripes 2, 3, 4, 5 (N+1..=N+4)!
        let rd_s1 = FuseReadIn {
            fh,
            offset: 1024 * 1024,
            size: 128 * 1024,
            ..Default::default()
        };
        let Some(InlineFuseReply::Slice(slice)) =
            fs.try_dispatch_inline(&make_hdr(FUSE_READ, ino, 20), as_bytes(&rd_s1), &mut resp)
        else {
            panic!("expected inline zero-copy Slice hit on stripe 1");
        };
        assert!(resp.is_empty(), "zero-copy Slice must not copy into resp_buf");
        assert_eq!(
            slice.as_slice(),
            &orig[1024 * 1024..1024 * 1024 + 128 * 1024]
        );
        drop(slice);

        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        // 3 earlier + 5 ahead stripes available in 7 MiB file (2, 3, 4, 5, 6; depth=6 clamped by EOF) = 8 Read RPCs!
        assert_eq!(agent.count(Opcode::Read), 8);

        // Stripes 2, 3, 4, 5, 6 must all be immediate inline zero-copy Slice hits with 0 new RPCs!
        for stripe in 2..=6u64 {
            let off = stripe * 1024 * 1024;
            let rd = FuseReadIn {
                fh,
                offset: off,
                size: 128 * 1024,
                ..Default::default()
            };
            let Some(InlineFuseReply::Slice(s)) = fs.try_dispatch_inline(
                &make_hdr(FUSE_READ, ino, 30 + stripe),
                as_bytes(&rd),
                &mut resp,
            ) else {
                panic!("stripe {stripe} must hit inline zero-copy prefetch");
            };
            assert_eq!(
                s.as_slice(),
                &orig[off as usize..off as usize + 128 * 1024]
            );
        }
    }

    #[tokio::test]
    async fn round4_small_write_buf_write_close_barriers_and_batch_release() {
        let agent = crate::fuse::mock_agent::spawn().await;
        for i in 0..10 {
            agent.seed(&format!("clean{i}.txt"), b"hello");
        }
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let counters = Arc::new(FuseCounters::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::clone(&counters),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        let create_file = |name: &str| {
            let mut body = Vec::new();
            push_pod(
                &mut body,
                &FuseCreateIn {
                    flags: (libc::O_CREAT | libc::O_RDWR) as u32,
                    mode: 0o644,
                    umask: 0,
                    open_flags: 0,
                },
            );
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body
        };

        // 1. Contiguous small writes + mtime setattr folded into 1 OP_WRITE_CLOSE (0 Write, 0 Setattr).
        agent.reset_counts();
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, FUSE_ROOT_ID, 1), &create_file("wc.txt"), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let fh = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap().fh;

        for (i, chunk) in [b"hello-".as_slice(), b"world!".as_slice()].iter().enumerate() {
            let mut wr = Vec::new();
            push_pod(
                &mut wr,
                &FuseWriteIn {
                    fh,
                    offset: (i * 6) as u64,
                    size: chunk.len() as u32,
                    ..Default::default()
                },
            );
            wr.extend_from_slice(chunk);
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_WRITE, ino, 2 + i as u64), &wr, &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
        }
        let sa = FuseSetattrIn {
            valid: FATTR_MTIME | FATTR_CTIME | FATTR_FH,
            fh,
            mtime: 1_750_000_123,
            mtimensec: 456,
            ctime: 1_750_000_123,
            ctimensec: 456,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_SETATTR, ino, 4), as_bytes(&sa), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.count(Opcode::Write), 0);
        assert_eq!(agent.count(Opcode::Setattr), 0);

        let rel = FuseReleaseIn {
            fh,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RELEASE, ino, 5), as_bytes(&rel), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(fs.drain_closes(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::Write), 0);
        assert_eq!(agent.count(Opcode::Setattr), 0);
        assert_eq!(
            agent.count(Opcode::WriteClose) + agent.batch_write_close_items(),
            1
        );
        assert_eq!(agent.count(Opcode::BatchWriteClose), 1);
        assert_eq!(agent.file_data("wc.txt").as_deref(), Some(b"hello-world!".as_slice()));
        assert_eq!(agent.mtime_of("wc.txt"), Some(1_750_000_123));
        assert_eq!(fs.active_write_buf_bytes.load(Ordering::Relaxed), 0);

        // 2. Read-after-write barrier flushes PendingSmallWrite before OP_READ.
        agent.reset_counts();
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, FUSE_ROOT_ID, 10), &create_file("raw.txt"), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino2 = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let fh2 = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap().fh;
        let mut wr2 = Vec::new();
        push_pod(
            &mut wr2,
            &FuseWriteIn {
                fh: fh2,
                offset: 0,
                size: 9,
                ..Default::default()
            },
        );
        wr2.extend_from_slice(b"barrier42");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, ino2, 11), &wr2, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.count(Opcode::Write), 0);
        let rd2 = FuseReadIn {
            fh: fh2,
            offset: 0,
            size: 64,
            ..Default::default()
        };
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READ, ino2, 12), as_bytes(&rd2), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), b"barrier42");
        assert_eq!(agent.count(Opcode::Write), 1);
        assert_eq!(fs.active_write_buf_bytes.load(Ordering::Relaxed), 0);

        // 3. Clean read handles coalesce via ReleaseBatcher -> OP_BATCH_RELEASE.
        agent.reset_counts();
        for i in 0..10 {
            let name = format!("clean{i}.txt\0");
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 30 + i), name.as_bytes(), &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
            let c_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_OPEN, c_ino, 50 + i),
                    as_bytes(&FuseOpenIn {
                        flags: libc::O_RDONLY as u32,
                        open_flags: 0,
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Ok
            ));
            let c_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_RELEASE, c_ino, 70 + i),
                    as_bytes(&FuseReleaseIn {
                        fh: c_fh,
                        ..Default::default()
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Ok
            ));
        }
        assert_eq!(fs.drain_closes(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::Release), 0);
        assert!(agent.count(Opcode::BatchRelease) >= 1);
        assert_eq!(agent.batch_released_handles(), 10);
    }

    #[tokio::test]
    async fn round5_bidirectional_batch_opendir_forward_and_reverse_lookahead() {
        let agent = crate::fuse::mock_agent::spawn().await;
        for i in 0..20 {
            agent.seed(&format!("fwd/d{i:02}/f.txt"), b"x");
            agent.seed(&format!("rev/d{i:02}/f.txt"), b"y");
        }
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        // Helper: lookup parent, opendir parent (populates DirSnapshotCache), lookup 20 children.
        let prep_tree = |root_name: &'static str| {
            let fs = &fs;
            async move {
                let mut r = Vec::new();
                let mut s = Vec::new();
                let cname = format!("{root_name}\0");
                assert!(matches!(
                    fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), cname.as_bytes(), &mut r, &mut s)
                        .await,
                    FuseReply::Ok
                ));
                let parent_ino = read_pod::<FuseEntryOut>(&r).unwrap().nodeid;
                assert!(matches!(
                    fs.dispatch(&make_hdr(FUSE_OPENDIR, parent_ino, 2), &[], &mut r, &mut s)
                        .await,
                    FuseReply::Ok
                ));
                let mut child_inos = Vec::with_capacity(20);
                for i in 0..20 {
                    let dn = format!("d{i:02}\0");
                    assert!(matches!(
                        fs.dispatch(&make_hdr(FUSE_LOOKUP, parent_ino, 10 + i as u64), dn.as_bytes(), &mut r, &mut s)
                            .await,
                        FuseReply::Ok
                    ));
                    child_inos.push(read_pod::<FuseEntryOut>(&r).unwrap().nodeid);
                }
                child_inos
            }
        };

        let fwd_inos = prep_tree("fwd").await;
        agent.reset_counts();

        // Forward traversal: opening d00 immediately fires 1 BatchOpendir for d01..=d16 (16 dirs).
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, fwd_inos[0], 100), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        let fwd_batches = agent.batch_opendir_batches();
        assert_eq!(fwd_batches.len(), 1);
        assert_eq!(fwd_batches[0].len(), DIR_LOOKAHEAD_BATCH);
        assert_eq!(fwd_batches[0][0], "fwd/d01");
        assert_eq!(fwd_batches[0][15], "fwd/d16");
        for idx in 1..=16 {
            assert!(
                matches!(
                    fs.try_dispatch_inline(&make_hdr(FUSE_OPENDIR, fwd_inos[idx], 200 + idx as u64), &[], &mut resp),
                    Some(InlineFuseReply::Ok)
                ),
                "forward prefetched fwd/d{idx:02} must hit DirSnapshotCache inline"
            );
        }

        // Reverse traversal (stack DFS): open d19 (initial forward wrap d00..=d15), then open d18
        // (child_idx=18 < prev=19) -> detects reverse stride and prefetches d17, d16 in reverse order!
        let rev_inos = prep_tree("rev").await;
        agent.reset_counts();
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, rev_inos[19], 300), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, rev_inos[18], 301), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        let rev_batches = agent.batch_opendir_batches();
        assert_eq!(rev_batches.len(), 2);
        assert_eq!(
            rev_batches[1],
            vec!["rev/d17".to_string(), "rev/d16".to_string()],
            "reverse traversal must prefetch remaining siblings in descending index order"
        );
        for idx in [17usize, 16] {
            assert!(
                matches!(
                    fs.try_dispatch_inline(&make_hdr(FUSE_OPENDIR, rev_inos[idx], 400 + idx as u64), &[], &mut resp),
                    Some(InlineFuseReply::Ok)
                ),
                "reverse prefetched rev/d{idx:02} must hit DirSnapshotCache inline"
            );
        }
    }

    #[tokio::test]
    async fn round5_write_close_batcher_instant_per_inode_flush_coherence() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig::default(),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        let mut create_body = Vec::new();
        push_pod(
            &mut create_body,
            &FuseCreateIn {
                flags: (libc::O_CREAT | libc::O_WRONLY) as u32,
                mode: 0o644,
                umask: 0,
                open_flags: 0,
            },
        );
        create_body.extend_from_slice(b"cohere.txt\0");

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, FUSE_ROOT_ID, 1), &create_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let fh = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap().fh;

        // O_WRONLY handle has read_prefetch == None -> prefetch_handles_by_bucket stays 0!
        assert_eq!(
            fs.prefetch_handles_by_bucket[inode_bucket(ino)].load(Ordering::Acquire),
            0
        );

        let payload = b"instant-per-inode-coherence";
        let mut wr = Vec::new();
        push_pod(
            &mut wr,
            &FuseWriteIn {
                fh,
                offset: 0,
                size: payload.len() as u32,
                ..Default::default()
            },
        );
        wr.extend_from_slice(payload);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, ino, 2), &wr, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(
            fs.pending_small_writes_by_bucket[inode_bucket(ino)].load(Ordering::Acquire),
            1
        );

        // Release enqueues into WriteCloseBatcher (1.5 ms timer); do NOT sleep or call drain_closes.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_RELEASE, ino, 3),
                as_bytes(&FuseReleaseIn {
                    fh,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(
            fs.pending_small_writes_by_bucket[inode_bucket(ino)].load(Ordering::Acquire),
            0
        );

        // Immediately re-open and read: `flush_inode_now(ino)` must dispatch BatchWriteClose now!
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, ino, 4),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDONLY as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let rd_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        assert_eq!(agent.count(Opcode::BatchWriteClose), 1);
        assert_eq!(agent.file_data("cohere.txt").as_deref(), Some(payload.as_slice()));

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_READ, ino, 5),
                as_bytes(&FuseReadIn {
                    fh: rd_fh,
                    offset: 0,
                    size: 4096,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), payload);
    }

    #[tokio::test]
    async fn round5_1mib_aligned_read_prefetch_arms_and_hits_in_op_read() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let orig: Vec<u8> = (0..(8 * 1024 * 1024))
            .map(|i| ((i >> 14) as u8).wrapping_mul(29).wrapping_add(i as u8))
            .collect();
        agent.seed("big1m.bin", &orig);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"big1m.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, ino, 2),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDONLY as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        agent.reset_counts();
        // 1st aligned 1 MiB read: pass-through, does NOT amplify yet (1 Read RPC).
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_READ, ino, 10),
                as_bytes(&FuseReadIn {
                    fh,
                    offset: 0,
                    size: READ_PREFETCH_WINDOW as u32,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::Read), 1);

        // 2nd sequential 1 MiB read: arms and triggers N+1..=N+6 (stripes 2..=7)!
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_READ, ino, 11),
                as_bytes(&FuseReadIn {
                    fh,
                    offset: READ_PREFETCH_WINDOW as u64,
                    size: READ_PREFETCH_WINDOW as u32,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
        // 2 foreground + 6 background ahead stripes (2..=7) = 8 Read RPCs total.
        assert_eq!(agent.count(Opcode::Read), 8);

        // Stripes 2..=7 must all hit RAM directly via zero-copy InlineFuseReply::Slice with 0 RPCs!
        for stripe in 2..=7u64 {
            let off = stripe * READ_PREFETCH_WINDOW as u64;
            let Some(InlineFuseReply::Slice(s)) = fs.try_dispatch_inline(
                &make_hdr(FUSE_READ, ino, 20 + stripe),
                as_bytes(&FuseReadIn {
                    fh,
                    offset: off,
                    size: READ_PREFETCH_WINDOW as u32,
                    ..Default::default()
                }),
                &mut resp,
            ) else {
                panic!("1 MiB stripe {stripe} must hit inline zero-copy prefetch");
            };
            assert_eq!(s.as_slice(), &orig[off as usize..off as usize + READ_PREFETCH_WINDOW]);
        }
        assert_eq!(agent.count(Opcode::Read), 8);
    }

    #[tokio::test]
    async fn round6_random_1mib_aligned_reads_never_amplify_prefetch() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let orig: Vec<u8> = (0..(12 * 1024 * 1024))
            .map(|i| ((i / 4096) ^ (i & 0xff)) as u8)
            .collect();
        agent.seed("rand1m.bin", &orig);

        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let active_tasks = Arc::new(ActiveTasks::new());
        let fs = AnymacFs::new_with_tasks(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&active_tasks),
        )
        .unwrap();

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1),
                b"rand1m.bin\0",
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, ino, 2),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDONLY as u32,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        agent.reset_counts();
        // Random 1 MiB-aligned jumps (including non-zero initial offset and non-contiguous jumps)
        // must NEVER trigger background ahead prefetching: exactly 1 Read RPC per read!
        for (i, stripe) in [4u64, 0, 8, 2, 10, 6].into_iter().enumerate() {
            let off = stripe * READ_PREFETCH_WINDOW as u64;
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_READ, ino, 10 + i as u64),
                    as_bytes(&FuseReadIn {
                        fh,
                        offset: off,
                        size: READ_PREFETCH_WINDOW as u32,
                        ..Default::default()
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Ok
            ));
            assert_eq!(active_tasks.wait_idle(Duration::from_secs(2)).await, 0);
            assert_eq!(agent.count(Opcode::Read), i + 1);
        }
    }

    #[tokio::test]
    async fn round6_deferred_create_unlink_stat_refresh_excl_case_and_barriers() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(2),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = AnymacFs::new(
            Arc::new(pool),
            FuseMountConfig::default().with_fast_disk_bus(true),
            &[test_volume()],
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            uid: 501,
            gid: 20,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Create a known-empty directory `work`.
        let mut mk_body = Vec::new();
        push_pod(
            &mut mk_body,
            &FuseMkdirIn {
                mode: 0o755,
                umask: 0,
            },
        );
        mk_body.extend_from_slice(b"work\0");
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_MKDIR, FUSE_ROOT_ID, 1),
                &mk_body,
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let dir_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        agent.reset_counts();

        // 1. Deferred Create("Foo.txt") -> Write("hello") -> Close: 0 foreground OP_OPEN/OP_WRITE!
        let make_create = |name: &str, flags: i32| {
            let mut b = Vec::new();
            push_pod(
                &mut b,
                &FuseCreateIn {
                    flags: flags as u32,
                    mode: 0o100644,
                    umask: 0,
                    open_flags: 0,
                },
            );
            b.extend_from_slice(name.as_bytes());
            b.push(0);
            b
        };
        let c1 = make_create("Foo.txt", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, dir_ino, 2), &c1, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let e1 = read_pod::<FuseEntryOut>(&resp).unwrap();
        let o1 = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap();
        assert_ne!(o1.fh & VIRTUAL_CREATE_FH_FLAG, 0);
        assert_eq!(agent.count(Opcode::Open), 0);

        let mut wr_body = Vec::new();
        push_pod(
            &mut wr_body,
            &FuseWriteIn {
                fh: o1.fh,
                offset: 0,
                size: 5,
                ..Default::default()
            },
        );
        wr_body.extend_from_slice(b"hello");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, e1.nodeid, 3), &wr_body, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        assert_eq!(agent.count(Opcode::Open), 0);
        assert_eq!(agent.count(Opcode::Write), 0);

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_RELEASE, e1.nodeid, 4),
                as_bytes(&FuseReleaseIn {
                    fh: o1.fh,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        // Drain so OP_BATCH_CREATE_WRITE_CLOSE completes and refreshes StatAttr in RAM!
        assert_eq!(fs.drain_closes(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::Open), 0);
        assert_eq!(agent.count(Opcode::BatchCreateWriteClose), 1);
        assert_eq!(agent.batch_create_write_close_items(), 1);
        assert_eq!(agent.file_data("work/Foo.txt").as_deref(), Some(b"hello".as_slice()));

        // Authentic StatAttr refresh: cached attr now has guest uid=501, gid=20, size=5!
        let cached_attr = fs
            .cache
            .read()
            .unwrap()
            .get_attr(e1.nodeid, Instant::now())
            .expect("cached attr must be refreshed after BatchCreateWriteClose");
        assert_eq!(cached_attr.uid, 501);
        assert_eq!(cached_attr.gid, 20);
        assert_eq!(cached_attr.size, 5);

        // 2. Double O_CREAT|O_EXCL -> EEXIST (falls back to sync OP_OPEN because dir_lacks == false).
        let c1_dup = make_create("Foo.txt", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, dir_ino, 5), &c1_dup, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::EEXIST
        ));
        assert_eq!(agent.count(Opcode::Open), 1);

        // 3. Case-insensitive fallback: "foo.txt" collides case-insensitively with "Foo.txt"
        //    so dir_lacks("foo.txt") == false and it falls back to sync OP_OPEN.
        let c_ci = make_create("foo.txt", libc::O_WRONLY | libc::O_CREAT);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, dir_ino, 6), &c_ci, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let o_ci = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap();
        assert_eq!(o_ci.fh & VIRTUAL_CREATE_FH_FLAG, 0);
        assert_eq!(agent.count(Opcode::Open), 2);
        let _ = fs
            .dispatch(
                &make_hdr(FUSE_RELEASE, 0, 7),
                as_bytes(&FuseReleaseIn {
                    fh: o_ci.fh,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await;

        // 4. Double O_CREAT|O_EXCL while 1st deferred handle is STILL OPEN must still return EEXIST!
        let c_open = make_create("live.txt", libc::O_RDWR | libc::O_CREAT | libc::O_EXCL);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, dir_ino, 8), &c_open, &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let e_live = read_pod::<FuseEntryOut>(&resp).unwrap();
        let o_live = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap();
        assert_ne!(o_live.fh & VIRTUAL_CREATE_FH_FLAG, 0);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, dir_ino, 9), &c_open, &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::EEXIST
        ));
        let _ = fs
            .dispatch(
                &make_hdr(FUSE_RELEASE, e_live.nodeid, 10),
                as_bytes(&FuseReleaseIn {
                    fh: o_live.fh,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await;

        // 5. Deferred Unlink: unlink "Foo.txt" (closed, nlink=1) uses 0 foreground OP_UNLINK
        //    and batches into OP_BATCH_UNLINK!
        agent.reset_counts();
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_UNLINK, dir_ino, 11), b"Foo.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.count(Opcode::Unlink), 0);
        assert_eq!(fs.drain_closes(Duration::from_secs(2)).await, 0);
        assert_eq!(agent.count(Opcode::BatchUnlink), 1);
        assert_eq!(agent.batch_unlink_paths(), 1);
        assert_eq!(agent.file_data("work/Foo.txt"), None);
    }

    /// Regression test for the two RwLock deadlocks that wedged `r4_dir` / `apple_xattr`:
    /// 1. `op_opendir` held `self.cache.read()` across `maybe_spawn_sibling_dir_lookahead` via an
    ///    Edition-2021 `if let` scrutinee, causing a re-entrant `cache.read()` self-deadlock when
    ///    any concurrent writer waited on `self.cache.write()`.
    /// 2. `try_dispatch_inline(FUSE_LOOKUP)` and `op_lookup` held `self.cache.read()` while
    ///    acquiring `self.inodes.write()`, inverting the canonical `inodes -> cache` lock order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_deadlock_cached_opendir_and_lookup_under_concurrent_cache_and_inode_writes() {
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            len: 0,
            opcode,
            unique,
            nodeid,
            uid: 501,
            gid: 20,
            pid: 1,
            total_extlen: 0,
            padding: 0,
        };
        let agent = crate::fuse::mock_agent::spawn().await;
        for i in 0..10 {
            agent.seed(&format!("tree/d{i:02}/item.txt"), b"x");
        }
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = Arc::new(
            AnymacFs::new(
                Arc::new(pool),
                FuseMountConfig {
                    mount_point: PathBuf::from("/tmp/unused"),
                    read_only: false,
                    ignore_permissions: true,
                    puid: 1000,
                    pgid: 1000,
                    worker_count: 4,
                    fast_disk_bus: false,
                    initial_ro_vol_ids: HashSet::new(),
                },
                &[test_volume()],
                Arc::new(FuseCounters::new()),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap(),
        );

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Warm `tree` + `tree/d00..d09` snapshots and `tree/d00/item.txt` dentry cache.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"tree\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let tree_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, tree_ino, 2), &[], &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let mut dir_inos = Vec::new();
        for i in 0..10 {
            let name = format!("d{i:02}\0");
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_LOOKUP, tree_ino, 10 + i), name.as_bytes(), &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
            let d_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
            assert!(matches!(
                fs.dispatch(&make_hdr(FUSE_OPENDIR, d_ino, 30 + i), &[], &mut resp, &mut scratch)
                    .await,
                FuseReply::Ok
            ));
            dir_inos.push(d_ino);
        }
        let d0_ino = dir_inos[0];
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, d0_ino, 99), b"item.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));

        let stress = async {
            let fs1 = Arc::clone(&fs);
            let dir_inos_c = dir_inos.clone();
            let t_opendir = tokio::spawn(async move {
                let mut r = Vec::new();
                let mut s = Vec::new();
                for iter in 0..300u64 {
                    let ino = dir_inos_c[(iter as usize) % dir_inos_c.len()];
                    r.clear();
                    s.clear();
                    let _ = fs1
                        .dispatch(&make_hdr(FUSE_OPENDIR, ino, 1000 + iter), &[], &mut r, &mut s)
                        .await;
                }
            });

            let fs2 = Arc::clone(&fs);
            let t_lookup = tokio::spawn(async move {
                let mut r = Vec::new();
                let mut s = Vec::new();
                for iter in 0..600u64 {
                    r.clear();
                    let _ = fs2.try_dispatch_inline(
                        &make_hdr(FUSE_LOOKUP, d0_ino, 2000 + iter),
                        b"item.txt\0",
                        &mut r,
                    );
                    r.clear();
                    s.clear();
                    let _ = fs2
                        .dispatch(
                            &make_hdr(FUSE_LOOKUP, d0_ino, 3000 + iter),
                            b"item.txt\0",
                            &mut r,
                            &mut s,
                        )
                        .await;
                }
            });

            let fs3 = Arc::clone(&fs);
            let t_writer = tokio::spawn(async move {
                for _ in 0..600 {
                    // Canonical order: `inodes.write()` -> `cache.write()`.
                    {
                        let _inodes = fs3.inodes.write().unwrap();
                        let mut cache = fs3.cache.write().unwrap();
                        cache.invalidate_inode(d0_ino);
                    }
                    tokio::task::yield_now().await;
                }
            });

            let (r1, r2, r3) = tokio::join!(t_opendir, t_lookup, t_writer);
            r1.unwrap();
            r2.unwrap();
            r3.unwrap();
        };

        tokio::time::timeout(Duration::from_secs(5), stress)
            .await
            .expect("concurrent cached opendir + lookup + inodes/cache writes must never deadlock");
        assert_eq!(fs.drain_closes(Duration::from_secs(2)).await, 0);
    }

    /// Regression test for the async Mutex AB-BA deadlock between `flush_pending_write_for_handle`
    /// (`pending_write -> deferred_create`) and `op_release` (`deferred_create -> pending_write`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_deadlock_flush_pending_write_racing_with_deferred_create_release() {
        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            len: 0,
            opcode,
            unique,
            nodeid,
            uid: 501,
            gid: 20,
            pid: 1,
            total_extlen: 0,
            padding: 0,
        };
        let agent = crate::fuse::mock_agent::spawn().await;
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || Ok(()),
        )
        .await
        .unwrap();
        let fs = Arc::new(
            AnymacFs::new(
                Arc::new(pool),
                FuseMountConfig {
                    mount_point: PathBuf::from("/tmp/unused"),
                    read_only: false,
                    ignore_permissions: true,
                    puid: 1000,
                    pgid: 1000,
                    worker_count: 4,
                    fast_disk_bus: false,
                    initial_ro_vol_ids: HashSet::new(),
                },
                &[test_volume()],
                Arc::new(FuseCounters::new()),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap(),
        );

        let mut resp = Vec::new();
        let mut scratch = Vec::new();
        let mut mk_body = as_bytes(&FuseMkdirIn { mode: 0o755, umask: 0 }).to_vec();
        mk_body.extend_from_slice(b"race\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_MKDIR, FUSE_ROOT_ID, 1), &mk_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dir_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        let stress = async {
            for round in 0..40u64 {
                let mut c_body = as_bytes(&FuseCreateIn {
                    flags: (libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC) as u32,
                    mode: 0o100644,
                    umask: 0,
                    open_flags: 0,
                })
                .to_vec();
                c_body.extend_from_slice(format!("f_{round}.txt\0").as_bytes());
                let mut hdr = make_hdr(FUSE_CREATE, dir_ino, 100 + round * 10);
                hdr.uid = 501;
                hdr.gid = 20;
                assert!(matches!(
                    fs.dispatch(&hdr, &c_body, &mut resp, &mut scratch).await,
                    FuseReply::Ok
                ));
                let entry = read_pod::<FuseEntryOut>(&resp).unwrap();
                let open_out = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap();

                let mut w_body = as_bytes(&FuseWriteIn {
                    fh: open_out.fh,
                    offset: 0,
                    size: 5,
                    ..Default::default()
                })
                .to_vec();
                w_body.extend_from_slice(b"hello");
                assert!(matches!(
                    fs.dispatch(
                        &make_hdr(FUSE_WRITE, entry.nodeid, 101 + round * 10),
                        &w_body,
                        &mut resp,
                        &mut scratch,
                    )
                    .await,
                    FuseReply::Ok
                ));

                let fs_flush = Arc::clone(&fs);
                let fs_rel = Arc::clone(&fs);
                let ino = entry.nodeid;
                let fh = open_out.fh;
                let t1 = tokio::spawn(async move {
                    let _ = fs_flush.flush_pending_writes_for_inode(ino).await;
                });
                let t2 = tokio::spawn(async move {
                    let mut r = Vec::new();
                    let mut s = Vec::new();
                    let _ = fs_rel
                        .dispatch(
                            &make_hdr(FUSE_RELEASE, ino, 102 + round * 10),
                            as_bytes(&FuseReleaseIn {
                                fh,
                                ..Default::default()
                            }),
                            &mut r,
                            &mut s,
                        )
                        .await;
                });
                let (r1, r2) = tokio::join!(t1, t2);
                r1.unwrap();
                r2.unwrap();
            }
        };

        tokio::time::timeout(Duration::from_secs(5), stress)
            .await
            .expect("flush_pending_writes_for_inode racing with deferred-create op_release must never deadlock");
        assert_eq!(fs.drain_closes(Duration::from_secs(2)).await, 0);
    }

    async fn make_mock_fs(
        agent: &crate::fuse::mock_agent::MockAgent,
        cfg: FuseMountConfig,
        volumes: &[MountedVolume],
    ) -> AnymacFs {
        let (pool, _) = AgentPool::wait_and_connect(
            agent.addr,
            agent.token,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || Ok(()),
        )
        .await
        .unwrap();
        AnymacFs::new(
            Arc::new(pool),
            cfg,
            volumes,
            Arc::new(FuseCounters::new()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap()
    }

    fn parse_dirents(buf: &[u8]) -> Vec<(u64, u64, u32, String)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        let hdr_sz = size_of::<FuseDirent>();
        while pos + hdr_sz <= buf.len() {
            let d = read_pod::<FuseDirent>(&buf[pos..]).unwrap();
            let name_start = pos + hdr_sz;
            let name_end = name_start + d.namelen as usize;
            let name = std::str::from_utf8(&buf[name_start..name_end])
                .unwrap()
                .to_string();
            out.push((d.ino, d.off, d.typ, name));
            pos = name_start + dirent_align(d.namelen as usize);
        }
        out
    }

    #[tokio::test]
    async fn mock_mknod_fifo_and_symlink_readlink_roundtrip() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("plain.txt", b"data");
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // 1. FUSE_MKNOD FIFO with umask applied.
        let mut mknod_body = as_bytes(&FuseMknodIn {
            mode: (libc::S_IFIFO | 0o660) as u32,
            rdev: 0,
            umask: 0o020,
            padding: 0,
        })
        .to_vec();
        mknod_body.extend_from_slice(b"my_fifo\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_MKNOD, FUSE_ROOT_ID, 1), &mknod_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let fifo_entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(fifo_entry.attr.mode & (libc::S_IFMT as u32), libc::S_IFIFO as u32);
        assert_eq!(fifo_entry.attr.mode & 0o777, 0o640);

        // Duplicate FIFO returns EEXIST.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_MKNOD, FUSE_ROOT_ID, 2), &mknod_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EEXIST
        ));

        // Lookup + Getattr confirm FIFO.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 3), b"my_fifo\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let looked = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(looked.nodeid, fifo_entry.nodeid);
        assert_eq!(looked.attr.mode & (libc::S_IFMT as u32), libc::S_IFIFO as u32);

        // 2. FUSE_SYMLINK + FUSE_READLINK roundtrip.
        let mut sym_body = b"sym_link\0".to_vec();
        sym_body.extend_from_slice(b"/some/target/path\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_SYMLINK, FUSE_ROOT_ID, 4), &sym_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let sym_entry = read_pod::<FuseEntryOut>(&resp).unwrap();
        assert_eq!(sym_entry.attr.mode & (libc::S_IFMT as u32), libc::S_IFLNK as u32);

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READLINK, sym_entry.nodeid, 5), &[], &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), b"/some/target/path");

        // FUSE_READLINK on regular file returns EINVAL.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 6), b"plain.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let plain_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_READLINK, plain_ino, 7), &[], &mut resp, &mut scratch).await,
            FuseReply::Errno(e) if e == libc::EINVAL
        ));
    }

    #[tokio::test]
    async fn mock_rename_noreplace_and_exchange() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("a.txt", b"alpha");
        agent.seed("b.txt", b"beta");
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let make_rename2 = |newdir: u64, flags: u32, old_name: &str, new_name: &str| {
            let mut body = as_bytes(&FuseRename2In {
                newdir,
                flags,
                padding: 0,
            })
            .to_vec();
            body.extend_from_slice(old_name.as_bytes());
            body.push(0);
            body.extend_from_slice(new_name.as_bytes());
            body.push(0);
            body
        };

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Lookup both files to populate InodeTable.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"a.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino_a = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 2), b"b.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino_b = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        // RENAME_NOREPLACE onto existing file -> EEXIST, both files unchanged.
        let body_collide = make_rename2(FUSE_ROOT_ID, libc::RENAME_NOREPLACE, "a.txt", "b.txt");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RENAME2, FUSE_ROOT_ID, 3), &body_collide, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EEXIST
        ));
        assert_eq!(agent.file_data("a.txt").as_deref(), Some(b"alpha".as_slice()));
        assert_eq!(agent.file_data("b.txt").as_deref(), Some(b"beta".as_slice()));

        // RENAME_NOREPLACE onto absent target -> Ok.
        let body_move = make_rename2(FUSE_ROOT_ID, libc::RENAME_NOREPLACE, "a.txt", "c.txt");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RENAME2, FUSE_ROOT_ID, 4), &body_move, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.file_data("a.txt"), None);
        assert_eq!(agent.file_data("c.txt").as_deref(), Some(b"alpha".as_slice()));
        assert_eq!(fs.inodes.read().unwrap().ino_for_path(1, "c.txt"), Some(ino_a));

        // RENAME_EXCHANGE swaps c.txt and b.txt in both guest and InodeTable.
        let body_swap = make_rename2(FUSE_ROOT_ID, libc::RENAME_EXCHANGE, "c.txt", "b.txt");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RENAME2, FUSE_ROOT_ID, 5), &body_swap, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.file_data("c.txt").as_deref(), Some(b"beta".as_slice()));
        assert_eq!(agent.file_data("b.txt").as_deref(), Some(b"alpha".as_slice()));
        assert_eq!(fs.inodes.read().unwrap().ino_for_path(1, "c.txt"), Some(ino_b));
        assert_eq!(fs.inodes.read().unwrap().ino_for_path(1, "b.txt"), Some(ino_a));

        // Unsupported RENAME2 flag (e.g. RENAME_WHITEOUT) -> EOPNOTSUPP/EINVAL with no RPC.
        let before = agent.count(Opcode::Rename);
        let body_bad = make_rename2(FUSE_ROOT_ID, libc::RENAME_WHITEOUT, "c.txt", "d.txt");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RENAME2, FUSE_ROOT_ID, 6), &body_bad, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EOPNOTSUPP || e == libc::EINVAL
        ));
        assert_eq!(agent.count(Opcode::Rename), before);
    }

    #[tokio::test]
    async fn mock_cross_volume_rename_link_copy_file_range_return_exdev() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("src.txt", b"hello-vol1");
        agent.seed("dst.txt", b"");

        let vol1 = MountedVolume {
            vol_id: 1,
            name: "VolA".into(),
            uuid: "AAAAAAAA-1111-2222".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            dev_id: "disk3s1".into(),
            guest_mount_path: "/Volumes/VolA".into(),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: false,
        };
        let vol2 = MountedVolume {
            vol_id: 2,
            name: "VolB".into(),
            uuid: "BBBBBBBB-3333-4444".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            dev_id: "disk3s2".into(),
            guest_mount_path: "/Volumes/VolB".into(),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: false,
        };

        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[vol1, vol2]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Lookup synthetic volume roots under VirtualRoot.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"VolA\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let vol_a_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 2), b"VolB\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let vol_b_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        // Lookup files on separate volumes and open handles for copy_file_range.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, vol_a_ino, 3), b"src.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let src_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, vol_b_ino, 4), b"dst.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dst_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, src_ino, 5),
                as_bytes(&FuseOpenIn { flags: libc::O_RDONLY as u32, open_flags: 0 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let src_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, dst_ino, 6),
                as_bytes(&FuseOpenIn { flags: libc::O_RDWR as u32, open_flags: 0 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let dst_fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        agent.reset_counts();

        // Cross-volume FUSE_RENAME -> EXDEV (0 Rename RPCs).
        let mut ren_body = as_bytes(&FuseRenameIn { newdir: vol_b_ino }).to_vec();
        ren_body.extend_from_slice(b"src.txt\0moved.txt\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RENAME, vol_a_ino, 10), &ren_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EXDEV
        ));

        // Cross-volume FUSE_RENAME2 -> EXDEV.
        let mut ren2_body = as_bytes(&FuseRename2In {
            newdir: vol_b_ino,
            flags: libc::RENAME_NOREPLACE,
            padding: 0,
        })
        .to_vec();
        ren2_body.extend_from_slice(b"src.txt\0moved.txt\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_RENAME2, vol_a_ino, 11), &ren2_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EXDEV
        ));
        assert_eq!(agent.count(Opcode::Rename), 0);

        // Cross-volume FUSE_LINK -> EXDEV (0 Link RPCs).
        let mut link_body = as_bytes(&FuseLinkIn { oldnodeid: src_ino }).to_vec();
        link_body.extend_from_slice(b"linked.txt\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LINK, vol_b_ino, 12), &link_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EXDEV
        ));
        assert_eq!(agent.count(Opcode::Link), 0);

        // Cross-volume FUSE_COPY_FILE_RANGE & FUSE_COPY_FILE_RANGE_64 -> EXDEV (0 RPCs).
        let cfr = FuseCopyFileRangeIn {
            fh_in: src_fh,
            off_in: 0,
            nodeid_out: dst_ino,
            fh_out: dst_fh,
            off_out: 0,
            len: 10,
            flags: 0,
        };
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_COPY_FILE_RANGE, src_ino, 13),
                as_bytes(&cfr),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EXDEV
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_COPY_FILE_RANGE_64, src_ino, 14),
                as_bytes(&cfr),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EXDEV
        ));
        assert_eq!(agent.count(Opcode::CopyFileRange), 0);
    }

    #[tokio::test]
    async fn mock_non_virtual_guest_xattrs_roundtrip() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("xfile.txt", b"payload");
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let make_setxattr = |name: &str, value: &[u8], flags: u32| {
            let mut body = as_bytes(&FuseSetxattrInCompat {
                size: value.len() as u32,
                flags,
            })
            .to_vec();
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(value);
            body
        };
        let make_getxattr = |name: &str, size: u32| {
            let mut body = as_bytes(&FuseGetxattrIn { size, padding: 0 }).to_vec();
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body
        };

        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"xfile.txt\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        // Initially absent -> ENODATA.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_GETXATTR, ino, 2),
                &make_getxattr("user.tag", 0),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));

        // XATTR_REPLACE on absent attribute -> ENODATA.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETXATTR, ino, 3),
                &make_setxattr("user.tag", b"v1", libc::XATTR_REPLACE as u32),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));

        // Set two guest xattrs.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETXATTR, ino, 4),
                &make_setxattr("user.tag", b"hello-xattr", 0),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETXATTR, ino, 5),
                &make_setxattr("user.second", b"v2", libc::XATTR_CREATE as u32),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));

        // XATTR_CREATE on existing attribute -> EEXIST.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETXATTR, ino, 6),
                &make_setxattr("user.tag", b"dup", libc::XATTR_CREATE as u32),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EEXIST
        ));

        // GETXATTR size probe, ERANGE on short buffer, and full value read.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_GETXATTR, ino, 7),
                &make_getxattr("user.tag", 0),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(read_pod::<FuseGetxattrOut>(&resp).unwrap().size, 11);

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_GETXATTR, ino, 8),
                &make_getxattr("user.tag", 4),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::ERANGE
        ));

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_GETXATTR, ino, 9),
                &make_getxattr("user.tag", 64),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), b"hello-xattr");

        // LISTXATTR size probe, ERANGE on short buffer, and full list read.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_LISTXATTR, ino, 10),
                as_bytes(&FuseGetxattrIn { size: 0, padding: 0 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let expected_list = b"user.second\0user.tag\0";
        assert_eq!(
            read_pod::<FuseGetxattrOut>(&resp).unwrap().size as usize,
            expected_list.len()
        );

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_LISTXATTR, ino, 11),
                as_bytes(&FuseGetxattrIn { size: 4, padding: 0 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::ERANGE
        ));

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_LISTXATTR, ino, 12),
                as_bytes(&FuseGetxattrIn { size: 128, padding: 0 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), expected_list);

        // REMOVEXATTR removes attribute; subsequent GETXATTR/REMOVEXATTR return ENODATA.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_REMOVEXATTR, ino, 13), b"user.tag\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_GETXATTR, ino, 14),
                &make_getxattr("user.tag", 64),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_REMOVEXATTR, ino, 15), b"user.tag\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));

        // Virtual apple xattrs remain read-only (EOPNOTSUPP on set/remove).
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETXATTR, ino, 16),
                &make_setxattr(VIRTUAL_XATTR_CRTIME_NS, b"0", 0),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EOPNOTSUPP
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_REMOVEXATTR, ino, 17),
                format!("{VIRTUAL_XATTR_BSD_FLAGS}\0").as_bytes(),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EOPNOTSUPP
        ));
    }

    #[tokio::test]
    async fn mock_readdir_rewind_and_non_contiguous_seek() {
        let agent = crate::fuse::mock_agent::spawn().await;
        for i in 0..6 {
            agent.seed(&format!("dir/f{i}.txt"), b"x");
        }
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"dir\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dir_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        // Open dir and paginate with a small buffer size (forces multiple FUSE_READDIR pages).
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, dir_ino, 2), &[], &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        let dh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        let mut all_entries = Vec::new();
        let mut off = 0u64;
        let mut uid = 10u64;
        loop {
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_READDIR, dir_ino, uid),
                    as_bytes(&FuseReadIn {
                        fh: dh,
                        offset: off,
                        size: 96, // fits ~2-3 FuseDirent entries per page
                        ..Default::default()
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Ok
            ));
            uid += 1;
            if resp.is_empty() {
                break;
            }
            let page = parse_dirents(&resp);
            assert!(!page.is_empty());
            off = page.last().unwrap().1;
            all_entries.extend(page);
        }
        let names: Vec<&str> = all_entries.iter().map(|e| e.3.as_str()).collect();
        assert_eq!(
            names,
            vec![".", "..", "f0.txt", "f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt"]
        );
        let f2_cookie = all_entries.iter().find(|e| e.3 == "f2.txt").unwrap().1;

        // 1. Rewind to offset=0 on the SAME open dir handle after EOF returns full listing again.
        let mut rewound = Vec::new();
        off = 0;
        loop {
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_READDIR, dir_ino, uid),
                    as_bytes(&FuseReadIn {
                        fh: dh,
                        offset: off,
                        size: 4096,
                        ..Default::default()
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Ok
            ));
            uid += 1;
            if resp.is_empty() {
                break;
            }
            let page = parse_dirents(&resp);
            off = page.last().unwrap().1;
            rewound.extend(page.into_iter().map(|e| e.3));
        }
        assert_eq!(
            rewound,
            vec![".", "..", "f0.txt", "f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt"]
        );

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_RELEASEDIR, dir_ino, uid),
                as_bytes(&FuseReleaseIn { fh: dh, ..Default::default() }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        uid += 1;

        // 2. Non-contiguous seek on a fresh dir handle (without prior complete_dirs state):
        //    skip directly to f2_cookie -> yields f3..f5 and must NOT mark dir complete.
        fs.cache.write().unwrap().drop_dir_state(dir_ino);
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_OPENDIR, dir_ino, uid), &[], &mut resp, &mut scratch).await,
            FuseReply::Ok
        ));
        uid += 1;
        let dh2 = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_READDIR, dir_ino, uid),
                as_bytes(&FuseReadIn {
                    fh: dh2,
                    offset: f2_cookie,
                    size: 4096,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        uid += 1;
        let tail_names: Vec<String> = parse_dirents(&resp).into_iter().map(|e| e.3).collect();
        assert_eq!(tail_names, vec!["f3.txt", "f4.txt", "f5.txt"]);
        assert!(
            !fs.cache.read().unwrap().is_dir_complete(dir_ino, Instant::now()),
            "non-contiguous seek to EOF must not promote directory to complete_dirs"
        );

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_RELEASEDIR, dir_ino, uid),
                as_bytes(&FuseReleaseIn { fh: dh2, ..Default::default() }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
    }

    #[tokio::test]
    async fn mock_fallocate_modes_and_error_handling() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("alloc.bin", b"abcd");
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"alloc.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, ino, 2),
                as_bytes(&FuseOpenIn { flags: libc::O_RDWR as u32, open_flags: 0 }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        // Mode 0 (default): extends file size to 1024 and invalidates cached attr.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_FALLOCATE, ino, 3),
                as_bytes(&FuseFallocateIn {
                    fh,
                    offset: 0,
                    length: 1024,
                    mode: 0,
                    padding: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.file_data("alloc.bin").unwrap().len(), 1024);
        assert!(fs.cache.read().unwrap().get_attr(ino, Instant::now()).is_none());

        // Mode 1 (FALLOC_FL_KEEP_SIZE): succeeds without growing logical size.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_FALLOCATE, ino, 4),
                as_bytes(&FuseFallocateIn {
                    fh,
                    offset: 0,
                    length: 4096,
                    mode: 1,
                    padding: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert_eq!(agent.file_data("alloc.bin").unwrap().len(), 1024);

        // Unsupported mode (e.g. FALLOC_FL_PUNCH_HOLE = 2 or 3) -> EOPNOTSUPP with 0 RPCs.
        let before = agent.count(Opcode::Fallocate);
        for bad_mode in [2u32, 3u32, 0x10u32] {
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_FALLOCATE, ino, 10 + bad_mode as u64),
                    as_bytes(&FuseFallocateIn {
                        fh,
                        offset: 0,
                        length: 512,
                        mode: bad_mode,
                        padding: 0,
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Errno(e) if e == libc::EOPNOTSUPP
            ));
        }
        assert_eq!(agent.count(Opcode::Fallocate), before);

        // Read-only mount rejects FUSE_FALLOCATE with EROFS and 0 RPCs.
        let ro_cfg = FuseMountConfig {
            read_only: true,
            ..FuseMountConfig::default()
        };
        let ro_fs = make_mock_fs(&agent, ro_cfg, &[test_volume()]).await;
        assert!(matches!(
            ro_fs
                .dispatch(
                    &make_hdr(FUSE_FALLOCATE, FUSE_ROOT_ID, 20),
                    as_bytes(&FuseFallocateIn {
                        fh: 1,
                        offset: 0,
                        length: 64,
                        mode: 0,
                        padding: 0,
                    }),
                    &mut resp,
                    &mut scratch,
                )
                .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));
        assert_eq!(agent.count(Opcode::Fallocate), before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ordered_bulk_gate_concurrent_cancellation_preserves_inflight_invariant() {
        let limit = 2usize;
        let gate = OrderedBulkGate::new(limit);
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        // 1. Targeted race: cancel a waiting task right as the holder drops its permit.
        for round in 0..400u64 {
            let p1 = gate.acquire(0, 64 * 1024).await;
            let p2 = gate.acquire(64 * 1024, 64 * 1024).await;

            let g_wait = Arc::clone(&gate);
            let waiter = tokio::spawn(async move {
                let _p = g_wait.acquire(128 * 1024 + round, 64 * 1024).await;
                tokio::task::yield_now().await;
            });
            let g_wait2 = Arc::clone(&gate);
            let waiter2 = tokio::spawn(async move {
                let _p = g_wait2.acquire(256 * 1024 + round, 64 * 1024).await;
            });

            // Let both waiters enqueue.
            tokio::task::yield_now().await;
            // Race cancellation of waiter 1 against releasing p1 and p2.
            waiter.abort();
            drop(p1);
            drop(p2);
            let _ = waiter.await;
            waiter2.await.unwrap();

            let st = gate.state.lock().unwrap();
            assert_eq!(st.inflight, 0, "inflight drifted on round {round}");
            assert!(st.waiters.is_empty(), "waiters leaked on round {round}");
        }

        // 2. High-concurrency stress with random timeouts/cancellations and normal holders.
        let mut tasks = Vec::new();
        for tid in 0..16u64 {
            let g = Arc::clone(&gate);
            let act = Arc::clone(&active);
            let max_s = Arc::clone(&max_seen);
            tasks.push(tokio::spawn(async move {
                for iter in 0..120u64 {
                    let off = ((tid * 17 + iter * 31) % 64) * 64 * 1024;
                    if (tid + iter) % 3 == 0 {
                        // Frequently cancel mid-wait via 0/1ms timeout.
                        let _ = tokio::time::timeout(
                            Duration::from_micros(((tid + iter) % 50) * 5),
                            g.acquire(off, 64 * 1024),
                        )
                        .await;
                    } else {
                        let _permit = g.acquire(off, 64 * 1024).await;
                        let cur = act.fetch_add(1, Ordering::AcqRel) + 1;
                        max_s.fetch_max(cur, Ordering::AcqRel);
                        assert!(cur <= limit, "concurrency {cur} exceeded gate limit {limit}");
                        tokio::task::yield_now().await;
                        act.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }));
        }

        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert!(max_seen.load(Ordering::Acquire) <= limit);
        let st = gate.state.lock().unwrap();
        assert_eq!(st.inflight, 0, "inflight must return to 0 after concurrent cancellation stress");
        assert!(st.waiters.is_empty(), "waiters must be empty after stress");
    }

    #[tokio::test]
    async fn serve_readdir_from_prefetch_does_not_overwrite_newer_inode_attrs() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("d/target.bin", b"1234");
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Lookup `d` and `d/target.bin`.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"d\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let dir_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_LOOKUP, dir_ino, 2), b"target.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let file_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;

        // Open `d` so `OpenDir` captures a DirPrefetch with the old size=4 snapshot.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPENDIR, dir_ino, 3),
                as_bytes(&FuseOpenIn::default()),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let dh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;

        // Case 1: SETATTR updates file size to 4096 AFTER OPENDIR snapshot was taken.
        let mut sa = FuseSetattrIn::default();
        sa.valid = FATTR_SIZE;
        sa.size = 4096;
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_SETATTR, file_ino, 4), as_bytes(&sa), &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let after_setattr = fs
            .cache
            .read()
            .unwrap()
            .get_attr(file_ino, Instant::now())
            .expect("SETATTR must cache updated attr");
        assert_eq!(after_setattr.size, 4096);

        // Now serve READDIRPLUS from the pre-SETATTR DirPrefetch: must NOT overwrite size=4096 with size=4.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_READDIRPLUS, dir_ino, 5),
                as_bytes(&FuseReadIn {
                    fh: dh,
                    offset: 0,
                    size: 4096,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let cached_after_rdp = fs
            .cache
            .read()
            .unwrap()
            .get_attr(file_ino, Instant::now())
            .expect("updated attr must remain in cache");
        assert_eq!(
            cached_after_rdp.size, 4096,
            "serve_readdir_from_prefetch must not overwrite newer SETATTR size with stale snapshot"
        );

        // Case 2: WRITE marks cached attr stale; re-reading from prefetch must NOT revive stale size=4.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, file_ino, 6),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDWR as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let fh = read_pod::<FuseOpenOut>(&resp).unwrap().fh;
        let wr_in = FuseWriteIn {
            fh,
            offset: 4096,
            size: 8,
            ..Default::default()
        };
        let wr_body = [as_bytes(&wr_in), b"abcdefgh"].concat();
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, file_ino, 7), &wr_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert!(
            fs.cache.read().unwrap().get_attr(file_ino, Instant::now()).is_none(),
            "WRITE must mark cached attr stale"
        );

        // Rewind READDIRPLUS on the same dh (serving from the old prefetch): attr must stay stale.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_READDIRPLUS, dir_ino, 8),
                as_bytes(&FuseReadIn {
                    fh: dh,
                    offset: 0,
                    size: 4096,
                    ..Default::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert!(
            fs.cache.read().unwrap().get_attr(file_ino, Instant::now()).is_none(),
            "serve_readdir_from_prefetch must not revive a stale attr after WRITE"
        );
    }

    #[tokio::test]
    async fn persisted_linux_sys_xattr_survives_remount_and_neg_caches_per_inode() {
        let agent = crate::fuse::mock_agent::spawn().await;
        agent.seed("with_cap.bin", b"elf");
        agent.seed("plain.bin", b"txt");

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // Mount 1: persist `security.capability` and `system.posix_acl_access` on `with_cap.bin`.
        let fs1 = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;
        assert!(matches!(
            fs1.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 1), b"with_cap.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino1 = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let cap_val = b"\x01\x00\x00\x02cap";
        let sx_cap = [
            as_bytes(&FuseSetxattrInCompat {
                size: cap_val.len() as u32,
                flags: 0,
            }),
            b"security.capability\0",
            cap_val,
        ]
        .concat();
        assert!(matches!(
            fs1.dispatch(&make_hdr(FUSE_SETXATTR, ino1, 2), &sx_cap, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let acl_val = b"acl_blob";
        let sx_acl = [
            as_bytes(&FuseSetxattrInCompat {
                size: acl_val.len() as u32,
                flags: 0,
            }),
            b"system.posix_acl_access\0",
            acl_val,
        ]
        .concat();
        assert!(matches!(
            fs1.dispatch(&make_hdr(FUSE_SETXATTR, ino1, 3), &sx_acl, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        drop(fs1);

        // Mount 2 (fresh mount instance): persisted system xattrs must still be readable!
        let fs2 = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;
        agent.reset_counts();
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 10), b"with_cap.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino2_cap = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let gx_read = FuseGetxattrIn { size: 64, padding: 0 };
        let cap_probe = [as_bytes(&gx_read), b"security.capability\0"].concat();
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_GETXATTR, ino2_cap, 11), &cap_probe, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), cap_val);

        let acl_probe = [as_bytes(&gx_read), b"system.posix_acl_access\0"].concat();
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_GETXATTR, ino2_cap, 12), &acl_probe, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), acl_val);

        // Pre-existing file without system xattr: first probe hits guest (ENODATA), second hits neg cache (0 RPC).
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 13), b"plain.bin\0", &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let ino2_plain = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let rpc_before = agent.count(Opcode::Getxattr);
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_GETXATTR, ino2_plain, 14), &cap_probe, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));
        assert_eq!(agent.count(Opcode::Getxattr), rpc_before + 1);

        let hits_before = fs2.counters().snapshot().cache_hits;
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_GETXATTR, ino2_plain, 15), &cap_probe, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));
        assert_eq!(
            agent.count(Opcode::Getxattr),
            rpc_before + 1,
            "second probe on same inode must hit per-inode negative cache"
        );
        assert_eq!(fs2.counters().snapshot().cache_hits, hits_before + 1);

        // Newly created file (O_EXCL) short-circuits immediately (0 RPC), and SETXATTR clears neg cache.
        let cr_in = FuseCreateIn {
            flags: (libc::O_CREAT | libc::O_EXCL | libc::O_RDWR) as u32,
            mode: 0o644,
            umask: 0,
            open_flags: 0,
        };
        let cr_body = [as_bytes(&cr_in), b"fresh.bin\0"].concat();
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_CREATE, FUSE_ROOT_ID, 16), &cr_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let fresh_ino = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        let rpc_before_fresh = agent.count(Opcode::Getxattr);
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_GETXATTR, fresh_ino, 17), &cap_probe, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::ENODATA
        ));
        assert_eq!(agent.count(Opcode::Getxattr), rpc_before_fresh);

        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_SETXATTR, fresh_ino, 18), &sx_cap, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert!(matches!(
            fs2.dispatch(&make_hdr(FUSE_GETXATTR, fresh_ino, 19), &cap_probe, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        assert_eq!(resp.as_slice(), cap_val);
    }

    #[tokio::test]
    async fn batch_create_and_unlink_failures_invalidate_host_cache() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let fs = make_mock_fs(&agent, FuseMountConfig::default(), &[test_volume()]).await;
        let now = Instant::now();

        // 1. CreateWriteCloseBatcher failure cleanup: removes InodeTable path, MetadataCache entry,
        //    and parent directory listing/completeness cache.
        let parent_ino = FUSE_ROOT_ID;
        let (child_ino, _) = fs
            .inodes
            .write()
            .unwrap()
            .lookup_or_insert(1, "failed_create.txt", true);
        let attr = StatAttr {
            ino: child_ino,
            size: 12,
            mode: 0o100644,
            nlink: 1,
            ..Default::default()
        };
        {
            let mut c = fs.cache.write().unwrap();
            let tok = c.listing_token();
            c.mark_dir_complete(parent_ino, HashSet::new(), tok, now);
            c.record_created(parent_ino, "failed_create.txt", child_ino, attr, now);
        }
        assert_eq!(fs.inodes.read().unwrap().ino_for_path(1, "failed_create.txt"), Some(child_ino));
        assert!(fs.cache.read().unwrap().get_dentry(parent_ino, "failed_create.txt", now).is_some());
        assert!(fs.cache.read().unwrap().is_dir_complete(parent_ino, now));

        let create_item = PendingCreateWriteCloseItem {
            vol_id: 1,
            parent_ino,
            child_ino,
            rel_path: "failed_create.txt".to_string(),
            mode: 0o644,
            proto_flags: PROTO_O_RDWR | PROTO_O_CREAT,
            write_close_flags: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            pw: None,
            enqueue_epoch: 0,
            _wc_guard: fs.inflight_write_closes.enter(child_ino),
            _parent_guard: fs.inflight_parent_creates.enter(parent_ino),
        };
        CreateWriteCloseBatcher::invalidate_failed_item(&fs.inodes, &fs.cache, &create_item);
        assert_eq!(fs.inodes.read().unwrap().ino_for_path(1, "failed_create.txt"), None);
        assert!(fs.cache.read().unwrap().get_dentry(parent_ino, "failed_create.txt", now).is_none());
        assert!(fs.cache.read().unwrap().get_attr(child_ino, now).is_none());
        assert!(!fs.cache.read().unwrap().is_dir_complete(parent_ino, now));

        // 2. UnlinkBatcher failure cleanup: clears negative cache for child and invalidates parent
        //    directory listing/completeness cache so subsequent lookups re-query guest.
        {
            let mut c = fs.cache.write().unwrap();
            let tok = c.listing_token();
            let names: HashSet<String> = ["other.txt"].into_iter().map(String::from).collect();
            assert!(c.mark_dir_complete(parent_ino, names, tok, now));
            c.insert_negative(parent_ino, "still_there.txt", now);
        }
        assert!(fs.cache.read().unwrap().is_negative(parent_ino, "still_there.txt", now));
        assert!(fs.cache.read().unwrap().dir_lacks(parent_ino, "still_there.txt", now));

        let unlink_item = PendingUnlinkItem {
            vol_id: 1,
            parent_ino,
            rel_path: "still_there.txt".to_string(),
            _parent_guard: fs.inflight_parent_unlinks.enter(parent_ino),
        };
        UnlinkBatcher::invalidate_failed_item(&fs.cache, &unlink_item);
        assert!(!fs.cache.read().unwrap().is_negative(parent_ino, "still_there.txt", now));
        assert!(!fs.cache.read().unwrap().dir_lacks(parent_ino, "still_there.txt", now));
        assert!(!fs.cache.read().unwrap().is_dir_complete(parent_ino, now));
    }

    #[tokio::test]
    async fn per_volume_read_only_and_dynamic_toggle_enforce_erofs() {
        let agent = crate::fuse::mock_agent::spawn().await;
        let vol1 = MountedVolume {
            vol_id: 1,
            name: "VolRoInit".into(),
            uuid: "11111111-1111-1111".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            dev_id: "disk3s1".into(),
            guest_mount_path: "/Volumes/VolRoInit".into(),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: false,
        };
        let vol2 = MountedVolume {
            vol_id: 2,
            name: "VolRw".into(),
            uuid: "22222222-2222-2222".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            dev_id: "disk3s2".into(),
            guest_mount_path: "/Volumes/VolRw".into(),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: false,
        };
        let vol3 = MountedVolume {
            vol_id: 3,
            name: "VolFormatRo".into(),
            uuid: "33333333-3333-3333".into(),
            fs_type: "ntfs".into(),
            role: "Data".into(),
            dev_id: "disk3s3".into(),
            guest_mount_path: "/Volumes/VolFormatRo".into(),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: true,
        };

        let cfg = FuseMountConfig::default()
            .with_initial_ro_vol_ids([1u32].into_iter().collect());
        let fs = make_mock_fs(&agent, cfg, &[vol1, vol2, vol3]).await;

        let routes = fs.routed_volumes();
        assert_eq!(routes.len(), 3);
        assert!(routes[0].read_only);
        assert!(!routes[1].read_only);
        assert!(routes[2].read_only);
        assert!(fs.vol_access().can_toggle_vol(1));
        assert!(fs.vol_access().can_toggle_vol(2));
        assert!(!fs.vol_access().can_toggle_vol(3));

        let make_hdr = |opcode: u32, nodeid: u64, unique: u64| FuseInHeader {
            opcode,
            nodeid,
            unique,
            ..Default::default()
        };
        let mut resp = Vec::new();
        let mut scratch = Vec::new();

        // VirtualRoot rejects W_OK access and mutating open with EROFS.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_ACCESS, FUSE_ROOT_ID, 1),
                as_bytes(&FuseAccessIn {
                    mask: libc::W_OK as u32,
                    padding: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, FUSE_ROOT_ID, 2),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_WRONLY as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));

        // Resolve synthetic root inodes for all three volumes.
        let mut vol_inos = [0u64; 3];
        for (idx, name) in [b"VolRoInit\0".as_slice(), b"VolRw\0", b"VolFormatRo\0"]
            .into_iter()
            .enumerate()
        {
            assert!(matches!(
                fs.dispatch(
                    &make_hdr(FUSE_LOOKUP, FUSE_ROOT_ID, 10 + idx as u64),
                    name,
                    &mut resp,
                    &mut scratch,
                )
                .await,
                FuseReply::Ok
            ));
            vol_inos[idx] = read_pod::<FuseEntryOut>(&resp).unwrap().nodeid;
        }
        let [v1_ino, v2_ino, v3_ino] = vol_inos;

        // Initially RO volume 1 rejects mutating ops with EROFS and zero RPCs.
        let mkdir_before = agent.count(Opcode::Mkdir);
        let mut mk_body = as_bytes(&FuseMkdirIn {
            mode: 0o755,
            umask: 0,
        })
        .to_vec();
        mk_body.extend_from_slice(b"blocked\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_MKDIR, v1_ino, 20), &mk_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));
        assert_eq!(agent.count(Opcode::Mkdir), mkdir_before);

        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_ACCESS, v1_ino, 21),
                as_bytes(&FuseAccessIn {
                    mask: libc::W_OK as u32,
                    padding: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));

        let mut sx_body = as_bytes(&FuseSetxattrInCompat { size: 1, flags: 0 }).to_vec();
        sx_body.extend_from_slice(b"user.test\0v");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_SETXATTR, v1_ino, 22), &sx_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_REMOVEXATTR, v1_ino, 23),
                b"user.test\0",
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));

        // RW volume 2 allows create + write.
        let mut create_body = as_bytes(&FuseCreateIn {
            flags: (libc::O_CREAT | libc::O_RDWR) as u32,
            mode: 0o644,
            umask: 0,
            open_flags: 0,
        })
        .to_vec();
        create_body.extend_from_slice(b"live.txt\0");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_CREATE, v2_ino, 30), &create_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let file_entry = read_pod::<FuseEntryOut>(&resp[..size_of::<FuseEntryOut>()]).unwrap();
        let file_open = read_pod::<FuseOpenOut>(&resp[size_of::<FuseEntryOut>()..]).unwrap();

        let mut wr_body = as_bytes(&FuseWriteIn {
            fh: file_open.fh,
            offset: 0,
            size: 5,
            write_flags: 0,
            lock_owner: 0,
            flags: 0,
            padding: 0,
        })
        .to_vec();
        wr_body.extend_from_slice(b"hello");
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, file_entry.nodeid, 31), &wr_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));

        // Switch volume 2 to RO while handle is still open.
        assert_eq!(fs.set_volume_read_only(2, true).await.unwrap(), true);
        assert!(fs.vol_access().is_vol_read_only(2));

        // Subsequent write and W_OK access on the already-open handle return EROFS.
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_WRITE, file_entry.nodeid, 32), &wr_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_ACCESS, file_entry.nodeid, 33),
                as_bytes(&FuseAccessIn {
                    mask: libc::W_OK as u32,
                    padding: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));

        // Kernel writeback `fuse_flush_times` (MTIME|CTIME|FH) is absorbed cleanly without EROFS,
        // whereas explicit userland `utimens` (without FH) still returns EROFS.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETATTR, file_entry.nodeid, 330),
                as_bytes(&FuseSetattrIn {
                    valid: FATTR_MTIME | FATTR_CTIME | FATTR_FH,
                    fh: file_open.fh,
                    mtime: 1_999_999_999,
                    ctime: 1_999_999_999,
                    ..FuseSetattrIn::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_SETATTR, file_entry.nodeid, 331),
                as_bytes(&FuseSetattrIn {
                    valid: FATTR_MTIME,
                    fh: 0,
                    mtime: 1_999_999_999,
                    ..FuseSetattrIn::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));

        // Read-only re-open after a rejected write forces FOPEN_DIRECT_IO to bypass stale kernel
        // page-cache / extended i_size pages.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_OPEN, file_entry.nodeid, 332),
                as_bytes(&FuseOpenIn {
                    flags: libc::O_RDONLY as u32,
                    open_flags: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        let ro_reopen = read_pod::<FuseOpenOut>(&resp).unwrap();
        assert_ne!(ro_reopen.open_flags & FOPEN_DIRECT_IO, 0);
        let _ = fs
            .dispatch(
                &make_hdr(FUSE_RELEASE, file_entry.nodeid, 333),
                as_bytes(&FuseReleaseIn {
                    fh: ro_reopen.fh,
                    ..FuseReleaseIn::default()
                }),
                &mut resp,
                &mut scratch,
            )
            .await;

        // Flush and release remain unblocked on the previously opened handle.
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_FLUSH, file_entry.nodeid, 34),
                as_bytes(&FuseFlushIn {
                    fh: file_open.fh,
                    unused: 0,
                    padding: 0,
                    lock_owner: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_RELEASE, file_entry.nodeid, 35),
                as_bytes(&FuseReleaseIn {
                    fh: file_open.fh,
                    flags: 0,
                    release_flags: 0,
                    lock_owner: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Ok
        ));

        // Switch volume 2 back to RW and volume 1 to RW; format-RO volume 3 stays locked.
        assert_eq!(fs.set_volume_read_only(2, false).await.unwrap(), false);
        assert_eq!(fs.set_volume_read_only(1, false).await.unwrap(), false);
        assert!(fs.set_volume_read_only(3, false).await.is_err());
        assert!(matches!(
            fs.dispatch(
                &make_hdr(FUSE_ACCESS, v3_ino, 36),
                as_bytes(&FuseAccessIn {
                    mask: libc::W_OK as u32,
                    padding: 0,
                }),
                &mut resp,
                &mut scratch,
            )
            .await,
            FuseReply::Errno(e) if e == libc::EROFS
        ));
        assert!(matches!(
            fs.dispatch(&make_hdr(FUSE_MKDIR, v1_ino, 37), &mk_body, &mut resp, &mut scratch)
                .await,
            FuseReply::Ok
        ));
        let _ = fs.drain_closes(Duration::from_secs(2)).await;
    }
}
