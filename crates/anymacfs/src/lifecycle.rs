#[cfg(unix)]
use std::ffi::CString;
use std::fs;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anymacfs_dmg::bootimg::{ensure_boot_img, BootImgOptions};
use anymacfs_dmg::ensure_recovery_dmg;
use anymacfs_proto::control::{
    ApfsContainerInfo, DiskInfo, ListDisksResponse, MountSnapshotRequest, MountVolumesRequest,
    MountedVolume, ProbeDiskSlotRequest, ProbeDiskSlotResponse, UnlockVolumeRequest,
    UnmountAllRequest, UnmountAllResponse, VolumeInfo,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
#[cfg(not(unix))]
use tokio::net::{TcpListener, TcpStream};

const WIRE_ENOENT: i32 = 2;
const WIRE_EIO: i32 = 5;
const WIRE_EACCES: i32 = 13;
const WIRE_EINVAL: i32 = 22;
const WIRE_ENOSYS: i32 = 38;
const WIRE_ENOTSUP: i32 = 95;
#[cfg(target_os = "linux")]
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{MountEngine, RuntimeConfig};
use crate::net::{AgentEndpoint, AgentPool, RpcError};
use crate::qemu::QemuVm;

pub const MAX_UNLOCK_ATTEMPTS: usize = 3;
pub const FUSE_UMOUNT_RETRY_TIMEOUT: Duration = Duration::from_secs(3);
pub const FUSE_UMOUNT_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub const GUEST_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
pub const GUEST_UNMOUNT_TIMEOUT: Duration = Duration::from_millis(15_000);
#[cfg(not(target_os = "windows"))]
pub const AGENT_READY_TIMEOUT: Duration = Duration::from_secs(150);
#[cfg(target_os = "windows")]
pub const AGENT_READY_TIMEOUT: Duration = Duration::from_secs(240);
#[cfg(not(target_os = "windows"))]
pub const COLD_BOOT_RETRY_TIMEOUT: Duration = Duration::from_secs(110);
#[cfg(target_os = "windows")]
pub const COLD_BOOT_RETRY_TIMEOUT: Duration = Duration::from_secs(240);
pub const CTRL_UNMOUNT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

const BOOT_IMG_EXACT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("未配置目标磁盘或镜像 (TARGET)")]
    MissingTarget,

    #[error("目标磁盘或镜像不存在: {0}")]
    TargetNotFound(PathBuf),

    #[error("在虚拟机内未发现匹配的 APFS/HFS+ 目标磁盘: {detail}")]
    TargetDiskNotFound { detail: String },

    #[error("CoreStorage 卷在当前 macOS Recovery 环境中不受支持；请在 macOS 上转换为 APFS 或直接挂载")]
    CoreStorageUnsupported,

    #[error("{0}")]
    Unsupported(String),

    #[error("{0}")]
    RoUnsupported(String),

    #[error("原生只读引擎错误: {0}")]
    Ro(String),

    #[error("需要加密卷密码: 请设置 KEY_FILE、PASSPHRASE 或使用 -it 交互输入")]
    PassphraseRequired { dev_id: String },

    #[error("FileVault 加密卷 ({dev_id}) 解锁失败: {reason}")]
    UnlockAuthFailed { dev_id: String, reason: String },

    #[error("读取密钥文件 '{path}' 失败: {source}")]
    KeyFileIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("密钥文件 '{0}' 为空")]
    EmptyKeyFile(PathBuf),

    #[error("未找到匹配 VOLUME={filter} 的可挂载卷 (磁盘 {disk_id})")]
    VolumeFilterNoMatch { disk_id: String, filter: String },

    #[error("磁盘 {disk_id} 上未挂载任何 APFS/HFS+ 数据卷")]
    NoMountedVolumes { disk_id: String },

    #[error("准备 Recovery 或 OpenCore 启动镜像失败: {0}")]
    Dmg(#[from] anymacfs_dmg::DmgError),

    #[error("QEMU 虚拟机启动或运行失败: {0}")]
    Qemu(crate::qemu::QemuError),

    #[error("{0}")]
    UnsupportedDiskFormat(String),

    #[error("Agent RPC 通信失败: {0}")]
    Rpc(#[from] RpcError),

    #[error("卸载 Linux FUSE 挂载点失败: {0}")]
    FuseUnmount(String),

    #[error("挂载 Linux FUSE 失败: {0}")]
    FuseMount(String),

    #[error("控制套接字已被运行中的 anymacfs 实例占用: {0}")]
    CtrlSocketOccupied(PathBuf),

    #[error("控制套接字通信失败: {0}")]
    CtrlSocket(String),

    #[error("操作被信号中断")]
    Interrupted,

    #[error("目标安全检查/锁冲突失败: {0}")]
    DiskSafety(#[from] crate::disk::DiskSafetyError),

    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),
}

impl From<crate::qemu::QemuError> for LifecycleError {
    fn from(err: crate::qemu::QemuError) -> Self {
        match err {
            crate::qemu::QemuError::UnsupportedDiskFormat(reason) => {
                Self::UnsupportedDiskFormat(reason)
            }
            other => Self::Qemu(other),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    Idle,
    Booting,
    Locked,
    Mounted,
    Unmounting,
    Error,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IoStatsSnapshot {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub ops_total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountedVolumeStatus {
    pub vol_id: u32,
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub mount_point: Option<PathBuf>,
    #[serde(default)]
    pub finder_path: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub can_toggle_read_only: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountedDiskEntry {
    pub mount_id: String,
    #[serde(skip, default)]
    pub canon_target: String,
    #[serde(default)]
    pub slot_serial: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub disk_bus: Option<String>,
    pub phase: SessionPhase,
    pub target: String,
    pub display_name: String,
    pub mount_point: PathBuf,
    pub finder_root: String,
    #[serde(default)]
    pub host_usage_hint: Option<String>,
    pub read_only: bool,
    pub ignore_permissions: bool,
    #[serde(default)]
    pub active_snapshot: Option<String>,
    #[serde(default)]
    pub locked_devices: Vec<String>,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub stage_detail: Option<String>,
    #[serde(default)]
    pub stage_pct: Option<u8>,
    #[serde(default)]
    pub volumes: Vec<MountedVolumeStatus>,
    #[serde(default)]
    pub stats: IoStatsSnapshot,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CtrlStatusResponse {
    pub phase: SessionPhase,
    pub pid: u32,
    pub target: Option<String>,
    pub mount_point: PathBuf,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    pub macos_version: String,
    #[serde(default)]
    pub engine: Option<String>,
    pub disk_bus: String,
    pub network_mode: String,
    pub mtu: u32,
    pub fast_boot: bool,
    #[serde(default)]
    pub active_snapshot: Option<String>,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub stage_detail: Option<String>,
    #[serde(default)]
    pub stage_pct: Option<u8>,
    pub volumes: Vec<MountedVolumeStatus>,
    #[serde(default)]
    pub mounts: Vec<MountedDiskEntry>,
    pub stats: IoStatsSnapshot,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum CtrlRequest {
    Status,
    Unmount {
        #[serde(default)]
        target_or_mount: Option<String>,
        #[serde(default)]
        force: bool,
    },
    GuestAgentInfo,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Zeroize)]
pub struct CtrlGuestAgentInfoResponse {
    pub ok: bool,
    #[serde(default)]
    pub addr: Option<String>,
    #[serde(default)]
    pub token_hex: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

impl Drop for CtrlGuestAgentInfoResponse {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl std::fmt::Debug for CtrlGuestAgentInfoResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CtrlGuestAgentInfoResponse")
            .field("ok", &self.ok)
            .field("addr", &self.addr)
            .field("token_hex", &self.token_hex.as_ref().map(|_| "<redacted>"))
            .field("message", &self.message)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CtrlUnmountResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnmountReport {
    pub unmounted_volumes: Vec<String>,
    pub eject_attempted: bool,
    pub eject_succeeded: bool,
    pub warnings: Vec<String>,
}

/// Selected target physical/virtual disk inside macOS Recovery along with its
/// associated APFS containers and HFS+ partitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetDiskSelection {
    pub disk: DiskInfo,
    pub containers: Vec<ApfsContainerInfo>,
    pub hfs_volumes: Vec<VolumeInfo>,
}

/// Context passed to the FUSE mount starter callback in `run_mount_flow`.
#[allow(dead_code)]
pub struct MountFuseContext {
    pub cfg: RuntimeConfig,
    pub pool: Arc<AgentPool>,
    pub target_disk: DiskInfo,
    pub volumes: Vec<MountedVolume>,
    pub initial_ro_vol_ids: std::collections::HashSet<u32>,
    pub shutting_down: Arc<AtomicBool>,
    pub fast_disk_bus: bool,
}

/// Decoupled FUSE handle interface so `lifecycle.rs` coordinates cleanly with
/// `fuse::FuseSessionHandle` without requiring `main.rs` integration beforehand.
#[allow(dead_code)]
pub trait FuseHandleLike: Send + Sync {
    fn set_shutting_down(&self, val: bool);

    fn unmount(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), LifecycleError>> + Send + '_>>;

    fn stats(&self) -> IoStatsSnapshot {
        IoStatsSnapshot::default()
    }

    fn stats_reader(&self) -> Option<Arc<dyn Fn() -> IoStatsSnapshot + Send + Sync>> {
        None
    }

    fn routed_subpaths(&self) -> Vec<(u32, String)> {
        Vec::new()
    }

    fn set_volume_read_only(
        &self,
        _vol_id: u32,
        _read_only: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<bool, LifecycleError>> + Send + '_>> {
        Box::pin(async {
            Err(LifecycleError::FuseMount(
                "当前挂载引擎不支持动态切换分区读写状态".to_string(),
            ))
        })
    }
}

/// Fallback `FuseHandleLike` implementation that unmounts a Linux FUSE mount point
/// using `umount2` -> `fusermount3 -uz` -> `fusermount -uz` -> `umount -l`.
#[allow(dead_code)]
pub struct LinuxFuseUnmountHandle {
    mount_point: PathBuf,
    shutting_down: Arc<AtomicBool>,
}

#[allow(dead_code)]
impl LinuxFuseUnmountHandle {
    pub fn new(mount_point: impl Into<PathBuf>, shutting_down: Arc<AtomicBool>) -> Self {
        Self {
            mount_point: mount_point.into(),
            shutting_down,
        }
    }
}

impl FuseHandleLike for LinuxFuseUnmountHandle {
    fn set_shutting_down(&self, val: bool) {
        self.shutting_down.store(val, Ordering::SeqCst);
    }

    fn unmount(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), LifecycleError>> + Send + '_>> {
        Box::pin(async move { unmount_fuse_mountpoint(&self.mount_point).await })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveEngineChoice {
    NativeOnly,
    AutoNativeThenVm,
    VmOnly,
}

/// Decides how CLI and Web API should route a mount request between the pure-Rust
/// read-only engine and the macOS microVM.
pub fn decide_engine_route(engine: MountEngine, effective_ro: bool) -> EffectiveEngineChoice {
    match engine {
        MountEngine::Native => EffectiveEngineChoice::NativeOnly,
        MountEngine::Vm => EffectiveEngineChoice::VmOnly,
        MountEngine::Auto => {
            if effective_ro {
                EffectiveEngineChoice::AutoNativeThenVm
            } else {
                EffectiveEngineChoice::VmOnly
            }
        }
    }
}

/// Summarizes actual running engines across non-errored mount entries.
pub fn summarize_engines(mounts: &[MountedDiskEntry]) -> Option<String> {
    let mut has_native = false;
    let mut has_vm = false;
    for m in mounts {
        if m.phase == SessionPhase::Error {
            continue;
        }
        match m.engine.as_deref() {
            Some("native") => has_native = true,
            Some("vm") => has_vm = true,
            _ => {}
        }
    }
    match (has_native, has_vm) {
        (true, true) => Some("mixed".to_string()),
        (true, false) => Some("native".to_string()),
        (false, true) => Some("vm".to_string()),
        (false, false) => None,
    }
}

// ============================================================================
// 1. Target Disk Selection inside macOS Recovery (`select_target_disk`)
// ============================================================================

/// Normalizes device identifier like `/dev/disk2`, `/dev/rdisk2`, `rdisk2s1` -> `disk2` / `disk2s1`.
pub fn normalize_dev_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_dev = trimmed.strip_prefix("/dev/").unwrap_or(trimmed);
    if let Some(rest) = no_dev.strip_prefix("rdisk") {
        format!("disk{rest}")
    } else {
        no_dev.to_string()
    }
}

/// Returns `true` if `dev_id` is `disk_id` itself or a partition slice of it
/// (`disk2s1` belongs to `disk2`, while `disk10s1` does NOT belong to `disk1`).
pub fn dev_belongs_to_disk(dev_id: &str, disk_id: &str) -> bool {
    let dev = normalize_dev_id(dev_id);
    let disk = normalize_dev_id(disk_id);
    if dev == disk {
        return true;
    }
    dev.strip_prefix(&disk)
        .is_some_and(|rest| rest.starts_with('s'))
}

/// Returns `true` if the APFS role is an internal macOS system role excluded by default.
pub fn is_system_apfs_role(role: &str) -> bool {
    role.split(',').any(|part| {
        matches!(
            part.trim().to_ascii_lowercase().as_str(),
            "preboot"
                | "recovery"
                | "vm"
                | "update"
                | "xart"
                | "hardware"
                | "iscpreboot"
                | "system"
        )
    })
}

fn volume_matches_filter(vol: &VolumeInfo, filter: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let f_norm = normalize_dev_id(f);
    vol.name == f
        || vol.name.eq_ignore_ascii_case(f)
        || (!vol.uuid.is_empty() && vol.uuid.eq_ignore_ascii_case(f))
        || vol.dev_id.eq_ignore_ascii_case(&f_norm)
}

fn is_recovery_or_ram_mount_point(mp: Option<&str>) -> bool {
    let Some(mp) = mp.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    mp == "/" || mp.starts_with("/System/Volumes/") || mp.starts_with("/private/var/")
}

fn is_base_system_volume_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "macos base system"
        || lower == "os x base system"
        || lower.starts_with("macos base system ")
        || lower.starts_with("os x base system ")
}

fn is_excluded_system_or_ram_disk(
    disk: &DiskInfo,
    linked_containers: &[ApfsContainerInfo],
) -> bool {
    let proto_lower = disk.protocol.trim().to_ascii_lowercase();
    let media_lower = disk.media_name.trim().to_ascii_lowercase();

    // 1. macOS internal RAM disks / mounted DMG disk images (`Disk Image`).
    if proto_lower == "disk image"
        || media_lower == "disk image"
        || media_lower.contains("apple disk image")
        || media_lower.contains("ram disk")
    {
        return true;
    }

    // 2. OpenCore `boot.img` (256 MiB EFI disk) or BaseSystem media name.
    if media_lower.contains("basesystem") || media_lower.contains("base system") {
        return true;
    }
    if disk.size_bytes == BOOT_IMG_EXACT_BYTES
        && disk.partitions.is_empty()
        && linked_containers.is_empty()
    {
        return true;
    }

    // 3. Any disk hosting `/` or `/System/Volumes/*` or `macOS Base System`.
    for part in &disk.partitions {
        if is_recovery_or_ram_mount_point(part.mount_point.as_deref()) {
            return true;
        }
        if part.fs_type == "hfs"
            && is_base_system_volume_name(&part.name)
            && disk.partitions.len() == 1
            && linked_containers.is_empty()
        {
            return true;
        }
    }

    for cont in linked_containers {
        for vol in &cont.volumes {
            if is_recovery_or_ram_mount_point(vol.mount_point.as_deref())
                || is_base_system_volume_name(&vol.name)
            {
                return true;
            }
        }
    }

    false
}

/// Inspects `OP_LIST_DISKS` response and selects the attached target disk,
/// filtering out `boot.img` (256 MiB OpenCore ESP), `BaseSystem.dmg`, and
/// macOS internal RAM disks (`Disk Image`).
/// Returns `true` when every APFS container store partition reported on `sel.disk`
/// has a synthesized APFS container with at least one volume.
pub fn apfs_containers_fully_synthesized(sel: &TargetDiskSelection) -> bool {
    let expected_apfs = sel
        .disk
        .partitions
        .iter()
        .filter(|p| matches!(p.fs_type.as_str(), "apfs_container_store" | "apfs"))
        .count();
    if expected_apfs == 0 {
        return true;
    }
    sel.containers.len() >= expected_apfs && sel.containers.iter().all(|c| !c.volumes.is_empty())
}

/// Waits briefly for XNU `apfs.kext` to finish synthesizing all APFS containers on a
/// multi-APFS GPT disk so a slower second container (e.g. FileVault) is not missed.
pub async fn await_all_apfs_containers_synthesized(
    pool: &AgentPool,
    initial: TargetDiskSelection,
    timeout: Duration,
) -> TargetDiskSelection {
    if apfs_containers_fully_synthesized(&initial) {
        return initial;
    }
    let known_disk_id = initial.disk.dev_id.clone();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut best = initial;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            warn!(
                disk_id = %known_disk_id,
                containers = best.containers.len(),
                "等待多分区 APFS 容器全部合成超时，使用当前已识别结果继续"
            );
            return best;
        }
        tokio::time::sleep(Duration::from_millis(100).min(deadline - now)).await;
        if let Ok(list) = pool.list_disks().await {
            if let Some(candidate) = crate::selection_for_disk_id(&list, &known_disk_id) {
                let best_vols: usize = best.containers.iter().map(|c| c.volumes.len()).sum();
                let cand_vols: usize = candidate.containers.iter().map(|c| c.volumes.len()).sum();
                if candidate.containers.len() > best.containers.len()
                    || (candidate.containers.len() == best.containers.len() && cand_vols > best_vols)
                {
                    best = candidate;
                }
                if apfs_containers_fully_synthesized(&best) {
                    return best;
                }
            }
        }
    }
}

pub(crate) fn is_mountable_non_apfs_fs(fs_type: &str) -> bool {
    matches!(
        fs_type.trim().to_ascii_lowercase().as_str(),
        "hfs" | "exfat" | "msdos" | "ntfs" | "cd9660" | "iso9660" | "udf"
    )
}

fn selection_from_probe_response(
    probe_resp: ProbeDiskSlotResponse,
    slot_serial: &str,
    expected_size: Option<u64>,
) -> Result<TargetDiskSelection, LifecycleError> {
    if probe_resp.has_corestorage
        && probe_resp.containers.is_empty()
        && probe_resp.hfs_volumes.is_empty()
    {
        return Err(LifecycleError::CoreStorageUnsupported);
    }
    let Some(disk) = probe_resp.disk else {
        return Err(LifecycleError::TargetDiskNotFound {
            detail: format!("未在虚拟机内发现槽位 {slot_serial} 对应的目标磁盘"),
        });
    };
    let list = ListDisksResponse {
        disks: vec![disk],
        containers: probe_resp.containers,
    };
    select_target_disk(&list, expected_size)
}

pub fn select_target_disk(
    list: &ListDisksResponse,
    expected_size_bytes: Option<u64>,
) -> Result<TargetDiskSelection, LifecycleError> {
    let mut candidates: Vec<(i64, TargetDiskSelection)> = Vec::new();
    let mut saw_corestorage = false;

    for disk in &list.disks {
        let linked_containers: Vec<ApfsContainerInfo> = list
            .containers
            .iter()
            .filter(|c| {
                c.physical_store
                    .split(',')
                    .any(|s| !s.is_empty() && dev_belongs_to_disk(s, &disk.dev_id))
                    || normalize_dev_id(&c.container_dev) == normalize_dev_id(&disk.dev_id)
            })
            .cloned()
            .collect();

        if is_excluded_system_or_ram_disk(disk, &linked_containers) {
            debug!(
                dev_id = %disk.dev_id,
                media = %disk.media_name,
                protocol = %disk.protocol,
                size_bytes = disk.size_bytes,
                "excluding non-target system/boot/RAM disk"
            );
            continue;
        }

        let hfs_volumes: Vec<VolumeInfo> = disk
            .partitions
            .iter()
            .filter(|p| is_mountable_non_apfs_fs(&p.fs_type))
            .cloned()
            .collect();

        let has_apfs_store = disk
            .partitions
            .iter()
            .any(|p| p.fs_type == "apfs_container_store");
        let has_corestorage = disk
            .partitions
            .iter()
            .any(|p| p.fs_type == "corestorage");

        if linked_containers.is_empty() && hfs_volumes.is_empty() {
            if has_corestorage {
                saw_corestorage = true;
            } else if has_apfs_store {
                debug!(
                    dev_id = %disk.dev_id,
                    "disk has Apple_APFS store partition but no synthesized APFS container yet"
                );
            }
            continue;
        }

        let mut score: i64 = 0;

        // Explicit FAST_BOOT virtio-blk-swap placeholder (`serial=ANYMACFS-TGT`) is always the target disk,
        // even though its cached virtual size is 64 TiB rather than `expected_size_bytes`.
        if disk.media_name.to_ascii_uppercase().contains("ANYMACFS-TGT") {
            score += 20_000;
        }

        // Exact or sector-aligned size match against host target is the strongest signal.
        if let Some(expected) = expected_size_bytes {
            let diff = disk.size_bytes.abs_diff(expected);
            if diff == 0 {
                score += 10_000;
            } else if diff <= 4096 {
                score += 5_000;
            }
        }

        // Prefer disks that actually carry non-system APFS volumes or HFS+ volumes.
        let has_data_apfs = linked_containers
            .iter()
            .flat_map(|c| c.volumes.iter())
            .any(|v| !is_system_apfs_role(&v.role));
        if has_data_apfs || !hfs_volumes.is_empty() {
            score += 1_000;
        }

        // Prefer NVMe / USB / SATA / removable target buses over generic internal buses.
        let proto = disk.protocol.to_ascii_lowercase();
        if proto.contains("nvme") || proto.contains("pci") {
            score += 200;
        } else if proto.contains("usb") {
            score += 180;
        } else if proto.contains("sata") || proto.contains("ahci") {
            score += 150;
        }
        if disk.removable || disk.ejectable || !disk.internal {
            score += 50;
        }

        candidates.push((
            score,
            TargetDiskSelection {
                disk: disk.clone(),
                containers: linked_containers,
                hfs_volumes,
            },
        ));
    }

    if candidates.is_empty() {
        if saw_corestorage {
            return Err(LifecycleError::CoreStorageUnsupported);
        }
        let observed: Vec<String> = list
            .disks
            .iter()
            .map(|d| {
                format!(
                    "{} ({}, {}, {} MiB)",
                    d.dev_id,
                    d.protocol,
                    d.media_name,
                    d.size_bytes / (1024 * 1024)
                )
            })
            .collect();
        return Err(LifecycleError::TargetDiskNotFound {
            detail: if observed.is_empty() {
                "Guest 未报告任何磁盘".to_string()
            } else {
                format!("已发现磁盘: [{}]", observed.join(", "))
            },
        });
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(candidates.into_iter().next().unwrap().1)
}

// ============================================================================
// 2. FileVault Unlock Flow (`unlock_locked_volumes`)
// ============================================================================

/// Reads `KEY_FILE` secret bytes wrapped in `Zeroizing`.
/// Strips a single trailing `\n` or `\r\n` if the file is valid UTF-8 text;
/// preserves raw bytes verbatim for binary key files.
pub fn load_key_file_secret(path: &Path) -> Result<Zeroizing<Vec<u8>>, LifecycleError> {
    let raw = fs::read(path).map_err(|source| LifecycleError::KeyFileIo {
        path: path.to_path_buf(),
        source,
    })?;
    let mut secret = Zeroizing::new(raw);

    if std::str::from_utf8(&secret).is_ok() {
        if secret.ends_with(b"\r\n") {
            let new_len = secret.len() - 2;
            secret.truncate(new_len);
        } else if secret.ends_with(b"\n") {
            let new_len = secret.len() - 1;
            secret.truncate(new_len);
        }
    }

    if secret.is_empty() {
        return Err(LifecycleError::EmptyKeyFile(path.to_path_buf()));
    }

    Ok(secret)
}

pub(crate) fn collect_locked_target_volumes<'a>(
    selection: &'a TargetDiskSelection,
    volume_filter: Option<&str>,
) -> Vec<&'a VolumeInfo> {
    let filter = volume_filter.map(str::trim).filter(|s| !s.is_empty());
    let mut out = Vec::new();

    for cont in &selection.containers {
        for vol in &cont.volumes {
            if !(vol.encrypted && vol.locked) {
                continue;
            }
            let include = match filter {
                Some(f) => volume_matches_filter(vol, f),
                None => !is_system_apfs_role(&vol.role),
            };
            if include {
                out.push(vol);
            }
        }
    }

    for vol in &selection.hfs_volumes {
        if !(vol.encrypted && vol.locked) {
            continue;
        }
        let include = match filter {
            Some(f) => volume_matches_filter(vol, f),
            None => true,
        };
        if include {
            out.push(vol);
        }
    }

    out
}

pub(crate) fn collect_unlocked_target_volumes<'a>(
    selection: &'a TargetDiskSelection,
    volume_filter: Option<&str>,
) -> Vec<&'a VolumeInfo> {
    let filter = volume_filter.map(str::trim).filter(|s| !s.is_empty());
    let mut out = Vec::new();

    for cont in &selection.containers {
        for vol in &cont.volumes {
            if vol.locked {
                continue;
            }
            let include = match filter {
                Some(f) => volume_matches_filter(vol, f),
                None => !is_system_apfs_role(&vol.role),
            };
            if include {
                out.push(vol);
            }
        }
    }

    for vol in &selection.hfs_volumes {
        if vol.locked {
            continue;
        }
        let include = match filter {
            Some(f) => volume_matches_filter(vol, f),
            None => true,
        };
        if include {
            out.push(vol);
        }
    }

    out
}

/// Sends `OP_UNLOCK_VOLUME` to `anymacfs-agent` and maps authentication failures
/// cleanly without ever logging or retaining the passphrase.
pub async fn unlock_volume_with_secret(
    pool: &AgentPool,
    dev_id: &str,
    mut secret: Zeroizing<Vec<u8>>,
) -> Result<(), LifecycleError> {
    let req = UnlockVolumeRequest::new(dev_id, std::mem::take(&mut *secret));
    drop(secret);

    let res = pool.unlock_volume(&req).await;
    drop(req);

    match res {
        Ok(resp) if resp.unlocked => {
            info!(dev_id = %resp.dev_id, "FileVault 加密卷解锁成功");
            Ok(())
        }
        Ok(resp) => Err(LifecycleError::UnlockAuthFailed {
            dev_id: resp.dev_id,
            reason: resp
                .message
                .unwrap_or_else(|| "密码验证失败".to_string()),
        }),
        Err(RpcError::RemoteErrno { errno, message, .. })
            if errno == WIRE_EACCES || errno == WIRE_EINVAL =>
        {
            Err(LifecycleError::UnlockAuthFailed {
                dev_id: dev_id.to_string(),
                reason: message.unwrap_or_else(|| format!("认证被拒绝 (errno={errno})")),
            })
        }
        Err(e) => Err(LifecycleError::Rpc(e)),
    }
}

#[cfg(unix)]
fn is_stdin_tty() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

#[cfg(target_os = "windows")]
fn is_stdin_tty() -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE};
    let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut mode: u32 = 0;
    unsafe { GetConsoleMode(h, &mut mode) != 0 }
}

