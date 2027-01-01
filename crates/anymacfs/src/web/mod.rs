pub mod api;
pub mod assets;
pub mod resources;

pub use resources::{ResourceSampler, ResourceUsageSnapshot};

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anymacfs_proto::control::{
    CreateSnapshotResponse, ListDisksResponse, ListSnapshotsResponse, UnlockVolumeResponse,
};
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::config::RuntimeConfig;
use crate::config_store::PersistedConfig;
use crate::lifecycle::{
    CtrlStatusResponse, IoStatsSnapshot, MountedDiskEntry, MountedVolumeStatus, SessionPhase,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const MAX_LOG_LINES: usize = 2000;

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum WebControllerError {
    #[error("{0}")]
    BadRequest(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Forbidden(String),

    #[error("{0}")]
    Conflict(String),

    #[error("{message}")]
    MountBusy {
        message: String,
        busy_processes: Vec<crate::disk::BusyProcessInfo>,
    },

    #[error("{0}")]
    Unauthorized(String),

    #[error("{0}")]
    ServiceUnavailable(String),

    #[error("{0}")]
    Internal(String),
}

impl WebControllerError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Conflict(_) | Self::MountBusy { .. } => StatusCode::CONFLICT,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "bad_request",
            Self::NotFound(_) => "not_found",
            Self::Forbidden(_) => "permission_denied",
            Self::Conflict(_) => "conflict",
            Self::MountBusy { .. } => "mount_busy",
            Self::Unauthorized(_) => "unauthorized",
            Self::ServiceUnavailable(_) => "service_unavailable",
            Self::Internal(_) => "internal_error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostPartitionInfo {
    pub index: u32,
    pub name: String,
    pub type_guid: String,
    pub fs_type: String,
    pub start_lba: u64,
    pub size_bytes: u64,
    #[serde(default)]
    pub encrypted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostDiskInfo {
    pub path: String,
    pub kind: String,
    pub size_bytes: u64,
    pub model: String,
    pub removable: bool,
    pub read_only: bool,
    pub mounted_on_host: bool,
    #[serde(default)]
    pub is_system_disk: bool,
    pub has_apple_fs: bool,
    #[serde(default)]
    pub is_4kn: bool,
    #[serde(default)]
    pub usb_external: bool,
    #[serde(default)]
    pub access_denied: bool,
    #[serde(default)]
    pub logical_sector_size: u32,
    #[serde(default)]
    pub physical_sector_size: u32,
    #[serde(default)]
    pub partitions: Vec<HostPartitionInfo>,
    pub recommended_mount_cmd: String,
    #[serde(default)]
    pub format_label: Option<String>,
    #[serde(default)]
    pub format_detail: Option<String>,
    #[serde(default)]
    pub format_read_only: bool,
    #[serde(default)]
    pub unsupported_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiskListResult {
    pub disks: Vec<HostDiskInfo>,
    #[serde(default)]
    pub guest_disks: Option<ListDisksResponse>,
}

#[derive(Clone, Default, Deserialize)]
pub struct MountParams {
    pub target: String,
    #[serde(default)]
    pub mount_point: Option<PathBuf>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub ignore_permissions: Option<bool>,
    #[serde(default)]
    pub puid: Option<u32>,
    #[serde(default)]
    pub pgid: Option<u32>,
    #[serde(default)]
    pub volume: Option<String>,
    #[serde(default)]
    pub snapshot: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    #[serde(default)]
    pub fast_boot: Option<bool>,
    #[serde(default)]
    pub macos_version: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub disk_bus: Option<String>,
    #[serde(default)]
    pub read_only_partitions: Vec<u32>,
    #[serde(default)]
    pub read_only_volumes: Vec<String>,
    #[serde(default)]
    pub auto_unmount_host_conflicts: bool,
    #[serde(skip)]
    pub peer_mount_base: Option<PathBuf>,
}

impl MountParams {
    /// Extracts the passphrase wrapped in `Zeroizing<String>`, clearing the field in `self`.
    pub fn take_passphrase_zeroizing(&mut self) -> Option<Zeroizing<String>> {
        self.passphrase.take().map(Zeroizing::new)
    }
}

impl fmt::Debug for MountParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MountParams")
            .field("target", &self.target)
            .field("mount_point", &self.mount_point)
            .field("read_only", &self.read_only)
            .field("ignore_permissions", &self.ignore_permissions)
            .field("puid", &self.puid)
            .field("pgid", &self.pgid)
            .field("volume", &self.volume)
            .field("snapshot", &self.snapshot)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("key_file", &self.key_file)
            .field("fast_boot", &self.fast_boot)
            .field("macos_version", &self.macos_version)
            .field("engine", &self.engine)
            .field("disk_bus", &self.disk_bus)
            .field("read_only_partitions", &self.read_only_partitions)
            .field("read_only_volumes", &self.read_only_volumes)
            .field(
                "auto_unmount_host_conflicts",
                &self.auto_unmount_host_conflicts,
            )
            .field("peer_mount_base", &self.peer_mount_base)
            .finish()
    }
}

impl Drop for MountParams {
    fn drop(&mut self) {
        if let Some(ref mut p) = self.passphrase {
            p.zeroize();
        }
    }
}

#[derive(Clone, Deserialize)]
pub struct UnlockParams {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default, alias = "dev_id")]
    pub device: String,
    #[serde(default)]
    pub passphrase: String,
    #[serde(default)]
    pub skip_locked: bool,
}

impl UnlockParams {
    /// Extracts the passphrase wrapped in `Zeroizing<String>`, clearing the field in `self`.
    pub fn take_passphrase_zeroizing(&mut self) -> Zeroizing<String> {
        let mut s = std::mem::take(&mut self.passphrase);
        let out = Zeroizing::new(s.clone());
        s.zeroize();
        out
    }
}

impl fmt::Debug for UnlockParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnlockParams")
            .field("mount_id", &self.mount_id)
            .field("device", &self.device)
            .field("passphrase", &"<redacted>")
            .field("skip_locked", &self.skip_locked)
            .finish()
    }
}

impl Drop for UnlockParams {
    fn drop(&mut self) {
        self.passphrase.zeroize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnmountParams {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(default = "default_true")]
    pub stop_vm: bool,
}

impl Default for UnmountParams {
    fn default() -> Self {
        Self {
            mount_id: None,
            target: None,
            all: false,
            force: false,
            stop_vm: true,
        }
    }
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnmountResult {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetVolumeAccessParams {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default)]
    pub vol_id: Option<u32>,
    #[serde(default, alias = "dev_id")]
    pub device: Option<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetVolumeAccessResult {
    pub ok: bool,
    pub mount_id: String,
    pub vol_id: u32,
    pub device: String,
    pub name: String,
    pub read_only: bool,
    pub can_toggle_read_only: bool,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FsckVolumeParams {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default, alias = "dev_id")]
    pub device: Option<String>,
    #[serde(default)]
    pub repair: bool,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsckVolumeResult {
    pub ok: bool,
    pub mount_id: String,
    pub device: String,
    #[serde(default)]
    pub volume_name: Option<String>,
    pub fs_type: String,
    pub mode: String,
    pub clean: bool,
    pub repaired: bool,
    pub remounted: bool,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub summary: String,
    pub output: String,
    #[serde(default)]
    pub warning: Option<String>,
}

pub(crate) fn collect_ro_volume_selectors(volumes: &[MountedVolumeStatus]) -> Vec<String> {
    volumes
        .iter()
        .filter(|v| v.read_only && v.can_toggle_read_only)
        .filter_map(|v| {
            let uuid = v.uuid.trim();
            if !uuid.is_empty() {
                return Some(uuid.to_string());
            }
            let dev = v.dev.trim();
            if !dev.is_empty() {
                return Some(dev.to_string());
            }
            let name = v.name.trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
            None
        })
        .collect()
}

/// Decoupled controller interface injected by `main.rs` (M3-Integrator) so `web/`
/// does not directly depend on CLI wiring while cleanly driving disk scan, mount,
/// FileVault unlock, reverse unmount, and guest `OP_SHELL_PTY`.
pub trait MountController: Send + Sync {
    fn list_disks(&self) -> BoxFuture<'_, Result<DiskListResult, WebControllerError>>;

    fn mount(&self, params: MountParams) -> BoxFuture<'_, Result<(), WebControllerError>>;

    fn mount_with_id(
        &self,
        _mount_id: String,
        params: MountParams,
    ) -> BoxFuture<'_, Result<(), WebControllerError>> {
        self.mount(params)
    }

    fn unlock(
        &self,
        params: UnlockParams,
    ) -> BoxFuture<'_, Result<UnlockVolumeResponse, WebControllerError>>;

    fn unmount(
        &self,
        params: UnmountParams,
    ) -> BoxFuture<'_, Result<UnmountResult, WebControllerError>>;

    fn list_snapshots(
        &self,
        dev_id: String,
    ) -> BoxFuture<'_, Result<ListSnapshotsResponse, WebControllerError>>;

    fn create_snapshot(
        &self,
        dev_id: String,
        snapshot_name: String,
    ) -> BoxFuture<'_, Result<CreateSnapshotResponse, WebControllerError>>;

    fn set_volume_access(
        &self,
        _params: SetVolumeAccessParams,
    ) -> BoxFuture<'_, Result<SetVolumeAccessResult, WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "当前控制器不支持动态切换分区读写状态".to_string(),
            ))
        })
    }

    fn fsck_volume(
        &self,
        _params: FsckVolumeParams,
    ) -> BoxFuture<'_, Result<FsckVolumeResult, WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "当前控制器不支持文件系统体检与修复".to_string(),
            ))
        })
    }

    fn sleep_now(&self) -> BoxFuture<'_, Result<usize, WebControllerError>> {
        Box::pin(async move {
            self.unmount(UnmountParams {
                mount_id: None,
                target: None,
                all: true,
                force: false,
                stop_vm: true,
            })
            .await?;
            Ok(0)
        })
    }
}

/// Minimal fallback controller for standalone testing or unmounted previews.
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct NoopMountController;

impl MountController for NoopMountController {
    fn list_disks(&self) -> BoxFuture<'_, Result<DiskListResult, WebControllerError>> {
        Box::pin(async { Ok(DiskListResult::default()) })
    }

    fn mount(&self, _params: MountParams) -> BoxFuture<'_, Result<(), WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "未注入挂载控制器".to_string(),
            ))
        })
    }

    fn unlock(
        &self,
        _params: UnlockParams,
    ) -> BoxFuture<'_, Result<UnlockVolumeResponse, WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "当前无等待解锁的虚拟机会话".to_string(),
            ))
        })
    }

    fn unmount(
        &self,
        _params: UnmountParams,
    ) -> BoxFuture<'_, Result<UnmountResult, WebControllerError>> {
        Box::pin(async {
            Ok(UnmountResult {
                ok: true,
                message: "当前未挂载任何磁盘".to_string(),
                warnings: Vec::new(),
            })
        })
    }

    fn list_snapshots(
        &self,
        _dev_id: String,
    ) -> BoxFuture<'_, Result<ListSnapshotsResponse, WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "macOS Recovery 虚拟机未运行，无法查询快照".to_string(),
            ))
        })
    }

    fn create_snapshot(
        &self,
        _dev_id: String,
        _snapshot_name: String,
    ) -> BoxFuture<'_, Result<CreateSnapshotResponse, WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "macOS Recovery 虚拟机未运行，无法创建快照".to_string(),
            ))
        })
    }
}

pub fn detect_runtime_mode() -> String {
    if crate::config::is_container_env() {
        "container".to_string()
    } else {
        "native".to_string()
    }
}

pub fn format_host_usage_hint(runtime_mode: &str, mount_point: &std::path::Path) -> String {
    format_host_usage_hint_for_mode(runtime_mode, mount_point, false)
}

