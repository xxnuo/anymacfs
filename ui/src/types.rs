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
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Idle => "空闲",
            Self::Booting => "正在启动",
            Self::Locked => "等待解锁",
            Self::Mounted => "已挂载",
            Self::Unmounting => "正在弹出",
            Self::Error => "异常",
            Self::Unknown => "未知",
        }
    }

    pub fn is_transitional(self) -> bool {
        matches!(self, Self::Booting | Self::Locked | Self::Unmounting)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IoStatsSnapshot {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub ops_total: u64,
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MountedDiskEntry {
    pub mount_id: String,
    pub slot_serial: Option<String>,
    pub disk_bus: Option<String>,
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
    pub error: Option<String>,
    pub auth_required: bool,
    pub web_mode: bool,
    pub runtime_mode: String,
    pub kvm_available: bool,
    #[serde(default)]
    pub effective_uid: u32,
    #[serde(default)]
    pub can_elevate: bool,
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_unmount_host_conflicts: bool,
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
#[serde(default)]
pub struct IdleSettingsResponse {
    pub ok: bool,
    pub idle_timeout_secs: u64,
    pub auto_slept: bool,
    pub last_target: Option<String>,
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
pub struct FinderEntry {
    pub name: String,
    pub path: String,
    pub kind: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub symlink_target: Option<String>,
    pub ext: String,
}

impl FinderEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == "dir"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsListResponse {
    pub ok: bool,
    pub path: String,
    pub parent_path: Option<String>,
    pub read_only: bool,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub entries: Vec<FinderEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsPreviewResponse {
    pub ok: bool,
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub mime: String,
    pub preview_kind: String,
    pub text_content: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsPathOkResponse {
    pub ok: bool,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsCopyResponse {
    pub ok: bool,
    pub path: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsDeleteResponse {
    pub ok: bool,
    pub deleted: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FsUploadResponse {
    pub ok: bool,
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenericOkResponse {
    pub ok: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ElevateResponse {
    pub ok: bool,
    pub launched: bool,
    pub already_root: bool,
    pub cancelled: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalOpenResponse {
    pub ok: bool,
    pub session_id: String,
    pub target: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalPollResponse {
    pub ok: bool,
    pub data_hex: String,
    pub exited: Option<i32>,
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