#[cfg(not(any(unix, target_os = "windows")))]
fn is_stdin_tty() -> bool {
    false
}

/// RAII guard that disables `ECHO` on `STDIN_FILENO` and restores original termios
/// on drop (even across `Ctrl+C` cancellation or unwind).
#[cfg(unix)]
struct TermiosEchoGuard {
    fd: libc::c_int,
    original: libc::termios,
    restored: bool,
}

#[cfg(unix)]
impl TermiosEchoGuard {
    fn disable_echo(fd: libc::c_int) -> Result<Self, std::io::Error> {
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut no_echo = original;
        no_echo.c_lflag &= !libc::ECHO;
        // Ensure newline still moves cursor if terminal supports ECHONL, while keeping input hidden.
        no_echo.c_lflag |= libc::ECHONL;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &no_echo) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            fd,
            original,
            restored: false,
        })
    }

    fn restore(&mut self) {
        if !self.restored {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
            }
            self.restored = true;
        }
    }
}

#[cfg(unix)]
impl Drop for TermiosEchoGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Reads a passphrase from TTY stdin with `ECHO` disabled and responsive cancellation
/// when `cancel` becomes `true` (e.g., on `Ctrl+C` / `SIGTERM`).
async fn read_passphrase_tty(
    dev_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<Zeroizing<Vec<u8>>, LifecycleError> {
    let prompt = format!("请输入 FileVault 加密卷密码 ({dev_id}): ");
    {
        let mut stderr = std::io::stderr();
        let _ = stderr.write_all(prompt.as_bytes());
        let _ = stderr.flush();
    }

    tokio::task::spawn_blocking(move || read_passphrase_tty_blocking(cancel))
        .await
        .map_err(|e| {
            LifecycleError::Io(std::io::Error::other(format!(
                "TTY password reader task failed: {e}"
            )))
        })?
}

#[cfg(unix)]
fn read_passphrase_tty_blocking(
    cancel: Arc<AtomicBool>,
) -> Result<Zeroizing<Vec<u8>>, LifecycleError> {
    let mut guard = TermiosEchoGuard::disable_echo(libc::STDIN_FILENO)?;
    let mut buf = Zeroizing::new(Vec::<u8>::with_capacity(128));
    let mut byte = [0u8; 1];

    loop {
        if cancel.load(Ordering::SeqCst) {
            buf.zeroize();
            guard.restore();
            let _ = std::io::stderr().write_all(b"\n");
            return Err(LifecycleError::Interrupted);
        }

        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let poll_rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if poll_rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            buf.zeroize();
            guard.restore();
            return Err(LifecycleError::Io(err));
        }
        if poll_rc == 0 {
            continue;
        }

        let n = unsafe {
            libc::read(
                libc::STDIN_FILENO,
                byte.as_mut_ptr().cast::<libc::c_void>(),
                1,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            buf.zeroize();
            guard.restore();
            return Err(LifecycleError::Io(err));
        }
        if n == 0 {
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        if byte[0] == b'\r' {
            continue;
        }
        buf.push(byte[0]);
    }

    byte.zeroize();
    guard.restore();
    Ok(buf)
}

#[cfg(target_os = "windows")]
fn read_passphrase_tty_blocking(
    cancel: Arc<AtomicBool>,
) -> Result<Zeroizing<Vec<u8>>, LifecycleError> {
    use std::io::BufRead as _;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_ECHO_INPUT, STD_INPUT_HANDLE,
    };

    struct WinConsoleEchoGuard {
        handle: windows_sys::Win32::Foundation::HANDLE,
        original: u32,
    }
    impl Drop for WinConsoleEchoGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.handle, self.original);
            }
        }
    }

    let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut _guard = None;
    if !h.is_null() && h != INVALID_HANDLE_VALUE {
        let mut orig: u32 = 0;
        if unsafe { GetConsoleMode(h, &mut orig) != 0 } {
            let _ = unsafe { SetConsoleMode(h, orig & !ENABLE_ECHO_INPUT) };
            _guard = Some(WinConsoleEchoGuard {
                handle: h,
                original: orig,
            });
        }
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(LifecycleError::Interrupted);
    }

    let mut line = String::new();
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    lock.read_line(&mut line)?;
    drop(_guard);
    let _ = std::io::stderr().write_all(b"\n");

    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    let mut out = Zeroizing::new(trimmed.as_bytes().to_vec());
    line.zeroize();
    if cancel.load(Ordering::SeqCst) {
        out.zeroize();
        return Err(LifecycleError::Interrupted);
    }
    Ok(out)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn read_passphrase_tty_blocking(
    _cancel: Arc<AtomicBool>,
) -> Result<Zeroizing<Vec<u8>>, LifecycleError> {
    Err(LifecycleError::PassphraseRequired(
        "interactive TTY password input is not supported on this platform".to_string(),
    ))
}

/// Checks `TargetDiskSelection` for locked non-system encrypted volumes and unlocks
/// them following strict precedence:
/// 1. `cfg.key_file`
/// 2. `cfg.passphrase`
/// 3. Interactive TTY prompt (echo disabled via `termios`, max 3 attempts)
/// 4. Clear error when non-TTY and no secret configured
pub async fn unlock_locked_volumes(
    pool: &AgentPool,
    selection: &TargetDiskSelection,
    cfg: &RuntimeConfig,
    cancel_tty: &Arc<AtomicBool>,
) -> Result<(), LifecycleError> {
    let locked = collect_locked_target_volumes(selection, cfg.volume.as_deref());
    if locked.is_empty() {
        return Ok(());
    }

    info!(
        count = locked.len(),
        "检测到已锁定的 FileVault 加密卷，开始解锁流程"
    );

    if let Some(ref key_path) = cfg.key_file {
        let secret = load_key_file_secret(key_path)?;
        for vol in locked {
            let attempt_secret = Zeroizing::new(secret.to_vec());
            unlock_volume_with_secret(pool, &vol.dev_id, attempt_secret).await?;
        }
        return Ok(());
    }

    if let Some(ref pass) = cfg.passphrase {
        for vol in locked {
            let attempt_secret = Zeroizing::new(pass.as_bytes().to_vec());
            unlock_volume_with_secret(pool, &vol.dev_id, attempt_secret).await?;
        }
        return Ok(());
    }

    if !is_stdin_tty() {
        return Err(LifecycleError::PassphraseRequired {
            dev_id: locked[0].dev_id.clone(),
        });
    }

    for vol in locked {
        let mut unlocked = false;
        for attempt in 1..=MAX_UNLOCK_ATTEMPTS {
            let secret = read_passphrase_tty(&vol.dev_id, Arc::clone(cancel_tty)).await?;
            match unlock_volume_with_secret(pool, &vol.dev_id, secret).await {
                Ok(()) => {
                    unlocked = true;
                    break;
                }
                Err(LifecycleError::UnlockAuthFailed { reason, .. }) => {
                    if attempt < MAX_UNLOCK_ATTEMPTS {
                        eprintln!(
                            "密码错误 ({reason})，请重试（剩余 {} 次机会）",
                            MAX_UNLOCK_ATTEMPTS - attempt
                        );
                    } else {
                        return Err(LifecycleError::UnlockAuthFailed {
                            dev_id: vol.dev_id.clone(),
                            reason: format!("连续 {MAX_UNLOCK_ATTEMPTS} 次密码验证失败"),
                        });
                    }
                }
                Err(other) => return Err(other),
            }
        }
        if !unlocked {
            return Err(LifecycleError::UnlockAuthFailed {
                dev_id: vol.dev_id.clone(),
                reason: "未能解锁加密卷".to_string(),
            });
        }
    }

    Ok(())
}

// ============================================================================
// 3. Volume Mount inside macOS Recovery (`mount_target_volumes`)
// ============================================================================

fn map_mount_rpc_error(err: RpcError) -> LifecycleError {
    match &err {
        RpcError::RemoteErrno { errno, message, .. } if *errno == WIRE_ENOTSUP => {
            if let Some(msg) = message.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if msg.to_ascii_lowercase().contains("corestorage") {
                    LifecycleError::CoreStorageUnsupported
                } else {
                    LifecycleError::Unsupported(msg.to_string())
                }
            } else {
                LifecycleError::Rpc(err)
            }
        }
        _ => LifecycleError::Rpc(err),
    }
}

pub(crate) fn effective_cli_read_only(
    cfg_read_only: bool,
    has_snapshot: bool,
    format_force_ro: bool,
    mounted_volumes: &[MountedVolume],
) -> bool {
    cfg_read_only
        || has_snapshot
        || format_force_ro
        || (!mounted_volumes.is_empty() && mounted_volumes.iter().all(|v| v.read_only))
}

/// Calls `OP_MOUNT_VOLUMES` on `AgentPool` and validates that at least one volume
/// was mounted (returning clear errors on `VOLUME=` mismatch or unsupported filesystems).
pub async fn mount_target_volumes(
    pool: &AgentPool,
    disk_id: &str,
    cfg: &RuntimeConfig,
) -> Result<Vec<MountedVolume>, LifecycleError> {
    let req = MountVolumesRequest {
        disk_id: disk_id.to_string(),
        read_only: cfg.read_only,
        ignore_permissions: cfg.ignore_permissions,
        volume_filter: cfg.volume.clone(),
    };

    let resp = pool.mount_volumes(&req).await.map_err(|e| match e {
        RpcError::RemoteErrno { errno, .. }
            if errno == WIRE_ENOENT && cfg.volume.is_some() =>
        {
            LifecycleError::VolumeFilterNoMatch {
                disk_id: disk_id.to_string(),
                filter: cfg.volume.clone().unwrap_or_default(),
            }
        }
        other => map_mount_rpc_error(other),
    })?;

    if resp.volumes.is_empty() {
        if let Some(ref filter) = cfg.volume {
            return Err(LifecycleError::VolumeFilterNoMatch {
                disk_id: disk_id.to_string(),
                filter: filter.clone(),
            });
        }
        return Err(LifecycleError::NoMountedVolumes {
            disk_id: disk_id.to_string(),
        });
    }

    Ok(resp.volumes)
}

/// Locates the target APFS volume `dev_id` from a selected disk (honoring optional
/// `VOLUME` name / UUID / dev_id filter, and skipping macOS system roles by default).
pub fn select_target_apfs_volume_dev_id(
    selection: &TargetDiskSelection,
    volume_filter: Option<&str>,
) -> Result<String, LifecycleError> {
    let filter = volume_filter.map(str::trim).filter(|s| !s.is_empty());
    for cont in &selection.containers {
        for vol in &cont.volumes {
            let matched = match filter {
                Some(f) => volume_matches_filter(vol, f),
                None => !is_system_apfs_role(&vol.role),
            };
            if matched {
                return Ok(vol.dev_id.clone());
            }
        }
    }

    if let Some(f) = filter {
        return Err(LifecycleError::VolumeFilterNoMatch {
            disk_id: selection.disk.dev_id.clone(),
            filter: f.to_string(),
        });
    }
    Err(LifecycleError::NoMountedVolumes {
        disk_id: selection.disk.dev_id.clone(),
    })
}

/// Calls `OP_MOUNT_SNAPSHOT` on `AgentPool` to mount a specific APFS local snapshot read-only.
pub async fn mount_target_snapshot(
    pool: &AgentPool,
    selection: &TargetDiskSelection,
    snapshot_name: &str,
    cfg: &RuntimeConfig,
) -> Result<Vec<MountedVolume>, LifecycleError> {
    let dev_id = select_target_apfs_volume_dev_id(selection, cfg.volume.as_deref())?;
    info!(
        dev_id = %dev_id,
        snapshot = %snapshot_name,
        "以只读方式挂载 APFS 本地快照"
    );
    let req = MountSnapshotRequest {
        dev_id,
        snapshot_name: snapshot_name.to_string(),
        ignore_permissions: cfg.ignore_permissions,
    };

    let resp = pool
        .mount_snapshot(&req)
        .await
        .map_err(map_mount_rpc_error)?;

    if resp.volumes.is_empty() {
        return Err(LifecycleError::NoMountedVolumes {
            disk_id: selection.disk.dev_id.clone(),
        });
    }

    Ok(resp.volumes)
}

// ============================================================================
// 4. Linux FUSE Unmount Helper (`umount2` -> `fusermount3 -uz` -> `fusermount -uz` -> `umount -l`)
// ============================================================================