pub fn format_host_usage_hint_for_mode(
    runtime_mode: &str,
    mount_point: &std::path::Path,
    read_only: bool,
) -> String {
    let verb = if read_only { "只读访问" } else { "读写" };
    if runtime_mode == "native" {
        format!("宿主机可直接原生{verb} {}", mount_point.display())
    } else {
        format!(
            "宿主机可直接{verb} {}（Docker 部署需使用 :rshared 挂载传播）",
            mount_point.display()
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotplugPromptEvent {
    pub seq: u64,
    pub device: String,
    pub model: String,
    pub size_bytes: u64,
    pub has_apple_fs: bool,
    pub fs_summary: String,
    pub detected_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebSessionSnapshot {
    pub state: SessionPhase,
    pub phase: SessionPhase,
    pub pid: u32,
    pub target: Option<String>,
    pub mount_point: PathBuf,
    pub host_usage_hint: String,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    pub macos_version: String,
    #[serde(default)]
    pub default_engine: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    pub disk_bus: String,
    pub network_mode: String,
    pub mtu: u32,
    pub fast_boot: bool,
    #[serde(default)]
    pub active_snapshot: Option<String>,
    #[serde(default)]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub auto_slept: bool,
    #[serde(default)]
    pub last_target: Option<String>,
    #[serde(default)]
    pub recent_hotplug: Option<String>,
    #[serde(default)]
    pub hotplug_seq: u64,
    #[serde(default)]
    pub recent_hotplug_event: Option<HotplugPromptEvent>,
    #[serde(default)]
    pub disk_topology_seq: u64,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub stage_detail: Option<String>,
    #[serde(default)]
    pub stage_pct: Option<u8>,
    #[serde(default)]
    pub desktop_gui: bool,
    #[serde(default)]
    pub snapshot_cached: bool,
    pub volumes: Vec<MountedVolumeStatus>,
    #[serde(default)]
    pub mounts: Vec<MountedDiskEntry>,
    pub stats: IoStatsSnapshot,
    #[serde(default)]
    pub resources: ResourceUsageSnapshot,
    pub error: Option<String>,
    pub auth_required: bool,
    pub web_mode: bool,
    pub runtime_mode: String,
    pub kvm_available: bool,
    #[serde(default)]
    pub effective_uid: u32,
}

impl WebSessionSnapshot {
    pub fn from_runtime_config(
        cfg: &RuntimeConfig,
        initial_phase: SessionPhase,
        auth_required: bool,
        web_mode: bool,
    ) -> Self {
        let runtime_mode = detect_runtime_mode();
        let kvm_available = crate::config::probe_kvm_rw();
        let desktop_gui = crate::config::has_desktop_gui_session();
        let privileged = crate::desktop::is_privileged_user();
        let effective_uid = if privileged { 0 } else { 1000 };
        let snapshot_cached = crate::qemu::snapshot::list_snapshots(&cfg.cache_dir)
            .ok()
            .is_some_and(|snaps| snaps.iter().any(|s| s.complete_files));
        let host_usage_hint = format_host_usage_hint(&runtime_mode, &cfg.mount_point);
        Self {
            state: initial_phase,
            phase: initial_phase,
            pid: std::process::id(),
            target: cfg.target.clone(),
            mount_point: cfg.mount_point.clone(),
            host_usage_hint,
            read_only: cfg.read_only || cfg.snapshot.is_some(),
            ignore_permissions: cfg.ignore_permissions,
            puid: cfg.puid,
            pgid: cfg.pgid,
            macos_version: cfg.macos_version.as_str().to_string(),
            default_engine: Some(cfg.engine.as_str().to_string()),
            engine: None,
            disk_bus: cfg.disk_bus.resolve_effective().as_str().to_string(),
            network_mode: if initial_phase == SessionPhase::Idle {
                "idle".to_string()
            } else {
                "initializing".to_string()
            },
            mtu: cfg.agent_mtu,
            fast_boot: cfg.fast_boot,
            active_snapshot: cfg.snapshot.clone(),
            idle_timeout_secs: cfg.idle_timeout_secs,
            auto_slept: false,
            last_target: cfg.target.clone(),
            recent_hotplug: None,
            hotplug_seq: 0,
            recent_hotplug_event: None,
            disk_topology_seq: 0,
            stage: None,
            stage_detail: None,
            stage_pct: None,
            desktop_gui,
            snapshot_cached,
            volumes: Vec::new(),
            mounts: Vec::new(),
            stats: IoStatsSnapshot::default(),
            resources: ResourceUsageSnapshot::default(),
            error: None,
            auth_required,
            web_mode,
            runtime_mode,
            kvm_available,
            effective_uid,
        }
    }

    pub fn set_phase(&mut self, phase: SessionPhase) {
        self.state = phase;
        self.phase = phase;
    }

    pub fn apply_ctrl_status(&mut self, st: CtrlStatusResponse) {
        self.state = st.phase;
        self.phase = st.phase;
        self.pid = st.pid;
        if st.target.is_some() {
            self.last_target = st.target.clone();
        }
        self.target = st.target;
        self.mount_point = st.mount_point.clone();
        self.host_usage_hint = format_host_usage_hint(&self.runtime_mode, &st.mount_point);
        self.read_only = st.read_only;
        self.ignore_permissions = st.ignore_permissions;
        self.puid = st.puid;
        self.pgid = st.pgid;
        self.macos_version = st.macos_version;
        self.engine = st.engine;
        self.disk_bus = st.disk_bus;
        self.network_mode = st.network_mode;
        self.mtu = st.mtu;
        self.fast_boot = st.fast_boot;
        self.active_snapshot = st.active_snapshot;
        self.stage = st.stage;
        self.stage_detail = st.stage_detail;
        self.stage_pct = st.stage_pct;
        if st.phase == SessionPhase::Mounted {
            self.auto_slept = false;
            self.snapshot_cached = true;
        }
        self.volumes = st.volumes;
        self.mounts = st.mounts;
        self.stats = st.stats;
        self.error = st.error;
        self.kvm_available = crate::config::probe_kvm_rw();
    }

    /// Recomputes backwards-compatible top-level aggregate fields from `self.mounts`.
    pub fn recompute_aggregate_from_mounts(&mut self, base_cfg: &RuntimeConfig) {
        if self.mounts.is_empty() {
            let auto_slept = self.auto_slept;
            let last_target = self.last_target.clone();
            let recent_hotplug = self.recent_hotplug.clone();
            let hotplug_seq = self.hotplug_seq;
            let recent_hotplug_event = self.recent_hotplug_event.clone();
            let disk_topology_seq = self.disk_topology_seq;
            let idle_timeout_secs = self.idle_timeout_secs;
            self.reset_to_idle(base_cfg);
            self.auto_slept = auto_slept;
            self.last_target = last_target;
            self.recent_hotplug = recent_hotplug;
            self.hotplug_seq = hotplug_seq;
            self.recent_hotplug_event = recent_hotplug_event;
            self.disk_topology_seq = disk_topology_seq;
            self.idle_timeout_secs = idle_timeout_secs;
            return;
        }

        let has_mounted = self.mounts.iter().any(|m| m.phase == SessionPhase::Mounted);
        let has_locked = self.mounts.iter().any(|m| m.phase == SessionPhase::Locked);
        let has_booting = self.mounts.iter().any(|m| m.phase == SessionPhase::Booting);
        let has_unmounting = self
            .mounts
            .iter()
            .any(|m| m.phase == SessionPhase::Unmounting);

        let agg_phase = if has_mounted {
            SessionPhase::Mounted
        } else if has_locked {
            SessionPhase::Locked
        } else if has_booting {
            SessionPhase::Booting
        } else if has_unmounting {
            SessionPhase::Unmounting
        } else {
            SessionPhase::Error
        };
        self.set_phase(agg_phase);

        if matches!(agg_phase, SessionPhase::Mounted | SessionPhase::Booting) {
            self.auto_slept = false;
        }
        if agg_phase == SessionPhase::Mounted {
            self.snapshot_cached = true;
        }

        let mut agg_vols = Vec::new();
        let mut agg_stats = IoStatsSnapshot::default();
        for m in &self.mounts {
            agg_stats.read_bytes = agg_stats.read_bytes.saturating_add(m.stats.read_bytes);
            agg_stats.write_bytes = agg_stats.write_bytes.saturating_add(m.stats.write_bytes);
            agg_stats.ops_total = agg_stats.ops_total.saturating_add(m.stats.ops_total);
            if m.phase == SessionPhase::Mounted {
                agg_vols.extend(m.volumes.iter().cloned());
            }
        }
        self.volumes = agg_vols;
        self.stats = agg_stats;
        self.engine = crate::lifecycle::summarize_engines(&self.mounts);

        if self.mounts.len() == 1 {
            let m = &self.mounts[0];
            self.target = Some(m.target.clone());
            if !m.target.trim().is_empty() {
                self.last_target = Some(m.target.clone());
            }
            self.mount_point = m.mount_point.clone();
            self.host_usage_hint = m
                .host_usage_hint
                .clone()
                .unwrap_or_else(|| format_host_usage_hint(&self.runtime_mode, &m.mount_point));
            self.read_only = m.read_only;
            self.ignore_permissions = m.ignore_permissions;
            self.active_snapshot = m.active_snapshot.clone();
            if let Some(ref bus) = m.disk_bus {
                self.disk_bus = bus.clone();
            }
            self.stage = m.stage.clone();
            self.stage_detail = m.stage_detail.clone();
            self.stage_pct = m.stage_pct;
            self.error = m.error.clone();
        } else {
            let primary = self
                .mounts
                .iter()
                .find(|m| m.phase == SessionPhase::Mounted)
                .or_else(|| self.mounts.first())
                .unwrap();
            self.target = Some(primary.target.clone());
            if !primary.target.trim().is_empty() {
                self.last_target = Some(primary.target.clone());
            }
            self.mount_point = base_cfg.mount_point.clone();
            self.host_usage_hint =
                format_host_usage_hint(&self.runtime_mode, &base_cfg.mount_point);
            self.read_only = if has_mounted {
                self.mounts
                    .iter()
                    .filter(|m| m.phase == SessionPhase::Mounted)
                    .all(|m| m.read_only)
            } else {
                self.mounts.iter().all(|m| m.read_only)
            };
            self.active_snapshot = primary.active_snapshot.clone();
            if matches!(agg_phase, SessionPhase::Booting | SessionPhase::Unmounting) {
                let stage_entry = self
                    .mounts
                    .iter()
                    .find(|m| m.phase == agg_phase)
                    .unwrap_or(primary);
                self.stage = stage_entry.stage.clone();
                self.stage_detail = stage_entry.stage_detail.clone();
                self.stage_pct = stage_entry.stage_pct;
            } else {
                self.stage = None;
                self.stage_detail = None;
                self.stage_pct = None;
            }
            self.error = if agg_phase == SessionPhase::Error {
                self.mounts.iter().find_map(|m| m.error.clone())
            } else {
                None
            };
        }
    }

    pub fn reset_to_idle(&mut self, cfg: &RuntimeConfig) {
        self.set_phase(SessionPhase::Idle);
        self.target = None;
        self.mount_point = cfg.mount_point.clone();
        self.host_usage_hint = format_host_usage_hint(&self.runtime_mode, &cfg.mount_point);
        self.read_only = cfg.read_only;
        self.ignore_permissions = cfg.ignore_permissions;
        self.puid = cfg.puid;
        self.pgid = cfg.pgid;
        self.macos_version = cfg.macos_version.as_str().to_string();
        self.default_engine = Some(cfg.engine.as_str().to_string());
        self.engine = None;
        self.disk_bus = cfg.disk_bus.resolve_effective().as_str().to_string();
        self.network_mode = "idle".to_string();
        self.mtu = cfg.agent_mtu;
        self.fast_boot = cfg.fast_boot;
        self.active_snapshot = None;
        self.stage = None;
        self.stage_detail = None;
        self.stage_pct = None;
        self.desktop_gui = crate::config::has_desktop_gui_session();
        self.snapshot_cached = crate::qemu::snapshot::list_snapshots(&cfg.cache_dir)
            .ok()
            .is_some_and(|snaps| snaps.iter().any(|s| s.complete_files));
        self.volumes.clear();
        self.mounts.clear();
        self.stats = IoStatsSnapshot::default();
        self.error = None;
        self.kvm_available = crate::config::probe_kvm_rw();
    }
}

#[derive(Clone)]
pub struct WebAuthPolicy {
    pub auth_required: bool,
    pub expected_token: Option<Zeroizing<String>>,
    pub auto_generated: bool,
}

impl fmt::Debug for WebAuthPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAuthPolicy")
            .field("auth_required", &self.auth_required)
            .field(
                "expected_token",
                &self.expected_token.as_ref().map(|_| "<redacted>"),
            )
            .field("auto_generated", &self.auto_generated)
            .finish()
    }
}

impl WebAuthPolicy {
    pub fn from_config(cfg: &RuntimeConfig, print_generated: bool) -> Self {
        if let Some(ref tok) = cfg.web_token {
            if !tok.is_empty() {
                return Self {
                    auth_required: true,
                    expected_token: Some(Zeroizing::new(tok.expose().to_string())),
                    auto_generated: false,
                };
            }
        }

        if cfg.web_bind.is_loopback() || cfg.web_no_auth {
            return Self {
                auth_required: false,
                expected_token: None,
                auto_generated: false,
            };
        }

        // Non-loopback bind without WEB_TOKEN and without WEB_NO_AUTH=true:
        // generate a 32-hex-char CSPRNG Bearer Token and display it once.
        let mut raw = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut raw);
        let generated = hex::encode(raw);
        if print_generated {
            println!("WebUI 访问令牌 (WEB_TOKEN): {generated}");
        }

        Self {
            auth_required: true,
            expected_token: Some(Zeroizing::new(generated)),
            auto_generated: true,
        }
    }

    pub fn verify(&self, candidate: Option<&str>) -> bool {
        if !self.auth_required {
            return true;
        }
        let Some(ref expected) = self.expected_token else {
            return false;
        };
        let Some(got) = candidate else {
            return false;
        };
        constant_time_eq_str(expected.as_str(), got)
    }
}

#[inline]
pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let max_len = ab.len().max(bb.len());
    let mut diff: u8 = if ab.len() == bb.len() { 0 } else { 1 };
    for i in 0..max_len {
        let x = ab.get(i).copied().unwrap_or(0);
        let y = bb.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[derive(Clone)]
pub struct WebAppState {
    pub config: RuntimeConfig,
    pub snapshot: Arc<RwLock<WebSessionSnapshot>>,
    pub controller: Arc<dyn MountController>,
    pub auth: WebAuthPolicy,
    pub logs: Arc<RwLock<VecDeque<String>>>,
    pub last_mount_params: Arc<RwLock<Option<MountParams>>>,
    pub saved_sleep_mounts: Arc<RwLock<Vec<MountParams>>>,
    pub mount_params_by_id: Arc<RwLock<HashMap<String, MountParams>>>,
    pub hotplug_seq: Arc<AtomicU64>,
    pub disk_topology_seq: Arc<AtomicU64>,
    pub idle_timeout_secs: Arc<AtomicU64>,
    pub idle_setting_epoch: Arc<AtomicU64>,
    pub idle_reset_at: Arc<RwLock<Instant>>,
    pub next_mount_seq: Arc<AtomicU64>,
    pub wake_in_progress: Arc<AtomicBool>,
    pub resource_sampler: Arc<std::sync::Mutex<ResourceSampler>>,
    pub disk_health_cache: Arc<RwLock<HashMap<String, (Instant, crate::disk::DiskHealthInfo)>>>,
    pub persisted_config: Arc<tokio::sync::Mutex<PersistedConfig>>,
    pub config_path: Option<PathBuf>,
}

impl fmt::Debug for WebAppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAppState")
            .field("web_bind", &self.config.web_bind)
            .field("web_port", &self.config.web_port)
            .field("auth", &self.auth)
            .finish()
    }
}

static GLOBAL_TRACING_LOGS: std::sync::OnceLock<std::sync::Mutex<VecDeque<String>>> =
    std::sync::OnceLock::new();
static LOG_SUBSCRIBERS: std::sync::OnceLock<
    std::sync::Mutex<Vec<std::sync::Weak<RwLock<VecDeque<String>>>>>,
> = std::sync::OnceLock::new();

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for ch in chars.by_ref() {
                    if ch.is_ascii_alphabetic() {
                        break;
                    }
                }
                continue;
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub fn record_global_log_line(raw: &str) {
    let stripped = strip_ansi_escapes(raw);
    let trimmed = stripped.trim_end_matches(&['\r', '\n'][..]).trim();
    if trimmed.is_empty() {
        return;
    }
    let sanitized = sanitize_log_line(trimmed);
    let ring = GLOBAL_TRACING_LOGS
        .get_or_init(|| std::sync::Mutex::new(VecDeque::with_capacity(256)));
    {
        let mut guard = ring.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(sanitized.clone());
    }
    if let Some(subs) = LOG_SUBSCRIBERS.get() {
        let mut guard = subs.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|weak| {
            let Some(arc) = weak.upgrade() else {
                return false;
            };
            if let Ok(mut logs) = arc.try_write() {
                if logs.len() >= MAX_LOG_LINES {
                    logs.pop_front();
                }
                logs.push_back(sanitized.clone());
            }
            true
        });
    }
}

fn register_log_subscriber(logs: &Arc<RwLock<VecDeque<String>>>) {
    let subs = LOG_SUBSCRIBERS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut guard = subs.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|w| w.strong_count() > 0);
    guard.push(Arc::downgrade(logs));
}

fn make_initial_logs(runtime_mode: &str, idle_secs: u64, auth_required: bool) -> VecDeque<String> {
    let mut buf = VecDeque::with_capacity(256);
    if let Some(ring) = GLOBAL_TRACING_LOGS.get() {
        if let Ok(guard) = ring.lock() {
            let skip = guard.len().saturating_sub(200);
            for line in guard.iter().skip(skip) {
                buf.push_back(line.clone());
            }
        }
    }
    buf.push_back(format!(
        "INFO AnyMacFS 引擎已就绪 (mode={runtime_mode}, idle_timeout={idle_secs}s, auth={auth_required})"
    ));
    buf
}

