use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    #[default]
    Idle,
    Booting,
    Locked,
    Mounted,
    Unmounting,
    Error,
    #[serde(other)]
    Unknown,
}

impl SessionPhase {
    pub fn label(self, lang: crate::i18n::Lang) -> &'static str {
        match (lang, self) {
            (crate::i18n::Lang::Zh, Self::Idle) => "空闲",
            (crate::i18n::Lang::Zh, Self::Booting) => "正在启动",
            (crate::i18n::Lang::Zh, Self::Locked) => "等待解锁",
            (crate::i18n::Lang::Zh, Self::Mounted) => "已挂载",
            (crate::i18n::Lang::Zh, Self::Unmounting) => "正在弹出",
            (crate::i18n::Lang::Zh, Self::Error) => "异常",
            (crate::i18n::Lang::Zh, Self::Unknown) => "未知",
            (crate::i18n::Lang::En, Self::Idle) => "Idle",
            (crate::i18n::Lang::En, Self::Booting) => "Starting",
            (crate::i18n::Lang::En, Self::Locked) => "Locked",
            (crate::i18n::Lang::En, Self::Mounted) => "Mounted",
            (crate::i18n::Lang::En, Self::Unmounting) => "Ejecting",
            (crate::i18n::Lang::En, Self::Error) => "Error",
            (crate::i18n::Lang::En, Self::Unknown) => "Unknown",
        }
    }

    pub fn label_zh(self) -> &'static str {
        self.label(crate::i18n::Lang::Zh)
    }

    pub fn is_transitional(self) -> bool {
        matches!(self, Self::Booting | Self::Locked | Self::Unmounting)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineMode {
    #[default]
    Auto,
    Native,
    Vm,
}

impl EngineMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Native, Self::Vm];

    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "native",
            Self::Vm => "vm",
        }
    }

    pub fn from_api_str(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("native") => Self::Native,
            Some("vm") => Self::Vm,
            _ => Self::Auto,
        }
    }

    pub const fn label(self, lang: crate::i18n::Lang) -> &'static str {
        match (lang, self) {
            (crate::i18n::Lang::Zh, Self::Auto) => "自动",
            (crate::i18n::Lang::Zh, Self::Native) => "开源 Rust 只读驱动",
            (crate::i18n::Lang::Zh, Self::Vm) => "原版 macOS 驱动",
            (crate::i18n::Lang::En, Self::Auto) => "Auto",
            (crate::i18n::Lang::En, Self::Native) => "Rust RO Driver",
            (crate::i18n::Lang::En, Self::Vm) => "macOS Driver",
        }
    }

    pub const fn short_label(self, lang: crate::i18n::Lang) -> &'static str {
        match (lang, self) {
            (crate::i18n::Lang::Zh, Self::Auto) => "自动",
            (crate::i18n::Lang::Zh, Self::Native) => "开源 Rust 只读驱动",
            (crate::i18n::Lang::Zh, Self::Vm) => "原版 macOS 驱动",
            (crate::i18n::Lang::En, Self::Auto) => "Auto",
            (crate::i18n::Lang::En, Self::Native) => "Rust RO Driver",
            (crate::i18n::Lang::En, Self::Vm) => "macOS Driver",
        }
    }

    pub const fn description(self, lang: crate::i18n::Lang) -> &'static str {
        match (lang, self) {
            (crate::i18n::Lang::Zh, Self::Auto) => {
                "只读模式优先使用开源 Rust 只读驱动，遇到特殊格式时自动兼容回退。"
            }
            (crate::i18n::Lang::Zh, Self::Native) => {
                "仅使用开源 Rust 只读驱动：内存占用低，仅支持只读挂载。"
            }
            (crate::i18n::Lang::Zh, Self::Vm) => {
                "使用原版 macOS 完整驱动：安全但内存占用稍高，支持完整文件读写。"
            }
            (crate::i18n::Lang::En, Self::Auto) => {
                "Prefers the open-source Rust read-only driver for read-only mounts and falls back automatically when needed."
            }
            (crate::i18n::Lang::En, Self::Native) => {
                "Open-source Rust read-only driver only: low memory, read-only mounts."
            }
            (crate::i18n::Lang::En, Self::Vm) => {
                "Native macOS driver: safe full read/write with slightly higher memory usage."
            }
        }
    }
}