#[cfg(target_os = "linux")]
fn is_mountpoint_active(mount_point: &Path) -> bool {
    if crate::fuse::session::is_mountpoint_in_mountinfo(mount_point, false) {
        return true;
    }
    if let Ok(c_path) = CString::new(mount_point.as_os_str().as_bytes()) {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut st) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOTCONN) {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
async fn run_unmount_fallback_with<F, Fut, M>(
    mount_point: &Path,
    last_err: &std::io::Error,
    mut run_cmd: F,
    mut is_active: M,
) -> Result<(), LifecycleError>
where
    F: FnMut(&'static str, &'static str, PathBuf) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<std::process::Output>>,
    M: FnMut(&Path) -> bool,
{
    let candidates = [
        ("fusermount3", "-uz"),
        ("fusermount", "-uz"),
        ("umount", "-l"),
    ];
    let mut errors = Vec::new();

    for (bin, arg) in candidates {
        match run_cmd(bin, arg, mount_point.to_path_buf()).await {
            Ok(out) => {
                if out.status.success() || !is_active(mount_point) {
                    debug!(
                        mount_point = %mount_point.display(),
                        cmd = bin,
                        arg,
                        "FUSE 卸载兜底命令成功"
                    );
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                warn!(
                    mount_point = %mount_point.display(),
                    cmd = bin,
                    arg,
                    status = %out.status,
                    stderr = %stderr,
                    "FUSE 卸载兜底命令返回非零状态"
                );
                errors.push(format!("{bin} {arg}: {} ({stderr})", out.status));
            }
            Err(e) => {
                debug!(
                    mount_point = %mount_point.display(),
                    cmd = bin,
                    arg,
                    error = %e,
                    "无法执行 FUSE 卸载兜底命令"
                );
                errors.push(format!("{bin} {arg}: {e}"));
            }
        }
    }

    if !is_active(mount_point) {
        return Ok(());
    }

    Err(LifecycleError::FuseUnmount(format!(
        "无法卸载 {}: umount2={:?}; fallback=[{}]",
        mount_point.display(),
        last_err,
        errors.join("; ")
    )))
}

/// Unmounts a Linux FUSE mount point using `umount2(0)` with `EBUSY` retry
/// up to 3 seconds before falling back to `fusermount3 -uz` -> `fusermount -uz` -> `umount -l`.
#[cfg(target_os = "linux")]
pub async fn unmount_fuse_mountpoint(mount_point: &Path) -> Result<(), LifecycleError> {
    if !is_mountpoint_active(mount_point) {
        debug!(mount_point = %mount_point.display(), "FUSE 挂载点已处于未挂载状态");
        return Ok(());
    }

    let mp = mount_point.to_path_buf();
    let c_path = CString::new(mp.as_os_str().as_bytes()).map_err(|_| {
        LifecycleError::FuseUnmount(format!("挂载路径包含空字节: {}", mp.display()))
    })?;

    let start = Instant::now();
    let last_err: std::io::Error = loop {
        let rc = unsafe { libc::umount2(c_path.as_ptr(), 0) };
        if rc == 0 {
            debug!(mount_point = %mp.display(), "umount2 成功卸载 FUSE 挂载点");
            return Ok(());
        }

        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if matches!(raw, libc::EINVAL | libc::ENOENT) && !is_mountpoint_active(&mp) {
            debug!(mount_point = %mp.display(), "FUSE 挂载点已处于未挂载状态");
            return Ok(());
        }
        if matches!(raw, libc::EPERM | libc::EACCES) {
            break err;
        }

        if raw != libc::EBUSY || start.elapsed() >= FUSE_UMOUNT_RETRY_TIMEOUT {
            break err;
        }
        tokio::time::sleep(FUSE_UMOUNT_POLL_INTERVAL).await;
    };

    warn!(
        mount_point = %mp.display(),
        error = ?last_err,
        "umount2 失败或重试超时，依次回退 fusermount3 -uz -> fusermount -uz -> umount -l"
    );

    run_unmount_fallback_with(
        &mp,
        &last_err,
        |bin, arg, path| async move {
            Command::new(bin)
                .args([arg])
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
        },
        is_mountpoint_active,
    )
    .await
}

#[cfg(not(target_os = "linux"))]
pub async fn unmount_fuse_mountpoint(mount_point: &Path) -> Result<(), LifecycleError> {
    crate::fuse::unmount_path(mount_point)
        .map_err(|e| LifecycleError::FuseUnmount(e.to_string()))
}

// ============================================================================
// 5. Shutdown Coordinator & Control Socket (`ctrl.sock`)
// ============================================================================

/// Coordinates idempotent shutdown across `SIGINT`, `SIGTERM`, and `/run/anymacfs/ctrl.sock`.
pub struct ShutdownCoordinator {
    shutting_down: Arc<AtomicBool>,
    shutdown_requested: AtomicBool,
    shutdown_completed: AtomicBool,
    cancel_tty: Arc<AtomicBool>,
    request_notify: Notify,
    complete_notify: Notify,
    status: RwLock<CtrlStatusResponse>,
    stats_provider: RwLock<Option<Arc<dyn Fn() -> IoStatsSnapshot + Send + Sync>>>,
    agent_endpoint: RwLock<Option<(AgentEndpoint, [u8; 32])>>,
    unmount_result: Mutex<Option<CtrlUnmountResponse>>,
}

impl Drop for ShutdownCoordinator {
    fn drop(&mut self) {
        self.clear_agent_endpoint();
    }
}

#[allow(dead_code)]
impl ShutdownCoordinator {
    pub fn new(cfg: &RuntimeConfig) -> Arc<Self> {
        let status = CtrlStatusResponse {
            phase: SessionPhase::Booting,
            pid: std::process::id(),
            target: cfg.target.clone(),
            mount_point: cfg.mount_point.clone(),
            read_only: cfg.read_only || cfg.snapshot.is_some(),
            ignore_permissions: cfg.ignore_permissions,
            puid: cfg.puid,
            pgid: cfg.pgid,
            macos_version: cfg.macos_version.as_str().to_string(),
            engine: None,
            disk_bus: cfg.disk_bus.resolve_effective().as_str().to_string(),
            network_mode: "initializing".to_string(),
            mtu: cfg.agent_mtu,
            fast_boot: cfg.fast_boot,
            active_snapshot: cfg.snapshot.clone(),
            stage: Some("checking_safety".to_string()),
            stage_detail: Some("正在检查磁盘锁与安全状态...".to_string()),
            stage_pct: Some(5),
            volumes: Vec::new(),
            mounts: Vec::new(),
            stats: IoStatsSnapshot::default(),
            error: None,
        };

        Arc::new(Self {
            shutting_down: Arc::new(AtomicBool::new(false)),
            shutdown_requested: AtomicBool::new(false),
            shutdown_completed: AtomicBool::new(false),
            cancel_tty: Arc::new(AtomicBool::new(false)),
            request_notify: Notify::new(),
            complete_notify: Notify::new(),
            status: RwLock::new(status),
            stats_provider: RwLock::new(None),
            agent_endpoint: RwLock::new(None),
            unmount_result: Mutex::new(None),
        })
    }

    pub fn shutting_down_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutting_down)
    }

    pub fn cancel_tty_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_tty)
    }

    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::SeqCst)
    }

    pub fn request_shutdown(&self, reason: &str) {
        self.cancel_tty.store(true, Ordering::SeqCst);
        if !self.shutdown_requested.swap(true, Ordering::SeqCst) {
            info!(reason = %reason, "触发安全关闭序列");
            self.request_notify.notify_waiters();
        }
    }

    pub async fn wait_shutdown_requested(&self) {
        while !self.shutdown_requested.load(Ordering::SeqCst) {
            self.request_notify.notified().await;
        }
    }

    pub fn mark_shutdown_completed(&self, resp: CtrlUnmountResponse) {
        if let Ok(mut guard) = self.unmount_result.try_lock() {
            *guard = Some(resp);
        }
        self.shutdown_completed.store(true, Ordering::SeqCst);
        self.complete_notify.notify_waiters();
    }

    pub async fn mark_shutdown_completed_async(&self, resp: CtrlUnmountResponse) {
        {
            let mut guard = self.unmount_result.lock().await;
            *guard = Some(resp);
        }
        self.shutdown_completed.store(true, Ordering::SeqCst);
        self.complete_notify.notify_waiters();
    }

    pub async fn wait_shutdown_completed(&self, timeout: Duration) -> Option<CtrlUnmountResponse> {
        if !self.shutdown_completed.load(Ordering::SeqCst) {
            let fut = async {
                while !self.shutdown_completed.load(Ordering::SeqCst) {
                    self.complete_notify.notified().await;
                }
            };
            if tokio::time::timeout(timeout, fut).await.is_err() {
                return None;
            }
        }
        self.unmount_result.lock().await.clone()
    }

    pub fn set_phase(&self, phase: SessionPhase) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.phase = phase;
        if phase == SessionPhase::Mounted || phase == SessionPhase::Idle {
            guard.stage = None;
            guard.stage_detail = None;
            guard.stage_pct = None;
        }
    }

    pub fn set_stage(&self, stage: impl Into<String>, detail: impl Into<String>, pct: u8) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.stage = Some(stage.into());
        guard.stage_detail = Some(detail.into());
        guard.stage_pct = Some(pct.min(100));
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.phase = SessionPhase::Error;
        guard.error = Some(msg.into());
    }

    pub fn set_network_info(&self, mode: impl Into<String>, mtu: u32) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.network_mode = mode.into();
        guard.mtu = mtu;
    }

    pub fn set_disk_bus(&self, bus: impl Into<String>) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.disk_bus = bus.into();
    }

    pub fn set_engine(&self, engine: impl Into<String>) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.engine = Some(engine.into());
    }

    pub fn set_read_only(&self, read_only: bool) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.read_only = read_only;
    }

    pub fn set_mounted_volumes(&self, volumes: Vec<MountedVolumeStatus>) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.volumes = volumes;
    }

    pub fn set_mounts(&self, mounts: Vec<MountedDiskEntry>) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.engine = summarize_engines(&mounts);
        guard.mounts = mounts;
    }

    pub fn apply_aggregate_status(
        &self,
        phase: SessionPhase,
        target: Option<String>,
        mount_point: PathBuf,
        read_only: bool,
        volumes: Vec<MountedVolumeStatus>,
        mounts: Vec<MountedDiskEntry>,
        stats: IoStatsSnapshot,
        error: Option<String>,
    ) {
        let mut guard = self.status.write().expect("status lock poisoned");
        guard.phase = phase;
        guard.target = target;
        guard.mount_point = mount_point;
        guard.read_only = read_only;
        guard.volumes = volumes;
        guard.engine = summarize_engines(&mounts);
        guard.mounts = mounts;
        guard.stats = stats;
        guard.error = error;
    }

    pub fn set_stats_provider(
        &self,
        provider: Arc<dyn Fn() -> IoStatsSnapshot + Send + Sync>,
    ) {
        let mut guard = self.stats_provider.write().expect("stats provider lock poisoned");
        *guard = Some(provider);
    }

    pub fn set_agent_endpoint(&self, endpoint: impl Into<AgentEndpoint>, token: [u8; 32]) {
        let mut guard = self.agent_endpoint.write().expect("agent endpoint lock poisoned");
        if let Some((_, ref mut old_tok)) = *guard {
            old_tok.zeroize();
        }
        *guard = Some((endpoint.into(), token));
    }

    pub fn clear_agent_endpoint(&self) {
        let mut guard = self.agent_endpoint.write().expect("agent endpoint lock poisoned");
        if let Some((_, ref mut old_tok)) = *guard {
            old_tok.zeroize();
        }
        *guard = None;
    }

    pub fn get_agent_endpoint(&self) -> Option<(AgentEndpoint, [u8; 32])> {
        *self.agent_endpoint.read().expect("agent endpoint lock poisoned")
    }

    pub fn snapshot_status(&self) -> CtrlStatusResponse {
        let mut st = self.status.read().expect("status lock poisoned").clone();
        if let Some(ref prov) = *self.stats_provider.read().expect("stats provider lock poisoned") {
            st.stats = prov();
        }
        st
    }
}

/// Installs `SIGINT` (`ctrl_c`) and `SIGTERM` signal listeners feeding into `coordinator`.
pub fn spawn_signal_handlers(coordinator: Arc<ShutdownCoordinator>) -> JoinHandle<()> {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            loop {
                tokio::select! {
                    res = tokio::signal::ctrl_c() => {
                        if res.is_ok() {
                            coordinator.request_shutdown("收到 SIGINT (Ctrl+C)");
                        } else {
                            break;
                        }
                    }
                    _ = async {
                        if let Some(ref mut s) = sigterm {
                            s.recv().await
                        } else {
                            std::future::pending::<Option<()>>().await
                        }
                    } => {
                        coordinator.request_shutdown("收到 SIGTERM");
                    }
                }
                if coordinator.shutdown_completed.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            use tokio::signal::windows as win_sig;
            let mut ctrl_break = win_sig::ctrl_break().ok();
            let mut ctrl_close = win_sig::ctrl_close().ok();
            let mut ctrl_logoff = win_sig::ctrl_logoff().ok();
            let mut ctrl_shutdown = win_sig::ctrl_shutdown().ok();

            loop {
                tokio::select! {
                    res = tokio::signal::ctrl_c() => {
                        if res.is_ok() {
                            coordinator.request_shutdown("收到 CTRL_C_EVENT (Ctrl+C)");
                        } else {
                            break;
                        }
                    }
                    _ = async {
                        if let Some(ref mut s) = ctrl_break { s.recv().await } else { std::future::pending().await }
                    } => {
                        coordinator.request_shutdown("收到 CTRL_BREAK_EVENT");
                    }
                    _ = async {
                        if let Some(ref mut s) = ctrl_close { s.recv().await } else { std::future::pending().await }
                    } => {
                        coordinator.request_shutdown("收到 CTRL_CLOSE_EVENT (终端窗口关闭)");
                    }
                    _ = async {
                        if let Some(ref mut s) = ctrl_logoff { s.recv().await } else { std::future::pending().await }
                    } => {
                        coordinator.request_shutdown("收到 CTRL_LOGOFF_EVENT (系统注销)");
                    }
                    _ = async {
                        if let Some(ref mut s) = ctrl_shutdown { s.recv().await } else { std::future::pending().await }
                    } => {
                        coordinator.request_shutdown("收到 CTRL_SHUTDOWN_EVENT (系统关机)");
                    }
                }
                if coordinator.shutdown_completed.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            if tokio::signal::ctrl_c().await.is_ok() {
                coordinator.request_shutdown("收到 SIGINT (Ctrl+C)");
            }
        }
    })
}

pub fn ctrl_sock_path(cfg: &RuntimeConfig) -> PathBuf {
    cfg.run_dir.join("ctrl.sock")
}

pub fn has_explicit_run_dir() -> bool {
    std::env::var("RUN_DIR")
        .ok()
        .is_some_and(|s| !s.trim().is_empty())
}

pub fn system_ctrl_sock_fallback() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("AnyMacFS")
            .join("run")
            .join("ctrl.sock")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/run/anymacfs/ctrl.sock")
    }
}

pub fn resolve_existing_ctrl_sock(cfg: &RuntimeConfig) -> PathBuf {
    let primary = ctrl_sock_path(cfg);
    if primary.exists() || has_explicit_run_dir() {
        return primary;
    }
    let fallback = system_ctrl_sock_fallback();
    if fallback.exists() {
        return fallback;
    }
    primary
}

/// Normalizes a CLI mount point or target query for exact cross-platform comparison
/// (unifying Windows `M:`, `M:\`, `m:/`, `\\?\`, `\\.\PhysicalDriveN`, case, and trailing slashes).
pub fn normalize_cli_mount_query(raw: &str, is_windows: bool) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return s;
    }
    if is_windows {
        let lower_check = s.to_ascii_lowercase();
        if let Some(rest) = lower_check
            .strip_prefix(r"\\.\physicaldrive")
            .or_else(|| lower_check.strip_prefix(r"\\?\physicaldrive"))
            .or_else(|| lower_check.strip_prefix("//./physicaldrive"))
            .or_else(|| lower_check.strip_prefix("//?/physicaldrive"))
        {
            return format!("//./physicaldrive{}", rest.trim_end_matches(['\\', '/']));
        }
        if lower_check.starts_with(r"\\?\unc\") {
            s = format!(r"\\{}", &s[8..]);
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_string();
        }
        s = s.replace('\\', "/");
        let bytes = s.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            s.push('/');
        }
        while s.len() > 1 && s.ends_with('/') {
            if s.len() == 3 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
                break;
            }
            s.pop();
        }
        s.to_lowercase()
    } else {
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    }
}

pub struct CtrlSockServer {
    sock_path: PathBuf,
    task: Option<JoinHandle<()>>,
}

#[allow(dead_code)]
impl CtrlSockServer {
    pub fn bind(
        sock_path: impl Into<PathBuf>,
        coordinator: Arc<ShutdownCoordinator>,
    ) -> Result<Self, LifecycleError> {
        let sock_path = sock_path.into();
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent)?;
        }

        #[cfg(unix)]
        {
            if sock_path.exists() {
                if StdUnixStream::connect(&sock_path).is_ok() {
                    return Err(LifecycleError::CtrlSocketOccupied(sock_path));
                }
                let _ = fs::remove_file(&sock_path);
            }

            let listener = UnixListener::bind(&sock_path)?;
            let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));

            let path_for_log = sock_path.clone();
            let task = tokio::spawn(async move {
                debug!(sock = %path_for_log.display(), "控制套接字已开始监听");
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let coord = Arc::clone(&coordinator);
                            tokio::spawn(async move {
                                let (rd, wr) = stream.into_split();
                                if let Err(e) = handle_ctrl_conn(rd, wr, coord).await {
                                    debug!(error = %e, "ctrl.sock 连接处理结束");
                                }
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "ctrl.sock accept 错误");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            });

            Ok(Self {
                sock_path,
                task: Some(task),
            })
        }
        #[cfg(not(unix))]
        {
            if let Ok(existing) = fs::read_to_string(&sock_path) {
                let addr = existing.trim();
                if !addr.is_empty() && std::net::TcpStream::connect(addr).is_ok() {
                    return Err(LifecycleError::CtrlSocketOccupied(sock_path));
                }
                let _ = fs::remove_file(&sock_path);
            }

            let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            std_listener.set_nonblocking(true)?;
            let local_addr = std_listener.local_addr()?;
            let listener = TcpListener::from_std(std_listener)?;
            fs::write(&sock_path, format!("{local_addr}\n"))?;

            let path_for_log = sock_path.clone();
            let task = tokio::spawn(async move {
                debug!(sock = %path_for_log.display(), addr = %local_addr, "本地控制服务已开始监听");
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let coord = Arc::clone(&coordinator);
                            tokio::spawn(async move {
                                let (rd, wr) = stream.into_split();
                                if let Err(e) = handle_ctrl_conn(rd, wr, coord).await {
                                    debug!(error = %e, "ctrl 连接处理结束");
                                }
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, "ctrl accept 错误");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            });

            Ok(Self {
                sock_path,
                task: Some(task),
            })
        }
    }

    pub fn path(&self) -> &Path {
        &self.sock_path
    }

    pub fn shutdown(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

impl Drop for CtrlSockServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn target_or_mount_matches(status: &CtrlStatusResponse, filter: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let is_win = cfg!(target_os = "windows");
    let norm_f = normalize_cli_mount_query(f, is_win);
    let mp_str = status.mount_point.to_string_lossy();
    if mp_str == f || (!norm_f.is_empty() && normalize_cli_mount_query(&mp_str, is_win) == norm_f) {
        return true;
    }
    if let Some(ref t) = status.target {
        if t == f || (!norm_f.is_empty() && normalize_cli_mount_query(t, is_win) == norm_f) {
            return true;
        }
        if let (Ok(canon_f), Ok(canon_t)) = (fs::canonicalize(f), fs::canonicalize(t)) {
            if canon_f == canon_t {
                return true;
            }
        }
    }
    if let (Ok(canon_f), Ok(canon_mp)) = (fs::canonicalize(f), fs::canonicalize(&status.mount_point)) {
        if canon_f == canon_mp {
            return true;
        }
    }
    false
}

fn parse_ctrl_line(line: &str) -> Result<CtrlRequest, String> {
    let trimmed = line.trim();
    if trimmed.eq_ignore_ascii_case("status") {
        return Ok(CtrlRequest::Status);
    }
    if trimmed.eq_ignore_ascii_case("unmount") {
        return Ok(CtrlRequest::Unmount {
            target_or_mount: None,
            force: false,
        });
    }
    serde_json::from_str::<CtrlRequest>(trimmed)
        .map_err(|e| format!("无效的控制命令: {e}"))
}

async fn handle_ctrl_conn<R, W>(
    rd: R,
    mut wr: W,
    coordinator: Arc<ShutdownCoordinator>,
) -> Result<(), LifecycleError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(rd);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }

    let req = match parse_ctrl_line(&line) {
        Ok(r) => r,
        Err(msg) => {
            let err_resp = CtrlUnmountResponse {
                ok: false,
                message: msg,
                warnings: Vec::new(),
            };
            let mut out = serde_json::to_vec(&err_resp)
                .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
            out.push(b'\n');
            wr.write_all(&out).await?;
            wr.flush().await?;
            return Ok(());
        }
    };

    match req {
        CtrlRequest::Status => {
            let status = coordinator.snapshot_status();
            let mut out = serde_json::to_vec(&status)
                .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
            out.push(b'\n');
            wr.write_all(&out).await?;
            wr.flush().await?;
        }
        CtrlRequest::Unmount {
            target_or_mount,
            force: _,
        } => {
            let st = coordinator.snapshot_status();
            if let Some(ref filter) = target_or_mount {
                if !target_or_mount_matches(&st, filter) {
                    let resp = CtrlUnmountResponse {
                        ok: false,
                        message: format!(
                            "未找到匹配 '{filter}' 的运行中挂载实例（当前 target={:?}, mount_point={}）",
                            st.target,
                            st.mount_point.display()
                        ),
                        warnings: Vec::new(),
                    };
                    let mut out = serde_json::to_vec(&resp)
                        .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
                    out.push(b'\n');
                    wr.write_all(&out).await?;
                    wr.flush().await?;
                    return Ok(());
                }
            }

            coordinator.request_shutdown("收到 ctrl.sock unmount 指令");
            let resp = coordinator
                .wait_shutdown_completed(CTRL_UNMOUNT_WAIT_TIMEOUT)
                .await
                .unwrap_or_else(|| CtrlUnmountResponse {
                    ok: false,
                    message: "等待安全卸载完成超时".to_string(),
                    warnings: Vec::new(),
                });

            let mut out = serde_json::to_vec(&resp)
                .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
            out.push(b'\n');
            wr.write_all(&out).await?;
            wr.flush().await?;
        }
        CtrlRequest::GuestAgentInfo => {
            let resp = match coordinator.get_agent_endpoint() {
                Some((addr, mut tok)) => {
                    let hex_tok = hex::encode(tok);
                    tok.zeroize();
                    CtrlGuestAgentInfoResponse {
                        ok: true,
                        addr: Some(addr.to_string()),
                        token_hex: Some(hex_tok),
                        message: None,
                    }
                }
                None => CtrlGuestAgentInfoResponse {
                    ok: false,
                    addr: None,
                    token_hex: None,
                    message: Some("Guest Agent 当前未就绪或已关闭".to_string()),
                },
            };
            let mut out = Zeroizing::new(
                serde_json::to_vec(&resp)
                    .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?,
            );
            out.push(b'\n');
            wr.write_all(&out).await?;
            wr.flush().await?;
        }
    }

    Ok(())
}

#[cfg(unix)]
async fn connect_ctrl_stream(
    sock_path: &Path,
) -> Result<(tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf), LifecycleError> {
    let stream = UnixStream::connect(sock_path).await.map_err(|e| {
        LifecycleError::CtrlSocket(format!(
            "无法连接控制套接字 {}: {e}（请确认 anymacfs 正在运行）",
            sock_path.display()
        ))
    })?;
    Ok(stream.into_split())
}

#[cfg(not(unix))]
async fn connect_ctrl_stream(
    sock_path: &Path,
) -> Result<(tokio::net::tcp::OwnedReadHalf, tokio::net::tcp::OwnedWriteHalf), LifecycleError> {
    let raw = fs::read_to_string(sock_path).map_err(|e| {
        LifecycleError::CtrlSocket(format!(
            "无法读取控制通道 {}: {e}（请确认 anymacfs 正在运行）",
            sock_path.display()
        ))
    })?;
    let addr = raw.trim();
    let stream = TcpStream::connect(addr).await.map_err(|e| {
        LifecycleError::CtrlSocket(format!(
            "无法连接控制端点 {addr}: {e}（请确认 anymacfs 正在运行）"
        ))
    })?;
    Ok(stream.into_split())
}