#[allow(dead_code)]
impl WebAppState {
    pub fn new(
        config: RuntimeConfig,
        initial_phase: SessionPhase,
        web_mode: bool,
        controller: Arc<dyn MountController>,
    ) -> Self {
        let auth = WebAuthPolicy::from_config(&config, true);
        Self::with_auth_policy(config, initial_phase, web_mode, controller, auth)
    }

    pub fn with_auth_policy(
        config: RuntimeConfig,
        initial_phase: SessionPhase,
        web_mode: bool,
        controller: Arc<dyn MountController>,
        auth: WebAuthPolicy,
    ) -> Self {
        let config_path = crate::config_store::resolve_active_config_path();
        Self::with_auth_policy_and_config_path(
            config,
            initial_phase,
            web_mode,
            controller,
            auth,
            config_path,
        )
    }

    pub fn with_auth_policy_and_config_path(
        mut config: RuntimeConfig,
        initial_phase: SessionPhase,
        web_mode: bool,
        controller: Arc<dyn MountController>,
        auth: WebAuthPolicy,
        config_path: Option<PathBuf>,
    ) -> Self {
        let persisted = config_path
            .as_deref()
            .map(crate::config_store::load_config)
            .unwrap_or_default();
        let has_explicit_idle_env = std::env::var("IDLE_UNMOUNT_SECS")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
        if let Some(saved_idle) = persisted.idle_timeout_secs {
            if !has_explicit_idle_env && config.idle_timeout_secs == 300 {
                config.idle_timeout_secs = saved_idle;
            }
        }
        let idle_secs = config.idle_timeout_secs;
        let snap = WebSessionSnapshot::from_runtime_config(
            &config,
            initial_phase,
            auth.auth_required,
            web_mode,
        );
        let init_logs = make_initial_logs(&snap.runtime_mode, idle_secs, auth.auth_required);
        let logs = Arc::new(RwLock::new(init_logs));
        register_log_subscriber(&logs);
        let snapshot = Arc::new(RwLock::new(snap));
        Self {
            config,
            snapshot,
            controller,
            auth,
            logs,
            last_mount_params: Arc::new(RwLock::new(None)),
            saved_sleep_mounts: Arc::new(RwLock::new(Vec::new())),
            mount_params_by_id: Arc::new(RwLock::new(HashMap::new())),
            hotplug_seq: Arc::new(AtomicU64::new(0)),
            disk_topology_seq: Arc::new(AtomicU64::new(0)),
            idle_timeout_secs: Arc::new(AtomicU64::new(idle_secs)),
            idle_setting_epoch: Arc::new(AtomicU64::new(0)),
            idle_reset_at: Arc::new(RwLock::new(Instant::now())),
            next_mount_seq: Arc::new(AtomicU64::new(1)),
            wake_in_progress: Arc::new(AtomicBool::new(false)),
            resource_sampler: Arc::new(std::sync::Mutex::new(ResourceSampler::new())),
            disk_health_cache: Arc::new(RwLock::new(HashMap::new())),
            persisted_config: Arc::new(tokio::sync::Mutex::new(persisted)),
            config_path,
        }
    }

    pub async fn get_persisted_config(&self) -> PersistedConfig {
        self.persisted_config.lock().await.clone()
    }

    pub async fn update_persisted_config<F>(&self, update: F) -> std::io::Result<PersistedConfig>
    where
        F: FnOnce(&mut PersistedConfig),
    {
        let snapshot = {
            let mut guard = self.persisted_config.lock().await;
            update(&mut guard);
            guard.normalize();
            guard.clone()
        };
        if let Some(ref path) = self.config_path {
            let path_bg = path.clone();
            let snap_bg = snapshot.clone();
            let save_res = tokio::task::spawn_blocking(move || {
                crate::config_store::save_config(&path_bg, &snap_bg)
            })
            .await;
            match save_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(path = %path.display(), error = %e, "持久化配置落盘失败");
                    return Err(e);
                }
                Err(e) => {
                    let io_err = std::io::Error::other(format!("save_config task failed: {e}"));
                    warn!(path = %path.display(), error = %io_err, "持久化配置落盘任务异常");
                    return Err(io_err);
                }
            }
        }
        Ok(snapshot)
    }

    pub fn next_mount_id(&self) -> String {
        let seq = self.next_mount_seq.fetch_add(1, Ordering::Relaxed);
        format!("m-{seq}")
    }

    pub fn get_idle_timeout_secs(&self) -> u64 {
        self.idle_timeout_secs.load(Ordering::Relaxed)
    }

    pub async fn set_idle_timeout_secs(&self, secs: u64) {
        self.idle_timeout_secs.store(secs, Ordering::Relaxed);
        *self.idle_reset_at.write().await = Instant::now();
        self.idle_setting_epoch.fetch_add(1, Ordering::SeqCst);
        self.snapshot.write().await.idle_timeout_secs = secs;
    }

    pub async fn save_last_mount_params(&self, params: &MountParams) {
        let sanitized = sanitize_mount_params(params);
        let target = sanitized.target.trim().to_string();
        if !target.is_empty() {
            self.snapshot.write().await.last_target = Some(target);
        }
        *self.last_mount_params.write().await = Some(sanitized);
    }

    pub async fn save_mount_params_for_id(&self, mount_id: &str, params: &MountParams) {
        let sanitized = sanitize_mount_params(params);
        let target = sanitized.target.trim().to_string();
        if !target.is_empty() {
            self.snapshot.write().await.last_target = Some(target);
        }
        *self.last_mount_params.write().await = Some(sanitized.clone());
        self.mount_params_by_id
            .write()
            .await
            .insert(mount_id.to_string(), sanitized);
    }

    pub async fn remove_mount_params_for_id(&self, mount_id: &str) {
        self.mount_params_by_id.write().await.remove(mount_id);
    }

    pub async fn snapshot_active_sleep_mounts(&self) -> Vec<MountParams> {
        let by_id = self.mount_params_by_id.read().await.clone();
        let snap = self.snapshot.read().await.clone();
        let mut out = Vec::new();
        for m in snap.mounts.iter().filter(|m| m.phase == SessionPhase::Mounted) {
            if let Some(saved) = by_id.get(&m.mount_id) {
                out.push(sanitize_mount_params(saved));
            } else if !m.target.trim().is_empty() {
                let mut p = MountParams::default();
                p.target = m.target.clone();
                p.mount_point = Some(m.mount_point.clone());
                p.read_only = Some(m.read_only);
                p.ignore_permissions = Some(m.ignore_permissions);
                p.puid = Some(snap.puid);
                p.pgid = Some(snap.pgid);
                p.volume = self.config.volume.clone();
                p.snapshot = m.active_snapshot.clone();
                p.key_file = self.config.key_file.clone();
                p.fast_boot = Some(snap.fast_boot);
                p.macos_version = Some(snap.macos_version.clone());
                p.engine = m.engine.clone().or_else(|| snap.default_engine.clone());
                p.disk_bus = m.disk_bus.clone().or_else(|| Some(snap.disk_bus.clone()));
                p.read_only_volumes = collect_ro_volume_selectors(&m.volumes);
                out.push(p);
            }
        }
        if out.is_empty() && snap.mounts.is_empty() && snap.phase == SessionPhase::Mounted {
            drop(by_id);
            drop(snap);
            if let Some(single) = self.get_or_synthesize_last_mount_params().await {
                out.push(sanitize_mount_params(&single));
            }
        }
        out
    }

    pub async fn save_sleep_mounts(&self, mounts: Vec<MountParams>) {
        let sanitized: Vec<MountParams> = mounts.iter().map(sanitize_mount_params).collect();
        if let Some(first) = sanitized.first() {
            let target = first.target.trim().to_string();
            if !target.is_empty() {
                self.snapshot.write().await.last_target = Some(target);
            }
            *self.last_mount_params.write().await = Some(first.clone());
        }
        *self.saved_sleep_mounts.write().await = sanitized;
    }

    pub async fn take_sleep_mounts(&self) -> Vec<MountParams> {
        let mut guard = self.saved_sleep_mounts.write().await;
        std::mem::take(&mut *guard)
    }

    pub async fn get_or_synthesize_last_mount_params(&self) -> Option<MountParams> {
        if let Some(saved) = self.last_mount_params.read().await.clone() {
            return Some(saved);
        }
        let snap = self.snapshot.read().await.clone();
        let target = snap.target.or(snap.last_target)?;
        if target.trim().is_empty() {
            return None;
        }
        let mut p = MountParams::default();
        p.target = target;
        p.mount_point = Some(snap.mount_point);
        p.read_only = Some(snap.read_only);
        p.ignore_permissions = Some(snap.ignore_permissions);
        p.puid = Some(snap.puid);
        p.pgid = Some(snap.pgid);
        p.volume = self.config.volume.clone();
        p.snapshot = snap.active_snapshot;
        p.key_file = self.config.key_file.clone();
        p.fast_boot = Some(snap.fast_boot);
        p.macos_version = Some(snap.macos_version);
        p.engine = snap.default_engine;
        p.disk_bus = Some(snap.disk_bus);
        p.read_only_volumes = collect_ro_volume_selectors(&snap.volumes);
        Some(p)
    }

    pub async fn push_log(&self, line: impl Into<String>) {
        let sanitized = sanitize_log_line(&line.into());
        let mut guard = self.logs.write().await;
        if guard.len() >= MAX_LOG_LINES {
            guard.pop_front();
        }
        guard.push_back(sanitized);
    }

    pub async fn tail_logs(&self, tail: usize) -> Vec<String> {
        let guard = self.logs.read().await;
        let len = guard.len();
        let skip = len.saturating_sub(tail.min(MAX_LOG_LINES));
        guard.iter().skip(skip).cloned().collect()
    }
}

fn is_secret_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "passphrase"
            | "password"
            | "web_token"
            | "token"
            | "agent_token"
            | "secret"
            | "key_file_content"
            | "key_content"
            | "key_data"
            | "key_bytes"
            | "keyfile_content"
    )
}

