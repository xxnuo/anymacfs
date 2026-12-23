// SPDX-License-Identifier: Apache-2.0

//! Pure-Rust, VM-less, platform-independent read-only engine for Apple disks and images.
//!
//! Supports:
//! - Partition tables: GPT (512B and 4Kn), MBR, Apple Partition Map (APM), and bare volumes
//! - Disk images: UDIF `.dmg` (raw/zero/ADC/zlib/bzip2/LZFSE/LZMA via `atlas-dmg`)
//! - Filesystems: APFS (plain, multi-volume, FileVault software encryption, local snapshots),
//!   HFS+/HFSX (including journal replay and decmpfs), and CoreStorage (single-PV plain/FV2)
//! - Host files (`pread` / `seek_read`) and Linux raw block devices (`BLKGETSIZE64`)
//! - Bounded LRU block cache and bounded open-handle table

pub mod block;
pub mod container;
pub mod dmg;
pub mod error;
pub mod vfs;

pub use block::{
    CachedBlockSource, HostBlockSource, DEFAULT_CACHE_BLOCK_SIZE, DEFAULT_CACHE_MAX_BYTES,
};
pub use container::{RoDiskSession, RoFsKind, RoOpenOptions, RoSnapshotInfo, RoVolumeInfo};
pub use dmg::{is_dmg_file, open_dmg};
pub use error::{Result, RoError};
pub use vfs::{
    RoAttr, RoDirEntry, RoFileKind, RoStatFs, RoVfs, RoVfsOptions, FUSE_ROOT_ID,
};