pub fn engine_badge_label(
    engine: Option<&str>,
    lang: crate::i18n::Lang,
) -> Option<&'static str> {
    match engine.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("native") => Some(lang.pick("开源 Rust 只读驱动", "Rust RO Driver")),
        Some("vm") => Some(lang.pick("原版 macOS 驱动", "macOS Driver")),
        Some("mixed") => Some(lang.pick("混合驱动", "Mixed Drivers")),
        _ => None,
    }
}

pub const fn mount_mode_label(read_only: bool, lang: crate::i18n::Lang) -> &'static str {
    if read_only {
        lang.pick("只读模式", "Read-Only")
    } else {
        lang.pick("读写模式", "Read-Write")
    }
}

pub const fn mount_mode_summary(read_only: bool, lang: crate::i18n::Lang) -> &'static str {
    if read_only {
        lang.pick(
            "开源 Rust 只读驱动：内存占用低",
            "Open-source Rust read-only driver: low memory",
        )
    } else {
        lang.pick(
            "原版 macOS 完整驱动：安全但内存占用稍高",
            "Native macOS driver: safe, slightly higher memory",
        )
    }
}

pub const fn mount_mode_option_label(read_only: bool, lang: crate::i18n::Lang) -> &'static str {
    if read_only {
        lang.pick(
            "只读模式（开源 Rust 只读驱动：内存占用低）",
            "Read-Only (Open-source Rust read-only driver: low memory)",
        )
    } else {
        lang.pick(
            "读写模式（原版 macOS 完整驱动：安全但内存占用稍高）",
            "Read-Write (Native macOS driver: safe, slightly higher memory)",
        )
    }
}

pub const fn mount_mode_description(read_only: bool, lang: crate::i18n::Lang) -> &'static str {
    if read_only {
        lang.pick(
            "只读模式（开源 Rust 只读驱动：内存占用低，打开迅速，仅查看和拷贝文件）。",
            "Read-Only (Open-source Rust read-only driver: low memory, instant mount for browsing and copying).",
        )
    } else {
        lang.pick(
            "读写模式（原版 macOS 完整驱动：安全但内存占用稍高，支持完整文件读写）。",
            "Read-Write (Native macOS driver: safe full read/write with slightly higher memory usage).",
        )
    }
}