fn find_closing_quote(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn sanitize_json_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some(key_end) = find_closing_quote(bytes, i + 1) {
                let key = &input[i + 1..key_end];
                if is_secret_key(key) {
                    let mut j = key_end + 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b':' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == b'"' {
                            if let Some(val_end) = find_closing_quote(bytes, j + 1) {
                                out.push_str(&input[i..=j]);
                                out.push_str("<redacted>\"");
                                i = val_end + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn sanitize_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if i + 7 <= bytes.len()
            && input[i..]
                .get(..6)
                .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        {
            let prev_ok =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let sep = bytes[i + 6];
            if prev_ok && (sep == b' ' || sep == b'\t') {
                let mut k = i + 6;
                while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                    k += 1;
                }
                if k < bytes.len() && !matches!(bytes[k], b'"' | b'\'' | b',' | b'}' | b']') {
                    out.push_str("Bearer <redacted>");
                    while k < bytes.len()
                        && !bytes[k].is_ascii_whitespace()
                        && !matches!(bytes[k], b'"' | b'\'' | b',' | b';' | b'}' | b']')
                    {
                        k += 1;
                    }
                    i = k;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn sanitize_kv_secrets(input: &str) -> String {
    const KV_KEYS: &[&str] = &[
        "key_file_content",
        "KEY_FILE_CONTENT",
        "key_content",
        "KEY_CONTENT",
        "KEY_FILE内容",
        "key_file内容",
        "passphrase",
        "PASSPHRASE",
        "password",
        "PASSWORD",
        "agent_token",
        "AGENT_TOKEN",
        "web_token",
        "WEB_TOKEN",
        "token",
        "TOKEN",
        "secret",
        "SECRET",
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let mut matched_key: Option<&str> = None;
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if prev_ok {
            for &k in KV_KEYS {
                if input[i..].starts_with(k) {
                    let after_idx = i + k.len();
                    if after_idx < bytes.len()
                        && (bytes[after_idx] == b'=' || bytes[after_idx] == b':')
                    {
                        matched_key = Some(k);
                        break;
                    }
                }
            }
        }

        if let Some(k) = matched_key {
            let sep_idx = i + k.len();
            let sep = bytes[sep_idx] as char;
            out.push_str(k);
            out.push(sep);
            let mut j = sep_idx + 1;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                out.push(bytes[j] as char);
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let q = bytes[j];
                out.push(q as char);
                out.push_str("<redacted>");
                j += 1;
                while j < bytes.len() {
                    if bytes[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == q {
                        out.push(q as char);
                        j += 1;
                        break;
                    }
                    j += 1;
                }
            } else {
                out.push_str("<redacted>");
                while j < bytes.len()
                    && !bytes[j].is_ascii_whitespace()
                    && !matches!(bytes[j], b',' | b';' | b'&' | b')' | b'}' | b']')
                {
                    j += 1;
                }
            }
            i = j;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

pub fn sanitize_log_line(raw: &str) -> String {
    let step1 = sanitize_json_secrets(raw);
    let step2 = sanitize_bearer_tokens(&step1);
    sanitize_kv_secrets(&step2)
}

fn extract_bearer_from_headers(headers: &HeaderMap) -> Option<&str> {
    if let Some(val) = headers.get(header::AUTHORIZATION) {
        if let Ok(s) = val.to_str() {
            let trimmed = s.trim();
            if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                return Some(trimmed[7..].trim());
            }
        }
    }
    if let Some(proto) = headers.get("sec-websocket-protocol") {
        if let Ok(s) = proto.to_str() {
            for part in s.split(',').map(str::trim) {
                if let Some(tok) = part.strip_prefix("bearer.") {
                    if !tok.is_empty() {
                        return Some(tok);
                    }
                }
            }
        }
    }
    None
}

async fn require_auth(
    State(state): State<WebAppState>,
    Query(query): Query<HashMap<String, String>>,
    req: Request,
    next: Next,
) -> Response {
    if !state.auth.auth_required {
        return next.run(req).await;
    }

    let candidate = extract_bearer_from_headers(req.headers())
        .or_else(|| query.get("token").map(String::as_str));

    if state.auth.verify(candidate) {
        return next.run(req).await;
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "ok": false,
            "error": "unauthorized",
            "message": "缺少或无效的 WEB_TOKEN 认证令牌（请使用 Authorization: Bearer <token> 或 ?token=<token>）",
        })),
    )
        .into_response()
}

pub fn build_router(state: WebAppState) -> Router {
    let protected_api = Router::new()
        .route("/api/v1/status", get(api::get_status))
        .route("/api/v1/disks", get(api::get_disks))
        .route("/api/v1/disks/health", get(api::get_disk_health))
        .route("/api/v1/mount", post(api::post_mount))
        .route("/api/v1/unlock", post(api::post_unlock))
        .route("/api/v1/unmount", post(api::post_unmount))
        .route("/api/v1/eject", post(api::post_unmount))
        .route("/api/v1/volumes/access", post(api::post_volume_access))
        .route("/api/v1/fsck", post(api::post_fsck))
        .route("/api/v1/mount/busy", get(api::get_mount_busy))
        .route("/api/v1/snapshots", get(api::get_snapshots))
        .route("/api/v1/snapshots/create", post(api::post_snapshots_create))
        .route("/api/v1/snapshots/mount", post(api::post_snapshots_mount))
        .route(
            "/api/v1/timemachine/timeline",
            get(api::get_timemachine_timeline),
        )
        .route(
            "/api/v1/settings/idle",
            get(api::get_idle_settings).post(api::post_idle_settings),
        )
        .route(
            "/api/v1/settings/preferences",
            get(api::get_preferences).post(api::post_preferences),
        )
        .route("/api/v1/idle/sleep", post(api::post_idle_sleep))
        .route("/api/v1/wake", post(api::post_wake))
        .route("/api/v1/usage", get(api::get_usage))
        .route("/api/v1/logs", get(api::get_logs))
        .route(
            "/api/v1/system/open-folder",
            post(api::post_system_open_folder),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ));

    let public_routes = Router::new()
        .route("/api/v1/health", get(api::get_health))
        .route("/", get(assets::serve_index))
        .route("/assets/{*path}", get(assets::serve_asset_path))
        .fallback(get(assets::serve_fallback));

    Router::new()
        .merge(protected_api)
        .merge(public_routes)
        .with_state(state)
}

/// Public alias for constructing the in-memory Axum router without binding a TCP listener.
pub fn build_web_router(state: WebAppState) -> Router {
    build_router(state)
}

#[allow(dead_code)]
pub async fn serve_web(state: WebAppState) -> anyhow::Result<()> {
    let addr = SocketAddr::new(state.config.web_bind, state.config.web_port);
    let listener = TcpListener::bind(addr).await?;
    serve_web_with_listener(listener, state).await
}

pub async fn serve_web_with_listener(
    listener: TcpListener,
    state: WebAppState,
) -> anyhow::Result<()> {
    let local_addr = listener.local_addr()?;
    if !state.auth.auth_required {
        if state.config.web_no_auth {
            info!(
                addr = %local_addr,
                "WebUI 管理服务已启动（WEB_NO_AUTH=true，已显式禁用令牌认证）"
            );
        } else {
            info!(
                addr = %local_addr,
                "WebUI 管理服务已启动（绑定回环地址，免密本地访问）"
            );
        }
    } else {
        info!(
            addr = %local_addr,
            auto_token = state.auth.auto_generated,
            "WebUI 管理服务已启动（已启用 Bearer Token 认证）"
        );
    }

    let web_mode = state.snapshot.read().await.web_mode;
    let bg_tasks = if web_mode {
        spawn_prewarm_snapshot_files(state.config.cache_dir.clone(), "web startup");
        Some(spawn_web_background_monitors(state.clone()))
    } else {
        None
    };

    let app = build_router(state);
    let res = axum::serve(listener, app).await;
    if let Some((idle_task, hotplug_task)) = bg_tasks {
        idle_task.abort();
        hotplug_task.abort();
    }
    res?;
    Ok(())
}

/// Returns a copy of `MountParams` with any FileVault passphrase zeroized and stripped.
pub(crate) fn sanitize_mount_params(params: &MountParams) -> MountParams {
    let mut sanitized = params.clone();
    if let Some(ref mut p) = sanitized.passphrase {
        p.zeroize();
    }
    sanitized.passphrase = None;
    sanitized.auto_unmount_host_conflicts = false;
    sanitized
}

/// Scans `/proc` across all provided mountpoints and deduplicates `(pid, kind)` entries.
pub(crate) async fn detect_busy_processes_for_mountpoints(
    mps: Vec<PathBuf>,
) -> Vec<crate::disk::BusyProcessInfo> {
    if mps.is_empty() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(move || {
        let mut all = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for mp in mps {
            for p in crate::disk::detect_mount_busy_processes(&mp) {
                if seen.insert((p.pid, p.kind.clone())) {
                    all.push(p);
                }
            }
        }
        all
    })
    .await
    .unwrap_or_default()
}

pub(crate) fn is_apple_candidate_disk(disk: &HostDiskInfo) -> bool {
    if disk.is_system_disk {
        return false;
    }
    if disk.has_apple_fs {
        return true;
    }
    disk.access_denied
        && (disk.usb_external || disk.removable)
        && !disk.mounted_on_host
        && disk.partitions.is_empty()
        && disk.size_bytes >= 64 * 1024 * 1024
}

pub(crate) fn is_hotplug_prompt_eligible(
    disk: &HostDiskInfo,
    mounted_targets: &BTreeSet<String>,
) -> bool {
    if disk.is_system_disk {
        return false;
    }
    if disk.mounted_on_host && !disk.has_apple_fs {
        return false;
    }
    if mounted_targets.contains(&disk.path) {
        return false;
    }
    if let Ok(canon) = std::fs::canonicalize(&disk.path) {
        if mounted_targets.contains(&canon.to_string_lossy().into_owned()) {
            return false;
        }
    }
    is_apple_candidate_disk(disk)
}

pub(crate) fn build_hotplug_fs_summary(disk: &HostDiskInfo) -> String {
    let mut labels = Vec::new();
    for p in &disk.partitions {
        let raw = p.fs_type.trim();
        if raw.is_empty() || raw.eq_ignore_ascii_case("unknown") {
            continue;
        }
        let formatted = match raw.to_ascii_lowercase().as_str() {
            "apfs" => {
                if p.encrypted {
                    "APFS (FileVault)".to_string()
                } else {
                    "APFS".to_string()
                }
            }
            "hfs" | "hfs+" | "hfsplus" => "HFS+".to_string(),
            "efi" => "EFI".to_string(),
            "exfat" => "exFAT".to_string(),
            "fat32" | "vfat" => "FAT32".to_string(),
            "ntfs" => "NTFS".to_string(),
            "cd9660" | "iso9660" => "ISO 9660".to_string(),
            "udf" => "UDF".to_string(),
            "ext4" => "ext4".to_string(),
            _ => raw.to_string(),
        };
        if !labels.contains(&formatted) {
            labels.push(formatted);
        }
    }
    if !labels.is_empty() {
        labels.join(", ")
    } else if disk.has_apple_fs {
        "APFS / HFS+".to_string()
    } else {
        "未识别文件系统".to_string()
    }
}

/// Triggers non-blocking `posix_fadvise(POSIX_FADV_WILLNEED)` page-cache pre-warming for cached
/// `vmstate.bin` and `OVMF_VARS.fd` files unless `ANYMACFS_WEB_PREWARM=0`.
pub(crate) fn spawn_prewarm_snapshot_files(cache_dir: PathBuf, trigger: &'static str) {
    if !crate::qemu::snapshot::web_prewarm_enabled() {
        return;
    }
    tokio::task::spawn_blocking(move || {
        let advised = crate::qemu::snapshot::prewarm_snapshot_files(&cache_dir);
        if advised > 0 {
            debug!(
                trigger,
                files = advised,
                cache_dir = %cache_dir.display(),
                "prewarmed FAST_BOOT snapshot files into page cache"
            );
        }
    });
}

/// Scans a `/sys/block`-like directory and returns non-loop/non-ram block device names.
pub(crate) fn scan_sys_block_names(sys_block_dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(sys_block_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.is_empty()
            || name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("zram")
        {
            continue;
        }
        out.insert(name);
    }
    out
}

#[cfg(target_os = "windows")]
fn scan_windows_physical_drives() -> BTreeSet<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let mut out = BTreeSet::new();
    for idx in 0..32u32 {
        let path = format!(r"\\.\PhysicalDrive{idx}");
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0, // metadata-only probe; works even without admin on existing drives
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(h) };
            out.insert(path);
        } else if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            out.insert(path);
        }
    }
    out
}

fn scan_host_hotplug_devices(sys_block_dir: &Path) -> BTreeSet<String> {
    #[cfg(target_os = "windows")]
    {
        let _ = sys_block_dir;
        scan_windows_physical_drives()
    }
    #[cfg(not(target_os = "windows"))]
    {
        scan_sys_block_names(sys_block_dir)
    }
}

fn format_hotplug_dev_path(name: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        name.to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("/dev/{name}")
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn should_retry_hotplug_disk_scan(
    disks: &[HostDiskInfo],
    added_paths: &BTreeSet<String>,
) -> bool {
    if added_paths.is_empty() {
        return false;
    }
    let mut found_any = false;
    for d in disks.iter().filter(|d| added_paths.contains(&d.path)) {
        found_any = true;
        if d.partitions.is_empty() || d.access_denied {
            return true;
        }
    }
    !found_any
}

/// Parses a `/proc/self/mountinfo`-like file into a set of `(mount_source, mount_point)` pairs
/// for `/dev/*` sources. Pure procfs/RAM read (zero block-device I/O).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn read_dev_mountinfo_signature(mountinfo_path: &Path) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    let Ok(text) = std::fs::read_to_string(mountinfo_path) else {
        return out;
    };
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point) = left.split_whitespace().nth(4) else {
            continue;
        };
        let Some(mount_source) = right.split_whitespace().nth(1) else {
            continue;
        };
        if mount_source.starts_with("/dev/") {
            out.insert((mount_source.to_string(), mount_point.to_string()));
        }
    }
    out
}

/// Converts a Win32 `GetLogicalDrives()` 26-bit drive bitmask into sorted drive root entries
/// (e.g. `0b101` -> `{"A:\\", "C:\\"}`). Pure helper available on all targets for unit testing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn logical_drive_mask_to_entries(mask: u32) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for idx in 0..26u32 {
        if (mask & (1u32 << idx)) != 0 {
            let letter = (b'A' + idx as u8) as char;
            out.insert(format!("{letter}:\\"));
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn scan_windows_logical_drive_entries() -> BTreeSet<String> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    // SAFETY: `GetLogicalDrives` takes no arguments and returns a bitmask of currently available
    // logical drives (bits 0..=25 correspond to A:\..=Z:\).
    let mask = unsafe { GetLogicalDrives() };
    logical_drive_mask_to_entries(mask)
}

/// Reads the host volume/mount topology signature without issuing block-device I/O.
/// - Linux: parses `/proc/self/mountinfo` for `/dev/*` mount pairs.
/// - Windows: queries `GetLogicalDrives()` bitmask so drive-letter attach/detach updates topology.
pub(crate) fn scan_host_mount_signature(mountinfo_path: &Path) -> BTreeSet<(String, String)> {
    #[cfg(target_os = "linux")]
    {
        read_dev_mountinfo_signature(mountinfo_path)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = mountinfo_path;
        scan_windows_logical_drive_entries()
            .into_iter()
            .map(|drive| (drive.clone(), drive))
            .collect()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = mountinfo_path;
        BTreeSet::new()
    }
}

/// Pure helper determining whether host block device set or volume/mount signature changed.
pub(crate) fn host_topology_changed<T: Eq>(
    prev_devices: &BTreeSet<String>,
    cur_devices: &BTreeSet<String>,
    prev_mounts: &BTreeSet<T>,
    cur_mounts: &BTreeSet<T>,
) -> bool {
    prev_devices != cur_devices || prev_mounts != cur_mounts
}

