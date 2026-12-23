pub mod cache;
pub mod fs;
pub mod ro;
pub mod session;

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod mock_agent;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[allow(unused_imports)]
pub use cache::{InodeTable, MetadataCache, NodeIdentity, SyntheticVolumeEntry};
#[allow(unused_imports)]
pub use fs::AnymacFs;
#[allow(unused_imports)]
pub use ro::mount_and_serve_ro;
#[allow(unused_imports)]
pub use session::{heal_stale_mount, mount_and_serve, unmount_path, FuseSessionHandle};

use crate::config::RuntimeConfig;

/// Configuration for mounting and running the pure-Rust `/dev/fuse` filesystem.
#[derive(Debug, Clone)]
pub struct FuseMountConfig {
    pub mount_point: PathBuf,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    /// Number of concurrent `/dev/fuse` reader/worker tasks (`0` = auto).
    pub worker_count: usize,
    /// `true` when the guest target disk uses a multi-queue bus (`virtio-blk` or `nvme`),
    /// enabling higher bulk I/O overlap (`READ_QD=4`, 16-way sharded `WRITE_QD=3`, `max_readahead=2 MiB`).
    /// `false` preserves `QD=1` ordered bulk I/O and `2 MiB` readahead for single-queue USB BOT.
    pub fast_disk_bus: bool,
}

impl Default for FuseMountConfig {
    fn default() -> Self {
        Self {
            mount_point: PathBuf::new(),
            read_only: false,
            ignore_permissions: false,
            puid: 0,
            pgid: 0,
            worker_count: 0,
            fast_disk_bus: false,
        }
    }
}

impl FuseMountConfig {
    pub fn from_runtime_config(cfg: &RuntimeConfig) -> Self {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(8, 32))
            .unwrap_or(8);
        Self {
            mount_point: cfg.mount_point.clone(),
            read_only: cfg.read_only,
            ignore_permissions: cfg.ignore_permissions,
            puid: cfg.puid,
            pgid: cfg.pgid,
            worker_count: workers,
            fast_disk_bus: false,
        }
    }

    pub fn with_fast_disk_bus(mut self, fast_disk_bus: bool) -> Self {
        self.fast_disk_bus = fast_disk_bus;
        self
    }

    pub fn effective_workers(&self) -> usize {
        if self.worker_count == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(8, 32))
                .unwrap_or(8)
        } else {
            self.worker_count.clamp(1, 64)
        }
    }
}

/// Snapshot of FUSE data-plane counters for `status` and WebUI telemetry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FuseStatsSnapshot {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub ops_total: u64,
    pub cache_hits: u64,
}

/// Lock-free atomic FUSE I/O and cache telemetry counters.
#[derive(Debug, Default)]
pub struct FuseCounters {
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub ops_total: AtomicU64,
    pub cache_hits: AtomicU64,
}

impl FuseCounters {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn inc_ops(&self) {
        self.ops_total.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_cache_hits(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn add_read_bytes(&self, n: u64) {
        self.read_bytes.fetch_add(n, Ordering::Relaxed);
    }

    #[inline]
    pub fn add_write_bytes(&self, n: u64) {
        self.write_bytes.fetch_add(n, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> FuseStatsSnapshot {
        FuseStatsSnapshot {
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
            ops_total: self.ops_total.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
        }
    }
}

/// Negotiated kernel FUSE protocol capabilities reported after `FUSE_INIT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FuseCapabilitiesInfo {
    pub proto_major: u32,
    pub proto_minor: u32,
    pub writeback_cache: bool,
    pub async_read: bool,
    pub parallel_dirops: bool,
    pub readdirplus: bool,
    pub splice: bool,
    pub max_write: u32,
    pub max_readahead: u32,
    pub io_uring_active: bool,
}

/// Volume routing entry exposed by `AnymacFs` for `status` and `/api/v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountedVolumeRoute {
    pub vol_id: u32,
    pub name: String,
    pub uuid: String,
    pub dev_id: String,
    pub mount_subpath: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub read_only: bool,
}

#[derive(Debug, Error)]
pub enum FuseError {
    #[error("invalid FUSE mount configuration: {0}")]
    InvalidConfig(String),

    #[error("FUSE mountpoint I/O error at {path}: {source}")]
    MountPointIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to heal stale FUSE mount at {path}: {reason}")]
    StaleMountCleanup { path: PathBuf, reason: String },

    #[error("failed to mount FUSE filesystem at {path}: {reason}")]
    MountFailed { path: PathBuf, reason: String },

    #[error("FUSE_INIT handshake failed: {0}")]
    InitFailed(String),

    #[error("failed to unmount FUSE filesystem at {path}: {reason}")]
    UnmountFailed { path: PathBuf, reason: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