pub fn is_native_engine(engine: Option<&str>) -> bool {
    engine.is_some_and(|s| s.trim().eq_ignore_ascii_case("native"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IoStatsSnapshot {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub ops_total: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceUsageSnapshot {
    pub cpu_pct_x10: u16,
    pub memory_rss_bytes: u64,
    pub memory_total_bytes: u64,
    pub io_read_bytes_per_sec: u64,
    pub io_write_bytes_per_sec: u64,
    pub process_count: u32,
    pub vm_running: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MountedVolumeStatus {
    pub vol_id: u32,
    pub mount_id: Option<String>,
    pub target: Option<String>,
    pub mount_point: Option<String>,
    pub finder_path: Option<String>,
    pub read_only: bool,
    pub name: String,
    pub uuid: String,
    pub dev: String,
    pub fs_type: String,
    pub role: String,
    pub encrypted: bool,
    pub locked: bool,
    pub mount_subpath: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    #[serde(default)]
    pub can_toggle_read_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MountedDiskEntry {
    pub mount_id: String,
    pub slot_serial: Option<String>,
    pub disk_bus: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    pub phase: SessionPhase,
    pub target: String,
    pub display_name: String,
    pub mount_point: String,
    pub finder_root: String,
    pub host_usage_hint: Option<String>,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub active_snapshot: Option<String>,
    pub locked_devices: Vec<String>,
    pub stage: Option<String>,
    pub stage_detail: Option<String>,
    pub stage_pct: Option<u8>,
    pub volumes: Vec<MountedVolumeStatus>,
    pub stats: IoStatsSnapshot,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotplugPromptEvent {
    pub seq: u64,
    pub device: String,
    pub model: String,
    pub size_bytes: u64,
    pub has_apple_fs: bool,
    pub fs_summary: String,
    pub detected_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSessionSnapshot {
    pub state: SessionPhase,
    pub phase: SessionPhase,
    pub pid: u32,
    pub target: Option<String>,
    pub mount_point: String,
    pub host_usage_hint: String,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    pub macos_version: String,
    pub disk_bus: String,
    #[serde(default)]
    pub default_engine: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    pub network_mode: String,
    pub mtu: u32,
    pub fast_boot: bool,
    pub active_snapshot: Option<String>,
    pub idle_timeout_secs: u64,
    pub auto_slept: bool,
    pub last_target: Option<String>,
    pub recent_hotplug: Option<String>,
    #[serde(default)]
    pub recent_hotplug_event: Option<HotplugPromptEvent>,
    #[serde(default)]
    pub disk_topology_seq: u64,
    pub stage: Option<String>,
    pub stage_detail: Option<String>,
    pub stage_pct: Option<u8>,
    pub desktop_gui: bool,
    pub snapshot_cached: bool,
    pub volumes: Vec<MountedVolumeStatus>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostPartitionInfo {
    pub index: u32,
    pub name: String,
    pub type_guid: String,
    pub fs_type: String,
    pub start_lba: u64,
    pub size_bytes: u64,
    pub encrypted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostDiskInfo {
    pub path: String,
    pub kind: String,
    pub size_bytes: u64,
    pub model: String,
    pub removable: bool,
    pub read_only: bool,
    pub mounted_on_host: bool,
    pub is_system_disk: bool,
    pub has_apple_fs: bool,
    pub is_4kn: bool,
    pub usb_external: bool,
    #[serde(default)]
    pub access_denied: bool,
    pub logical_sector_size: u32,
    pub physical_sector_size: u32,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VolumeInfo {
    pub dev_id: String,
    pub name: String,
    pub uuid: String,
    pub fs_type: String,
    pub role: String,
    pub encrypted: bool,
    pub locked: bool,
    pub mount_point: Option<String>,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskInfo {
    pub dev_id: String,
    pub media_name: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub protocol: String,
    pub removable: bool,
    pub internal: bool,
    pub ejectable: bool,
    pub partitions: Vec<VolumeInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApfsContainerInfo {
    pub container_dev: String,
    pub uuid: String,
    pub physical_store: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub volumes: Vec<VolumeInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListDisksResponse {
    pub disks: Vec<DiskInfo>,
    pub containers: Vec<ApfsContainerInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskListResult {
    pub disks: Vec<HostDiskInfo>,
    pub guest_disks: Option<ListDisksResponse>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskHealthInfo {
    pub device: String,
    pub status: String,
    pub source: String,
    pub interface_type: Option<String>,
    pub media_type: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub smart_passed: Option<bool>,
    pub temperature_c: Option<i32>,
    pub power_on_hours: Option<u64>,
    pub power_cycle_count: Option<u64>,
    pub percentage_used: Option<u8>,
    pub available_spare: Option<u8>,
    pub data_read_bytes: Option<u64>,
    pub data_written_bytes: Option<u64>,
    pub media_errors: Option<u64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub critical_warning: Option<u8>,
    pub message: Option<String>,
    pub collected_at_unix: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskHealthResponse {
    pub ok: bool,
    pub cached: bool,
    pub health: DiskHealthInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostMountConflictItem {
    pub source: String,
    pub mount_point: String,
    pub fstype: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MountRequest {
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_permissions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub puid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pgid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passphrase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_boot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macos_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_bus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only_partitions: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only_volumes: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_unmount_host_conflicts: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SetVolumeAccessRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vol_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SetVolumeAccessResponse {
    pub ok: bool,
    pub mount_id: String,
    pub vol_id: u32,
    pub device: String,
    pub name: String,
    pub read_only: bool,
    pub can_toggle_read_only: bool,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MountResponse {
    pub ok: bool,
    pub mount_id: Option<String>,
    pub state: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UnlockRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_id: Option<String>,
    pub device: String,
    pub passphrase: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skip_locked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnlockResponse {
    pub ok: bool,
    pub unlocked: bool,
    pub skipped: bool,
    pub device: String,
    pub message: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UnmountRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub all: bool,
    pub force: bool,
    pub stop_vm: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BusyProcessInfo {
    pub pid: u32,
    pub comm: String,
    pub kind: String,
    pub user: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnmountResponse {
    pub ok: bool,
    pub state: Option<SessionPhase>,
    pub message: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MountBusyResponse {
    pub ok: bool,
    pub busy: bool,
    pub mount_id: Option<String>,
    pub busy_processes: Vec<BusyProcessInfo>,
    pub processes: Vec<BusyProcessInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApfsSnapshotInfo {
    pub name: String,
    pub uuid: String,
    pub xid: Option<u64>,
    pub purgeable: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListSnapshotsResponse {
    pub dev_id: String,
    pub snapshots: Vec<ApfsSnapshotInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreateSnapshotResponse {
    pub ok: bool,
    pub dev_id: String,
    pub snapshot_name: String,
    pub created: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MountSnapshotResponse {
    pub ok: bool,
    pub mount_id: Option<String>,
    pub state: Option<String>,
    pub target: Option<String>,
    pub active_snapshot: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsckVolumeRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default)]
    pub repair: bool,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsckVolumeResult {
    pub ok: bool,
    pub mount_id: String,
    pub device: String,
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
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeMachineBackupEntry {
    pub id: String,
    pub kind: String,
    pub timestamp_iso: String,
    pub date_group: String,
    pub time_label: String,
    pub machine_name: Option<String>,
    pub snapshot_name: Option<String>,
    pub browse_path: Option<String>,
    pub dev: Option<String>,
    pub xid: Option<u64>,
    pub uuid: Option<String>,
    pub purgeable: Option<bool>,
    pub is_latest: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeMachineTimelineResponse {
    pub ok: bool,
    pub mount_id: String,
    pub volume_name: Option<String>,
    pub is_time_machine_volume: bool,
    pub format: String,
    pub active_snapshot: Option<String>,
    pub machine_names: Vec<String>,
    pub total_count: usize,
    pub earliest_iso: Option<String>,
    pub latest_iso: Option<String>,
    pub entries: Vec<TimeMachineBackupEntry>,
}

pub fn is_backup_volume_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("backup")
}

pub fn is_tm_snapshot_name(name: &str) -> bool {
    name.trim().starts_with("com.apple.TimeMachine.")
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdleSettingsResponse {
    pub ok: bool,
    pub idle_timeout_secs: u64,
    pub auto_slept: bool,
    pub last_target: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreferencesResponse {
    pub ok: bool,
    pub idle_timeout_secs: Option<u64>,
    pub default_read_only: Option<bool>,
    #[serde(default)]
    pub read_only_volumes_by_target: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatePreferencesRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_volumes_by_target: Option<std::collections::BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageCommandItem {
    pub label_zh: String,
    pub label_en: String,
    pub command: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageGuideResponse {
    pub mount_point: String,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    pub host_propagation: String,
    pub title_zh: String,
    pub title_en: String,
    pub summary_zh: String,
    pub summary_en: String,
    pub notes_zh: Vec<String>,
    pub notes_en: Vec<String>,
    pub commands: Vec<UsageCommandItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogsResponse {
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenericOkResponse {
    pub ok: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiErrorBody {
    pub ok: Option<bool>,
    pub error: Option<String>,
    pub message: Option<String>,
    pub mount_id: Option<String>,
    pub busy_processes: Vec<BusyProcessInfo>,
    pub can_auto_unmount: bool,
    pub blocked_reason: Option<String>,
    pub host_conflicts: Vec<HostMountConflictItem>,
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_io_rate(bytes_per_sec: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    if bytes_per_sec == 0 {
        return "0 B/s".to_owned();
    }
    let b = bytes_per_sec as f64;
    if b >= GIB {
        format!("{:.1} GiB/s", b / GIB)
    } else if b >= 100.0 * MIB {
        format!("{:.0} MiB/s", b / MIB)
    } else if b >= MIB {
        format!("{:.1} MiB/s", b / MIB)
    } else if b >= 100.0 * KIB {
        format!("{:.0} KiB/s", b / KIB)
    } else if b >= KIB {
        format!("{:.1} KiB/s", b / KIB)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}

pub fn format_disk_size_decimal(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    const MB: f64 = KB * 1000.0;
    const GB: f64 = MB * 1000.0;
    const TB: f64 = GB * 1000.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn session_phase_serde_and_unknown_fallback() {
        for (phase, wire) in [
            (SessionPhase::Idle, "\"idle\""),
            (SessionPhase::Booting, "\"booting\""),
            (SessionPhase::Locked, "\"locked\""),
            (SessionPhase::Mounted, "\"mounted\""),
            (SessionPhase::Unmounting, "\"unmounting\""),
            (SessionPhase::Error, "\"error\""),
        ] {
            let json = serde_json::to_string(&phase).unwrap();
            assert_eq!(json, wire);
            let parsed: SessionPhase = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, phase);
            assert!(!phase.label(Lang::Zh).is_empty());
            assert!(!phase.label(Lang::En).is_empty());
        }

        let future_phase: SessionPhase = serde_json::from_str("\"migrating_v2\"").unwrap();
        assert_eq!(future_phase, SessionPhase::Unknown);
        assert!(SessionPhase::Booting.is_transitional());
        assert!(SessionPhase::Locked.is_transitional());
        assert!(SessionPhase::Unmounting.is_transitional());
        assert!(!SessionPhase::Idle.is_transitional());
        assert!(!SessionPhase::Mounted.is_transitional());
        assert!(!SessionPhase::Error.is_transitional());
    }

    #[test]
    fn engine_mode_roundtrip_labels_and_helpers() {
        for mode in EngineMode::ALL {
            let wire = serde_json::to_string(&mode).unwrap();
            let parsed: EngineMode = serde_json::from_str(&wire).unwrap();
            assert_eq!(parsed, mode);
            assert_eq!(EngineMode::from_api_str(Some(mode.as_api_str())), mode);
            assert!(!mode.label(Lang::Zh).is_empty());
            assert!(!mode.label(Lang::En).is_empty());
            assert!(!mode.short_label(Lang::Zh).is_empty());
            assert!(!mode.short_label(Lang::En).is_empty());
            assert!(!mode.description(Lang::Zh).is_empty());
            assert!(!mode.description(Lang::En).is_empty());
        }

        assert_eq!(EngineMode::from_api_str(Some(" NATIVE ")), EngineMode::Native);
        assert_eq!(EngineMode::from_api_str(Some("VM")), EngineMode::Vm);
        assert_eq!(EngineMode::from_api_str(Some("unknown")), EngineMode::Auto);
        assert_eq!(EngineMode::from_api_str(None), EngineMode::Auto);

        assert_eq!(
            engine_badge_label(Some("native"), Lang::Zh),
            Some("开源 Rust 只读驱动")
        );
        assert_eq!(
            engine_badge_label(Some("native"), Lang::En),
            Some("Rust RO Driver")
        );
        assert_eq!(
            engine_badge_label(Some("vm"), Lang::Zh),
            Some("原版 macOS 驱动")
        );
        assert_eq!(
            engine_badge_label(Some("vm"), Lang::En),
            Some("macOS Driver")
        );
        assert_eq!(
            engine_badge_label(Some("mixed"), Lang::Zh),
            Some("混合驱动")
        );
        assert_eq!(
            engine_badge_label(Some("mixed"), Lang::En),
            Some("Mixed Drivers")
        );
        assert_eq!(engine_badge_label(Some("other"), Lang::En), None);

        assert_eq!(mount_mode_label(true, Lang::Zh), "只读模式");
        assert_eq!(mount_mode_label(false, Lang::Zh), "读写模式");
        assert_eq!(mount_mode_label(true, Lang::En), "Read-Only");
        assert_eq!(mount_mode_label(false, Lang::En), "Read-Write");
        assert_eq!(
            mount_mode_summary(true, Lang::Zh),
            "开源 Rust 只读驱动：内存占用低"
        );
        assert_eq!(
            mount_mode_summary(false, Lang::Zh),
            "原版 macOS 完整驱动：安全但内存占用稍高"
        );
        assert_eq!(
            mount_mode_description(true, Lang::Zh),
            "只读模式（开源 Rust 只读驱动：内存占用低，打开迅速，仅查看和拷贝文件）。"
        );
        assert_eq!(
            mount_mode_description(false, Lang::Zh),
            "读写模式（原版 macOS 完整驱动：安全但内存占用稍高，支持完整文件读写）。"
        );
        assert!(!mount_mode_option_label(true, Lang::En).is_empty());
        assert!(!mount_mode_option_label(false, Lang::En).is_empty());
        assert!(!mount_mode_description(true, Lang::En).is_empty());
        assert!(!mount_mode_description(false, Lang::En).is_empty());
        assert!(is_native_engine(Some(" Native ")));
        assert!(!is_native_engine(Some("vm")));
        assert!(!is_native_engine(None));
    }

    #[test]
    fn web_session_snapshot_and_request_serde_roundtrips() {
        let snap = WebSessionSnapshot {
            state: SessionPhase::Mounted,
            phase: SessionPhase::Mounted,
            pid: 4242,
            target: Some("/dev/sdb".into()),
            mount_point: "/mnt/apfs".into(),
            read_only: true,
            default_engine: Some("auto".into()),
            engine: Some("native".into()),
            fast_boot: true,
            active_snapshot: Some("snap-1".into()),
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-1".into(),
                engine: Some("native".into()),
                phase: SessionPhase::Mounted,
                target: "/dev/sdb".into(),
                display_name: "MacSSD".into(),
                mount_point: "/mnt/apfs/MacSSD".into(),
                read_only: true,
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-1".into()),
                    name: "Macintosh HD".into(),
                    dev: "disk2s1".into(),
                    fs_type: "apfs".into(),
                    capacity_bytes: 500_000_000_000,
                    free_bytes: 120_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            resources: ResourceUsageSnapshot {
                cpu_pct_x10: 125,
                memory_rss_bytes: 64 * 1024 * 1024,
                memory_total_bytes: 16 * 1024 * 1024 * 1024,
                io_read_bytes_per_sec: 1024 * 1024,
                io_write_bytes_per_sec: 0,
                process_count: 1,
                vm_running: false,
            },
            ..Default::default()
        };

        let json = serde_json::to_string(&snap).unwrap();
        let back: WebSessionSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back, snap);

        // Partial JSON deserializes cleanly via #[serde(default)]
        let partial: WebSessionSnapshot = serde_json::from_str(r#"{"phase":"idle"}"#).unwrap();
        assert_eq!(partial.phase, SessionPhase::Idle);
        assert!(partial.mounts.is_empty());

        // MountRequest omits None/false/empty optional fields and roundtrips cleanly.
        let req = MountRequest {
            target: "/tmp/test.dmg".into(),
            read_only: Some(true),
            engine: Some("native".into()),
            auto_unmount_host_conflicts: false,
            ..Default::default()
        };
        let req_val = serde_json::to_value(&req).unwrap();
        assert_eq!(req_val["target"], "/tmp/test.dmg");
        assert_eq!(req_val["read_only"], true);
        assert_eq!(req_val["engine"], "native");
        assert!(req_val.get("passphrase").is_none());
        assert!(req_val.get("read_only_partitions").is_none());
        assert!(req_val.get("read_only_volumes").is_none());
        assert!(req_val.get("auto_unmount_host_conflicts").is_none());
        let req_back: MountRequest = serde_json::from_value(req_val).unwrap();
        assert_eq!(req_back.target, req.target);
        assert_eq!(req_back.engine, req.engine);

        let rw_req = MountRequest {
            target: "/dev/sdb".into(),
            read_only: Some(false),
            engine: Some("vm".into()),
            read_only_partitions: vec![2, 4],
            read_only_volumes: vec!["disk4s2".into()],
            ..Default::default()
        };
        let rw_val = serde_json::to_value(&rw_req).unwrap();
        assert_eq!(rw_val["read_only_partitions"], serde_json::json!([2, 4]));
        assert_eq!(
            rw_val["read_only_volumes"],
            serde_json::json!(["disk4s2"])
        );
        let rw_back: MountRequest = serde_json::from_value(rw_val).unwrap();
        assert_eq!(rw_back.read_only_partitions, vec![2, 4]);
        assert_eq!(rw_back.read_only_volumes, vec!["disk4s2"]);

        let access_req = SetVolumeAccessRequest {
            mount_id: Some("m-1".into()),
            vol_id: Some(2),
            device: Some("disk4s2".into()),
            read_only: true,
        };
        let access_val = serde_json::to_value(&access_req).unwrap();
        assert_eq!(access_val["mount_id"], "m-1");
        assert_eq!(access_val["vol_id"], 2);
        assert_eq!(access_val["device"], "disk4s2");
        assert_eq!(access_val["read_only"], true);

        let access_resp = SetVolumeAccessResponse {
            ok: true,
            mount_id: "m-1".into(),
            vol_id: 2,
            device: "disk4s2".into(),
            name: "Archive".into(),
            read_only: true,
            can_toggle_read_only: true,
            message: "已将 Archive 设为只读".into(),
        };
        let access_json = serde_json::to_string(&access_resp).unwrap();
        let access_back: SetVolumeAccessResponse = serde_json::from_str(&access_json).unwrap();
        assert_eq!(access_back, access_resp);

        let health_resp = DiskHealthResponse {
            ok: true,
            cached: true,
            health: DiskHealthInfo {
                device: "/dev/nvme0n1".into(),
                status: "healthy".into(),
                source: "smartctl".into(),
                interface_type: Some("NVMe".into()),
                media_type: Some("SSD".into()),
                model: Some("Samsung SSD 990 PRO".into()),
                serial: Some("SN123456".into()),
                firmware: Some("4B2QJXD7".into()),
                smart_passed: Some(true),
                temperature_c: Some(42),
                power_on_hours: Some(1200),
                power_cycle_count: Some(85),
                percentage_used: Some(4),
                available_spare: Some(100),
                data_read_bytes: Some(10 * 1024 * 1024 * 1024),
                data_written_bytes: Some(20 * 1024 * 1024 * 1024),
                media_errors: Some(0),
                reallocated_sectors: None,
                pending_sectors: None,
                critical_warning: Some(0),
                message: None,
                collected_at_unix: 1_700_000_000,
            },
        };
        let health_json = serde_json::to_string(&health_resp).unwrap();
        let health_back: DiskHealthResponse = serde_json::from_str(&health_json).unwrap();
        assert_eq!(health_back, health_resp);
    }

    #[test]
    fn byte_and_rate_formatters_cover_all_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
        assert_eq!(format_bytes(2u64 << 40), "2.00 TiB");

        assert_eq!(format_io_rate(0), "0 B/s");
        assert_eq!(format_io_rate(500), "500 B/s");
        assert_eq!(format_io_rate(10 * 1024), "10.0 KiB/s");
        assert_eq!(format_io_rate(256 * 1024), "256 KiB/s");
        assert_eq!(format_io_rate(12 * 1024 * 1024), "12.0 MiB/s");
        assert_eq!(format_io_rate(250 * 1024 * 1024), "250 MiB/s");
        assert_eq!(format_io_rate(2 * 1024 * 1024 * 1024), "2.0 GiB/s");

        assert_eq!(format_disk_size_decimal(999), "999 B");
        assert_eq!(format_disk_size_decimal(500_000_000_000), "500.0 GB");
        assert_eq!(format_disk_size_decimal(2_000_000_000_000), "2.00 TB");
    }
}