pub(crate) fn spawn_web_background_monitors(
    state: WebAppState,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let idle_state = state.clone();
    let idle_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut seen_epoch = idle_state.idle_setting_epoch.load(Ordering::SeqCst);
        let mut last_ops: Option<u64> = None;
        let mut idle_since: Option<Instant> = None;

        loop {
            ticker.tick().await;
            let timeout_secs = idle_state.get_idle_timeout_secs();
            let cur_epoch = idle_state.idle_setting_epoch.load(Ordering::SeqCst);

            let (phase, ops_total, has_pending, active_mps) = {
                let snap = idle_state.snapshot.read().await;
                let pending = snap.mounts.iter().any(|m| {
                    matches!(
                        m.phase,
                        SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Unmounting
                    )
                });
                let mounts_ops: u64 = snap
                    .mounts
                    .iter()
                    .fold(0u64, |acc, m| acc.saturating_add(m.stats.ops_total));
                let total_ops = mounts_ops.saturating_add(snap.stats.ops_total);
                let mps: Vec<PathBuf> = if !snap.mounts.is_empty() {
                    snap.mounts
                        .iter()
                        .filter(|m| m.phase == SessionPhase::Mounted)
                        .map(|m| m.mount_point.clone())
                        .collect()
                } else if snap.phase == SessionPhase::Mounted {
                    vec![snap.mount_point.clone()]
                } else {
                    Vec::new()
                };
                (snap.phase, total_ops, pending, mps)
            };

            if timeout_secs == 0 || phase != SessionPhase::Mounted || has_pending {
                last_ops = None;
                idle_since = None;
                seen_epoch = cur_epoch;
                continue;
            }

            if cur_epoch != seen_epoch {
                seen_epoch = cur_epoch;
                last_ops = Some(ops_total);
                idle_since = Some(*idle_state.idle_reset_at.read().await);
            }

            match last_ops {
                Some(prev) if prev == ops_total => {
                    let started = *idle_since.get_or_insert_with(Instant::now);
                    if started.elapsed() >= Duration::from_secs(timeout_secs) {
                        let busy_procs =
                            detect_busy_processes_for_mountpoints(active_mps).await;
                        if !busy_procs.is_empty() {
                            let summary: Vec<String> = busy_procs
                                .iter()
                                .map(|p| format!("{} (PID {})", p.comm, p.pid))
                                .collect();
                            info!(
                                idle_timeout_secs = timeout_secs,
                                busy = %summary.join(", "),
                                "检测到宿主机进程仍占用挂载点，跳过自动休眠并重置空闲计时"
                            );
                            last_ops = Some(ops_total);
                            idle_since = Some(Instant::now());
                            continue;
                        }

                        let saved_mounts = idle_state.snapshot_active_sleep_mounts().await;
                        let saved_count = saved_mounts.len();
                        let target_for_log = {
                            let snap = idle_state.snapshot.read().await;
                            if snap.phase != SessionPhase::Mounted {
                                last_ops = None;
                                idle_since = None;
                                continue;
                            }
                            snap.last_target.clone().or_else(|| snap.target.clone())
                        };
                        idle_state.save_sleep_mounts(saved_mounts).await;

                        info!(
                            idle_timeout_secs = timeout_secs,
                            mounts = saved_count,
                            target = ?target_for_log,
                            "空闲超时，自动休眠卸载并停止 QEMU 以释放内存"
                        );
                        idle_state
                            .push_log(format!(
                                "空闲超时 ({timeout_secs}s)，自动休眠卸载并停止 QEMU 释放内存"
                            ))
                            .await;

                        match idle_state.controller.sleep_now().await {
                            Ok(slept) => {
                                let effective_slept = if slept > 0 { slept } else { saved_count };
                                let mut snap = idle_state.snapshot.write().await;
                                let last_target = snap.last_target.clone();
                                let recent_hotplug = snap.recent_hotplug.clone();
                                let hotplug_seq = snap.hotplug_seq;
                                let recent_hotplug_event = snap.recent_hotplug_event.clone();
                                let disk_topology_seq = snap.disk_topology_seq;
                                let idle_timeout_secs = snap.idle_timeout_secs;
                                if snap.web_mode {
                                    snap.reset_to_idle(&idle_state.config);
                                    snap.auto_slept = effective_slept > 0;
                                    snap.last_target = last_target;
                                    snap.recent_hotplug = recent_hotplug;
                                    snap.hotplug_seq = hotplug_seq;
                                    snap.recent_hotplug_event = recent_hotplug_event;
                                    snap.disk_topology_seq = disk_topology_seq;
                                    snap.idle_timeout_secs = idle_timeout_secs;
                                }
                                drop(snap);
                                idle_state.mount_params_by_id.write().await.clear();
                                idle_state
                                    .push_log(format!(
                                        "自动休眠完成（已释放 QEMU 内存，休眠 {effective_slept} 块硬盘）"
                                    ))
                                    .await;
                                last_ops = None;
                                idle_since = None;
                            }
                            Err(WebControllerError::MountBusy {
                                message,
                                busy_processes,
                            }) => {
                                info!(
                                    busy_count = busy_processes.len(),
                                    reason = %message,
                                    "自动休眠前发现挂载点被占用，已跳过并重置空闲计时"
                                );
                                last_ops = Some(ops_total);
                                idle_since = Some(Instant::now());
                            }
                            Err(e) => {
                                warn!(error = %e, "空闲自动休眠卸载失败");
                                idle_state.snapshot.write().await.auto_slept = false;
                                idle_state
                                    .push_log(format!("空闲自动休眠卸载失败: {e}"))
                                    .await;
                                last_ops = None;
                                idle_since = None;
                            }
                        }
                    }
                }
                _ => {
                    last_ops = Some(ops_total);
                    idle_since = Some(Instant::now());
                }
            }
        }
    });

    let hotplug_state = state;
    let hotplug_task = tokio::spawn(async move {
        let sys_block = PathBuf::from("/sys/block");
        let mountinfo = PathBuf::from("/proc/self/mountinfo");
        let mut known = tokio::task::spawn_blocking({
            let p = sys_block.clone();
            move || scan_host_hotplug_devices(&p)
        })
        .await
        .unwrap_or_default();
        let mut known_mount_sig = tokio::task::spawn_blocking({
            let m = mountinfo.clone();
            move || scan_host_mount_signature(&m)
        })
        .await
        .unwrap_or_default();

        let mut ticker = tokio::time::interval(Duration::from_millis(1500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;

        loop {
            ticker.tick().await;
            let p = sys_block.clone();
            let m = mountinfo.clone();
            let (current, mount_sig) = tokio::task::spawn_blocking(move || {
                (
                    scan_host_hotplug_devices(&p),
                    scan_host_mount_signature(&m),
                )
            })
            .await
            .unwrap_or_default();

            let added: Vec<String> = current.difference(&known).cloned().collect();
            let removed: Vec<String> = known.difference(&current).cloned().collect();
            let topo_changed = host_topology_changed(&known, &current, &known_mount_sig, &mount_sig);
            // Always update known set on both additions and removals so replugging the same device
            // (e.g. /dev/sdb) emits a fresh monotonically increasing hotplug_seq.
            known = current;
            if topo_changed {
                known_mount_sig = mount_sig;
                let topo_seq = hotplug_state
                    .disk_topology_seq
                    .fetch_add(1, Ordering::SeqCst)
                    + 1;
                hotplug_state.snapshot.write().await.disk_topology_seq = topo_seq;
            }

            if !removed.is_empty() {
                debug!(removed = ?removed, "热插拔监控检测到块设备移除");
            }

            if let Some(new_dev_name) = added.first() {
                let dev_path = format_hotplug_dev_path(new_dev_name);
                info!(device = %dev_path, "热插拔监控检测到新接入块设备，刷新磁盘列表");
                let added_paths: BTreeSet<String> =
                    added.iter().map(|n| format_hotplug_dev_path(n)).collect();
                #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
                let mut disks_res = hotplug_state.controller.list_disks().await;
                #[cfg(target_os = "linux")]
                if disks_res
                    .as_ref()
                    .ok()
                    .is_some_and(|res| should_retry_hotplug_disk_scan(&res.disks, &added_paths))
                {
                    debug!(
                        device = %dev_path,
                        "新接入块设备首次扫描未识别到分区或权限受限，300ms 后重扫一次"
                    );
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    if let Ok(retried) = hotplug_state.controller.list_disks().await {
                        disks_res = Ok(retried);
                        let topo_seq = hotplug_state
                            .disk_topology_seq
                            .fetch_add(1, Ordering::SeqCst)
                            + 1;
                        hotplug_state.snapshot.write().await.disk_topology_seq = topo_seq;
                    }
                }

                let mounted_targets: BTreeSet<String> = {
                    let snap = hotplug_state.snapshot.read().await;
                    let mut set = BTreeSet::new();
                    for m in &snap.mounts {
                        if m.phase != SessionPhase::Error {
                            set.insert(m.target.clone());
                            if !m.canon_target.is_empty() {
                                set.insert(m.canon_target.clone());
                            }
                        }
                    }
                    if let Some(ref t) = snap.target {
                        if snap.phase != SessionPhase::Idle && snap.phase != SessionPhase::Error {
                            set.insert(t.clone());
                        }
                    }
                    set
                };

                let mut prompt_event = None;
                let mut has_new_apple_disk = false;
                if let Ok(ref res) = disks_res {
                    let matching: Vec<&HostDiskInfo> = res
                        .disks
                        .iter()
                        .filter(|d| added_paths.contains(&d.path))
                        .collect();
                    has_new_apple_disk = matching.iter().any(|d| d.has_apple_fs);
                    let picked = matching
                        .iter()
                        .copied()
                        .filter(|d| is_hotplug_prompt_eligible(d, &mounted_targets))
                        .max_by_key(|d| d.has_apple_fs);
                    if let Some(disk) = picked {
                        let seq = hotplug_state.hotplug_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        let detected_at_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        prompt_event = Some(HotplugPromptEvent {
                            seq,
                            device: disk.path.clone(),
                            model: disk.model.clone(),
                            size_bytes: disk.size_bytes,
                            has_apple_fs: disk.has_apple_fs,
                            fs_summary: build_hotplug_fs_summary(disk),
                            detected_at_ms,
                        });
                    }
                }

                {
                    let mut snap = hotplug_state.snapshot.write().await;
                    snap.recent_hotplug = Some(dev_path.clone());
                    if let Some(evt) = prompt_event {
                        snap.hotplug_seq = evt.seq;
                        snap.recent_hotplug_event = Some(evt);
                    }
                }
                hotplug_state
                    .push_log(format!("检测到新接入块设备: {dev_path}"))
                    .await;
                if has_new_apple_disk {
                    spawn_prewarm_snapshot_files(
                        hotplug_state.config.cache_dir.clone(),
                        "apple disk hotplug",
                    );
                }
            }
        }
    });

    (idle_task, hotplug_task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use anymacfs_dmg::MacOsVersion;

    use crate::config::{DiskBus, RecoveryBus, SecretString};

    fn test_cfg(bind: IpAddr, token: Option<&str>, no_auth: bool) -> RuntimeConfig {
        RuntimeConfig {
            target: None,
            mount_point: PathBuf::from("/mnt/apfs"),
            macos_version: MacOsVersion::Sequoia,
            puid: 1000,
            pgid: 1000,
            ignore_permissions: true,
            engine: crate::config::MountEngine::Auto,
            read_only: false,
            read_only_partitions: Vec::new(),
            read_only_volumes: Vec::new(),
            passphrase: None,
            key_file: None,
            volume: None,
            snapshot: None,
            idle_timeout_secs: 0,
            cpu_cores: 4,
            ram_mib: 4096,
            disk_bus: DiskBus::Auto,
            recovery_bus: RecoveryBus::VirtioBlk,
            fast_boot: false,
            cache_dir: PathBuf::from(".tmp/cache"),
            assets_dir: PathBuf::from("assets"),
            run_dir: PathBuf::from(".tmp/run"),
            debug: false,
            web_enable: true,
            web_port: 8080,
            web_bind: bind,
            web_token: token.map(SecretString::new),
            web_no_auth: no_auth,
            web_no_open: false,
            agent_mtu: 9000,
            agent_port: 19999,
            allow_shared_ro: false,
            auto_unmount_host: false,
            daemon: false,
            probe_only: false,
        }
    }

    struct MockWebController {
        base_cfg: RuntimeConfig,
        snapshot: Arc<RwLock<WebSessionSnapshot>>,
        mount_called: AtomicBool,
        unmount_called: AtomicBool,
        unmount_calls: tokio::sync::Mutex<Vec<UnmountParams>>,
        snapshots: tokio::sync::Mutex<Vec<anymacfs_proto::control::ApfsSnapshotInfo>>,
    }

    impl MockWebController {
        fn new(base_cfg: RuntimeConfig, snapshot: Arc<RwLock<WebSessionSnapshot>>) -> Self {
            Self {
                base_cfg,
                snapshot,
                mount_called: AtomicBool::new(false),
                unmount_called: AtomicBool::new(false),
                unmount_calls: tokio::sync::Mutex::new(Vec::new()),
                snapshots: tokio::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl MountController for MockWebController {
        fn list_disks(&self) -> BoxFuture<'_, Result<DiskListResult, WebControllerError>> {
            Box::pin(async {
                Ok(DiskListResult {
                    disks: vec![HostDiskInfo {
                        path: "/dev/sdb".into(),
                        kind: "block".into(),
                        size_bytes: 1_073_741_824,
                        model: "Mock APFS SSD".into(),
                        removable: true,
                        read_only: false,
                        mounted_on_host: false,
                        is_system_disk: false,
                        has_apple_fs: true,
                        is_4kn: false,
                        access_denied: false,
                        usb_external: true,
                        logical_sector_size: 512,
                        physical_sector_size: 4096,
                        partitions: vec![HostPartitionInfo {
                            index: 2,
                            name: "TestPlain".into(),
                            type_guid: "7C3457EF-0000-11AA-AA11-00306543ECAC".into(),
                            fs_type: "apfs".into(),
                            start_lba: 409640,
                            size_bytes: 1_000_000_000,
                            encrypted: false,
                        }],
                        recommended_mount_cmd: "anymacfs mount /dev/sdb /mnt/apfs".into(),
                        format_label: None,
                        format_detail: None,
                        format_read_only: false,
                        unsupported_reason: None,
                    }],
                    guest_disks: None,
                })
            })
        }

        fn mount(&self, params: MountParams) -> BoxFuture<'_, Result<(), WebControllerError>> {
            self.mount_with_id("m-mock".to_string(), params)
        }

        fn mount_with_id(
            &self,
            mount_id: String,
            mut params: MountParams,
        ) -> BoxFuture<'_, Result<(), WebControllerError>> {
            self.mount_called.store(true, Ordering::SeqCst);
            let _pw = params.take_passphrase_zeroizing();
            let snap_opt = params.snapshot.clone();
            let ro = params.read_only.unwrap_or(false) || snap_opt.is_some();
            let target = params.target.clone();
            let mp = params
                .mount_point
                .clone()
                .unwrap_or_else(|| self.base_cfg.mount_point.clone());
            let base_cfg = self.base_cfg.clone();
            let snap = Arc::clone(&self.snapshot);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let mut g = snap.write().await;
                g.network_mode = "tap+vhost-net".into();
                let vol = MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some(mount_id.clone()),
                    target: Some(target.clone()),
                    mount_point: Some(mp.clone()),
                    finder_path: Some("/TestPlain".into()),
                    read_only: ro,
                    can_toggle_read_only: !ro,
                    name: "TestPlain".into(),
                    uuid: "UUID-MOCK".into(),
                    dev: "disk2s1".into(),
                    fs_type: "apfs".into(),
                    role: "Data".into(),
                    encrypted: false,
                    locked: false,
                    mount_subpath: "/".into(),
                    capacity_bytes: 1_000_000_000,
                    free_bytes: 800_000_000,
                };
                let hint = format_host_usage_hint(&g.runtime_mode, &mp);
                if let Some(entry) = g.mounts.iter_mut().find(|m| m.mount_id == mount_id) {
                    entry.phase = SessionPhase::Mounted;
                    entry.engine = params.engine.clone().or_else(|| Some("vm".into()));
                    entry.mount_point = mp;
                    entry.host_usage_hint = Some(hint);
                    entry.read_only = ro;
                    entry.active_snapshot = snap_opt;
                    entry.stage = None;
                    entry.stage_detail = None;
                    entry.stage_pct = None;
                    entry.error = None;
                    entry.volumes = vec![vol];
                } else {
                    g.mounts.push(MountedDiskEntry {
                        mount_id,
                        canon_target: target.clone(),
                        slot_serial: None,
                        engine: params.engine.clone().or_else(|| Some("vm".into())),
                        disk_bus: Some("virtio-blk".into()),
                        phase: SessionPhase::Mounted,
                        target,
                        display_name: "TestPlain".into(),
                        mount_point: mp,
                        finder_root: "/TestPlain".into(),
                        host_usage_hint: Some(hint),
                        read_only: ro,
                        ignore_permissions: true,
                        active_snapshot: snap_opt,
                        locked_devices: Vec::new(),
                        stage: None,
                        stage_detail: None,
                        stage_pct: None,
                        volumes: vec![vol],
                        stats: IoStatsSnapshot::default(),
                        error: None,
                    });
                }
                g.recompute_aggregate_from_mounts(&base_cfg);
                Ok(())
            })
        }

        fn unlock(
            &self,
            mut params: UnlockParams,
        ) -> BoxFuture<'_, Result<UnlockVolumeResponse, WebControllerError>> {
            let pw = params.take_passphrase_zeroizing();
            let dev = params.device.clone();
            Box::pin(async move {
                Ok(UnlockVolumeResponse {
                    dev_id: dev,
                    unlocked: pw.as_str() == "correct-pass",
                    message: None,
                })
            })
        }

        fn unmount(
            &self,
            params: UnmountParams,
        ) -> BoxFuture<'_, Result<UnmountResult, WebControllerError>> {
            self.unmount_called.store(true, Ordering::SeqCst);
            Box::pin(async move {
                self.unmount_calls.lock().await.push(params);
                Ok(UnmountResult {
                    ok: true,
                    message: "安全弹出完成，可安全拔出硬盘".into(),
                    warnings: vec![],
                })
            })
        }

        fn list_snapshots(
            &self,
            dev_id: String,
        ) -> BoxFuture<'_, Result<ListSnapshotsResponse, WebControllerError>> {
            Box::pin(async move {
                let snapshots = self.snapshots.lock().await.clone();
                Ok(ListSnapshotsResponse { dev_id, snapshots })
            })
        }

        fn create_snapshot(
            &self,
            dev_id: String,
            snapshot_name: String,
        ) -> BoxFuture<'_, Result<CreateSnapshotResponse, WebControllerError>> {
            Box::pin(async move {
                let mut list = self.snapshots.lock().await;
                let idx = list.len();
                list.push(anymacfs_proto::control::ApfsSnapshotInfo {
                    name: snapshot_name.clone(),
                    uuid: format!("UUID-{}", idx + 1),
                    xid: Some((idx + 10) as u64),
                    purgeable: Some(false),
                });
                Ok(CreateSnapshotResponse {
                    dev_id,
                    snapshot_name,
                    created: true,
                })
            })
        }
    }

    async fn spawn_test_server(
        cfg: RuntimeConfig,
    ) -> (SocketAddr, WebAppState, Arc<MockWebController>) {
        let auth = WebAuthPolicy::from_config(&cfg, false);
        let snapshot = Arc::new(RwLock::new(WebSessionSnapshot::from_runtime_config(
            &cfg,
            SessionPhase::Idle,
            auth.auth_required,
            true,
        )));
        let ctrl = Arc::new(MockWebController::new(cfg.clone(), Arc::clone(&snapshot)));
        let idle_secs = cfg.idle_timeout_secs;
        let state = WebAppState {
            config: cfg,
            snapshot,
            controller: ctrl.clone(),
            auth,
            logs: Arc::new(RwLock::new(VecDeque::new())),
            last_mount_params: Arc::new(RwLock::new(None)),
            saved_sleep_mounts: Arc::new(RwLock::new(Vec::new())),
            mount_params_by_id: Arc::new(RwLock::new(HashMap::new())),
            hotplug_seq: Arc::new(AtomicU64::new(0)),
            disk_topology_seq: Arc::new(AtomicU64::new(0)),
            idle_timeout_secs: Arc::new(AtomicU64::new(idle_secs)),
            idle_setting_epoch: Arc::new(AtomicU64::new(0)),
            idle_reset_at: Arc::new(RwLock::new(Instant::now())),
            next_mount_seq: Arc::new(AtomicU64::new(1)),
            wake_in_progress: Arc::new(AtomicBool::new(false)),
            resource_sampler: Arc::new(std::sync::Mutex::new(ResourceSampler::new())),
            disk_health_cache: Arc::new(RwLock::new(HashMap::new())),
            persisted_config: Arc::new(tokio::sync::Mutex::new(PersistedConfig::default())),
            config_path: None,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st_clone = state.clone();
        tokio::spawn(async move {
            let _ = serve_web_with_listener(listener, st_clone).await;
        });
        (addr, state, ctrl)
    }

    #[test]
    fn auth_policy_and_constant_time_eq() {
        assert!(constant_time_eq_str("abc123", "abc123"));
        assert!(!constant_time_eq_str("abc123", "abc124"));
        assert!(!constant_time_eq_str("abc123", "abc1234"));

        // Loopback without WEB_TOKEN => no auth
        let p1 = WebAuthPolicy::from_config(
            &test_cfg(IpAddr::from([127, 0, 0, 1]), None, false),
            false,
        );
        assert!(!p1.auth_required);
        assert!(p1.verify(None));

        // Non-loopback without WEB_TOKEN and !web_no_auth => auto-generated 32-hex token
        let p2 = WebAuthPolicy::from_config(
            &test_cfg(IpAddr::from([0, 0, 0, 0]), None, false),
            false,
        );
        assert!(p2.auth_required);
        assert!(p2.auto_generated);
        let tok = p2.expected_token.as_ref().unwrap().as_str();
        assert_eq!(tok.len(), 32);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(p2.verify(Some(tok)));
        assert!(!p2.verify(Some("wrong")));
        assert!(!p2.verify(None));

        // Non-loopback with WEB_NO_AUTH=true => no auth
        let p3 = WebAuthPolicy::from_config(
            &test_cfg(IpAddr::from([0, 0, 0, 0]), None, true),
            false,
        );
        assert!(!p3.auth_required);

        // Explicit WEB_TOKEN on loopback => auth required
        let p4 = WebAuthPolicy::from_config(
            &test_cfg(IpAddr::from([127, 0, 0, 1]), Some("secret-tok"), false),
            false,
        );
        assert!(p4.auth_required);
        assert!(!p4.auto_generated);
        assert!(p4.verify(Some("secret-tok")));
        assert!(!p4.verify(Some("other")));
    }

    #[tokio::test]
    async fn api_auth_mount_conflict_unmount_docs_and_usage() {
        let cfg = test_cfg(IpAddr::from([0, 0, 0, 0]), Some("my-web-token"), false);
        let (addr, state, ctrl) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Public endpoints do not require auth
        let health_bytes = client
            .get(format!("{base}/api/v1/health"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let health: serde_json::Value = serde_json::from_slice(&health_bytes).unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["auth_required"], true);

        let root_resp = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(root_resp.status(), StatusCode::OK);

        // Protected endpoint without token -> 401
        let unauth = client
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Protected endpoint with Bearer token -> 200
        let status_bytes = client
            .get(format!("{base}/api/v1/status"))
            .bearer_auth("my-web-token")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&status_bytes).unwrap();
        assert_eq!(status["state"], "idle");
        assert_eq!(status["auth_required"], true);
        let expected_runtime_mode = if crate::config::is_container_env() {
            "container"
        } else {
            "native"
        };
        assert_eq!(status["runtime_mode"], expected_runtime_mode);
        assert_eq!(status["kvm_available"], crate::config::probe_kvm_rw());

        // Disks endpoint
        let disks_bytes = client
            .get(format!("{base}/api/v1/disks"))
            .bearer_auth("my-web-token")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let disks: DiskListResult = serde_json::from_slice(&disks_bytes).unwrap();
        assert_eq!(disks.disks.len(), 1);
        assert_eq!(disks.disks[0].path, "/dev/sdb");

        // Mount -> 202 Accepted
        let mount_resp = client
            .post(format!("{base}/api/v1/mount"))
            .bearer_auth("my-web-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "target": "/dev/sdb",
                    "read_only": false,
                    "passphrase": "secret-fv-password"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mount_resp.status(), StatusCode::ACCEPTED);

        // Duplicate mount of the SAME target while Booting/Mounted -> 409 Conflict
        let conflict_resp = client
            .post(format!("{base}/api/v1/mount"))
            .bearer_auth("my-web-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "target": "/dev/sdb" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(conflict_resp.status(), StatusCode::CONFLICT);

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(ctrl.mount_called.load(Ordering::SeqCst));
        let st_mounted = state.snapshot.read().await.clone();
        assert_eq!(st_mounted.state, SessionPhase::Mounted);

        // Usage guide
        let usage_bytes = client
            .get(format!("{base}/api/v1/usage"))
            .bearer_auth("my-web-token")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let usage: serde_json::Value = serde_json::from_slice(&usage_bytes).unwrap();
        let expected_propagation = if expected_runtime_mode == "native" {
            "direct"
        } else {
            "rshared"
        };
        assert_eq!(usage["host_propagation"], expected_propagation);
        assert!(!usage["commands"].as_array().unwrap().is_empty());

        // Unlock endpoint
        let unlock_bad = client
            .post(format!("{base}/api/v1/unlock"))
            .bearer_auth("my-web-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(
                    &serde_json::json!({ "device": "disk2s1", "passphrase": "wrong" }),
                )
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(unlock_bad.status(), StatusCode::UNAUTHORIZED);

        let unlock_ok = client
            .post(format!("{base}/api/v1/unlock"))
            .bearer_auth("my-web-token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(
                    &serde_json::json!({ "device": "disk2s1", "passphrase": "correct-pass" }),
                )
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(unlock_ok.status(), StatusCode::OK);

        // Unmount / eject -> resets back to idle in web mode
        let eject_bytes = client
            .post(format!("{base}/api/v1/eject"))
            .bearer_auth("my-web-token")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let eject_resp: serde_json::Value = serde_json::from_slice(&eject_bytes).unwrap();
        assert_eq!(eject_resp["ok"], true);
        assert_eq!(eject_resp["state"], "idle");
        assert!(ctrl.unmount_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn assets_static_serving_and_traversal_block() {
        let _env_guard = assets::WEB_DIR_ENV_TEST_LOCK.lock().await;
        let dir = PathBuf::from(".tmp/test-web-assets");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<html><body>OK_SPA</body></html>").unwrap();
        std::fs::write(dir.join("assets/app.js"), "console.log('ok');").unwrap();
        std::env::set_var("ANYMACFS_WEB_DIR", &dir);

        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, false);
        let (addr, _, _) = spawn_test_server(cfg).await;
        let client = reqwest::Client::new();

        let r_idx = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(r_idx.status(), StatusCode::OK);
        assert!(r_idx.text().await.unwrap().contains("OK_SPA"));

        let r_js = client
            .get(format!("http://{addr}/assets/app.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_js.status(), StatusCode::OK);
        assert_eq!(
            r_js.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );

        // Test raw HTTP path traversal without client-side URL normalization
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            tcp.write_all(
                b"GET /assets/%2e%2e/index.html HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            let mut buf = Vec::new();
            tcp.read_to_end(&mut buf).await.unwrap();
            let resp_head = String::from_utf8_lossy(&buf);
            assert!(
                resp_head.starts_with("HTTP/1.1 403"),
                "expected 403 Forbidden, got: {resp_head}"
            );
        }

        std::env::remove_var("ANYMACFS_WEB_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn adversarial_auth_all_protected_routes_traversal_race_and_redaction() {
        // 1. Non-loopback bind without explicit WEB_TOKEN enforces auto-generated token on all protected routes
        let cfg = test_cfg(IpAddr::from([0, 0, 0, 0]), None, false);
        let (addr, state, _) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let token = state
            .auth
            .expected_token
            .as_ref()
            .expect("auto token generated")
            .as_str()
            .to_string();

        // All protected GET & POST endpoints MUST return 401 without token or with wrong token
        for ep in ["/api/v1/status", "/api/v1/disks", "/api/v1/usage", "/api/v1/logs"] {
            let r1 = client.get(format!("{base}{ep}")).send().await.unwrap();
            assert_eq!(r1.status(), StatusCode::UNAUTHORIZED, "GET {ep} without auth");
            let r2 = client
                .get(format!("{base}{ep}"))
                .bearer_auth("wrong-token")
                .send()
                .await
                .unwrap();
            assert_eq!(r2.status(), StatusCode::UNAUTHORIZED, "GET {ep} with bad token");
        }
        for (ep, body) in [
            ("/api/v1/mount", r#"{"target":"/dev/sdb"}"#),
            ("/api/v1/unlock", r#"{"device":"disk2s1","passphrase":"x"}"#),
            ("/api/v1/unmount", r#"{}"#),
            ("/api/v1/eject", r#"{}"#),
        ] {
            let r1 = client
                .post(format!("{base}{ep}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(r1.status(), StatusCode::UNAUTHORIZED, "POST {ep} without auth");
            let r2 = client
                .post(format!("{base}{ep}"))
                .bearer_auth("wrong-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(r2.status(), StatusCode::UNAUTHORIZED, "POST {ep} with bad token");
        }

        // 2. Traversal probes (single-encoded, double-encoded, /%2e%2e/) via raw TCP
        for raw_req_path in [
            "/assets/%2e%2e/index.html",
            "/assets/%2e%2e%2fetc/passwd",
            "/assets/%252e%252e%252findex.html",
            "/assets/%252e%252e%252fetc/passwd",
            "/%2e%2e/Cargo.toml",
            "/assets/.%2e/index.html",
        ] {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET {raw_req_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            );
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            tcp.read_to_end(&mut buf).await.unwrap();
            let resp = String::from_utf8_lossy(&buf);
            assert!(
                resp.starts_with("HTTP/1.1 403") || resp.starts_with("HTTP/1.1 404"),
                "expected 403 or 404 for {raw_req_path}, got: {}",
                resp.lines().next().unwrap_or("")
            );
        }

        // 3. Concurrent POST /api/v1/mount race on the SAME target: strictly 1 x 202 Accepted, 9 x 409 Conflict
        let mut futs = Vec::new();
        for _ in 0..10 {
            let c = client.clone();
            let url = format!("{base}/api/v1/mount");
            let tok = token.clone();
            futs.push(tokio::spawn(async move {
                c.post(url)
                    .bearer_auth(tok)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(
                        serde_json::to_vec(&serde_json::json!({
                            "target": "/dev/sdb",
                            "passphrase": "TOP_SECRET_FV_PASSWORD_123"
                        }))
                        .unwrap(),
                    )
                    .send()
                    .await
                    .unwrap()
                    .status()
            }));
        }
        let mut accepted = 0usize;
        let mut conflicts = 0usize;
        for f in futs {
            match f.await.unwrap() {
                StatusCode::ACCEPTED => accepted += 1,
                StatusCode::CONFLICT => conflicts += 1,
                other => panic!("unexpected concurrent mount status: {other}"),
            }
        }
        assert_eq!(accepted, 1, "exactly one concurrent mount for same target must succeed");
        assert_eq!(conflicts, 9, "duplicate concurrent mounts must get 409 Conflict");

        // Multi-disk: mounting a DISTINCT target concurrently MUST return 202 Accepted
        let second_disk = client
            .post(format!("{base}/api/v1/mount"))
            .bearer_auth(token.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "target": "/dev/sdc" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(second_disk.status(), StatusCode::ACCEPTED);

        // 4. SecretString, MountParams, UnlockParams, WebAuthPolicy & logs zero plaintext leakage
        let secret = SecretString::new("SUPER_SECRET_PASS_999");
        assert!(!format!("{secret:?}").contains("SUPER_SECRET"));
        assert!(!format!("{secret}").contains("SUPER_SECRET"));

        let mut mp = MountParams::default();
        mp.target = "/dev/sdb".into();
        mp.passphrase = Some("SUPER_SECRET_PASS_999".into());
        assert!(!format!("{mp:?}").contains("SUPER_SECRET"));

        let up = UnlockParams {
            mount_id: None,
            device: "disk2s1".into(),
            passphrase: "SUPER_SECRET_PASS_999".into(),
            skip_locked: false,
        };
        assert!(!format!("{up:?}").contains("SUPER_SECRET"));
        assert!(!format!("{:?}", state.auth).contains(&token));

        state
            .push_log("attempt passphrase=SUPER_SECRET_PASS_999")
            .await;
        let logs = state.tail_logs(50).await;
        assert!(logs.iter().all(|l| !l.contains("SUPER_SECRET") && !l.contains("TOP_SECRET")));
    }

    #[test]
    fn sanitize_log_line_redacts_json_bearer_kv_and_keyfile_content() {
        assert_eq!(
            sanitize_log_line(
                r#"{"target":"/dev/sdb","passphrase":"my \"quoted\" secret","read_only":false}"#
            ),
            r#"{"target":"/dev/sdb","passphrase":"<redacted>","read_only":false}"#
        );
        assert_eq!(
            sanitize_log_line(r#"{"token": "tok-123", "key_file_content":"raw-key"}"#),
            r#"{"token": "<redacted>", "key_file_content":"<redacted>"}"#
        );
        assert_eq!(
            sanitize_log_line("GET /ws/terminal?target=container&token=abc123&cols=80"),
            "GET /ws/terminal?target=container&token=<redacted>&cols=80"
        );
        assert_eq!(
            sanitize_log_line("Authorization: Bearer super_secret_token_123"),
            "Authorization: Bearer <redacted>"
        );
        assert_eq!(
            sanitize_log_line("KEY_FILE_CONTENT=mykeybytes passphrase=hunter2"),
            "KEY_FILE_CONTENT=<redacted> passphrase=<redacted>"
        );
    }

    #[tokio::test]
    async fn status_and_usage_branch_correctly_for_native_and_container_modes() {
        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, false);
        let (addr, state, _) = spawn_test_server(cfg.clone()).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. GET /api/v1/status exposes runtime_mode and kvm_available
        let st_bytes = client
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let st: serde_json::Value = serde_json::from_slice(&st_bytes).unwrap();
        assert!(matches!(st["runtime_mode"].as_str(), Some("native" | "container")));
        assert!(st["kvm_available"].is_boolean());

        // 2. Native mode usage -> host_propagation == "direct", no docker/:rshared commands
        {
            let mut snap = state.snapshot.write().await;
            snap.runtime_mode = "native".to_string();
            snap.mount_point = PathBuf::from("/home/user/anymacfs-mnt");
            snap.host_usage_hint =
                format_host_usage_hint(&snap.runtime_mode, &snap.mount_point);
            assert!(snap.host_usage_hint.contains("原生读写"));
            assert!(!snap.host_usage_hint.contains("rshared"));
        }

        let native_usage_bytes = client
            .get(format!("{base}/api/v1/usage"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let native_usage: serde_json::Value = serde_json::from_slice(&native_usage_bytes).unwrap();
        assert_eq!(native_usage["host_propagation"], "direct");
        let native_cmds: Vec<String> = native_usage["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["command"].as_str().unwrap().to_string())
            .collect();
        #[cfg(target_os = "windows")]
        {
            assert!(
                native_cmds.iter().any(|c| c.starts_with("dir ")),
                "expected Windows dir command, got: {native_cmds:?}"
            );
            assert!(
                native_cmds.iter().any(|c| c.starts_with("robocopy ")),
                "expected Windows robocopy command, got: {native_cmds:?}"
            );
            assert!(
                native_cmds.iter().any(|c| c.starts_with("anymacfs-cli unmount ")),
                "expected Windows anymacfs-cli unmount command, got: {native_cmds:?}"
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert!(native_cmds.iter().any(|c| c.starts_with("ls -la ")));
            assert!(native_cmds.iter().any(|c| c.starts_with("rsync ")));
            assert!(native_cmds.iter().any(|c| c.starts_with("anymacfs unmount ")));
        }
        assert!(
            native_cmds
                .iter()
                .all(|c| !c.contains("docker") && !c.contains(":rshared")),
            "native commands must not include docker or :rshared: {native_cmds:?}"
        );
        assert!(!native_usage["summary_en"].as_str().unwrap().contains("rshared"));

        // post_mount updates host_usage_hint according to native runtime_mode
        let mount_resp = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "target": "/tmp/test.img",
                    "mount_point": "/home/user/custom-mnt"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mount_resp.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(50)).await;
        {
            let snap = state.snapshot.read().await;
            assert!(snap.host_usage_hint.contains("原生读写 /home/user/custom-mnt"));
            assert!(!snap.host_usage_hint.contains("rshared"));
        }

        // 3. Container mode usage -> host_propagation == "rshared", includes docker run & :rshared
        {
            let mut snap = state.snapshot.write().await;
            snap.runtime_mode = "container".to_string();
            snap.reset_to_idle(&cfg);
            assert!(snap.host_usage_hint.contains(":rshared"));
        }

        let container_usage_bytes = client
            .get(format!("{base}/api/v1/usage"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let container_usage: serde_json::Value =
            serde_json::from_slice(&container_usage_bytes).unwrap();
        assert_eq!(container_usage["host_propagation"], "rshared");
        let container_cmds: Vec<String> = container_usage["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["command"].as_str().unwrap().to_string())
            .collect();
        assert!(container_cmds
            .iter()
            .any(|c| c.contains("docker run") && c.contains(":rshared")));
    }

    #[tokio::test]
    async fn round3_snapshots_idle_sleep_and_hot_wake_api() {
        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, true);
        let (addr, state, _ctrl) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. Mount live R/W
        let m = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "target": "/dev/sdb",
                    "read_only": false,
                    "fast_boot": true
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(m.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;

        // 2. Create and list APFS snapshots
        let c = client
            .post(format!("{base}/api/v1/snapshots/create"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": "r3_snap_1"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(c.status(), StatusCode::OK);

        let ls: serde_json::Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/v1/snapshots?device=disk2s1"))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ls["dev_id"], "disk2s1");
        assert_eq!(ls["snapshots"][0]["name"], "r3_snap_1");

        // 3. Mount snapshot read-only -> active_snapshot == "r3_snap_1" && read_only == true
        let ms = client
            .post(format!("{base}/api/v1/snapshots/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": "r3_snap_1"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(ms.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let snap = state.snapshot.read().await;
            assert_eq!(snap.phase, SessionPhase::Mounted);
            assert_eq!(snap.active_snapshot.as_deref(), Some("r3_snap_1"));
            assert!(snap.read_only);
        }

        // 4. Switch back to live R/W mount (snapshot_name = null)
        let live = client
            .post(format!("{base}/api/v1/snapshots/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": null
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(live.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let snap = state.snapshot.read().await;
            assert_eq!(snap.phase, SessionPhase::Mounted);
            assert_eq!(snap.active_snapshot, None);
            assert!(!snap.read_only);
        }

        // 5. Configure idle auto-sleep to 1s and verify auto-sleep triggers cleanly
        let idle_set = client
            .post(format!("{base}/api/v1/settings/idle"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "idle_timeout_secs": 1 })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(idle_set.status(), StatusCode::OK);

        let idle_get: serde_json::Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/v1/settings/idle"))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(idle_get["idle_timeout_secs"], 1);

        // Wait up to 3.5s for the 1s idle monitor to unmount and mark auto_slept == true
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let snap = state.snapshot.read().await;
            if snap.phase == SessionPhase::Idle && snap.auto_slept {
                assert_eq!(snap.last_target.as_deref(), Some("/dev/sdb"));
                break;
            }
            drop(snap);
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for idle auto-sleep"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Disable idle timeout before waking so it stays mounted during assertion
        let _ = client
            .post(format!("{base}/api/v1/settings/idle"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "idle_timeout_secs": 0 })).unwrap())
            .send()
            .await
            .unwrap();

        // 6. Hot wake via POST /api/v1/wake
        let wake = client
            .post(format!("{base}/api/v1/wake"))
            .send()
            .await
            .unwrap();
        assert_eq!(wake.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let snap = state.snapshot.read().await;
            assert_eq!(snap.phase, SessionPhase::Mounted);
            assert!(!snap.auto_slept);
            assert_eq!(snap.target.as_deref(), Some("/dev/sdb"));
        }
    }

    #[test]
    fn sys_block_scanner_filters_loop_and_ram_devices() {
        let dir = PathBuf::from(format!(".tmp/sys-block-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["loop0", "loop1", "ram0", "zram0", "sda", "sdb", "nvme0n1"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        let scanned = scan_sys_block_names(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(scanned.contains("sda"));
        assert!(scanned.contains("sdb"));
        assert!(scanned.contains("nvme0n1"));
        assert!(!scanned.contains("loop0"));
        assert!(!scanned.contains("ram0"));
        assert!(!scanned.contains("zram0"));
    }

    #[test]
    fn hotplug_prompt_filter_and_fs_summary() {
        let mut mounted = BTreeSet::new();
        mounted.insert("/dev/sdc".to_string());

        let make_disk = |path: &str, sys: bool, mounted_host: bool, rem: bool, usb: bool, apple: bool| {
            HostDiskInfo {
                path: path.to_string(),
                kind: "block".to_string(),
                size_bytes: 512 * 1024 * 1024 * 1024,
                model: "Test Disk".to_string(),
                removable: rem,
                read_only: false,
                mounted_on_host: mounted_host,
                is_system_disk: sys,
                has_apple_fs: apple,
                is_4kn: false,
                usb_external: usb,
                access_denied: false,
                logical_sector_size: 512,
                physical_sector_size: 512,
                partitions: vec![
                    HostPartitionInfo {
                        index: 1,
                        name: "EFI".to_string(),
                        type_guid: String::new(),
                        fs_type: "efi".to_string(),
                        start_lba: 40,
                        size_bytes: 200 * 1024 * 1024,
                        encrypted: false,
                    },
                    HostPartitionInfo {
                        index: 2,
                        name: "Macintosh HD".to_string(),
                        type_guid: String::new(),
                        fs_type: "apfs".to_string(),
                        start_lba: 409640,
                        size_bytes: 500 * 1024 * 1024 * 1024,
                        encrypted: true,
                    },
                ],
                recommended_mount_cmd: String::new(),
                format_label: None,
                format_detail: None,
                format_read_only: false,
                unsupported_reason: None,
            }
        };

        let apple_usb = make_disk("/dev/sdb", false, false, false, true, true);
        assert!(is_hotplug_prompt_eligible(&apple_usb, &mounted));
        assert_eq!(build_hotplug_fs_summary(&apple_usb), "EFI, APFS (FileVault)");

        let mut optical = make_disk("/dev/sr0", false, false, true, true, false);
        optical.partitions = vec![
            HostPartitionInfo {
                index: 1,
                name: "ISO".to_string(),
                type_guid: String::new(),
                fs_type: "cd9660".to_string(),
                start_lba: 0,
                size_bytes: 16 * 1024 * 1024,
                encrypted: false,
            },
            HostPartitionInfo {
                index: 2,
                name: "ISO9660".to_string(),
                type_guid: String::new(),
                fs_type: "ISO9660".to_string(),
                start_lba: 0,
                size_bytes: 16 * 1024 * 1024,
                encrypted: false,
            },
            HostPartitionInfo {
                index: 3,
                name: "UDF".to_string(),
                type_guid: String::new(),
                fs_type: "udf".to_string(),
                start_lba: 0,
                size_bytes: 16 * 1024 * 1024,
                encrypted: false,
            },
        ];
        assert_eq!(build_hotplug_fs_summary(&optical), "ISO 9660, UDF");

        let sys_disk = make_disk("/dev/sda", true, false, true, true, true);
        assert!(!is_hotplug_prompt_eligible(&sys_disk, &mounted));

        let host_mounted_apple = make_disk("/dev/sdd", false, true, true, true, true);
        assert!(is_hotplug_prompt_eligible(&host_mounted_apple, &mounted));

        let host_mounted_non_apple = make_disk("/dev/sdh", false, true, true, true, false);
        assert!(!is_hotplug_prompt_eligible(&host_mounted_non_apple, &mounted));

        let already_mounted = make_disk("/dev/sdc", false, false, true, true, true);
        assert!(!is_hotplug_prompt_eligible(&already_mounted, &mounted));

        let internal_non_apple = make_disk("/dev/nvme1n1", false, false, false, false, false);
        assert!(!is_hotplug_prompt_eligible(&internal_non_apple, &mounted));

        let removable_exfat = make_disk("/dev/sde", false, false, true, false, false);
        assert!(!is_hotplug_prompt_eligible(&removable_exfat, &mounted));

        let mut jetson_gadget = make_disk("/dev/sdf", false, true, true, true, false);
        jetson_gadget.size_bytes = 16 * 1024 * 1024;
        jetson_gadget.read_only = true;
        jetson_gadget.partitions = vec![HostPartitionInfo {
            index: 1,
            name: "L4T-README".to_string(),
            type_guid: String::new(),
            fs_type: "FAT16".to_string(),
            start_lba: 0,
            size_bytes: 16 * 1024 * 1024,
            encrypted: false,
        }];
        assert!(!is_hotplug_prompt_eligible(&jetson_gadget, &mounted));

        let mut unreadable_large_usb = make_disk("/dev/sdg", false, false, false, true, false);
        unreadable_large_usb.access_denied = true;
        unreadable_large_usb.partitions.clear();
        assert!(is_hotplug_prompt_eligible(&unreadable_large_usb, &mounted));
    }

    #[tokio::test]
    async fn manual_sleep_saves_all_mounts_and_wake_restores_all() {
        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, true);
        let (addr, state, _ctrl) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        for target in ["/dev/sdb", "/dev/sdc"] {
            let resp = client
                .post(format!("{base}/api/v1/mount"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "target": target,
                        "read_only": false,
                        "fast_boot": true
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::ACCEPTED);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Seed hotplug metadata and ensure it survives sleep/reset.
        {
            let mut snap = state.snapshot.write().await;
            snap.hotplug_seq = 7;
            snap.recent_hotplug_event = Some(HotplugPromptEvent {
                seq: 7,
                device: "/dev/sdd".to_string(),
                model: "External SSD".to_string(),
                size_bytes: 1_000_000,
                has_apple_fs: true,
                fs_summary: "APFS".to_string(),
                detected_at_ms: 12345,
            });
        }

        let sleep_resp = client
            .post(format!("{base}/api/v1/idle/sleep"))
            .send()
            .await
            .unwrap();
        assert_eq!(sleep_resp.status(), StatusCode::OK);
        let sleep_json: serde_json::Value =
            serde_json::from_slice(&sleep_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(sleep_json["ok"], true);
        assert_eq!(sleep_json["slept_count"], 2);

        let status_json: serde_json::Value = serde_json::from_slice(
            &client
                .get(format!("{base}/api/v1/status"))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status_json["state"], "idle");
        assert_eq!(status_json["auto_slept"], true);
        assert_eq!(status_json["hotplug_seq"], 7);
        assert_eq!(status_json["recent_hotplug_event"]["device"], "/dev/sdd");

        // Disable idle timeout before waking so both disks stay mounted during assertions.
        let _ = client
            .post(format!("{base}/api/v1/settings/idle"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "idle_timeout_secs": 0 })).unwrap())
            .send()
            .await
            .unwrap();

        let wake_resp = client
            .post(format!("{base}/api/v1/wake"))
            .send()
            .await
            .unwrap();
        assert_eq!(wake_resp.status(), StatusCode::ACCEPTED);
        let wake_json: serde_json::Value =
            serde_json::from_slice(&wake_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(wake_json["targets"].as_array().unwrap().len(), 2);

        tokio::time::sleep(Duration::from_millis(80)).await;
        let snap = state.snapshot.read().await;
        assert_eq!(snap.mounts.len(), 2);
        assert!(snap.mounts.iter().all(|m| m.phase == SessionPhase::Mounted));
        assert!(!snap.auto_slept);
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn idle_sleep_skips_when_mount_is_busy_with_child_cwd() {
        let busy_dir = PathBuf::from(format!(".tmp/idle-busy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&busy_dir);
        std::fs::create_dir_all(&busy_dir).unwrap();

        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .current_dir(&busy_dir)
            .spawn()
            .unwrap();

        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, true);
        let (addr, state, _ctrl) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let m = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "target": "/dev/sdb",
                    "mount_point": busy_dir,
                    "read_only": false,
                    "fast_boot": true
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(m.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Manual sleep must return 409 mount_busy.
        let manual_sleep = client
            .post(format!("{base}/api/v1/idle/sleep"))
            .send()
            .await
            .unwrap();
        assert_eq!(manual_sleep.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&manual_sleep.bytes().await.unwrap()).unwrap();
        assert_eq!(body["error"], "mount_busy");
        assert!(!body["busy_processes"].as_array().unwrap().is_empty());

        // Auto-sleep must also skip while busy_dir is occupied.
        let _ = client
            .post(format!("{base}/api/v1/settings/idle"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "idle_timeout_secs": 1 })).unwrap())
            .send()
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2200)).await;
        {
            let snap = state.snapshot.read().await;
            assert_eq!(snap.phase, SessionPhase::Mounted);
            assert!(!snap.auto_slept);
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&busy_dir);
    }

    #[tokio::test]
    async fn global_tracing_log_records_and_redacts_secrets() {
        let cfg = test_cfg("127.0.0.1".parse().unwrap(), None, false);
        let state = WebAppState::new(
            cfg,
            SessionPhase::Idle,
            true,
            Arc::new(NoopMountController),
        );
        record_global_log_line("\x1b[32mINFO\x1b[0m unlock passphrase=super-secret-value token=tok123");
        let lines = state.tail_logs(50).await;
        assert!(
            lines.iter().any(|l| l.contains("AnyMacFS 引擎已就绪")),
            "expected startup log line, got: {lines:?}"
        );
        let captured = lines
            .iter()
            .find(|l| l.contains("unlock"))
            .expect("expected captured global log line");
        assert!(!captured.contains("super-secret-value"));
        assert!(!captured.contains("tok123"));
        assert!(!captured.contains('\x1b'));
        assert!(captured.contains("<redacted>"));
    }

    #[test]
    fn mountinfo_signature_tracks_only_dev_mounts_and_topo_seq_survives_reset() {
        let dir = std::env::current_dir()
            .unwrap()
            .join(".tmp")
            .join(format!("mountinfo-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("mountinfo");
        let sample = "\
22 1 0:21 / /proc rw,nosuid,nodev - proc proc rw
30 29 259:2 / /home rw,relatime - ext4 /dev/nvme0n1p2 rw
45 29 8:18 / /run/media/user/USB rw,nosuid - exfat /dev/sdb2 rw
46 29 0:42 / /mnt/mac rw,nosuid - fuse.anymacfs anymacfs rw
";
        std::fs::write(&path, sample).unwrap();
        let sig = read_dev_mountinfo_signature(&path);
        assert_eq!(sig.len(), 2);
        assert!(sig.contains(&("/dev/nvme0n1p2".to_string(), "/home".to_string())));
        assert!(sig.contains(&("/dev/sdb2".to_string(), "/run/media/user/USB".to_string())));
        let _ = std::fs::remove_dir_all(&dir);

        let cfg = test_cfg("127.0.0.1".parse().unwrap(), None, false);
        let mut snap = WebSessionSnapshot::from_runtime_config(&cfg, SessionPhase::Idle, false, true);
        snap.disk_topology_seq = 7;
        snap.mounts.clear();
        snap.recompute_aggregate_from_mounts(&cfg);
        assert_eq!(snap.disk_topology_seq, 7);
    }

    #[test]
    fn windows_logical_drive_mask_parsing_and_topology_change_detection() {
        // Empty mask -> empty set.
        assert!(logical_drive_mask_to_entries(0).is_empty());

        // Single and multiple bits, including boundary letters A (bit 0) and Z (bit 25).
        let base_mask = (1u32 << 0) | (1u32 << 2) | (1u32 << 25); // A:\, C:\, Z:\
        let entries = logical_drive_mask_to_entries(base_mask);
        let expected: BTreeSet<String> = ["A:\\", "C:\\", "Z:\\"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(entries, expected);

        // Bits above 25 (26..=31) must be ignored cleanly.
        let high_bits_mask = base_mask | 0xFC00_0000;
        assert_eq!(logical_drive_mask_to_entries(high_bits_mask), expected);

        // Topology change detection: physical drive set unchanged, drive letter added/removed.
        let devs: BTreeSet<String> = [r"\\.\PhysicalDrive0".to_string()].into_iter().collect();
        let mounts_c = logical_drive_mask_to_entries(1u32 << 2); // C:\
        let mounts_cd = logical_drive_mask_to_entries((1u32 << 2) | (1u32 << 3)); // C:\, D:\

        assert!(!host_topology_changed(&devs, &devs, &mounts_c, &mounts_c));
        assert!(host_topology_changed(&devs, &devs, &mounts_c, &mounts_cd));
        assert!(host_topology_changed(&devs, &devs, &mounts_cd, &mounts_c));

        // Topology change detection: device added/removed while mounts stay identical.
        let devs2: BTreeSet<String> = [
            r"\\.\PhysicalDrive0".to_string(),
            r"\\.\PhysicalDrive1".to_string(),
        ]
        .into_iter()
        .collect();
        assert!(host_topology_changed(&devs, &devs2, &mounts_c, &mounts_c));
        assert!(host_topology_changed(&devs2, &devs, &mounts_c, &mounts_c));
    }

    #[tokio::test]
    async fn engine_json_contract_backcompat_and_validation() {
        // Legacy JSON without `engine` deserializes cleanly.
        let legacy: MountParams = serde_json::from_str(r#"{"target":"/dev/sdb"}"#).unwrap();
        assert_eq!(legacy.engine, None);

        let explicit: MountParams =
            serde_json::from_str(r#"{"target":"/dev/sdb","engine":"native"}"#).unwrap();
        assert_eq!(explicit.engine.as_deref(), Some("native"));

        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, true);
        let (addr, _state, _ctrl) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Status exposes default_engine="auto" and engine=null while idle.
        let st_raw = client
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let st_json: serde_json::Value = serde_json::from_slice(&st_raw).unwrap();
        assert_eq!(st_json["default_engine"], "auto");
        assert!(st_json["engine"].is_null());

        // Invalid engine returns 400 bad_request.
        let bad = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"target":"/dev/sdb","engine":"bogus"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let bad_json: serde_json::Value =
            serde_json::from_slice(&bad.bytes().await.unwrap()).unwrap();
        assert_eq!(bad_json["error"], "bad_request");

        // `engine: "native"` forces read_only=true and propagates engine to mount entry.
        let ok = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"target":"/dev/sdb","engine":"native","read_only":false}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let st_after_raw = client
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let st_after: serde_json::Value = serde_json::from_slice(&st_after_raw).unwrap();
        assert_eq!(st_after["read_only"], true);
        assert_eq!(st_after["engine"], "native");
        assert_eq!(st_after["mounts"][0]["read_only"], true);
        assert_eq!(st_after["mounts"][0]["engine"], "native");
    }

    #[tokio::test]
    async fn router_health_usage_busy_snapshots_stop_vm_false_and_open_folder_malformed_json() {
        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, true);
        let (addr, state, ctrl) = spawn_test_server(cfg).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. GET /api/v1/health
        let health_resp = client
            .get(format!("{base}/api/v1/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health: serde_json::Value =
            serde_json::from_slice(&health_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["auth_required"], false);

        // 2. GET /api/v1/usage
        let usage_resp = client
            .get(format!("{base}/api/v1/usage"))
            .send()
            .await
            .unwrap();
        assert_eq!(usage_resp.status(), StatusCode::OK);
        let usage: serde_json::Value =
            serde_json::from_slice(&usage_resp.bytes().await.unwrap()).unwrap();
        assert!(!usage["title_en"].as_str().unwrap().is_empty());
        assert!(!usage["commands"].as_array().unwrap().is_empty());

        // 3. GET /api/v1/mount/busy while idle -> ok: true, busy: false
        let busy_idle_resp = client
            .get(format!("{base}/api/v1/mount/busy"))
            .send()
            .await
            .unwrap();
        assert_eq!(busy_idle_resp.status(), StatusCode::OK);
        let busy_idle: serde_json::Value =
            serde_json::from_slice(&busy_idle_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(busy_idle["ok"], true);
        assert_eq!(busy_idle["busy"], false);
        assert!(busy_idle["busy_processes"].as_array().unwrap().is_empty());

        // 4. POST /api/v1/system/open-folder with malformed JSON -> 400 bad_request
        let bad_open = client
            .post(format!("{base}/api/v1/system/open-folder"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{not valid json")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_open.status(), StatusCode::BAD_REQUEST);
        let bad_open_json: serde_json::Value =
            serde_json::from_slice(&bad_open.bytes().await.unwrap()).unwrap();
        assert_eq!(bad_open_json["ok"], false);
        assert_eq!(bad_open_json["error"], "bad_request");

        // 5. Mount a disk so we can test busy query, snapshot creation, and snapshot mount.
        let mount_resp = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&serde_json::json!({ "target": "/dev/sdb" })).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(mount_resp.status(), StatusCode::ACCEPTED);
        let mount_json: serde_json::Value =
            serde_json::from_slice(&mount_resp.bytes().await.unwrap()).unwrap();
        let mount_id = mount_json["mount_id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let busy_mounted_resp = client
            .get(format!("{base}/api/v1/mount/busy?mount_id={mount_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(busy_mounted_resp.status(), StatusCode::OK);
        let busy_mounted: serde_json::Value =
            serde_json::from_slice(&busy_mounted_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(busy_mounted["ok"], true);
        assert_eq!(busy_mounted["mount_id"], mount_id);

        // 6. POST /api/v1/snapshots/create rejects invalid snapshot name containing '/'
        let bad_snap = client
            .post(format!("{base}/api/v1/snapshots/create"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": "bad/name"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(bad_snap.status(), StatusCode::BAD_REQUEST);

        // Valid POST /api/v1/snapshots/create -> 200 OK
        let create_snap = client
            .post(format!("{base}/api/v1/snapshots/create"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": "warm_vm_snap"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(create_snap.status(), StatusCode::OK);
        let create_json: serde_json::Value =
            serde_json::from_slice(&create_snap.bytes().await.unwrap()).unwrap();
        assert_eq!(create_json["ok"], true);
        assert_eq!(create_json["created"], true);
        assert_eq!(create_json["snapshot_name"], "warm_vm_snap");

        // 7. POST /api/v1/snapshots/mount must pass `stop_vm: false` to controller.unmount()
        ctrl.unmount_calls.lock().await.clear();
        let mount_snap = client
            .post(format!("{base}/api/v1/snapshots/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": "warm_vm_snap"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mount_snap.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;

        let calls = ctrl.unmount_calls.lock().await;
        assert_eq!(
            calls.len(),
            1,
            "expected exactly one unmount call before snapshot remount"
        );
        assert!(
            !calls[0].stop_vm,
            "post_snapshots_mount MUST pass stop_vm=false to keep shared VM warm, got {:?}",
            calls[0]
        );
        assert_eq!(calls[0].mount_id.as_deref(), Some(mount_id.as_str()));
        drop(calls);

        let snap = state.snapshot.read().await;
        assert_eq!(snap.active_snapshot.as_deref(), Some("warm_vm_snap"));
        assert!(snap.read_only);
    }

    #[test]
    fn should_retry_hotplug_disk_scan_detects_missing_partitions_or_access_denied() {
        let added: BTreeSet<String> = ["/dev/sdb".to_string()].into_iter().collect();
        assert!(!should_retry_hotplug_disk_scan(&[], &BTreeSet::new()));
        assert!(should_retry_hotplug_disk_scan(&[], &added));

        let mut disk = HostDiskInfo {
            path: "/dev/sdb".into(),
            kind: "block".into(),
            size_bytes: 1_000_000_000,
            model: "USB SSD".into(),
            removable: true,
            read_only: false,
            mounted_on_host: false,
            is_system_disk: false,
            has_apple_fs: false,
            is_4kn: false,
            usb_external: true,
            access_denied: false,
            logical_sector_size: 512,
            physical_sector_size: 4096,
            partitions: Vec::new(),
            recommended_mount_cmd: String::new(),
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };
        // Empty partitions -> retry
        assert!(should_retry_hotplug_disk_scan(&[disk.clone()], &added));

        // Has partition but access_denied -> retry
        disk.partitions.push(HostPartitionInfo {
            index: 1,
            name: "Data".into(),
            type_guid: "7C3457EF-0000-11AA-AA11-00306543ECAC".into(),
            fs_type: "apfs".into(),
            start_lba: 2048,
            size_bytes: 500_000_000,
            encrypted: false,
        });
        disk.access_denied = true;
        assert!(should_retry_hotplug_disk_scan(&[disk.clone()], &added));

        // Partition discovered and accessible -> no retry
        disk.access_denied = false;
        assert!(!should_retry_hotplug_disk_scan(&[disk], &added));
    }

    #[tokio::test]
    async fn snapshot_return_to_live_preserves_original_read_only_setting() {
        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, false);
        let (addr, state, _ctrl) = spawn_test_server(cfg).await;
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Mount disk explicitly as read-only
        let mount_resp = client
            .post(format!("{base}/api/v1/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "target": "/dev/sdb",
                    "read_only": true
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(mount_resp.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(state.snapshot.read().await.read_only);

        // Switch to snapshot
        let snap_resp = client
            .post(format!("{base}/api/v1/snapshots/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": "snap-ro-test"
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(snap_resp.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Return to live volume -> must preserve read_only = true!
        let live_resp = client
            .post(format!("{base}/api/v1/snapshots/mount"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "device": "disk2s1",
                    "snapshot_name": null
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(live_resp.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(60)).await;

        let snap = state.snapshot.read().await;
        assert!(snap.active_snapshot.is_none());
        assert!(
            snap.read_only,
            "returning to live volume must keep original read_only=true"
        );
    }

    #[tokio::test]
    async fn concurrent_wake_requests_only_trigger_single_mount() {
        let cfg = test_cfg(IpAddr::from([127, 0, 0, 1]), None, false);
        let (addr, state, _ctrl) = spawn_test_server(cfg).await;
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Put state into auto_slept with one saved mount
        let mut p = MountParams::default();
        p.target = "/dev/sdb".into();
        p.mount_point = Some(PathBuf::from("/mnt/apfs"));
        p.read_only = Some(false);
        p.ignore_permissions = Some(true);
        p.puid = Some(1000);
        p.pgid = Some(1000);
        p.fast_boot = Some(true);
        p.engine = Some("vm".into());
        state.save_sleep_mounts(vec![p]).await;
        {
            let mut snap = state.snapshot.write().await;
            snap.phase = SessionPhase::Idle;
            snap.state = SessionPhase::Idle;
            snap.auto_slept = true;
        }

        let r1 = client.post(format!("{base}/api/v1/wake")).send();
        let r2 = client.post(format!("{base}/api/v1/wake")).send();
        let (res1, res2) = tokio::join!(r1, r2);
        let s1 = res1.unwrap().status();
        let s2 = res2.unwrap().status();
        let accepted = [s1, s2].iter().filter(|&&s| s == StatusCode::ACCEPTED).count();
        let conflicts = [s1, s2].iter().filter(|&&s| s == StatusCode::CONFLICT).count();
        assert_eq!(accepted, 1, "expected exactly 1 accepted wake, got {s1:?}, {s2:?}");
        assert_eq!(conflicts, 1, "expected exactly 1 conflict wake, got {s1:?}, {s2:?}");

        tokio::time::sleep(Duration::from_millis(60)).await;
        let snap = state.snapshot.read().await;
        assert_eq!(snap.mounts.len(), 1, "concurrent wake must not duplicate mounts");
        assert!(!state.wake_in_progress.load(Ordering::SeqCst));
    }
}