/// Sends an `unmount` request to a running `anymacfs` instance over `ctrl.sock`.
pub async fn trigger_unmount_via_sock(
    sock_path: &Path,
    target_or_mount: Option<&str>,
    force: bool,
) -> Result<CtrlUnmountResponse, LifecycleError> {
    let (rd, mut wr) = connect_ctrl_stream(sock_path).await?;

    let req = CtrlRequest::Unmount {
        target_or_mount: target_or_mount.map(str::to_string),
        force,
    };
    let mut payload =
        serde_json::to_vec(&req).map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
    payload.push(b'\n');
    wr.write_all(&payload).await?;
    wr.flush().await?;

    let mut reader = BufReader::new(rd);
    let mut resp_line = String::new();
    let n = tokio::time::timeout(CTRL_UNMOUNT_WAIT_TIMEOUT, reader.read_line(&mut resp_line))
        .await
        .map_err(|_| LifecycleError::CtrlSocket("等待 unmount 响应超时".to_string()))??;
    if n == 0 {
        return Err(LifecycleError::CtrlSocket(
            "控制套接字在返回 unmount 结果前已关闭".to_string(),
        ));
    }

    serde_json::from_str::<CtrlUnmountResponse>(resp_line.trim())
        .map_err(|e| LifecycleError::CtrlSocket(format!("解析 unmount 响应失败: {e}")))
}

/// Queries live session status from a running `anymacfs` instance over `ctrl.sock`.
pub async fn query_status_via_sock(sock_path: &Path) -> Result<CtrlStatusResponse, LifecycleError> {
    let (rd, mut wr) = connect_ctrl_stream(sock_path).await?;

    let mut payload = serde_json::to_vec(&CtrlRequest::Status)
        .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
    payload.push(b'\n');
    wr.write_all(&payload).await?;
    wr.flush().await?;

    let mut reader = BufReader::new(rd);
    let mut resp_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut resp_line))
        .await
        .map_err(|_| LifecycleError::CtrlSocket("等待 status 响应超时".to_string()))??;
    if n == 0 {
        return Err(LifecycleError::CtrlSocket(
            "控制套接字未返回状态数据".to_string(),
        ));
    }

    serde_json::from_str::<CtrlStatusResponse>(resp_line.trim())
        .map_err(|e| LifecycleError::CtrlSocket(format!("解析 status 响应失败: {e}")))
}

/// Queries the active Guest Agent endpoint (`Tcp` or `Vsock`) and token from a running `anymacfs`
/// instance over local `0600` `ctrl.sock` for `anymacfs shell`.
pub async fn query_guest_agent_info_via_sock(
    sock_path: &Path,
) -> Result<(AgentEndpoint, [u8; 32]), LifecycleError> {
    let (rd, mut wr) = connect_ctrl_stream(sock_path).await?;

    let mut payload = serde_json::to_vec(&CtrlRequest::GuestAgentInfo)
        .map_err(|e| LifecycleError::CtrlSocket(e.to_string()))?;
    payload.push(b'\n');
    wr.write_all(&payload).await?;
    wr.flush().await?;

    let mut reader = BufReader::new(rd);
    let mut resp_line = Zeroizing::new(String::new());
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut resp_line))
        .await
        .map_err(|_| LifecycleError::CtrlSocket("等待 guest_agent_info 响应超时".to_string()))??;
    if n == 0 {
        return Err(LifecycleError::CtrlSocket(
            "控制套接字未返回 Guest Agent 信息".to_string(),
        ));
    }

    let resp: CtrlGuestAgentInfoResponse = serde_json::from_str(resp_line.trim())
        .map_err(|e| LifecycleError::CtrlSocket(format!("解析 guest_agent_info 响应失败: {e}")))?;
    if !resp.ok {
        return Err(LifecycleError::CtrlSocket(
            resp.message
                .clone()
                .unwrap_or_else(|| "Guest Agent 当前不可用".to_string()),
        ));
    }

    let addr_str = resp
        .addr
        .as_deref()
        .ok_or_else(|| LifecycleError::CtrlSocket("响应缺少 addr 字段".to_string()))?;
    let endpoint = AgentEndpoint::parse_str(addr_str)
        .ok_or_else(|| LifecycleError::CtrlSocket(format!("无效的 Agent 地址 '{addr_str}'")))?;

    let tok_hex = resp
        .token_hex
        .as_deref()
        .ok_or_else(|| LifecycleError::CtrlSocket("响应缺少 token 字段".to_string()))?;
    let decoded = Zeroizing::new(
        hex::decode(tok_hex)
            .map_err(|e| LifecycleError::CtrlSocket(format!("解析 Agent 令牌失败: {e}")))?,
    );
    if decoded.len() != 32 {
        return Err(LifecycleError::CtrlSocket(format!(
            "Agent 令牌长度异常: {}",
            decoded.len()
        )));
    }
    let mut token = [0u8; 32];
    token.copy_from_slice(&decoded);
    Ok((endpoint, token))
}

// ============================================================================
// 6. MountSession & Strict Reverse Shutdown (`graceful_shutdown`)
// ============================================================================

/// Lifecycle observer callbacks used by `WebAppState` / management mode to mirror live
/// mount state, `AgentPool`, and `ShutdownCoordinator`.
pub trait LifecycleObserver: Send + Sync {
    fn on_coordinator(&self, _coordinator: Arc<ShutdownCoordinator>) {}
    fn on_status_changed(&self, _status: CtrlStatusResponse) {}
    fn on_agent_pool_ready(&self, _pool: Arc<AgentPool>) {}
    fn on_agent_pool_closed(&self) {}
    fn on_ro_session_ready(&self, _session: Arc<anymacfs_ro::RoDiskSession>) {}
    fn on_ro_session_closed(&self) {}
}

pub struct MountFlowOptions {
    pub observer: Option<Arc<dyn LifecycleObserver>>,
    pub unlock_notify: Option<Arc<Notify>>,
    pub wait_for_web_unlock: bool,
    pub install_signal_handlers: bool,
}

impl Default for MountFlowOptions {
    fn default() -> Self {
        Self {
            observer: None,
            unlock_notify: None,
            wait_for_web_unlock: false,
            install_signal_handlers: true,
        }
    }
}

/// Active mount session holding QEMU VM, RPC pool, FUSE handle, target flock guard, and shutdown coordination.
pub struct MountSession {
    pub cfg: RuntimeConfig,
    pub vm: Option<QemuVm>,
    pub pool: Option<Arc<AgentPool>>,
    pub target_disk: Option<DiskInfo>,
    pub volumes: Vec<MountedVolume>,
    pub fuse_handle: Option<Box<dyn FuseHandleLike>>,
    pub coordinator: Arc<ShutdownCoordinator>,
    target_lock: Option<crate::disk::TargetLockGuard>,
    observer: Option<Arc<dyn LifecycleObserver>>,
    ctrl_sock: Option<CtrlSockServer>,
    signal_task: Option<JoinHandle<()>>,
    stats_sync_task: Option<JoinHandle<()>>,
    idle_ram_task: Option<JoinHandle<()>>,
    idle_unmount_task: Option<JoinHandle<()>>,
    completed_report: Arc<Mutex<Option<UnmountReport>>>,
}

#[allow(dead_code)]
impl MountSession {
    pub fn new(
        cfg: RuntimeConfig,
        coordinator: Arc<ShutdownCoordinator>,
        vm: Option<QemuVm>,
    ) -> Self {
        Self {
            cfg,
            vm,
            pool: None,
            target_disk: None,
            volumes: Vec::new(),
            fuse_handle: None,
            coordinator,
            target_lock: None,
            observer: None,
            ctrl_sock: None,
            signal_task: None,
            stats_sync_task: None,
            idle_ram_task: None,
            idle_unmount_task: None,
            completed_report: Arc::new(Mutex::new(None)),
        }
    }

    pub fn status(&self) -> CtrlStatusResponse {
        self.coordinator.snapshot_status()
    }

    pub fn coordinator(&self) -> &Arc<ShutdownCoordinator> {
        &self.coordinator
    }

    /// Executes the strict reverse shutdown sequence (idempotent via `AtomicBool`):
    /// 1. Set `shutting_down` flag & notify FUSE.
    /// 2. Send `pool.sync_all()` while FUSE drains.
    /// 3. Unmount Linux FUSE mount point (`fuse_handle.unmount()`).
    /// 4. Call `pool.unmount_all(...)` (Guest drains FDs -> `sync()` -> `diskutil unmount` -> `unmountDisk` -> best-effort `eject`).
    /// 5. Call `vm.shutdown(pool)` (`OP_SHUTDOWN` -> wait -> QMP `system_powerdown` -> `quit`).
    /// 6. Print `安全弹出完成，可安全拔出硬盘`.
    pub async fn graceful_shutdown(&mut self) -> Result<UnmountReport, LifecycleError> {
        // Idempotent guard: double Ctrl+C or concurrent unmount awaits first shutdown.
        if self.coordinator.shutting_down.swap(true, Ordering::SeqCst) {
            debug!("graceful_shutdown 已在进行中，等待首次卸载流程完成");
            let _ = self
                .coordinator
                .wait_shutdown_completed(CTRL_UNMOUNT_WAIT_TIMEOUT)
                .await;
            if let Some(report) = self.completed_report.lock().await.clone() {
                return Ok(report);
            }
            return Ok(UnmountReport::default());
        }

        // 1. Set shutting_down state & signal FUSE loop.
        if let Some(task) = self.stats_sync_task.take() {
            task.abort();
        }
        if let Some(task) = self.idle_ram_task.take() {
            task.abort();
        }
        if let Some(task) = self.idle_unmount_task.take() {
            task.abort();
        }
        self.coordinator.set_phase(SessionPhase::Unmounting);
        if let Some(ref obs) = self.observer {
            obs.on_status_changed(self.coordinator.snapshot_status());
        }
        self.coordinator.cancel_tty.store(true, Ordering::SeqCst);
        if let Some(ref handle) = self.fuse_handle {
            handle.set_shutting_down(true);
        }

        let mut report = UnmountReport::default();
        let mut first_err: Option<LifecycleError> = None;

        // 2. Flush dirty guest UBC / FDs before detaching FUSE.
        if let Some(ref pool) = self.pool {
            self.coordinator
                .set_stage("syncing_cache", "正在将缓存数据安全刷入物理硬盘...", 30);
            if let Some(ref obs) = self.observer {
                obs.on_status_changed(self.coordinator.snapshot_status());
            }
            debug!("步骤 2/6: 发送 OP_SYNC_ALL 刷新 Guest 缓存");
            match tokio::time::timeout(GUEST_SYNC_TIMEOUT, pool.sync_all()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(error = %e, "OP_SYNC_ALL 返回错误，继续卸载流程");
                    report.warnings.push(format!("OP_SYNC_ALL: {e}"));
                }
                Err(_) => {
                    warn!("OP_SYNC_ALL 超时，继续卸载流程");
                    report.warnings.push("OP_SYNC_ALL 超时".to_string());
                }
            }
        }

        // 3. Unmount Linux FUSE mount point.
        if let Some(mut handle) = self.fuse_handle.take() {
            self.coordinator
                .set_stage("unmounting_fuse", "正在断开本地挂载目录...", 55);
            if let Some(ref obs) = self.observer {
                obs.on_status_changed(self.coordinator.snapshot_status());
            }
            debug!("步骤 3/6: 卸载 Linux FUSE 挂载点");
            if let Err(e) = handle.unmount().await {
                warn!(error = %e, "FUSE 挂载点卸载返回错误，尝试兜底卸载");
                if let Err(fallback_err) = unmount_fuse_mountpoint(&self.cfg.mount_point).await {
                    report.warnings.push(format!("FUSE 卸载警告: {fallback_err}"));
                    if first_err.is_none() {
                        first_err = Some(fallback_err);
                    }
                }
            }
        }

        // 4. Guest OP_UNMOUNT_ALL (only if volumes were mounted or target disk was selected).
        if let Some(ref pool) = self.pool {
            if !self.volumes.is_empty() {
                self.coordinator
                    .set_stage("ejecting_apfs", "正在安全卸载 APFS 卷...", 75);
                if let Some(ref obs) = self.observer {
                    obs.on_status_changed(self.coordinator.snapshot_status());
                }
                debug!("步骤 4/6: 发送 OP_UNMOUNT_ALL 执行 diskutil unmount/unmountDisk/eject");
                let req = UnmountAllRequest {
                    force: false,
                    eject: true,
                };
                let guest_res = match tokio::time::timeout(
                    GUEST_UNMOUNT_TIMEOUT,
                    pool.unmount_all(&req),
                )
                .await
                {
                    Ok(Ok(r)) => Ok(r),
                    Ok(Err(e)) => {
                        warn!(error = %e, "OP_UNMOUNT_ALL 失败，重建 Ctrl 通道并尝试 force=true 重试");
                        if let Err(re) = pool.reconnect_ctrl().await {
                            warn!(error = %re, "重建 Ctrl 通道失败，继续尝试 force=true");
                        }
                        let force_req = UnmountAllRequest {
                            force: true,
                            eject: true,
                        };
                        tokio::time::timeout(Duration::from_secs(10), pool.unmount_all(&force_req))
                            .await
                            .map_err(|_| LifecycleError::FuseUnmount("OP_UNMOUNT_ALL force 超时".into()))
                            .and_then(|r| r.map_err(LifecycleError::Rpc))
                    }
                    Err(_) => {
                        warn!("OP_UNMOUNT_ALL 超时，重建 Ctrl 通道并尝试 force=true 重试");
                        if let Err(re) = pool.reconnect_ctrl().await {
                            warn!(error = %re, "重建 Ctrl 通道失败，继续尝试 force=true");
                        }
                        let force_req = UnmountAllRequest {
                            force: true,
                            eject: true,
                        };
                        tokio::time::timeout(Duration::from_secs(10), pool.unmount_all(&force_req))
                            .await
                            .map_err(|_| LifecycleError::FuseUnmount("OP_UNMOUNT_ALL force 超时".into()))
                            .and_then(|r| r.map_err(LifecycleError::Rpc))
                    }
                };

                match guest_res {
                    Ok(resp) => {
                        apply_unmount_response(&mut report, resp);
                    }
                    Err(e) => {
                        error!(error = %e, "Guest OP_UNMOUNT_ALL 失败");
                        report.warnings.push(format!("Guest unmount_all 失败: {e}"));
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
        }

        // 5. Shut down macOS Recovery VM cleanly (`OP_SHUTDOWN` -> QMP `system_powerdown` -> `quit`).
        self.coordinator
            .set_stage("stopping_vm", "正在关闭存储引擎并断电保护...", 90);
        if let Some(ref obs) = self.observer {
            obs.on_status_changed(self.coordinator.snapshot_status());
        }
        debug!("步骤 5/6: 关闭 QEMU/KVM 虚拟机");
        self.coordinator.clear_agent_endpoint();
        if let Some(ref obs) = self.observer {
            obs.on_agent_pool_closed();
        }
        let pool_ref = self.pool.take();
        if let Some(mut vm) = self.vm.take() {
            vm.shutdown(pool_ref.as_deref()).await;
        } else if let Some(ref pool) = pool_ref {
            let _ = pool.shutdown().await;
        }

        // Release target flock strictly AFTER QEMU exits so no concurrent container can open the image early.
        drop(self.target_lock.take());

        // Tear down ctrl.sock listener & signal watcher BEFORE marking shutdown completed / Idle,
        // so callers resuming immediately after `idle` never hit CtrlSocketOccupied.
        if let Some(mut srv) = self.ctrl_sock.take() {
            srv.shutdown();
        }
        if let Some(task) = self.signal_task.take() {
            task.abort();
        }

        // 6. Completion message & notify Web/ctrl.sock callers only once all locks and sockets are free.
        let ok = first_err.is_none();
        let message = if ok {
            println!("安全弹出完成，可安全拔出硬盘");
            info!("安全弹出完成，可安全拔出硬盘");
            "安全弹出完成，可安全拔出硬盘".to_string()
        } else {
            let msg = format!(
                "安全卸载流程结束但存在警告/错误: {}",
                first_err.as_ref().map(|e| e.to_string()).unwrap_or_default()
            );
            warn!("{}", msg);
            msg
        };

        {
            let mut guard = self.completed_report.lock().await;
            *guard = Some(report.clone());
        }

        if first_err.is_none() {
            self.coordinator.set_phase(SessionPhase::Idle);
        }
        if let Some(ref obs) = self.observer {
            obs.on_status_changed(self.coordinator.snapshot_status());
        }

        self.coordinator
            .mark_shutdown_completed_async(CtrlUnmountResponse {
                ok,
                message,
                warnings: report.warnings.clone(),
            })
            .await;

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(report)
    }
}

fn apply_unmount_response(report: &mut UnmountReport, resp: UnmountAllResponse) {
    for w in &resp.warnings {
        warn!(warning = %w, "Guest 卸载提示");
    }
    report.unmounted_volumes = resp.unmounted_volumes;
    report.eject_attempted = resp.eject_attempted;
    report.eject_succeeded = resp.eject_succeeded;
    report.warnings.extend(resp.warnings);
}

pub(crate) fn probe_expected_raw_target_size(path: &Path) -> Option<u64> {
    let detected = crate::disk::format::probe_image_format(path).ok()?;
    if !detected.supported {
        return None;
    }
    detected.virtual_size_hint
}

/// Maps `anymacfs_ro::RoError` into `LifecycleError`, preserving `RoUnsupported`
/// distinctly so `MountEngine::Auto` falls back to QEMU/VM strictly for unsupported formats/features.
pub fn map_ro_error(err: anymacfs_ro::RoError) -> LifecycleError {
    match err {
        anymacfs_ro::RoError::Unsupported(reason) => LifecycleError::RoUnsupported(reason),
        anymacfs_ro::RoError::WrongPassword => LifecycleError::UnlockAuthFailed {
            dev_id: "FileVault".to_string(),
            reason: "密码错误，加密卷解锁失败".to_string(),
        },
        anymacfs_ro::RoError::Locked { volume } => {
            LifecycleError::PassphraseRequired { dev_id: volume }
        }
        anymacfs_ro::RoError::Io(e) => LifecycleError::Io(e),
        other => LifecycleError::Ro(other.to_string()),
    }
}

/// Builds `RoOpenOptions` from `RuntimeConfig`, validating `KEY_FILE` via `load_key_file_secret`.
pub fn build_ro_open_options(
    cfg: &RuntimeConfig,
) -> Result<anymacfs_ro::RoOpenOptions, LifecycleError> {
    let mut opts = anymacfs_ro::RoOpenOptions {
        passphrase: None,
        key_file: None,
        volume_filter: cfg
            .volume
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        snapshot: cfg
            .snapshot
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        cache_bytes: None,
    };

    if let Some(ref pass) = cfg.passphrase {
        if !pass.is_empty() {
            opts.passphrase = Some(pass.expose().to_string());
        }
    } else if let Some(ref kf) = cfg.key_file {
        let secret = load_key_file_secret(kf)?;
        if let Ok(s) = std::str::from_utf8(&secret) {
            opts.passphrase = Some(s.to_string());
        } else {
            opts.key_file = Some(kf.clone());
        }
    }

    Ok(opts)
}

pub fn ro_vfs_options_from_cfg(cfg: &RuntimeConfig) -> anymacfs_ro::RoVfsOptions {
    anymacfs_ro::RoVfsOptions {
        ignore_permissions: cfg.ignore_permissions,
        puid: cfg.puid,
        pgid: cfg.pgid,
        max_open_handles: 0,
    }
}

pub fn ro_volume_matches_filter(vol: &anymacfs_ro::RoVolumeInfo, filter: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let f_norm = normalize_dev_id(f);
    vol.name == f
        || vol.name.eq_ignore_ascii_case(f)
        || (!vol.uuid.is_empty() && vol.uuid.eq_ignore_ascii_case(f))
        || vol.dev_id.eq_ignore_ascii_case(&f_norm)
        || f.parse::<u32>().ok() == Some(vol.vol_id)
}

pub fn collect_locked_ro_volumes<'a>(
    volumes: &'a [anymacfs_ro::RoVolumeInfo],
    volume_filter: Option<&str>,
) -> Vec<&'a anymacfs_ro::RoVolumeInfo> {
    let filter = volume_filter.map(str::trim).filter(|s| !s.is_empty());
    volumes
        .iter()
        .filter(|v| v.locked)
        .filter(|v| match filter {
            Some(f) => ro_volume_matches_filter(v, f),
            None => !is_system_apfs_role(&v.role),
        })
        .collect()
}

pub fn ro_volume_to_mounted_volume(v: &anymacfs_ro::RoVolumeInfo) -> MountedVolume {
    MountedVolume {
        vol_id: v.vol_id,
        name: v.name.clone(),
        uuid: v.uuid.clone(),
        fs_type: v.fs_type.clone(),
        role: v.role.clone(),
        dev_id: v.dev_id.clone(),
        guest_mount_path: String::new(),
        capacity_bytes: v.capacity_bytes,
        free_bytes: v.free_bytes,
        block_size: v.block_size,
        read_only: true,
    }
}

struct RoFuseHandleAdapter {
    handle: crate::fuse::FuseSessionHandle,
}

impl FuseHandleLike for RoFuseHandleAdapter {
    fn set_shutting_down(&self, val: bool) {
        self.handle.set_shutting_down(val);
    }

    fn unmount(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), LifecycleError>> + Send + '_>> {
        Box::pin(async move {
            self.handle
                .unmount()
                .await
                .map_err(|e| LifecycleError::FuseUnmount(e.to_string()))
        })
    }

    fn stats(&self) -> IoStatsSnapshot {
        let s = self.handle.stats();
        IoStatsSnapshot {
            read_bytes: s.read_bytes,
            write_bytes: s.write_bytes,
            ops_total: s.ops_total,
        }
    }

    fn stats_reader(&self) -> Option<Arc<dyn Fn() -> IoStatsSnapshot + Send + Sync>> {
        let counters = Arc::clone(self.handle.counters());
        Some(Arc::new(move || {
            let s = counters.snapshot();
            IoStatsSnapshot {
                read_bytes: s.read_bytes,
                write_bytes: s.write_bytes,
                ops_total: s.ops_total,
            }
        }))
    }

    fn routed_subpaths(&self) -> Vec<(u32, String)> {
        self.handle
            .routed_volumes
            .iter()
            .map(|v| (v.vol_id, v.mount_subpath.clone()))
            .collect()
    }
}

