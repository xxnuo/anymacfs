pub mod cache;
#[cfg(target_os = "linux")]
pub mod fs;
#[cfg(target_os = "linux")]
pub mod ro;
#[cfg(target_os = "linux")]
pub mod session;

#[cfg(all(test, target_os = "linux"))]
mod e2e_tests;
#[cfg(all(test, target_os = "linux"))]
mod mock_agent;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[allow(unused_imports)]
pub use cache::{InodeTable, MetadataCache, NodeIdentity, SyntheticVolumeEntry};
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use fs::AnymacFs;
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use ro::mount_and_serve_ro;
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use session::{
    heal_stale_mount, is_mountpoint_in_mountinfo, mount_and_serve, unmount_path, FuseSessionHandle,
};

#[cfg(target_os = "windows")]
pub use win_bridge::{
    heal_stale_mount, is_mountpoint_in_mountinfo, mount_and_serve, mount_and_serve_ro,
    unmount_path, FuseSessionHandle,
};

#[cfg(target_os = "windows")]
mod win_bridge {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    use anymacfs_proto::control::MountedVolume;

    use super::{FuseCounters, FuseError, FuseMountConfig, FuseStatsSnapshot, MountedVolumeRoute};
    use crate::net::AgentPool;
    use crate::winfsp::ro::WinFspSessionHandle as WinRoHandle;
    use crate::winfsp::rw::WinFspRwHandle as WinRwHandle;

    enum WinHandleInner {
        Ro(WinRoHandle),
        Rw(WinRwHandle),
    }

    pub struct FuseSessionHandle {
        pub routed_volumes: Vec<MountedVolumeRoute>,
        inner: WinHandleInner,
    }

    impl std::fmt::Debug for FuseSessionHandle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FuseSessionHandle")
                .field("mount_point", &self.mount_point())
                .field("routed_volumes", &self.routed_volumes.len())
                .finish()
        }
    }

    #[allow(dead_code)]
    impl FuseSessionHandle {
        pub fn mount_point(&self) -> &Path {
            match &self.inner {
                WinHandleInner::Ro(h) => h.mount_point(),
                WinHandleInner::Rw(h) => h.mount_point(),
            }
        }

        pub fn routed_volumes(&self) -> &[MountedVolumeRoute] {
            &self.routed_volumes
        }

        pub fn counters(&self) -> &Arc<FuseCounters> {
            match &self.inner {
                WinHandleInner::Ro(h) => h.counters(),
                WinHandleInner::Rw(h) => h.counters(),
            }
        }

        pub fn stats(&self) -> FuseStatsSnapshot {
            match &self.inner {
                WinHandleInner::Ro(h) => h.stats(),
                WinHandleInner::Rw(h) => h.stats(),
            }
        }

        pub fn last_activity_ms(&self) -> &Arc<AtomicU64> {
            match &self.inner {
                WinHandleInner::Ro(h) => h.last_activity_ms(),
                WinHandleInner::Rw(h) => h.last_activity_ms(),
            }
        }

        pub fn last_activity_epoch_ms(&self) -> u64 {
            match &self.inner {
                WinHandleInner::Ro(h) => h.last_activity_epoch_ms(),
                WinHandleInner::Rw(h) => h.last_activity_epoch_ms(),
            }
        }

        pub fn set_shutting_down(&self, val: bool) {
            match &self.inner {
                WinHandleInner::Ro(h) => h.set_shutting_down(val),
                WinHandleInner::Rw(h) => h.set_shutting_down(val),
            }
        }

        pub fn is_shutting_down(&self) -> bool {
            match &self.inner {
                WinHandleInner::Ro(h) => h.is_shutting_down(),
                WinHandleInner::Rw(h) => h.is_shutting_down(),
            }
        }

        pub async fn unmount(&mut self) -> Result<(), FuseError> {
            match &mut self.inner {
                WinHandleInner::Ro(h) => h.unmount().await,
                WinHandleInner::Rw(h) => h.unmount().await,
            }
        }

        pub fn unmount_blocking(&mut self) -> Result<(), FuseError> {
            match &mut self.inner {
                WinHandleInner::Ro(h) => h.unmount_blocking(),
                WinHandleInner::Rw(h) => h.unmount_blocking(),
            }
        }
    }

    pub fn is_mountpoint_in_mountinfo(mount_point: &Path, _fuse_only: bool) -> bool {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
        };

        let s = mount_point.to_string_lossy();
        let trimmed = s.trim_end_matches(&['\\', '/'][..]);
        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
            Path::new(&format!("{trimmed}\\")).exists()
        } else {
            let mut wide: Vec<u16> = mount_point.as_os_str().encode_wide().collect();
            while matches!(wide.last().copied(), Some(c) if c == b'\\' as u16 || c == b'/' as u16)
            {
                wide.pop();
            }
            if wide.is_empty() {
                return false;
            }
            wide.push(0);
            let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
            attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
    }

    pub fn heal_stale_mount(mount_point: &Path) -> Result<(), FuseError> {
        crate::disk::cleanup_stale_fuse_mount(mount_point).map_err(|e| {
            FuseError::StaleMountCleanup {
                path: mount_point.to_path_buf(),
                reason: e.to_string(),
            }
        })
    }

    pub fn unmount_path(mount_point: &Path) -> Result<(), FuseError> {
        let s = mount_point.to_string_lossy();
        let is_drive = s.len() == 2 && s.as_bytes()[1] == b':';
        if !is_drive && mount_point.is_dir() {
            let _ = std::fs::remove_dir(mount_point);
        }
        Ok(())
    }

    pub async fn mount_and_serve_ro(
        cfg: FuseMountConfig,
        vfs: Arc<anymacfs_ro::RoVfs>,
        volumes: &[MountedVolume],
    ) -> Result<FuseSessionHandle, FuseError> {
        let h = crate::winfsp::ro::mount_and_serve_ro(cfg, vfs, volumes).await?;
        let routed_volumes = h.routed_volumes().to_vec();
        Ok(FuseSessionHandle {
            routed_volumes,
            inner: WinHandleInner::Ro(h),
        })
    }

    pub async fn mount_and_serve(
        cfg: FuseMountConfig,
        pool: Arc<AgentPool>,
        volumes: &[MountedVolume],
    ) -> Result<FuseSessionHandle, FuseError> {
        let h = crate::winfsp::rw::mount_and_serve(cfg, pool, volumes).await?;
        let routed_volumes = h.routed_volumes().to_vec();
        Ok(FuseSessionHandle {
            routed_volumes,
            inner: WinHandleInner::Rw(h),
        })
    }

    #[allow(dead_code)]
    fn _assert_send_sync() {
        fn assert_send<T: Send>() {}
        assert_send::<FuseSessionHandle>();
        let _ = PathBuf::new();
    }
}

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

#[cfg(all(test, target_os = "windows"))]
mod win_tests {
    use super::*;

    #[test]
    fn plain_empty_directory_is_not_treated_as_mounted() {
        let tmp = std::env::temp_dir().join(format!(
            "anymacfs_win_mp_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        assert!(
            !is_mountpoint_in_mountinfo(&tmp, false),
            "plain empty directory without FILE_ATTRIBUTE_REPARSE_POINT must not be reported as mounted"
        );
        let nonexistent = tmp.join("does_not_exist");
        assert!(!is_mountpoint_in_mountinfo(&nonexistent, false));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