/// Pure-Rust VM-free read-only CLI mount flow.
/// Never downloads Apple Recovery DMGs and never launches QEMU.
pub async fn run_native_ro_mount_flow(
    cfg: &RuntimeConfig,
    opts: MountFlowOptions,
) -> Result<(), LifecycleError> {
    let Some(ref target_str) = cfg.target else {
        return Err(LifecycleError::MissingTarget);
    };
    let target_path = PathBuf::from(target_str);
    if crate::classify_try_exists_result(target_path.try_exists())
        == crate::TargetExistence::NotFound
    {
        return Err(LifecycleError::TargetNotFound(target_path));
    }

    // Acquire read-only flock before probing so we never race a live RW mount.
    // Dropped immediately if `RoDiskSession::open` returns `RoError::Unsupported`
    // so `MountEngine::Auto` can seamlessly fall back to the VM flow.
    let mut lock_guard = crate::disk::acquire_target_lock(
        &cfg.cache_dir,
        target_str,
        true,
        cfg.allow_shared_ro,
    )?;

    let ro_open_opts = build_ro_open_options(cfg)?;
    let has_inline_secret =
        ro_open_opts.passphrase.is_some() || ro_open_opts.key_file.is_some();
    let open_path = target_path.clone();
    let ro_session = match tokio::task::spawn_blocking(move || {
        anymacfs_ro::RoDiskSession::open(&open_path, &ro_open_opts)
    })
    .await
    .map_err(|e| LifecycleError::Ro(format!("打开原生只读引擎任务异常: {e}")))?
    {
        Ok(s) => Arc::new(s),
        Err(err) => {
            drop(lock_guard);
            return Err(map_ro_error(err));
        }
    };

    // Host partition conflict check (strictly read-only).
    let conflict_report =
        crate::disk::inspect_host_mount_conflicts(target_str, true, cfg.allow_shared_ro)?;
    if !conflict_report.conflicts.is_empty() {
        let should_unmount = if cfg.auto_unmount_host {
            true
        } else if conflict_report.can_auto_unmount && is_stdin_tty() {
            eprintln!("检测到目标磁盘 {} 的关联分区已在宿主机挂载:", target_str);
            for item in &conflict_report.conflicts {
                let mode = if item.read_only { "只读" } else { "读写" };
                eprintln!(
                    "  - {} -> {} ({}, {})",
                    item.source, item.mount_point, item.fstype, mode
                );
            }
            eprint!("是否自动安全卸载上述分区并继续挂载？[y/N]: ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        } else {
            false
        };

        if should_unmount {
            let unmounted_conflicts = crate::disk::resolve_host_mount_conflicts(
                target_str,
                true,
                cfg.allow_shared_ro,
            )?;
            for entry in &unmounted_conflicts {
                info!(
                    target = %target_str,
                    source = %entry.source,
                    mount_point = %entry.mount_point,
                    fstype = %entry.fstype,
                    "已按确认安全卸载宿主机冲突分区"
                );
            }
            lock_guard.attach_host_volume_locks(unmounted_conflicts);
        } else {
            crate::disk::check_host_mount_conflicts(target_str, true, cfg.allow_shared_ro)
                .map_err(|err| {
                    if conflict_report.can_auto_unmount {
                        crate::disk::DiskSafetyError::HostMountConflict {
                            target: target_str.clone(),
                            mount_point: conflict_report.conflicts[0].mount_point.clone(),
                            detail: format!(
                                "{err}（如确认安全卸载上述分区，可添加 --auto-unmount-host 参数重试）"
                            ),
                        }
                    } else {
                        err
                    }
                })?;
        }
    }

    crate::disk::cleanup_stale_fuse_mount(&cfg.mount_point)?;

    let coordinator = ShutdownCoordinator::new(cfg);
    coordinator.set_engine("native");
    coordinator.set_disk_bus("native-ro");
    coordinator.set_network_info("native-ro", 0);
    coordinator.set_read_only(true);
    if let Some(ref obs) = opts.observer {
        obs.on_coordinator(Arc::clone(&coordinator));
        obs.on_ro_session_ready(Arc::clone(&ro_session));
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let sock_path = ctrl_sock_path(cfg);
    let mut ctrl_sock = CtrlSockServer::bind(&sock_path, Arc::clone(&coordinator))?;
    let signal_task = if opts.install_signal_handlers {
        Some(spawn_signal_handlers(Arc::clone(&coordinator)))
    } else {
        None
    };

    coordinator.set_stage("probing_disk", "正在使用原生只读引擎识别分区与卷...", 45);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let all_vols = ro_session.volumes();
    let locked_vols: Vec<anymacfs_ro::RoVolumeInfo> =
        collect_locked_ro_volumes(&all_vols, cfg.volume.as_deref())
            .into_iter()
            .cloned()
            .collect();

    if !locked_vols.is_empty() {
        if has_inline_secret {
            let err = LifecycleError::UnlockAuthFailed {
                dev_id: locked_vols[0].dev_id.clone(),
                reason: "密码错误或未能解锁全部目标加密卷".to_string(),
            };
            coordinator.set_error(err.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_ro_session_closed();
                obs.on_status_changed(coordinator.snapshot_status());
            }
            if let Some(task) = signal_task {
                task.abort();
            }
            ctrl_sock.shutdown();
            drop(lock_guard);
            return Err(err);
        }

        coordinator.set_phase(SessionPhase::Locked);
        coordinator.set_stage("waiting_unlock", "这块硬盘已加密，请输入密码解锁", 65);
        let locked_statuses: Vec<MountedVolumeStatus> = locked_vols
            .iter()
            .map(|v| MountedVolumeStatus {
                vol_id: v.vol_id,
                mount_id: None,
                target: cfg.target.clone(),
                mount_point: Some(cfg.mount_point.clone()),
                finder_path: None,
                read_only: true,
                can_toggle_read_only: false,
                name: v.name.clone(),
                uuid: v.uuid.clone(),
                dev: v.dev_id.clone(),
                fs_type: v.fs_type.clone(),
                role: v.role.clone(),
                encrypted: v.encrypted,
                locked: v.locked,
                mount_subpath: "/".to_string(),
                capacity_bytes: v.capacity_bytes,
                free_bytes: v.free_bytes,
            })
            .collect();
        coordinator.set_mounted_volumes(locked_statuses);
        if let Some(ref obs) = opts.observer {
            obs.on_status_changed(coordinator.snapshot_status());
        }

        if opts.wait_for_web_unlock {
            let unlock_notify = opts
                .unlock_notify
                .clone()
                .unwrap_or_else(|| Arc::new(Notify::new()));
            loop {
                tokio::select! {
                    _ = unlock_notify.notified() => {
                        let latest = ro_session.volumes();
                        if collect_locked_ro_volumes(&latest, cfg.volume.as_deref()).is_empty() {
                            break;
                        }
                    }
                    _ = coordinator.wait_shutdown_requested() => {
                        if let Some(ref obs) = opts.observer {
                            obs.on_ro_session_closed();
                        }
                        if let Some(task) = signal_task {
                            task.abort();
                        }
                        ctrl_sock.shutdown();
                        drop(lock_guard);
                        return Err(LifecycleError::Interrupted);
                    }
                }
            }
        } else if is_stdin_tty() {
            for locked in &locked_vols {
                let mut unlocked = false;
                for attempt in 1..=MAX_UNLOCK_ATTEMPTS {
                    let pass = match read_passphrase_tty(
                        &locked.dev_id,
                        coordinator.cancel_tty_flag(),
                    )
                    .await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            coordinator.set_error(e.to_string());
                            if let Some(ref obs) = opts.observer {
                                obs.on_ro_session_closed();
                                obs.on_status_changed(coordinator.snapshot_status());
                            }
                            if let Some(task) = signal_task {
                                task.abort();
                            }
                            ctrl_sock.shutdown();
                            drop(lock_guard);
                            return Err(e);
                        }
                    };
                    let pass_str = match std::str::from_utf8(&pass) {
                        Ok(s) => Zeroizing::new(s.to_string()),
                        Err(_) => {
                            eprintln!("密码必须是有效的 UTF-8 字符串");
                            continue;
                        }
                    };
                    let sess_bg = Arc::clone(&ro_session);
                    let dev_bg = locked.dev_id.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        sess_bg.unlock(&dev_bg, pass_str.as_str())
                    })
                    .await
                    .map_err(|e| LifecycleError::Ro(format!("解锁任务异常: {e}")))?;
                    match res {
                        Ok(_) => {
                            unlocked = true;
                            break;
                        }
                        Err(anymacfs_ro::RoError::WrongPassword) => {
                            eprintln!(
                                "密码错误 ({attempt}/{MAX_UNLOCK_ATTEMPTS}): {}",
                                locked.dev_id
                            );
                        }
                        Err(e) => {
                            let le = map_ro_error(e);
                            coordinator.set_error(le.to_string());
                            if let Some(ref obs) = opts.observer {
                                obs.on_ro_session_closed();
                                obs.on_status_changed(coordinator.snapshot_status());
                            }
                            if let Some(task) = signal_task {
                                task.abort();
                            }
                            ctrl_sock.shutdown();
                            drop(lock_guard);
                            return Err(le);
                        }
                    }
                }
                if !unlocked {
                    let le = LifecycleError::UnlockAuthFailed {
                        dev_id: locked.dev_id.clone(),
                        reason: format!("连续 {MAX_UNLOCK_ATTEMPTS} 次密码错误"),
                    };
                    coordinator.set_error(le.to_string());
                    if let Some(ref obs) = opts.observer {
                        obs.on_ro_session_closed();
                        obs.on_status_changed(coordinator.snapshot_status());
                    }
                    if let Some(task) = signal_task {
                        task.abort();
                    }
                    ctrl_sock.shutdown();
                    drop(lock_guard);
                    return Err(le);
                }
            }
        } else {
            let err = LifecycleError::PassphraseRequired {
                dev_id: locked_vols[0].dev_id.clone(),
            };
            coordinator.set_error(err.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_ro_session_closed();
                obs.on_status_changed(coordinator.snapshot_status());
            }
            if let Some(task) = signal_task {
                task.abort();
            }
            ctrl_sock.shutdown();
            drop(lock_guard);
            return Err(err);
        }
    }

    coordinator.set_stage("starting_fuse", "正在挂载原生只读 FUSE 文件系统...", 85);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let vfs_opts = ro_vfs_options_from_cfg(cfg);
    let vol_filter = cfg
        .volume
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let sess_build = Arc::clone(&ro_session);
    let vfs = match tokio::task::spawn_blocking(move || {
        sess_build.build_vfs(vol_filter.as_deref(), vfs_opts)
    })
    .await
    .map_err(|e| LifecycleError::Ro(format!("构建只读 VFS 任务异常: {e}")))?
    {
        Ok(v) => Arc::new(v),
        Err(e) => {
            let le = map_ro_error(e);
            coordinator.set_error(le.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_ro_session_closed();
                obs.on_status_changed(coordinator.snapshot_status());
            }
            if let Some(task) = signal_task {
                task.abort();
            }
            ctrl_sock.shutdown();
            drop(lock_guard);
            return Err(le);
        }
    };

    let mounted_volumes: Vec<MountedVolume> = vfs
        .volumes()
        .iter()
        .map(ro_volume_to_mounted_volume)
        .collect();
    let mut effective_fuse_cfg = cfg.clone();
    effective_fuse_cfg.read_only = true;
    let fuse_cfg = crate::fuse::FuseMountConfig::from_runtime_config(&effective_fuse_cfg);
    let handle = match crate::fuse::mount_and_serve_ro(
        fuse_cfg,
        Arc::clone(&vfs),
        &mounted_volumes,
    )
    .await
    {
        Ok(h) => RoFuseHandleAdapter { handle: h },
        Err(e) => {
            let le = LifecycleError::FuseMount(e.to_string());
            coordinator.set_error(le.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_ro_session_closed();
                obs.on_status_changed(coordinator.snapshot_status());
            }
            if let Some(task) = signal_task {
                task.abort();
            }
            ctrl_sock.shutdown();
            drop(lock_guard);
            return Err(le);
        }
    };

    let stats_reader = handle.stats_reader();
    if let Some(ref reader) = stats_reader {
        coordinator.set_stats_provider(Arc::clone(reader));
    }
    let routed = handle.routed_subpaths();
    let vol_statuses: Vec<MountedVolumeStatus> = mounted_volumes
        .iter()
        .map(|v| {
            let subpath = routed
                .iter()
                .find(|(id, _)| *id == v.vol_id)
                .map(|(_, p)| p.clone())
                .unwrap_or_else(|| {
                    if mounted_volumes.len() == 1 {
                        "/".to_string()
                    } else {
                        format!("/{}", v.name)
                    }
                });
            MountedVolumeStatus {
                vol_id: v.vol_id,
                mount_id: None,
                target: cfg.target.clone(),
                mount_point: Some(cfg.mount_point.clone()),
                finder_path: Some(subpath.clone()),
                read_only: true,
                can_toggle_read_only: false,
                name: v.name.clone(),
                uuid: v.uuid.clone(),
                dev: v.dev_id.clone(),
                fs_type: v.fs_type.clone(),
                role: v.role.clone(),
                encrypted: false,
                locked: false,
                mount_subpath: subpath,
                capacity_bytes: v.capacity_bytes,
                free_bytes: v.free_bytes,
            }
        })
        .collect();
    coordinator.set_mounted_volumes(vol_statuses);
    coordinator.set_phase(SessionPhase::Mounted);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let mut session = MountSession {
        cfg: effective_fuse_cfg,
        vm: None,
        pool: None,
        target_disk: None,
        volumes: Vec::new(),
        fuse_handle: Some(Box::new(handle)),
        coordinator: Arc::clone(&coordinator),
        target_lock: Some(lock_guard),
        observer: opts.observer.clone(),
        ctrl_sock: Some(ctrl_sock),
        signal_task,
        stats_sync_task: None,
        idle_ram_task: None,
        idle_unmount_task: None,
        completed_report: Arc::new(Mutex::new(None)),
    };

    if let Some(ref obs) = opts.observer {
        let obs_bg = Arc::clone(obs);
        let coord_bg = Arc::clone(&coordinator);
        session.stats_sync_task = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(500));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if coord_bg.is_shutdown_requested() {
                    break;
                }
                obs_bg.on_status_changed(coord_bg.snapshot_status());
            }
        }));
    }

    if opts.install_signal_handlers && cfg.idle_timeout_secs > 0 {
        let coord_idle_unmount = Arc::clone(&coordinator);
        let reader_idle_unmount = stats_reader;
        let timeout_secs = cfg.idle_timeout_secs;
        session.idle_unmount_task = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            let mut last_ops = reader_idle_unmount
                .as_ref()
                .map(|r| r().ops_total)
                .unwrap_or(0);
            let mut last_activity = Instant::now();

            loop {
                ticker.tick().await;
                if coord_idle_unmount.is_shutdown_requested() {
                    break;
                }
                let cur_ops = reader_idle_unmount
                    .as_ref()
                    .map(|r| r().ops_total)
                    .unwrap_or(last_ops);
                if cur_ops != last_ops {
                    last_ops = cur_ops;
                    last_activity = Instant::now();
                } else if last_activity.elapsed() >= Duration::from_secs(timeout_secs) {
                    info!(
                        idle_timeout_secs = timeout_secs,
                        "原生只读模式空闲超时，触发自动安全卸载"
                    );
                    coord_idle_unmount.request_shutdown("空闲超时自动安全卸载");
                    break;
                }
            }
        }));
    }

    info!(
        target = %target_str,
        mount_point = %cfg.mount_point.display(),
        engine = "native",
        volumes = mounted_volumes.len(),
        snapshot = ?cfg.snapshot,
        "原生只读挂载完成（免虚拟机），等待退出信号或 anymacfs unmount 指令"
    );

    coordinator.wait_shutdown_requested().await;
    if let Some(ref obs) = opts.observer {
        obs.on_ro_session_closed();
    }
    session.graceful_shutdown().await?;
    drop(vfs);
    drop(ro_session);
    Ok(())
}

/// Full end-to-end mount lifecycle:
/// 1. Acquire cross-container `flock`, check `/proc/mounts` conflicts, heal stale FUSE mountpoints.
/// 2. Prepare Recovery DMG + OpenCore `boot.img`, bind `ctrl.sock`, install `SIGINT`/`SIGTERM`.
/// 3. Boot headless QEMU and wait for `anymacfs-agent` (`OP_AUTH` + `OP_PING`).
/// 4. `OP_LIST_DISKS` -> `select_target_disk` -> `unlock_locked_volumes` -> `mount_target_volumes`.
/// 5. Invoke `start_fuse(MountFuseContext)` to mount `/dev/fuse` at `cfg.mount_point`.
/// 6. Wait for `SIGINT` / `SIGTERM` / `ctrl.sock` `unmount` -> execute `graceful_shutdown()`.
#[allow(dead_code)]
pub async fn run_mount_flow<F, Fut, H>(
    cfg: &RuntimeConfig,
    start_fuse: F,
) -> Result<(), LifecycleError>
where
    F: FnOnce(MountFuseContext) -> Fut,
    Fut: std::future::Future<Output = Result<H, LifecycleError>>,
    H: FuseHandleLike + 'static,
{
    run_mount_flow_with_options(cfg, MountFlowOptions::default(), start_fuse).await
}

pub async fn run_mount_flow_with_options<F, Fut, H>(
    cfg: &RuntimeConfig,
    opts: MountFlowOptions,
    start_fuse: F,
) -> Result<(), LifecycleError>
where
    F: FnOnce(MountFuseContext) -> Fut,
    Fut: std::future::Future<Output = Result<H, LifecycleError>>,
    H: FuseHandleLike + 'static,
{
    let Some(ref target_str) = cfg.target else {
        return Err(LifecycleError::MissingTarget);
    };
    let target_path = PathBuf::from(target_str);
    if crate::classify_try_exists_result(target_path.try_exists())
        == crate::TargetExistence::NotFound
    {
        return Err(LifecycleError::TargetNotFound(target_path));
    }
    let detected_fmt = crate::disk::format::probe_image_format(&target_path)?;
    if !detected_fmt.supported {
        let reason = detected_fmt
            .unsupported_reason
            .unwrap_or_else(|| format!("不支持的镜像格式: {}", target_path.display()));
        return Err(LifecycleError::UnsupportedDiskFormat(reason));
    }
    let format_force_ro = detected_fmt.force_read_only;

    // M3 Safety Gates BEFORE starting QEMU or touching ctrl.sock:
    // 1) Cross-container advisory flock in `$CACHE_DIR/.locks/`
    // 2) Host `/proc/mounts` & `/proc/self/mountinfo` conflict rejection
    // 3) Stale `ENOTCONN` FUSE mountpoint self-healing
    let mut lock_guard = crate::disk::acquire_target_lock(
        &cfg.cache_dir,
        target_str,
        cfg.read_only,
        cfg.allow_shared_ro,
    )?;
    let conflict_report = crate::disk::inspect_host_mount_conflicts(
        target_str,
        cfg.read_only,
        cfg.allow_shared_ro,
    )?;
    if !conflict_report.conflicts.is_empty() {
        let should_unmount = if cfg.auto_unmount_host {
            true
        } else if conflict_report.can_auto_unmount && is_stdin_tty() {
            eprintln!("检测到目标磁盘 {} 的关联分区已在宿主机挂载:", target_str);
            for item in &conflict_report.conflicts {
                let mode = if item.read_only { "只读" } else { "读写" };
                eprintln!(
                    "  - {} -> {} ({}, {})",
                    item.source, item.mount_point, item.fstype, mode
                );
            }
            eprint!("是否自动安全卸载上述分区并继续挂载？[y/N]: ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        } else {
            false
        };

        if should_unmount {
            let unmounted_conflicts = crate::disk::resolve_host_mount_conflicts(
                target_str,
                cfg.read_only,
                cfg.allow_shared_ro,
            )?;
            for entry in &unmounted_conflicts {
                info!(
                    target = %target_str,
                    source = %entry.source,
                    mount_point = %entry.mount_point,
                    fstype = %entry.fstype,
                    "已按确认安全卸载宿主机冲突分区"
                );
            }
            lock_guard.attach_host_volume_locks(unmounted_conflicts);
        } else {
            crate::disk::check_host_mount_conflicts(
                target_str,
                cfg.read_only,
                cfg.allow_shared_ro,
            )
            .map_err(|err| {
                if conflict_report.can_auto_unmount {
                    crate::disk::DiskSafetyError::HostMountConflict {
                        target: target_str.clone(),
                        mount_point: conflict_report.conflicts[0].mount_point.clone(),
                        detail: format!(
                            "{err}（如确认安全卸载上述分区，可添加 --auto-unmount-host 参数重试）"
                        ),
                    }
                } else {
                    err
                }
            })?;
        }
    }
    crate::disk::cleanup_stale_fuse_mount(&cfg.mount_point)?;

    let expected_size = probe_expected_raw_target_size(&target_path);

    let coordinator = ShutdownCoordinator::new(cfg);
    if format_force_ro {
        coordinator.set_read_only(true);
    }
    if let Some(ref obs) = opts.observer {
        obs.on_coordinator(Arc::clone(&coordinator));
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let sock_path = ctrl_sock_path(cfg);
    let ctrl_sock = CtrlSockServer::bind(&sock_path, Arc::clone(&coordinator))?;
    let signal_task = if opts.install_signal_handlers {
        Some(spawn_signal_handlers(Arc::clone(&coordinator)))
    } else {
        None
    };

    let ver_dir = cfg.cache_dir.join(cfg.macos_version.as_str());
    let has_recovery_cache = ver_dir.join(anymacfs_dmg::RAW_OK_FILENAME).is_file()
        || ver_dir.join("BaseSystem.dmg").is_file();
    if has_recovery_cache {
        coordinator.set_stage("preparing_recovery", "已命中本地 Apple 原版驱动缓存...", 22);
    } else {
        coordinator.set_stage(
            "downloading_recovery",
            "正在从 Apple 官方获取原版驱动镜像（仅首次需要，约 850 MB）...",
            18,
        );
    }
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }
    let recovery = ensure_recovery_dmg(&cfg.cache_dir, cfg.macos_version).await?;

    coordinator.set_stage("preparing_boot_image", "正在准备启动引导镜像...", 32);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }
    let boot_img = ensure_boot_img(&BootImgOptions {
        cache_dir: cfg.cache_dir.clone(),
        opencore_dir: cfg.opencore_dir(),
        config_tmpl_path: None,
        model: Some(cfg.macos_version.default_model().to_string()),
        debug: cfg.debug,
    })?;

    let effective_fast_boot = cfg.fast_boot
        && (!cfg!(target_os = "windows") || crate::qemu::windows_fast_boot_enabled());
    let has_snapshot = if effective_fast_boot {
        crate::qemu::snapshot::list_snapshots(&cfg.cache_dir)
            .ok()
            .is_some_and(|snaps| snaps.iter().any(|s| s.complete_files))
    } else {
        false
    };
    if effective_fast_boot && has_snapshot {
        coordinator.set_stage(
            "restoring_snapshot",
            if cfg!(target_os = "windows") {
                "正在从极速快照热恢复存储引擎（约 2~5 秒）..."
            } else {
                "正在从极速快照热恢复存储引擎（约 1~2 秒）..."
            },
            52,
        );
    } else if effective_fast_boot {
        coordinator.set_stage(
            "building_snapshot",
            if cfg!(target_os = "windows") {
                "正在首次初始化极速启动快照（仅首次约 1~2 分钟，后续秒开）..."
            } else {
                "正在首次初始化 1 秒极速启动引擎（仅首次约 45 秒，后续插盘秒开）..."
            },
            48,
        );
    } else {
        coordinator.set_stage(
            "booting_vm",
            if cfg!(target_os = "windows") {
                "正在启动 macOS 存储引擎（首次约 1~2 分钟）..."
            } else {
                "正在冷启动 macOS 原版存储引擎..."
            },
            48,
        );
    }
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let (mut vm_opt, first_timeout) = if effective_fast_boot {
        let (vm, used_snapshot) = match QemuVm::launch_fast_boot(cfg, &recovery, &boot_img).await {
            Ok(res) => res,
            Err(e) => {
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                if let Some(task) = signal_task {
                    task.abort();
                }
                drop(ctrl_sock);
                drop(lock_guard);
                return Err(LifecycleError::from(e));
            }
        };
        let timeout = if used_snapshot {
            info!("FAST_BOOT=1 QMP 快照恢复完成，正在连接热插拔后 Agent");
            Duration::from_secs(30)
        } else if cfg!(target_os = "linux") {
            info!("FAST_BOOT=1 首次冷启动快照已保存并热插拔目标盘，正在重连 Agent");
            Duration::from_secs(30)
        } else {
            info!("虚拟机已冷启动，正在等待 macOS Recovery Agent 就绪");
            COLD_BOOT_RETRY_TIMEOUT
        };
        let freed = anymacfs_dmg::recovery::prune_redundant_recovery_dmg(
            &cfg.cache_dir,
            cfg.macos_version,
        );
        if freed > 0 {
            info!(
                freed_mib = freed / (1024 * 1024),
                freed_bytes = freed,
                "已清理冗余 BaseSystem.dmg / BaseSystem.chunklist 缓存"
            );
        }
        (Some(vm), timeout)
    } else {
        let vm = match QemuVm::launch(cfg, &recovery, &boot_img).await {
            Ok(vm) => vm,
            Err(e) => {
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                if let Some(task) = signal_task {
                    task.abort();
                }
                drop(ctrl_sock);
                drop(lock_guard);
                return Err(LifecycleError::from(e));
            }
        };
        (Some(vm), COLD_BOOT_RETRY_TIMEOUT)
    };
    if let Some(ref vm) = vm_opt {
        coordinator.set_network_info(vm.net_mode().label(), vm.net_mode().mtu());
        coordinator.set_disk_bus(vm.effective_target_bus().as_str());
    }
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let mut wait_res = {
        let vm = vm_opt.as_mut().expect("vm must exist");
        tokio::select! {
            res = vm.wait_for_agent(first_timeout) => Some(res),
            _ = coordinator.wait_shutdown_requested() => None,
        }
    };

    if !effective_fast_boot && !coordinator.is_shutdown_requested() {
        if let Some(Err(crate::qemu::QemuError::AgentRpc(RpcError::Timeout(ref reason)))) = wait_res {
            warn!(
                reason = %reason,
                "冷启动首轮等待 Agent 就绪超时 (110s)，清理旧 QEMU 实例并自动重试一次"
            );
            if let Some(mut old_vm) = vm_opt.take() {
                old_vm.shutdown(None).await;
                drop(old_vm);
            }

            if coordinator.is_shutdown_requested() {
                wait_res = None;
            } else {
                match QemuVm::launch(cfg, &recovery, &boot_img).await {
                    Ok(mut new_vm) => {
                        coordinator
                            .set_network_info(new_vm.net_mode().label(), new_vm.net_mode().mtu());
                        coordinator.set_disk_bus(new_vm.effective_target_bus().as_str());
                        if let Some(ref obs) = opts.observer {
                            obs.on_status_changed(coordinator.snapshot_status());
                        }
                        wait_res = tokio::select! {
                            res = new_vm.wait_for_agent(AGENT_READY_TIMEOUT) => Some(res),
                            _ = coordinator.wait_shutdown_requested() => None,
                        };
                        vm_opt = Some(new_vm);
                    }
                    Err(e) => {
                        coordinator.set_error(e.to_string());
                        if let Some(ref obs) = opts.observer {
                            obs.on_status_changed(coordinator.snapshot_status());
                        }
                        if let Some(task) = signal_task {
                            task.abort();
                        }
                        drop(ctrl_sock);
                        drop(lock_guard);
                        return Err(LifecycleError::from(e));
                    }
                }
            }
        }
    }

    let mut session = MountSession {
        cfg: cfg.clone(),
        vm: vm_opt,
        pool: None,
        target_disk: None,
        volumes: Vec::new(),
        fuse_handle: None,
        coordinator: Arc::clone(&coordinator),
        target_lock: Some(lock_guard),
        observer: opts.observer.clone(),
        ctrl_sock: Some(ctrl_sock),
        signal_task,
        stats_sync_task: None,
        idle_ram_task: None,
        idle_unmount_task: None,
        completed_report: Arc::new(Mutex::new(None)),
    };

    let (pool, ping) = match wait_res {
        Some(Ok((pool, ping))) => (Arc::new(pool), ping),
        Some(Err(err)) => {
            coordinator.set_error(err.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_status_changed(coordinator.snapshot_status());
            }
            let _ = session.graceful_shutdown().await;
            return Err(LifecycleError::from(err));
        }
        None => {
            let _ = session.graceful_shutdown().await;
            return Err(LifecycleError::Interrupted);
        }
    };

    if let Some(ref vm_ref) = session.vm {
        coordinator.set_network_info(vm_ref.net_mode().label(), ping.mtu);
        coordinator.set_agent_endpoint(vm_ref.agent_endpoint(), vm_ref.agent_token());
    }
    session.pool = Some(Arc::clone(&pool));
    coordinator.set_stage("discovering_volumes", "正在识别 Mac 分区与 APFS 容器...", 72);
    if let Some(ref obs) = opts.observer {
        obs.on_agent_pool_ready(Arc::clone(&pool));
        obs.on_status_changed(coordinator.snapshot_status());
    }

    let hotplug_deadline = if effective_fast_boot {
        Some(tokio::time::Instant::now() + Duration::from_secs(30))
    } else {
        None
    };

    let initial_slot = match session.vm.as_ref() {
        Some(vm) => vm.take_initial_attached_slot().await,
        None => None,
    };

    let selection = if let Some(slot) = initial_slot {
        let slot_serial = slot.serial_tag.clone();
        info!(
            serial = %slot_serial,
            bus = %slot.bus.as_str(),
            "FAST_BOOT 槽位热挂载完成，正在调用 probe_disk_slot 触发 guest 分区重探测"
        );
        let probe_req = ProbeDiskSlotRequest {
            serial_tag: slot_serial.clone(),
            clear_after_detach: false,
        };
        let probe_res = tokio::select! {
            res = pool.probe_disk_slot(&probe_req) => Some(res),
            _ = coordinator.wait_shutdown_requested() => None,
        };
        let probe_resp = match probe_res {
            Some(Ok(r)) => r,
            Some(Err(e)) => {
                let err = LifecycleError::Rpc(e);
                coordinator.set_error(err.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                let _ = session.graceful_shutdown().await;
                return Err(err);
            }
            None => {
                let _ = session.graceful_shutdown().await;
                return Err(LifecycleError::Interrupted);
            }
        };
        match selection_from_probe_response(probe_resp, &slot_serial, expected_size) {
            Ok(sel) => sel,
            Err(e) => {
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                let _ = session.graceful_shutdown().await;
                return Err(e);
            }
        }
    } else {
        loop {
            let disk_list = match pool.list_disks().await {
                Ok(d) => d,
                Err(e) => {
                    coordinator.set_error(e.to_string());
                    if let Some(ref obs) = opts.observer {
                        obs.on_status_changed(coordinator.snapshot_status());
                    }
                    let _ = session.graceful_shutdown().await;
                    return Err(LifecycleError::Rpc(e));
                }
            };

            match select_target_disk(&disk_list, expected_size) {
                Ok(sel) => break sel,
                Err(LifecycleError::TargetDiskNotFound { .. })
                    if hotplug_deadline
                        .map(|dl| {
                            tokio::time::Instant::now() < dl && !coordinator.is_shutdown_requested()
                        })
                        .unwrap_or(false) =>
                {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                        _ = coordinator.wait_shutdown_requested() => {
                            let _ = session.graceful_shutdown().await;
                            return Err(LifecycleError::Interrupted);
                        }
                    }
                }
                Err(e) => {
                    coordinator.set_error(e.to_string());
                    if let Some(ref obs) = opts.observer {
                        obs.on_status_changed(coordinator.snapshot_status());
                    }
                    let _ = session.graceful_shutdown().await;
                    return Err(e);
                }
            }
        }
    };
    let selection =
        await_all_apfs_containers_synthesized(&pool, selection, Duration::from_secs(5)).await;

    let locked_vols = collect_locked_target_volumes(&selection, cfg.volume.as_deref());
    let mut unlocked_via_web = false;
    if !locked_vols.is_empty() {
        coordinator.set_phase(SessionPhase::Locked);
        coordinator.set_stage(
            "waiting_unlock",
            "这块硬盘已加密，请输入密码解锁",
            80,
        );
        let locked_statuses: Vec<MountedVolumeStatus> = locked_vols
            .iter()
            .map(|v| MountedVolumeStatus {
                vol_id: 0,
                mount_id: None,
                target: cfg.target.clone(),
                mount_point: Some(cfg.mount_point.clone()),
                finder_path: None,
                read_only: cfg.read_only || cfg.snapshot.is_some() || format_force_ro,
                can_toggle_read_only: false,
                name: v.name.clone(),
                uuid: v.uuid.clone(),
                dev: v.dev_id.clone(),
                fs_type: v.fs_type.clone(),
                role: v.role.clone(),
                encrypted: v.encrypted,
                locked: v.locked,
                mount_subpath: "/".to_string(),
                capacity_bytes: v.capacity_bytes,
                free_bytes: v.free_bytes,
            })
            .collect();
        coordinator.set_mounted_volumes(locked_statuses);
        if let Some(ref obs) = opts.observer {
            obs.on_status_changed(coordinator.snapshot_status());
        }

        let has_inline_secret = cfg.key_file.is_some() || cfg.passphrase.is_some();
        if has_inline_secret {
            if let Err(e) = unlock_locked_volumes(
                &pool,
                &selection,
                cfg,
                &coordinator.cancel_tty_flag(),
            )
            .await
            {
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                let _ = session.graceful_shutdown().await;
                return Err(e);
            }
        } else if opts.wait_for_web_unlock {
            let unlock_notify = opts
                .unlock_notify
                .clone()
                .unwrap_or_else(|| Arc::new(Notify::new()));
            info!("检测到已锁定的 FileVault 加密卷，等待 WebUI / API (`POST /api/v1/unlock`) 解锁");
            loop {
                tokio::select! {
                    _ = unlock_notify.notified() => {
                        match pool.list_disks().await {
                            Ok(latest) => {
                                let still_locked = select_target_disk(&latest, expected_size)
                                    .map(|sel| !collect_locked_target_volumes(&sel, cfg.volume.as_deref()).is_empty())
                                    .unwrap_or(false);
                                if !still_locked {
                                    unlocked_via_web = true;
                                    break;
                                }
                            }
                            Err(e) => {
                                coordinator.set_error(e.to_string());
                                if let Some(ref obs) = opts.observer {
                                    obs.on_status_changed(coordinator.snapshot_status());
                                }
                                let _ = session.graceful_shutdown().await;
                                return Err(LifecycleError::Rpc(e));
                            }
                        }
                    }
                    _ = coordinator.wait_shutdown_requested() => {
                        let _ = session.graceful_shutdown().await;
                        return Err(LifecycleError::Interrupted);
                    }
                }
            }
        } else if is_stdin_tty() {
            if let Err(e) = unlock_locked_volumes(
                &pool,
                &selection,
                cfg,
                &coordinator.cancel_tty_flag(),
            )
            .await
            {
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                let _ = session.graceful_shutdown().await;
                return Err(e);
            }
        } else {
            let err = LifecycleError::PassphraseRequired {
                dev_id: locked_vols[0].dev_id.clone(),
            };
            coordinator.set_error(err.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_status_changed(coordinator.snapshot_status());
            }
            let _ = session.graceful_shutdown().await;
            return Err(err);
        }
    }

    // Skip the redundant second `OP_LIST_DISKS` RPC after inline/TTY FileVault unlock when not
    // mounting an APFS snapshot, since `mount_target_volumes` only uses `selection.disk.dev_id`.
    let selection = if should_refresh_disks_after_unlock(
        !locked_vols.is_empty(),
        cfg.snapshot.is_some(),
        unlocked_via_web,
    ) {
        match pool.list_disks().await {
            Ok(latest) => select_target_disk(&latest, expected_size).unwrap_or(selection),
            Err(_) => selection,
        }
    } else {
        selection
    };

    // Pre-heal any stale FUSE mountpoint concurrently while the guest mounts APFS/HFS+ volumes.
    coordinator.set_stage("mounting_volumes", "正在通过苹果原版驱动挂载数据卷...", 88);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }
    let pre_heal_mp = cfg.mount_point.clone();
    let pre_heal_task = tokio::task::spawn_blocking(move || {
        crate::fuse::heal_stale_mount(&pre_heal_mp)
    });

    let mounted_volumes = if let Some(ref snap_name) = cfg.snapshot {
        match mount_target_snapshot(&pool, &selection, snap_name, cfg).await {
            Ok(v) => v,
            Err(e) => {
                pre_heal_task.abort();
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                let _ = session.graceful_shutdown().await;
                return Err(e);
            }
        }
    } else {
        match mount_target_volumes(&pool, &selection.disk.dev_id, cfg).await {
            Ok(v) => v,
            Err(e) => {
                pre_heal_task.abort();
                coordinator.set_error(e.to_string());
                if let Some(ref obs) = opts.observer {
                    obs.on_status_changed(coordinator.snapshot_status());
                }
                let _ = session.graceful_shutdown().await;
                return Err(e);
            }
        }
    };

    match pre_heal_task.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            warn!(
                mount_point = %cfg.mount_point.display(),
                error = %e,
                "concurrent pre-mount stale-mount heal failed; start_fuse will retry"
            );
        }
        Err(e) => {
            warn!(
                mount_point = %cfg.mount_point.display(),
                error = %e,
                "concurrent pre-mount stale-mount heal task failed"
            );
        }
    }

    session.target_disk = Some(selection.disk.clone());
    session.volumes = mounted_volumes.clone();

    let effective_bus = session
        .vm
        .as_ref()
        .map(|vm| vm.effective_target_bus())
        .unwrap_or_else(|| cfg.disk_bus.resolve_effective());
    let fast_disk_bus = matches!(
        effective_bus,
        crate::config::DiskBus::VirtioBlk | crate::config::DiskBus::Nvme
    );

    let effective_ro = effective_cli_read_only(
        cfg.read_only,
        cfg.snapshot.is_some(),
        format_force_ro,
        &mounted_volumes,
    );
    let mut effective_fuse_cfg = cfg.clone();
    effective_fuse_cfg.read_only = effective_ro;
    coordinator.set_read_only(effective_ro);

    let initial_ro_vol_ids: std::collections::HashSet<u32> = if !effective_ro {
        mounted_volumes
            .iter()
            .filter(|v| {
                let matched_part = crate::resolve_guest_volume_partition_index(
                    &selection.disk.dev_id,
                    &selection.containers,
                    &v.dev_id,
                )
                .is_some_and(|idx| cfg.read_only_partitions.contains(&idx));
                matched_part || crate::volume_matches_ro_selector(v, &cfg.read_only_volumes)
            })
            .map(|v| v.vol_id)
            .collect()
    } else {
        std::collections::HashSet::new()
    };

    let fuse_ctx = MountFuseContext {
        cfg: effective_fuse_cfg,
        pool: Arc::clone(&pool),
        target_disk: selection.disk.clone(),
        volumes: mounted_volumes.clone(),
        initial_ro_vol_ids: initial_ro_vol_ids.clone(),
        shutting_down: coordinator.shutting_down_flag(),
        fast_disk_bus,
    };

    coordinator.set_stage("starting_fuse", "正在接入本地文件目录...", 95);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
    }
    let handle = match start_fuse(fuse_ctx).await {
        Ok(h) => h,
        Err(e) => {
            coordinator.set_error(e.to_string());
            if let Some(ref obs) = opts.observer {
                obs.on_status_changed(coordinator.snapshot_status());
            }
            let _ = session.graceful_shutdown().await;
            return Err(e);
        }
    };

    let stats_reader = handle.stats_reader();
    if let Some(ref reader) = stats_reader {
        coordinator.set_stats_provider(Arc::clone(reader));
    }
    let routed = handle.routed_subpaths();
    let vol_statuses: Vec<MountedVolumeStatus> = mounted_volumes
        .iter()
        .map(|v| {
            let subpath = routed
                .iter()
                .find(|(id, _)| *id == v.vol_id)
                .map(|(_, p)| p.clone())
                .unwrap_or_else(|| {
                    if mounted_volumes.len() == 1 {
                        "/".to_string()
                    } else {
                        format!("/{}", v.name)
                    }
                });
            let forced_ro = effective_ro
                || v.read_only
                || crate::is_read_only_volume_fs(&v.fs_type);
            let vol_ro = forced_ro || initial_ro_vol_ids.contains(&v.vol_id);
            MountedVolumeStatus {
                vol_id: v.vol_id,
                mount_id: None,
                target: cfg.target.clone(),
                mount_point: Some(cfg.mount_point.clone()),
                finder_path: Some(subpath.clone()),
                read_only: vol_ro,
                can_toggle_read_only: !forced_ro,
                name: v.name.clone(),
                uuid: v.uuid.clone(),
                dev: v.dev_id.clone(),
                fs_type: v.fs_type.clone(),
                role: v.role.clone(),
                encrypted: false,
                locked: false,
                mount_subpath: subpath,
                capacity_bytes: v.capacity_bytes,
                free_bytes: v.free_bytes,
            }
        })
        .collect();
    coordinator.set_mounted_volumes(vol_statuses);
    coordinator.set_phase(SessionPhase::Mounted);
    if let Some(ref obs) = opts.observer {
        obs.on_status_changed(coordinator.snapshot_status());
        let obs_bg = Arc::clone(obs);
        let coord_bg = Arc::clone(&coordinator);
        session.stats_sync_task = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(500));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if coord_bg.is_shutdown_requested() {
                    break;
                }
                obs_bg.on_status_changed(coord_bg.snapshot_status());
            }
        }));
    }

    let boxed_handle: Box<dyn FuseHandleLike> = Box::new(handle);
    session.fuse_handle = Some(boxed_handle);

    if opts.install_signal_handlers && cfg.idle_timeout_secs > 0 {
        let coord_idle_unmount = Arc::clone(&coordinator);
        let reader_idle_unmount = stats_reader.clone();
        let timeout_secs = cfg.idle_timeout_secs;
        session.idle_unmount_task = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            let mut last_ops = reader_idle_unmount
                .as_ref()
                .map(|r| r().ops_total)
                .unwrap_or(0);
            let mut last_activity = Instant::now();

            loop {
                ticker.tick().await;
                if coord_idle_unmount.is_shutdown_requested() {
                    break;
                }
                let cur_ops = reader_idle_unmount
                    .as_ref()
                    .map(|r| r().ops_total)
                    .unwrap_or(last_ops);
                if cur_ops != last_ops {
                    last_ops = cur_ops;
                    last_activity = Instant::now();
                } else if last_activity.elapsed() >= Duration::from_secs(timeout_secs) {
                    info!(
                        idle_timeout_secs = timeout_secs,
                        "CLI 模式空闲超时，触发自动安全卸载"
                    );
                    coord_idle_unmount.request_shutdown("空闲超时自动安全卸载");
                    break;
                }
            }
        }));
    }

    if let Some(qemu_pid) = session.vm.as_ref().and_then(|v| v.pid()) {
        let coord_idle = Arc::clone(&coordinator);
        let reader_idle = stats_reader.clone();
        let pageout_enabled = crate::qemu::idle_pageout_enabled();
        session.idle_ram_task = Some(tokio::spawn(async move {
            const IDLE_POLL: Duration = Duration::from_secs(5);
            const IDLE_COLD_SECS: Duration = Duration::from_secs(30);
            const IDLE_PAGEOUT_SECS: Duration = Duration::from_secs(120);

            let mut ticker = tokio::time::interval(IDLE_POLL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate first tick so we measure real idle duration after mount.
            ticker.tick().await;

            let mut last_ops = reader_idle
                .as_ref()
                .map(|r| r().ops_total)
                .unwrap_or(0);
            let mut last_activity = Instant::now();
            let mut cooled = false;
            let mut paged_out = false;

            loop {
                ticker.tick().await;
                if coord_idle.is_shutdown_requested() {
                    break;
                }
                let cur_ops = reader_idle
                    .as_ref()
                    .map(|r| r().ops_total)
                    .unwrap_or(last_ops);
                if cur_ops != last_ops {
                    last_ops = cur_ops;
                    last_activity = Instant::now();
                    cooled = false;
                    paged_out = false;
                    continue;
                }
                let idle_for = last_activity.elapsed();
                if !cooled && idle_for >= IDLE_COLD_SECS {
                    cooled = true;
                    match tokio::task::spawn_blocking(move || {
                        crate::qemu::advise_qemu_ram_vma(qemu_pid, false)
                    })
                    .await
                    {
                        Ok(Ok(bytes)) if bytes > 0 => {
                            debug!(
                                qemu_pid,
                                advised_mib = bytes / (1024 * 1024),
                                "FUSE 空闲 30s，已对 QEMU ram.bin 执行 MADV_COLD"
                            );
                        }
                        Ok(Err(e)) => {
                            debug!(qemu_pid, error = %e, "空闲 MADV_COLD 跳过");
                        }
                        _ => {}
                    }
                }
                if pageout_enabled && !paged_out && idle_for >= IDLE_PAGEOUT_SECS {
                    paged_out = true;
                    match tokio::task::spawn_blocking(move || {
                        crate::qemu::advise_qemu_ram_vma(qemu_pid, true)
                    })
                    .await
                    {
                        Ok(Ok(bytes)) if bytes > 0 => {
                            debug!(
                                qemu_pid,
                                advised_mib = bytes / (1024 * 1024),
                                "FUSE 空闲 120s，已对 QEMU ram.bin 执行 MADV_PAGEOUT"
                            );
                        }
                        Ok(Err(e)) => {
                            debug!(qemu_pid, error = %e, "空闲 MADV_PAGEOUT 跳过");
                        }
                        _ => {}
                    }
                }
            }
        }));
    }

    info!(
        target = %target_str,
        mount_point = %cfg.mount_point.display(),
        effective_bus = %effective_bus,
        fast_disk_bus,
        volumes = session.volumes.len(),
        "挂载完成，等待退出信号或 anymacfs unmount 指令"
    );

    coordinator.wait_shutdown_requested().await;
    session.graceful_shutdown().await?;
    Ok(())
}

// ============================================================================
// Unit Tests
// ============================================================================

/// Decides whether a post-unlock `OP_LIST_DISKS` refresh is needed before mounting.
///
/// Inline/TTY `unlock_locked_volumes` does not change `selection.disk.dev_id`, so standard
/// `mount_target_volumes` skips the extra RPC (`300-450 ms` saved). APFS snapshot mounts
/// (which inspect volume metadata) and `wait_for_web_unlock` paths retain the refresh.
fn should_refresh_disks_after_unlock(
    had_locked_volumes: bool,
    snapshot_requested: bool,
    unlocked_via_web: bool,
) -> bool {
    had_locked_volumes && (snapshot_requested || unlocked_via_web)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use anymacfs_dmg::MacOsVersion;
    use anymacfs_proto::control::{AuthRequest, AuthResponse, PingResponse};
    use anymacfs_proto::{read_frame, write_frame, FrameHeader, Opcode};
    use tokio::net::TcpListener;

    fn test_runtime_config(run_dir: PathBuf, mount_point: PathBuf) -> RuntimeConfig {
        RuntimeConfig {
            target: Some("/dev/sdb".to_string()),
            mount_point,
            macos_version: MacOsVersion::Sequoia,
            puid: 1000,
            pgid: 1000,
            ignore_permissions: true,
            engine: MountEngine::Auto,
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
            disk_bus: crate::config::DiskBus::Auto,
            recovery_bus: crate::config::RecoveryBus::VirtioBlk,
            fast_boot: false,
            cache_dir: run_dir.join("cache"),
            assets_dir: PathBuf::from("assets"),
            run_dir,
            debug: false,
            web_enable: false,
            web_port: 8080,
            web_bind: IpAddr::from([127, 0, 0, 1]),
            web_token: None,
            web_no_auth: false,
            web_no_open: false,
            agent_mtu: 9000,
            agent_port: 19999,
            allow_shared_ro: false,
            auto_unmount_host: false,
            daemon: false,
            probe_only: false,
        }
    }

    fn make_boot_img_disk() -> DiskInfo {
        DiskInfo {
            dev_id: "disk0".into(),
            media_name: "QEMU HARDDISK".into(),
            size_bytes: BOOT_IMG_EXACT_BYTES,
            sector_size: 512,
            protocol: "Virtual Interface".into(),
            removable: false,
            internal: true,
            ejectable: false,
            partitions: vec![], // EFI partition omitted by agent diskutil.rs
        }
    }

    fn make_base_system_disk() -> DiskInfo {
        DiskInfo {
            dev_id: "disk1".into(),
            media_name: "Apple read-only compressed (UDZO)".into(),
            size_bytes: 2_500_000_000,
            sector_size: 512,
            protocol: "Virtual Interface".into(),
            removable: false,
            internal: true,
            ejectable: false,
            partitions: vec![VolumeInfo {
                dev_id: "disk1s2".into(),
                name: "macOS Base System".into(),
                uuid: "BASE-UUID".into(),
                fs_type: "hfs".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: Some("/".into()),
                capacity_bytes: 2_500_000_000,
                free_bytes: 0,
            }],
        }
    }

    fn make_ram_disk() -> DiskInfo {
        DiskInfo {
            dev_id: "disk2".into(),
            media_name: "Disk Image".into(),
            size_bytes: 67_108_864,
            sector_size: 512,
            protocol: "Disk Image".into(),
            removable: false,
            internal: false,
            ejectable: true,
            partitions: vec![VolumeInfo {
                dev_id: "disk2s1".into(),
                name: "RAMScratch".into(),
                uuid: "RAM-UUID".into(),
                fs_type: "hfs".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: Some("/private/var/tmp/scratch".into()),
                capacity_bytes: 67_108_864,
                free_bytes: 32_000_000,
            }],
        }
    }

    #[test]
    fn select_target_disk_filters_boot_basesystem_ramdisk_and_matches_apfs() {
        let list = ListDisksResponse {
            disks: vec![
                make_boot_img_disk(),
                make_base_system_disk(),
                make_ram_disk(),
                DiskInfo {
                    dev_id: "disk3".into(),
                    media_name: "QEMU NVMe Ctrl".into(),
                    size_bytes: 1_073_741_824,
                    sector_size: 512,
                    protocol: "PCI-Express".into(),
                    removable: false,
                    internal: false,
                    ejectable: false,
                    partitions: vec![VolumeInfo {
                        dev_id: "disk3s2".into(),
                        name: "disk3s2".into(),
                        uuid: "".into(),
                        fs_type: "apfs_container_store".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 1_073_000_000,
                        free_bytes: 0,
                    }],
                },
            ],
            containers: vec![ApfsContainerInfo {
                container_dev: "disk4".into(),
                uuid: "CONT-1".into(),
                physical_store: "disk3s2".into(),
                capacity_bytes: 1_073_000_000,
                free_bytes: 800_000_000,
                volumes: vec![
                    VolumeInfo {
                        dev_id: "disk4s1".into(),
                        name: "Preboot".into(),
                        uuid: "PRE-1".into(),
                        fs_type: "apfs".into(),
                        role: "Preboot".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 1_073_000_000,
                        free_bytes: 800_000_000,
                    },
                    VolumeInfo {
                        dev_id: "disk4s2".into(),
                        name: "TestVault".into(),
                        uuid: "VOL-1".into(),
                        fs_type: "apfs".into(),
                        role: "Data".into(),
                        encrypted: true,
                        locked: true,
                        mount_point: None,
                        capacity_bytes: 1_073_000_000,
                        free_bytes: 800_000_000,
                    },
                ],
            }],
        };

        let sel = select_target_disk(&list, Some(1_073_741_824)).unwrap();
        assert_eq!(sel.disk.dev_id, "disk3");
        assert_eq!(sel.containers.len(), 1);
        assert_eq!(sel.containers[0].container_dev, "disk4");
        assert!(sel.hfs_volumes.is_empty());
    }

    #[test]
    fn select_target_disk_matches_hfs_and_rejects_corestorage_only() {
        let hfs_list = ListDisksResponse {
            disks: vec![
                make_boot_img_disk(),
                make_base_system_disk(),
                DiskInfo {
                    dev_id: "disk2".into(),
                    media_name: "QEMU HARDDISK".into(),
                    size_bytes: 536_870_912,
                    sector_size: 512,
                    protocol: "SATA".into(),
                    removable: false,
                    internal: false,
                    ejectable: false,
                    partitions: vec![VolumeInfo {
                        dev_id: "disk2s2".into(),
                        name: "TestHFS".into(),
                        uuid: "HFS-UUID".into(),
                        fs_type: "hfs".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 536_000_000,
                        free_bytes: 400_000_000,
                    }],
                },
            ],
            containers: vec![],
        };

        let sel = select_target_disk(&hfs_list, None).unwrap();
        assert_eq!(sel.disk.dev_id, "disk2");
        assert_eq!(sel.hfs_volumes.len(), 1);
        assert_eq!(sel.hfs_volumes[0].name, "TestHFS");

        let cs_list = ListDisksResponse {
            disks: vec![
                make_boot_img_disk(),
                make_base_system_disk(),
                DiskInfo {
                    dev_id: "disk2".into(),
                    media_name: "QEMU HARDDISK".into(),
                    size_bytes: 536_870_912,
                    sector_size: 512,
                    protocol: "SATA".into(),
                    removable: false,
                    internal: false,
                    ejectable: false,
                    partitions: vec![VolumeInfo {
                        dev_id: "disk2s2".into(),
                        name: "LegacyCS".into(),
                        uuid: "CS-UUID".into(),
                        fs_type: "corestorage".into(),
                        role: "None".into(),
                        encrypted: true,
                        locked: true,
                        mount_point: None,
                        capacity_bytes: 536_000_000,
                        free_bytes: 0,
                    }],
                },
            ],
            containers: vec![],
        };

        let err = select_target_disk(&cs_list, None).unwrap_err();
        assert!(matches!(err, LifecycleError::CoreStorageUnsupported));
    }

    #[test]
    fn select_target_disk_matches_optical_fs_case_insensitively() {
        for (fs, expected_fs) in [
            ("cd9660", "cd9660"),
            ("iso9660", "iso9660"),
            ("udf", "udf"),
            ("CD9660", "CD9660"),
            ("UDF", "UDF"),
        ] {
            let list = ListDisksResponse {
                disks: vec![
                    make_boot_img_disk(),
                    make_base_system_disk(),
                    DiskInfo {
                        dev_id: "disk2".into(),
                        media_name: "ANYMACFS-S00".into(),
                        size_bytes: 16 * 1024 * 1024,
                        sector_size: 2048,
                        protocol: "PCI-Express".into(),
                        removable: true,
                        internal: false,
                        ejectable: true,
                        partitions: vec![VolumeInfo {
                            dev_id: "disk2".into(),
                            name: "OpticalVol".into(),
                            uuid: String::new(),
                            fs_type: fs.into(),
                            role: "None".into(),
                            encrypted: false,
                            locked: false,
                            mount_point: None,
                            capacity_bytes: 16 * 1024 * 1024,
                            free_bytes: 0,
                        }],
                    },
                ],
                containers: vec![],
            };
            let sel = select_target_disk(&list, Some(16 * 1024 * 1024)).unwrap();
            assert_eq!(sel.disk.dev_id, "disk2");
            assert_eq!(sel.hfs_volumes.len(), 1);
            assert_eq!(sel.hfs_volumes[0].fs_type, expected_fs);
        }
    }

    #[test]
    fn selection_from_probe_response_handles_optical_missing_disk_and_corestorage() {
        let missing = selection_from_probe_response(ProbeDiskSlotResponse::default(), "ANYMACFS-S00", None)
            .unwrap_err();
        match missing {
            LifecycleError::TargetDiskNotFound { detail } => {
                assert!(detail.contains("ANYMACFS-S00"));
            }
            other => panic!("unexpected err: {other}"),
        }

        let cs = selection_from_probe_response(
            ProbeDiskSlotResponse {
                has_corestorage: true,
                ..Default::default()
            },
            "ANYMACFS-S00",
            None,
        )
        .unwrap_err();
        assert!(matches!(cs, LifecycleError::CoreStorageUnsupported));

        let optical = selection_from_probe_response(
            ProbeDiskSlotResponse {
                disk_id: Some("disk2".into()),
                reprobed: true,
                disk: Some(DiskInfo {
                    dev_id: "disk2".into(),
                    media_name: "ANYMACFS-S00".into(),
                    size_bytes: 16 * 1024 * 1024,
                    sector_size: 2048,
                    protocol: "PCI-Express".into(),
                    removable: true,
                    internal: false,
                    ejectable: true,
                    partitions: vec![VolumeInfo {
                        dev_id: "disk2".into(),
                        name: "TestISO".into(),
                        uuid: String::new(),
                        fs_type: "cd9660".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 16 * 1024 * 1024,
                        free_bytes: 0,
                    }],
                }),
                containers: vec![],
                hfs_volumes: vec![],
                has_corestorage: false,
            },
            "ANYMACFS-S00",
            Some(16 * 1024 * 1024),
        )
        .unwrap();
        assert_eq!(optical.disk.dev_id, "disk2");
        assert_eq!(optical.hfs_volumes.len(), 1);
        assert_eq!(optical.hfs_volumes[0].fs_type, "cd9660");
    }

    #[test]
    fn unsupported_disk_format_error_does_not_repeat_reason_or_qemu_prefix() {
        let reason = "检测到 VirtualBox VDI 镜像；请先转换";
        let err = LifecycleError::from(crate::qemu::QemuError::UnsupportedDiskFormat(
            reason.to_string(),
        ));
        assert!(matches!(err, LifecycleError::UnsupportedDiskFormat(_)));
        let rendered = format!("{:#}", anyhow::Error::from(err));
        assert_eq!(rendered, reason);
        assert_eq!(rendered.matches(reason).count(), 1);
        assert!(!rendered.contains("QEMU 虚拟机启动或运行失败"));
    }

    #[test]
    fn apfs_containers_fully_synthesized_checks_multi_store_disks() {
        let mk_store = |dev: &str| VolumeInfo {
            dev_id: dev.into(),
            name: dev.into(),
            uuid: "".into(),
            fs_type: "apfs_container_store".into(),
            role: "None".into(),
            encrypted: false,
            locked: false,
            mount_point: None,
            capacity_bytes: 100_000_000_000,
            free_bytes: 0,
        };
        let disk = DiskInfo {
            dev_id: "disk5".into(),
            media_name: "ANYMACFS-S00".into(),
            size_bytes: 512_000_000_000,
            sector_size: 512,
            protocol: "PCI-Express".into(),
            removable: false,
            internal: false,
            ejectable: false,
            partitions: vec![mk_store("disk5s3"), mk_store("disk5s4")],
        };
        let c1 = ApfsContainerInfo {
            container_dev: "disk6".into(),
            uuid: "C1".into(),
            physical_store: "disk5s3".into(),
            capacity_bytes: 100_000_000_000,
            free_bytes: 50_000_000_000,
            volumes: vec![VolumeInfo {
                dev_id: "disk6s1".into(),
                name: "Plain".into(),
                uuid: "V1".into(),
                fs_type: "apfs".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: None,
                capacity_bytes: 100_000_000_000,
                free_bytes: 50_000_000_000,
            }],
        };
        let c2 = ApfsContainerInfo {
            container_dev: "disk7".into(),
            uuid: "C2".into(),
            physical_store: "disk5s4".into(),
            capacity_bytes: 100_000_000_000,
            free_bytes: 50_000_000_000,
            volumes: vec![VolumeInfo {
                dev_id: "disk7s1".into(),
                name: "Vault".into(),
                uuid: "V2".into(),
                fs_type: "apfs".into(),
                role: "None".into(),
                encrypted: true,
                locked: true,
                mount_point: None,
                capacity_bytes: 100_000_000_000,
                free_bytes: 50_000_000_000,
            }],
        };

        let one = TargetDiskSelection {
            disk: disk.clone(),
            containers: vec![c1.clone()],
            hfs_volumes: vec![],
        };
        assert!(!apfs_containers_fully_synthesized(&one));

        let both = TargetDiskSelection {
            disk,
            containers: vec![c1, c2],
            hfs_volumes: vec![],
        };
        assert!(apfs_containers_fully_synthesized(&both));
    }

    #[test]
    fn keyfile_strips_single_trailing_newline_and_preserves_binary() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-lifecycle-keyfile")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let lf_path = dir.join("pass_lf.txt");
        fs::write(&lf_path, b"my-secret-pass\n").unwrap();
        let s1 = load_key_file_secret(&lf_path).unwrap();
        assert_eq!(s1.as_slice(), b"my-secret-pass");

        let crlf_path = dir.join("pass_crlf.txt");
        fs::write(&crlf_path, b"my-secret-pass\r\n").unwrap();
        let s2 = load_key_file_secret(&crlf_path).unwrap();
        assert_eq!(s2.as_slice(), b"my-secret-pass");

        // Second trailing newline must be preserved (strip only a single trailing newline).
        let dbl_path = dir.join("pass_dbl.txt");
        fs::write(&dbl_path, b"my-secret\n\n").unwrap();
        let s3 = load_key_file_secret(&dbl_path).unwrap();
        assert_eq!(s3.as_slice(), b"my-secret\n");

        // Invalid UTF-8 binary keyfile keeps trailing 0x0A byte intact.
        let bin_path = dir.join("pass.bin");
        fs::write(&bin_path, &[0xFF, 0xFE, 0x00, 0x0A]).unwrap();
        let s4 = load_key_file_secret(&bin_path).unwrap();
        assert_eq!(s4.as_slice(), &[0xFF, 0xFE, 0x00, 0x0A]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ctrl_socket_status_and_unmount_roundtrip() {
        let candidate_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/lc-cs")
            .join(format!("{}", std::process::id()));
        // Unix domain socket `sun_path` is limited to 108 bytes on Linux.
        let dir = if candidate_dir.join("ctrl.sock").as_os_str().len() < 96 {
            candidate_dir
        } else {
            PathBuf::from(format!(".tmp/lc-cs-{}", std::process::id()))
        };
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ctrl.sock");
        let cfg = test_runtime_config(dir.clone(), dir.join("mnt"));
        let coord = ShutdownCoordinator::new(&cfg);
        coord.set_network_info("tap+vhost-net", 9000);
        coord.set_mounted_volumes(vec![MountedVolumeStatus {
            vol_id: 1,
            mount_id: None,
            target: None,
            mount_point: None,
            finder_path: None,
            read_only: false,
            can_toggle_read_only: true,
            name: "TestPlain".into(),
            uuid: "UUID-1".into(),
            dev: "disk4s1".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            encrypted: false,
            locked: false,
            mount_subpath: "/".into(),
            capacity_bytes: 1_000_000,
            free_bytes: 500_000,
        }]);
        coord.set_phase(SessionPhase::Mounted);

        let mut srv = CtrlSockServer::bind(&sock, Arc::clone(&coord)).unwrap();

        let status = query_status_via_sock(&sock).await.unwrap();
        assert_eq!(status.phase, SessionPhase::Mounted);
        assert_eq!(status.mtu, 9000);
        assert_eq!(status.volumes.len(), 1);
        assert_eq!(status.volumes[0].name, "TestPlain");

        let coord_bg = Arc::clone(&coord);
        tokio::spawn(async move {
            coord_bg.wait_shutdown_requested().await;
            coord_bg
                .mark_shutdown_completed_async(CtrlUnmountResponse {
                    ok: true,
                    message: "安全弹出完成，可安全拔出硬盘".into(),
                    warnings: vec![],
                })
                .await;
        });

        let unmount_resp = trigger_unmount_via_sock(&sock, Some("/dev/sdb"), false)
            .await
            .unwrap();
        assert!(unmount_resp.ok);
        assert!(unmount_resp.message.contains("安全弹出完成"));

        srv.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mount_target_volumes_handles_success_and_filter_errors() {
        let token = [0x55u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let exp = token;
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    while let Ok((hdr, payload)) = read_frame(&mut rd).await {
                        match hdr.opcode {
                            Opcode::Auth => {
                                let req = AuthRequest::decode(&payload).unwrap();
                                assert_eq!(req.token, exp);
                                let body = anymacfs_proto::control::encode_json(&AuthResponse {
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
                                let body = anymacfs_proto::control::encode_json(&PingResponse {
                                    cpu_cores: 4,
                                    ram_bytes: 4096 * 1024 * 1024,
                                    mtu: 9000,
                                    sysctls: Default::default(),
                                    agent_version: "0.1.0".into(),
                                    kernel_release: "23.6.0".into(),
                                    en0_ip: Some("10.99.0.2".into()),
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
                            Opcode::MountVolumes => {
                                let req: MountVolumesRequest =
                                    anymacfs_proto::control::decode_json(&payload).unwrap();
                                if req.volume_filter.as_deref() == Some("MissingVol") {
                                    let rh = FrameHeader::error(
                                        Opcode::MountVolumes,
                                        hdr.request_id,
                                        WIRE_ENOENT,
                                    );
                                    write_frame(&mut wr, &rh, &[]).await.unwrap();
                                } else {
                                    let resp = anymacfs_proto::control::MountVolumesResponse {
                                        volumes: vec![MountedVolume {
                                            vol_id: 1,
                                            name: "VolAlpha".into(),
                                            uuid: "UUID-A".into(),
                                            fs_type: "apfs".into(),
                                            role: "Data".into(),
                                            dev_id: "disk3s1".into(),
                                            guest_mount_path: "/Volumes/anymacfs_mnt/vol_1".into(),
                                            capacity_bytes: 1_000_000,
                                            free_bytes: 900_000,
                                            block_size: 4096,
                                            read_only: req.read_only,
                                        }],
                                    };
                                    let body = anymacfs_proto::control::encode_json(&resp).unwrap();
                                    let rh = FrameHeader::response(
                                        Opcode::MountVolumes,
                                        hdr.request_id,
                                        body.len() as u32,
                                        0,
                                    );
                                    write_frame(&mut wr, &rh, &body).await.unwrap();
                                }
                            }
                            _ => {
                                let rh = FrameHeader::error(
                                    hdr.opcode,
                                    hdr.request_id,
                                    WIRE_ENOSYS,
                                );
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                        }
                        let _ = wr.flush().await;
                    }
                });
            }
        });

        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(3),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let mut cfg = test_runtime_config(PathBuf::from(".tmp/lc-mnt"), PathBuf::from(".tmp/mnt"));
        let vols = mount_target_volumes(&pool, "disk2", &cfg).await.unwrap();
        assert_eq!(vols.len(), 1);
        assert_eq!(vols[0].name, "VolAlpha");

        cfg.volume = Some("MissingVol".into());
        let err = mount_target_volumes(&pool, "disk2", &cfg).await.unwrap_err();
        assert!(matches!(err, LifecycleError::VolumeFilterNoMatch { .. }));
    }

    #[tokio::test]
    async fn graceful_shutdown_order_and_idempotency() {
        use std::sync::Mutex as StdMutex;

        struct MockFuse {
            events: Arc<StdMutex<Vec<&'static str>>>,
            shutting_down: Arc<AtomicBool>,
        }

        impl FuseHandleLike for MockFuse {
            fn set_shutting_down(&self, val: bool) {
                self.shutting_down.store(val, Ordering::SeqCst);
                self.events.lock().unwrap().push("fuse_set_shutting_down");
            }

            fn unmount(
                &mut self,
            ) -> Pin<Box<dyn std::future::Future<Output = Result<(), LifecycleError>> + Send + '_>>
            {
                Box::pin(async move {
                    self.events.lock().unwrap().push("fuse_unmount");
                    Ok(())
                })
            }
        }

        let events = Arc::new(StdMutex::new(Vec::<&'static str>::new()));
        let token = [0x77u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let events_srv = Arc::clone(&events);

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let exp = token;
                let ev = Arc::clone(&events_srv);
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    while let Ok((hdr, payload)) = read_frame(&mut rd).await {
                        match hdr.opcode {
                            Opcode::Auth => {
                                let req = AuthRequest::decode(&payload).unwrap();
                                assert_eq!(req.token, exp);
                                let body = anymacfs_proto::control::encode_json(&AuthResponse {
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
                                let body = anymacfs_proto::control::encode_json(&PingResponse {
                                    cpu_cores: 4,
                                    ram_bytes: 4096 * 1024 * 1024,
                                    mtu: 9000,
                                    sysctls: Default::default(),
                                    agent_version: "0.1.0".into(),
                                    kernel_release: "23.6.0".into(),
                                    en0_ip: Some("10.99.0.2".into()),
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
                            Opcode::SyncAll => {
                                ev.lock().unwrap().push("guest_sync_all");
                                let rh = FrameHeader::response(
                                    Opcode::SyncAll,
                                    hdr.request_id,
                                    0,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                            Opcode::UnmountAll => {
                                ev.lock().unwrap().push("guest_unmount_all");
                                let body = anymacfs_proto::control::encode_json(&UnmountAllResponse {
                                    unmounted_volumes: vec!["disk3s1".into()],
                                    eject_attempted: true,
                                    eject_succeeded: true,
                                    warnings: vec![],
                                })
                                .unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::UnmountAll,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::Shutdown => {
                                ev.lock().unwrap().push("guest_shutdown");
                                let rh = FrameHeader::response(
                                    Opcode::Shutdown,
                                    hdr.request_id,
                                    0,
                                    0,
                                );
                                let _ = write_frame(&mut wr, &rh, &[]).await;
                                break;
                            }
                            _ => {
                                let rh = FrameHeader::error(
                                    hdr.opcode,
                                    hdr.request_id,
                                    WIRE_ENOSYS,
                                );
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                        }
                        let _ = wr.flush().await;
                    }
                });
            }
        });

        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(3),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let dir = PathBuf::from(format!(".tmp/lc-gs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let cfg = test_runtime_config(dir.clone(), dir.join("mnt"));
        let coord = ShutdownCoordinator::new(&cfg);

        let mut session = MountSession {
            cfg,
            vm: None,
            pool: Some(Arc::new(pool)),
            target_disk: None,
            volumes: vec![MountedVolume {
                vol_id: 1,
                name: "TestPlain".into(),
                uuid: "U1".into(),
                fs_type: "apfs".into(),
                role: "Data".into(),
                dev_id: "disk3s1".into(),
                guest_mount_path: "/Volumes/anymacfs_mnt/vol_1".into(),
                capacity_bytes: 1_000_000,
                free_bytes: 500_000,
                block_size: 4096,
                read_only: false,
            }],
            fuse_handle: Some(Box::new(MockFuse {
                events: Arc::clone(&events),
                shutting_down: coord.shutting_down_flag(),
            })),
            coordinator: Arc::clone(&coord),
            target_lock: None,
            observer: None,
            ctrl_sock: None,
            signal_task: None,
            stats_sync_task: None,
            idle_ram_task: None,
            idle_unmount_task: None,
            completed_report: Arc::new(Mutex::new(None)),
        };

        let report1 = session.graceful_shutdown().await.unwrap();
        assert_eq!(report1.unmounted_volumes, vec!["disk3s1".to_string()]);
        assert!(report1.eject_succeeded);

        // Second call must be idempotent and NOT re-run any RPC/unmount step.
        let report2 = session.graceful_shutdown().await.unwrap();
        assert_eq!(report2.unmounted_volumes, vec!["disk3s1".to_string()]);

        let recorded = events.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "fuse_set_shutting_down",
                "guest_sync_all",
                "fuse_unmount",
                "guest_unmount_all",
                "guest_shutdown",
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unlock_locked_volumes_uses_keyfile_and_rejects_non_tty() {
        let token = [0x33u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let exp = token;
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    while let Ok((hdr, payload)) = read_frame(&mut rd).await {
                        match hdr.opcode {
                            Opcode::Auth => {
                                let req = AuthRequest::decode(&payload).unwrap();
                                assert_eq!(req.token, exp);
                                let body = anymacfs_proto::control::encode_json(&AuthResponse {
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
                                let body = anymacfs_proto::control::encode_json(&PingResponse {
                                    cpu_cores: 4,
                                    ram_bytes: 4096 * 1024 * 1024,
                                    mtu: 9000,
                                    sysctls: Default::default(),
                                    agent_version: "0.1.0".into(),
                                    kernel_release: "23.6.0".into(),
                                    en0_ip: Some("10.99.0.2".into()),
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
                            Opcode::UnlockVolume => {
                                let req = UnlockVolumeRequest::decode_binary(&payload).unwrap();
                                if req.passphrase == b"anymacfs-test-pass" {
                                    let body = anymacfs_proto::control::encode_json(
                                        &anymacfs_proto::control::UnlockVolumeResponse {
                                            dev_id: req.dev_id.clone(),
                                            unlocked: true,
                                            message: Some("unlocked".into()),
                                        },
                                    )
                                    .unwrap();
                                    let rh = FrameHeader::response(
                                        Opcode::UnlockVolume,
                                        hdr.request_id,
                                        body.len() as u32,
                                        0,
                                    );
                                    write_frame(&mut wr, &rh, &body).await.unwrap();
                                } else {
                                    let rh = FrameHeader::error(
                                        Opcode::UnlockVolume,
                                        hdr.request_id,
                                        WIRE_EACCES,
                                    );
                                    write_frame(&mut wr, &rh, &[]).await.unwrap();
                                }
                            }
                            _ => {
                                let rh = FrameHeader::error(
                                    hdr.opcode,
                                    hdr.request_id,
                                    WIRE_ENOSYS,
                                );
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                        }
                        let _ = wr.flush().await;
                    }
                });
            }
        });

        let (pool, _) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(3),
            Duration::from_millis(20),
            || Ok(()),
        )
        .await
        .unwrap();

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-lifecycle-unlock")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("fv.key");
        fs::write(&key_path, b"anymacfs-test-pass\n").unwrap();

        let selection = TargetDiskSelection {
            disk: DiskInfo {
                dev_id: "disk2".into(),
                media_name: "Test".into(),
                size_bytes: 1_073_741_824,
                sector_size: 512,
                protocol: "NVMe".into(),
                removable: false,
                internal: false,
                ejectable: false,
                partitions: vec![],
            },
            containers: vec![ApfsContainerInfo {
                container_dev: "disk3".into(),
                uuid: "C1".into(),
                physical_store: "disk2s2".into(),
                capacity_bytes: 1_000_000_000,
                free_bytes: 800_000_000,
                volumes: vec![VolumeInfo {
                    dev_id: "disk3s1".into(),
                    name: "TestVault".into(),
                    uuid: "V1".into(),
                    fs_type: "apfs".into(),
                    role: "Data".into(),
                    encrypted: true,
                    locked: true,
                    mount_point: None,
                    capacity_bytes: 1_000_000_000,
                    free_bytes: 800_000_000,
                }],
            }],
            hfs_volumes: vec![],
        };

        let mut cfg = test_runtime_config(dir.clone(), dir.join("mnt"));
        cfg.key_file = Some(key_path);
        unlock_locked_volumes(&pool, &selection, &cfg, &Arc::new(AtomicBool::new(false)))
            .await
            .unwrap();

        // Wrong passphrase must fail with UnlockAuthFailed.
        cfg.key_file = None;
        cfg.passphrase = Some(crate::config::SecretString::new("wrong-pass"));
        let err = unlock_locked_volumes(&pool, &selection, &cfg, &Arc::new(AtomicBool::new(false)))
            .await
            .unwrap_err();
        assert!(matches!(err, LifecycleError::UnlockAuthFailed { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unmount_fuse_mountpoint_and_unified_fallback_sequence() {
        use std::os::unix::process::ExitStatusExt;

        let dir = PathBuf::from(format!(".tmp/lc-unmount-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(unmount_fuse_mountpoint(&dir).await.is_ok());
        let _ = fs::remove_dir_all(&dir);

        let mut calls = Vec::new();
        let last_err = std::io::Error::from_raw_os_error(libc::EPERM);
        let res = run_unmount_fallback_with(
            Path::new("/tmp/dummy-mp"),
            &last_err,
            |bin, arg, _| {
                calls.push(format!("{bin} {arg}"));
                async move {
                    if bin == "fusermount" {
                        Ok(std::process::Output {
                            status: std::process::ExitStatus::from_raw(0),
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                        })
                    } else {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "missing",
                        ))
                    }
                }
            },
            |_| true,
        )
        .await;
        assert!(res.is_ok());
        assert_eq!(calls, vec!["fusermount3 -uz", "fusermount -uz"]);
    }

    #[test]
    fn select_target_apfs_volume_dev_id_skips_system_and_honors_filter() {
        let selection = TargetDiskSelection {
            disk: DiskInfo {
                dev_id: "disk2".into(),
                media_name: "Test APFS".into(),
                size_bytes: 10_000_000_000,
                sector_size: 512,
                protocol: "VirtIO".into(),
                removable: false,
                internal: true,
                ejectable: false,
                partitions: vec![],
            },
            containers: vec![ApfsContainerInfo {
                container_dev: "disk3".into(),
                uuid: "CONT-UUID".into(),
                physical_store: "disk2s2".into(),
                capacity_bytes: 9_000_000_000,
                free_bytes: 4_000_000_000,
                volumes: vec![
                    VolumeInfo {
                        dev_id: "disk3s1".into(),
                        name: "Preboot".into(),
                        uuid: "UUID-PREBOOT".into(),
                        fs_type: "apfs".into(),
                        role: "Preboot".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 9_000_000_000,
                        free_bytes: 4_000_000_000,
                    },
                    VolumeInfo {
                        dev_id: "disk3s2".into(),
                        name: "DataVol".into(),
                        uuid: "UUID-DATA".into(),
                        fs_type: "apfs".into(),
                        role: "Data".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 9_000_000_000,
                        free_bytes: 4_000_000_000,
                    },
                    VolumeInfo {
                        dev_id: "disk3s3".into(),
                        name: "SecondVol".into(),
                        uuid: "UUID-SECOND".into(),
                        fs_type: "apfs".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 9_000_000_000,
                        free_bytes: 4_000_000_000,
                    },
                ],
            }],
            hfs_volumes: vec![],
        };

        assert_eq!(
            select_target_apfs_volume_dev_id(&selection, None).unwrap(),
            "disk3s2"
        );
        assert_eq!(
            select_target_apfs_volume_dev_id(&selection, Some("SecondVol")).unwrap(),
            "disk3s3"
        );
        assert_eq!(
            select_target_apfs_volume_dev_id(&selection, Some("UUID-SECOND")).unwrap(),
            "disk3s3"
        );
        assert!(matches!(
            select_target_apfs_volume_dev_id(&selection, Some("NoSuchVol")),
            Err(LifecycleError::VolumeFilterNoMatch { .. })
        ));
    }

    #[test]
    fn shutdown_coordinator_forces_read_only_when_snapshot_set() {
        let dir = PathBuf::from(".tmp/lc-snap-coord");
        let mut cfg = test_runtime_config(dir.clone(), dir.join("mnt"));
        cfg.read_only = false;
        cfg.snapshot = Some("r3_snap_1".into());
        let coord = ShutdownCoordinator::new(&cfg);
        let st = coord.snapshot_status();
        assert!(st.read_only);
        assert_eq!(st.active_snapshot.as_deref(), Some("r3_snap_1"));
    }

    #[test]
    fn post_unlock_disk_refresh_skips_redundant_rpc_for_direct_unlock() {
        assert!(!should_refresh_disks_after_unlock(false, false, false));
        assert!(!should_refresh_disks_after_unlock(false, true, true));
        // Direct inline/TTY unlock without snapshot skips redundant list_disks RPC.
        assert!(!should_refresh_disks_after_unlock(true, false, false));
        // Snapshot mounts or web-unlock paths keep the refresh.
        assert!(should_refresh_disks_after_unlock(true, true, false));
        assert!(should_refresh_disks_after_unlock(true, false, true));
        assert!(should_refresh_disks_after_unlock(true, true, true));
    }

    fn make_mounted_volume(vol_id: u32, fs_type: &str, read_only: bool) -> MountedVolume {
        MountedVolume {
            vol_id,
            name: format!("vol{vol_id}"),
            uuid: format!("UUID-{vol_id}"),
            fs_type: fs_type.to_string(),
            role: "None".to_string(),
            dev_id: format!("disk2s{vol_id}"),
            guest_mount_path: format!("/Volumes/vol{vol_id}"),
            capacity_bytes: 1024,
            free_bytes: 512,
            block_size: 4096,
            read_only,
        }
    }

    #[test]
    fn effective_cli_read_only_inherits_format_and_volume_flags() {
        let rw = make_mounted_volume(1, "apfs", false);
        let ro = make_mounted_volume(2, "cd9660", true);

        assert!(!effective_cli_read_only(false, false, false, &[]));
        assert!(!effective_cli_read_only(false, false, false, std::slice::from_ref(&rw)));
        assert!(effective_cli_read_only(true, false, false, std::slice::from_ref(&rw)));
        assert!(effective_cli_read_only(false, true, false, std::slice::from_ref(&rw)));
        assert!(effective_cli_read_only(false, false, true, std::slice::from_ref(&rw)));
        assert!(effective_cli_read_only(false, false, false, std::slice::from_ref(&ro)));
        assert!(!effective_cli_read_only(false, false, false, &[ro.clone(), rw.clone()]));
        assert!(effective_cli_read_only(
            false,
            false,
            false,
            &[ro, make_mounted_volume(3, "udf", true)],
        ));
    }

    #[test]
    fn map_mount_rpc_error_distinguishes_corestorage_from_other_enotsup() {
        let cs_err = map_mount_rpc_error(RpcError::RemoteErrno {
            opcode: anymacfs_proto::Opcode::MountVolumes,
            errno: WIRE_ENOTSUP,
            message: Some("检测到 CoreStorage 卷，无法挂载".to_string()),
        });
        assert!(matches!(cs_err, LifecycleError::CoreStorageUnsupported));

        let ntfs_msg = "当前 macOS Recovery 环境缺少 mount_ntfs，暂不支持挂载 NTFS 分区";
        let ntfs_err = map_mount_rpc_error(RpcError::RemoteErrno {
            opcode: anymacfs_proto::Opcode::MountVolumes,
            errno: WIRE_ENOTSUP,
            message: Some(ntfs_msg.to_string()),
        });
        assert!(matches!(ntfs_err, LifecycleError::Unsupported(ref m) if m == ntfs_msg));
        assert_eq!(ntfs_err.to_string(), ntfs_msg);
        assert!(!ntfs_err.to_string().contains("CoreStorage"));

        let empty_enotsup = map_mount_rpc_error(RpcError::RemoteErrno {
            opcode: anymacfs_proto::Opcode::MountSnapshot,
            errno: WIRE_ENOTSUP,
            message: None,
        });
        assert!(matches!(empty_enotsup, LifecycleError::Rpc(_)));
        assert!(!empty_enotsup.to_string().contains("CoreStorage"));

        let other_errno = map_mount_rpc_error(RpcError::RemoteErrno {
            opcode: anymacfs_proto::Opcode::MountVolumes,
            errno: WIRE_EIO,
            message: Some("CoreStorage I/O error".to_string()),
        });
        assert!(matches!(other_errno, LifecycleError::Rpc(_)));
    }

    #[test]
    fn decide_engine_route_and_summarize_engines_work() {
        assert_eq!(
            decide_engine_route(MountEngine::Native, false),
            EffectiveEngineChoice::NativeOnly
        );
        assert_eq!(
            decide_engine_route(MountEngine::Native, true),
            EffectiveEngineChoice::NativeOnly
        );
        assert_eq!(
            decide_engine_route(MountEngine::Vm, false),
            EffectiveEngineChoice::VmOnly
        );
        assert_eq!(
            decide_engine_route(MountEngine::Vm, true),
            EffectiveEngineChoice::VmOnly
        );
        assert_eq!(
            decide_engine_route(MountEngine::Auto, true),
            EffectiveEngineChoice::AutoNativeThenVm
        );
        assert_eq!(
            decide_engine_route(MountEngine::Auto, false),
            EffectiveEngineChoice::VmOnly
        );

        let mk = |phase: SessionPhase, engine: Option<&str>| MountedDiskEntry {
            mount_id: "m-1".into(),
            canon_target: "/dev/null".into(),
            slot_serial: None,
            engine: engine.map(str::to_string),
            disk_bus: None,
            phase,
            target: "/dev/null".into(),
            display_name: "Test".into(),
            mount_point: PathBuf::from(".tmp/mnt"),
            finder_root: "/Test".into(),
            host_usage_hint: None,
            read_only: true,
            ignore_permissions: true,
            active_snapshot: None,
            locked_devices: Vec::new(),
            stage: None,
            stage_detail: None,
            stage_pct: None,
            volumes: Vec::new(),
            stats: IoStatsSnapshot::default(),
            error: None,
        };

        assert_eq!(summarize_engines(&[]), None);
        assert_eq!(summarize_engines(&[mk(SessionPhase::Mounted, Some("native"))]), Some("native".into()));
        assert_eq!(summarize_engines(&[mk(SessionPhase::Mounted, Some("vm"))]), Some("vm".into()));
        assert_eq!(
            summarize_engines(&[
                mk(SessionPhase::Mounted, Some("native")),
                mk(SessionPhase::Mounted, Some("vm")),
            ]),
            Some("mixed".into())
        );
        assert_eq!(
            summarize_engines(&[
                mk(SessionPhase::Mounted, Some("native")),
                mk(SessionPhase::Error, Some("vm")),
            ]),
            Some("native".into())
        );
    }
}
