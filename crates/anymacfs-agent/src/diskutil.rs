use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anymacfs_proto::control::{
    ApfsContainerInfo, DiskInfo, FsckCheckRequest, FsckCheckResponse, ListDisksResponse,
    MountVolumesRequest, MountVolumesResponse, MountedVolume, UnmountAllRequest,
    UnmountAllResponse, UnlockVolumeRequest, UnlockVolumeResponse, VolumeInfo,
};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

const DISKUTIL_BIN: &str = "/usr/sbin/diskutil";
const MOUNT_BIN: &str = "/sbin/mount";
const MOUNT_APFS_BIN: &str = "/sbin/mount_apfs";
const MOUNT_HFS_BIN: &str = "/sbin/mount_hfs";
const UMOUNT_BIN: &str = "/sbin/umount";
const FSCK_APFS_BIN: &str = "/sbin/fsck_apfs";
const FSCK_HFS_BIN: &str = "/sbin/fsck_hfs";
const MOUNT_BASE_DIR: &str = "/Volumes/anymacfs_mnt";

/// Darwin errno constants (always mapped cleanly before returning to wire/host).
#[allow(dead_code)]
pub mod darwin_errno {
    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EACCES: i32 = 13;
    pub const EBUSY: i32 = 16;
    pub const EINVAL: i32 = 22;
    pub const EROFS: i32 = 30;
    pub const ENOTSUP: i32 = 45;
    pub const ENOSYS: i32 = 78;
}

/// Structured error carrying a Darwin `errno` and a sanitized message (never containing secrets).
#[derive(Debug, Clone)]
pub struct DiskError {
    pub darwin_errno: i32,
    pub message: String,
}

impl DiskError {
    pub fn new(darwin_errno: i32, message: impl Into<String>) -> Self {
        Self {
            darwin_errno,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DiskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "errno {}: {}", self.darwin_errno, self.message)
    }
}

impl std::error::Error for DiskError {}

/// Active mounted volume metadata tracked by the agent for `fs_ops` and `unmount_all`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ActiveMount {
    pub vol_id: u32,
    pub disk_id: String,
    pub container_dev: Option<String>,
    pub dev_id: String,
    pub name: String,
    pub uuid: String,
    pub fs_type: String,
    pub role: String,
    pub mount_path: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Default)]
struct RegistryInner {
    next_vol_id: u32,
    mounts: Vec<ActiveMount>,
    by_vol_id: HashMap<u32, PathBuf>,
}

/// Thread-safe registry of currently mounted volumes managed by `anymacfs-agent`.
#[derive(Debug, Default)]
pub struct MountRegistry {
    inner: RwLock<RegistryInner>,
}

impl MountRegistry {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(RegistryInner {
                next_vol_id: 1,
                mounts: Vec::new(),
                by_vol_id: HashMap::new(),
            }),
        }
    }

    pub fn allocate_vol_id(&self) -> u32 {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        let id = guard.next_vol_id.max(1);
        guard.next_vol_id = id.saturating_add(1);
        id
    }

    pub fn register(&self, mount: ActiveMount) {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        guard
            .by_vol_id
            .insert(mount.vol_id, mount.mount_path.clone());
        guard.mounts.retain(|m| m.vol_id != mount.vol_id && m.dev_id != mount.dev_id);
        guard.mounts.push(mount);
    }

    #[allow(dead_code)]
    pub fn get_mount_path(&self, vol_id: u32) -> Option<PathBuf> {
        let guard = self.inner.read().expect("mount registry lock poisoned");
        guard.by_vol_id.get(&vol_id).cloned()
    }

    pub fn snapshot(&self) -> Vec<ActiveMount> {
        let guard = self.inner.read().expect("mount registry lock poisoned");
        guard.mounts.clone()
    }

    pub fn clear(&self) {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        guard.mounts.clear();
        guard.by_vol_id.clear();
    }
}

/// Normalize device identifier like `/dev/disk2`, `/dev/rdisk2`, `rdisk2s1` -> `disk2` / `disk2s1`.
pub fn normalize_dev_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_dev = trimmed.strip_prefix("/dev/").unwrap_or(trimmed);
    if let Some(rest) = no_dev.strip_prefix("rdisk") {
        format!("disk{rest}")
    } else {
        no_dev.to_string()
    }
}

/// Returns `true` if `dev_id` is `disk_id` itself or a partition slice of it (`disk2s1` belongs to `disk2`,
/// while `disk10s1` does NOT belong to `disk1`).
pub fn dev_belongs_to_disk(dev_id: &str, disk_id: &str) -> bool {
    let dev = normalize_dev_id(dev_id);
    let disk = normalize_dev_id(disk_id);
    if dev == disk {
        return true;
    }
    dev.strip_prefix(&disk)
        .is_some_and(|rest| rest.starts_with('s'))
}

/// Returns `true` if the APFS role is an internal macOS system role that should be skipped by default.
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

async fn run_cmd(program: &str, args: &[&str]) -> Result<std::process::Output, DiskError> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| DiskError::new(darwin_errno::EIO, format!("failed to spawn {program}: {e}")))
}

async fn run_diskutil_plist(args: &[&str]) -> Result<plist::Dictionary, DiskError> {
    let out = run_cmd(DISKUTIL_BIN, args).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(DiskError::new(
            darwin_errno::EIO,
            format!("diskutil {} failed ({:?}): {}", args.join(" "), out.status.code(), stderr),
        ));
    }
    parse_plist_dict(&out.stdout)
}

pub fn parse_plist_dict(xml_bytes: &[u8]) -> Result<plist::Dictionary, DiskError> {
    let val = plist::Value::from_reader(Cursor::new(xml_bytes)).map_err(|e| {
        DiskError::new(
            darwin_errno::EIO,
            format!("failed to parse diskutil plist XML: {e}"),
        )
    })?;
    val.into_dictionary().ok_or_else(|| {
        DiskError::new(
            darwin_errno::EIO,
            "diskutil plist root is not a dictionary",
        )
    })
}

fn dict_str(d: &plist::Dictionary, key: &str) -> Option<String> {
    d.get(key)
        .and_then(|v| v.as_string())
        .map(|s| s.to_string())
}

fn dict_u64(d: &plist::Dictionary, key: &str) -> Option<u64> {
    d.get(key).and_then(|v| {
        v.as_unsigned_integer()
            .or_else(|| v.as_signed_integer().and_then(|i| u64::try_from(i).ok()))
    })
}

fn dict_u32(d: &plist::Dictionary, key: &str) -> Option<u32> {
    dict_u64(d, key).and_then(|v| u32::try_from(v).ok())
}

fn dict_bool(d: &plist::Dictionary, key: &str) -> Option<bool> {
    d.get(key).and_then(|v| v.as_boolean())
}

fn dict_array<'a>(d: &'a plist::Dictionary, key: &str) -> Option<&'a [plist::Value]> {
    d.get(key).and_then(|v| v.as_array()).map(|v| v.as_slice())
}

#[derive(Debug, Default)]
struct DiskutilInfoSummary {
    media_name: Option<String>,
    size_bytes: Option<u64>,
    free_bytes: Option<u64>,
    sector_size: Option<u32>,
    protocol: Option<String>,
    removable: Option<bool>,
    internal: Option<bool>,
    ejectable: Option<bool>,
    volume_name: Option<String>,
    volume_uuid: Option<String>,
    mount_point: Option<String>,
    encrypted: Option<bool>,
    locked: Option<bool>,
}

fn parse_diskutil_info_dict(d: &plist::Dictionary) -> DiskutilInfoSummary {
    let size_bytes = dict_u64(d, "TotalSize")
        .or_else(|| dict_u64(d, "Size"))
        .or_else(|| dict_u64(d, "VolumeSize"));
    let free_bytes = dict_u64(d, "FreeSpace")
        .or_else(|| dict_u64(d, "APFSContainerFree"))
        .or_else(|| dict_u64(d, "AvailableSpace"));
    let removable = dict_bool(d, "RemovableMedia")
        .or_else(|| dict_bool(d, "Removable"))
        .or_else(|| dict_bool(d, "RemovableMediaOrExternalDevice"));
    let ejectable = dict_bool(d, "Ejectable").or_else(|| dict_bool(d, "EjectableOnly"));
    let mount_point = dict_str(d, "MountPoint").filter(|s| !s.is_empty());
    let encrypted = dict_bool(d, "Encrypted").or_else(|| dict_bool(d, "Encryption"));

    DiskutilInfoSummary {
        media_name: dict_str(d, "MediaName").or_else(|| dict_str(d, "IORegistryEntryName")),
        size_bytes,
        free_bytes,
        sector_size: dict_u32(d, "DeviceBlockSize"),
        protocol: dict_str(d, "BusProtocol"),
        removable,
        internal: dict_bool(d, "Internal"),
        ejectable,
        volume_name: dict_str(d, "VolumeName"),
        volume_uuid: dict_str(d, "VolumeUUID"),
        mount_point,
        encrypted,
        locked: dict_bool(d, "Locked"),
    }
}

async fn query_disk_info(dev_id: &str) -> Option<DiskutilInfoSummary> {
    match run_diskutil_plist(&["info", "-plist", dev_id]).await {
        Ok(dict) => Some(parse_diskutil_info_dict(&dict)),
        Err(e) => {
            debug!("diskutil info -plist {} failed: {}", dev_id, e);
            None
        }
    }
}

#[derive(Debug, Default)]
pub struct ListEntryMeta {
    pub mount_point: Option<String>,
    pub size_bytes: Option<u64>,
    pub volume_name: Option<String>,
    pub volume_uuid: Option<String>,
}

/// Pure plist parser for `diskutil apfs list -plist` output.
pub fn parse_apfs_list_dict(
    dict: &plist::Dictionary,
    apfs_vol_hints: &HashMap<String, ListEntryMeta>,
) -> Vec<ApfsContainerInfo> {
    let mut containers = Vec::new();
    let Some(arr) = dict_array(dict, "Containers") else {
        return containers;
    };

    for item in arr {
        let Some(cd) = item.as_dictionary() else {
            continue;
        };
        let container_dev = dict_str(cd, "ContainerReference").unwrap_or_default();
        let uuid = dict_str(cd, "APFSContainerUUID").unwrap_or_default();
        let mut physical_store = dict_str(cd, "DesignatedPhysicalStore").unwrap_or_default();
        if physical_store.is_empty() {
            if let Some(stores) = dict_array(cd, "PhysicalStores") {
                physical_store = stores
                    .iter()
                    .filter_map(|s| s.as_dictionary())
                    .filter_map(|s| dict_str(s, "DeviceIdentifier"))
                    .collect::<Vec<_>>()
                    .join(",");
            }
        }
        let capacity_bytes = dict_u64(cd, "CapacityCeiling").unwrap_or(0);
        let free_bytes = dict_u64(cd, "CapacityFree").unwrap_or(0);

        let mut volumes = Vec::new();
        if let Some(vols) = dict_array(cd, "Volumes") {
            for v in vols {
                let Some(vd) = v.as_dictionary() else {
                    continue;
                };
                let dev_id = dict_str(vd, "DeviceIdentifier").unwrap_or_default();
                if dev_id.is_empty() {
                    continue;
                }
                let hint = apfs_vol_hints.get(&dev_id);
                let name = dict_str(vd, "Name")
                    .filter(|s| !s.is_empty())
                    .or_else(|| hint.and_then(|h| h.volume_name.clone()))
                    .unwrap_or_else(|| dev_id.clone());
                let vol_uuid = dict_str(vd, "APFSVolumeUUID")
                    .or_else(|| hint.and_then(|h| h.volume_uuid.clone()))
                    .unwrap_or_default();

                let roles_vec: Vec<String> = dict_array(vd, "Roles")
                    .map(|r| {
                        r.iter()
                            .filter_map(|rv| rv.as_string())
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let role = if roles_vec.is_empty() {
                    "None".to_string()
                } else {
                    roles_vec.join(",")
                };

                let encrypted = dict_bool(vd, "Encryption")
                    .or_else(|| dict_bool(vd, "FileVault"))
                    .unwrap_or(false);
                let locked = dict_bool(vd, "Locked").unwrap_or(false);
                let mount_point = dict_str(vd, "MountPoint")
                    .filter(|s| !s.is_empty())
                    .or_else(|| hint.and_then(|h| h.mount_point.clone()));
                let vol_capacity = dict_u64(vd, "CapacityQuota")
                    .filter(|&c| c > 0)
                    .or_else(|| hint.and_then(|h| h.size_bytes))
                    .unwrap_or(capacity_bytes);

                volumes.push(VolumeInfo {
                    dev_id,
                    name,
                    uuid: vol_uuid,
                    fs_type: "apfs".to_string(),
                    role,
                    encrypted,
                    locked,
                    mount_point,
                    capacity_bytes: vol_capacity,
                    free_bytes,
                });
            }
        }

        containers.push(ApfsContainerInfo {
            container_dev,
            uuid,
            physical_store,
            capacity_bytes,
            free_bytes,
            volumes,
        });
    }

    containers
}

/// Pure parser for `diskutil cs list -plist` logical volumes.
pub fn parse_cs_list_dict(dict: &plist::Dictionary) -> Vec<VolumeInfo> {
    let mut out = Vec::new();
    let Some(lvgs) = dict_array(dict, "CoreStorageLogicalVolumeGroups") else {
        return out;
    };
    for lvg in lvgs {
        let Some(lvg_d) = lvg.as_dictionary() else {
            continue;
        };
        let Some(lvfs) = dict_array(lvg_d, "CoreStorageLogicalVolumeFamilies") else {
            continue;
        };
        for lvf in lvfs {
            let Some(lvf_d) = lvf.as_dictionary() else {
                continue;
            };
            let family_encrypted = dict_bool(lvf_d, "CoreStorageEncrypted")
                .or_else(|| {
                    dict_str(lvf_d, "CoreStorageEncryptionType")
                        .map(|s| !s.eq_ignore_ascii_case("None") && !s.is_empty())
                })
                .unwrap_or(false);
            let Some(lvs) = dict_array(lvf_d, "CoreStorageLogicalVolumes") else {
                continue;
            };
            for lv in lvs {
                let Some(lv_d) = lv.as_dictionary() else {
                    continue;
                };
                let dev_id = dict_str(lv_d, "DeviceIdentifier").unwrap_or_default();
                let uuid = dict_str(lv_d, "CoreStorageUUID").unwrap_or_default();
                let name = dict_str(lv_d, "VolumeName").unwrap_or_else(|| {
                    if dev_id.is_empty() {
                        uuid.clone()
                    } else {
                        dev_id.clone()
                    }
                });
                let size = dict_u64(lv_d, "Size").unwrap_or(0);
                let locked = dict_bool(lv_d, "Locked")
                    .or_else(|| {
                        dict_str(lv_d, "CoreStorageEncryptionStatus")
                            .map(|s| s.eq_ignore_ascii_case("Locked"))
                    })
                    .unwrap_or(false);
                let mount_point = dict_str(lv_d, "MountPoint").filter(|s| !s.is_empty());

                out.push(VolumeInfo {
                    dev_id,
                    name,
                    uuid,
                    fs_type: "corestorage".to_string(),
                    role: "None".to_string(),
                    encrypted: family_encrypted,
                    locked,
                    mount_point,
                    capacity_bytes: size,
                    free_bytes: 0,
                });
            }
        }
    }
    out
}

/// Extracted raw entries from `diskutil list -plist` before async `diskutil info` enrichment.
#[derive(Debug, Default)]
pub struct ParsedDiskList {
    pub raw_disks: Vec<RawDiskEntry>,
    pub apfs_vol_hints: HashMap<String, ListEntryMeta>,
    pub has_corestorage: bool,
}

#[derive(Debug)]
pub struct RawDiskEntry {
    pub dev_id: String,
    pub size_bytes: u64,
    pub content: String,
    pub is_apfs_container_synth: bool,
    pub volume_name: Option<String>,
    pub volume_uuid: Option<String>,
    pub mount_point: Option<String>,
    pub partitions: Vec<RawPartitionEntry>,
}

#[derive(Debug)]
pub struct RawPartitionEntry {
    pub dev_id: String,
    pub content: String,
    pub size_bytes: u64,
    pub volume_name: Option<String>,
    pub volume_uuid: Option<String>,
    pub mount_point: Option<String>,
}

pub fn parse_diskutil_list_dict(dict: &plist::Dictionary) -> ParsedDiskList {
    let mut parsed = ParsedDiskList::default();
    let Some(all) = dict_array(dict, "AllDisksAndPartitions") else {
        return parsed;
    };

    for entry in all {
        let Some(d) = entry.as_dictionary() else {
            continue;
        };
        let dev_id = dict_str(d, "DeviceIdentifier").unwrap_or_default();
        if dev_id.is_empty() {
            continue;
        }
        let size_bytes = dict_u64(d, "Size").unwrap_or(0);
        let content = dict_str(d, "Content").unwrap_or_default();

        // Collect APFS synthesized volume hints (mount points, sizes) for merging with `diskutil apfs list`
        let is_apfs_container_synth = dict_array(d, "APFSVolumes").is_some()
            || content == "EF57347C-0000-11AA-AA11-00306543ECAC";
        if let Some(apfs_vols) = dict_array(d, "APFSVolumes") {
            for av in apfs_vols {
                if let Some(avd) = av.as_dictionary() {
                    if let Some(vdev) = dict_str(avd, "DeviceIdentifier") {
                        parsed.apfs_vol_hints.insert(
                            vdev,
                            ListEntryMeta {
                                mount_point: dict_str(avd, "MountPoint").filter(|s| !s.is_empty()),
                                size_bytes: dict_u64(avd, "Size"),
                                volume_name: dict_str(avd, "VolumeName").filter(|s| !s.is_empty()),
                                volume_uuid: dict_str(avd, "VolumeUUID").filter(|s| !s.is_empty()),
                            },
                        );
                    }
                }
            }
        }

        let mut partitions = Vec::new();
        if let Some(parts) = dict_array(d, "Partitions") {
            for p in parts {
                let Some(pd) = p.as_dictionary() else {
                    continue;
                };
                let pdev = dict_str(pd, "DeviceIdentifier").unwrap_or_default();
                if pdev.is_empty() {
                    continue;
                }
                let pcontent = dict_str(pd, "Content").unwrap_or_default();
                if pcontent == "Apple_CoreStorage" {
                    parsed.has_corestorage = true;
                }
                partitions.push(RawPartitionEntry {
                    dev_id: pdev,
                    content: pcontent,
                    size_bytes: dict_u64(pd, "Size").unwrap_or(0),
                    volume_name: dict_str(pd, "VolumeName").filter(|s| !s.is_empty()),
                    volume_uuid: dict_str(pd, "VolumeUUID").filter(|s| !s.is_empty()),
                    mount_point: dict_str(pd, "MountPoint").filter(|s| !s.is_empty()),
                });
            }
        }

        if content == "Apple_CoreStorage" {
            parsed.has_corestorage = true;
        }

        parsed.raw_disks.push(RawDiskEntry {
            dev_id,
            size_bytes,
            content,
            is_apfs_container_synth,
            volume_name: dict_str(d, "VolumeName").filter(|s| !s.is_empty()),
            volume_uuid: dict_str(d, "VolumeUUID").filter(|s| !s.is_empty()),
            mount_point: dict_str(d, "MountPoint").filter(|s| !s.is_empty()),
            partitions,
        });
    }

    parsed
}

fn classify_partition_fs(content: &str) -> Option<&'static str> {
    match content {
        "Apple_APFS" | "EF57347C-0000-11AA-AA11-00306543ECAC" => Some("apfs"),
        "Apple_HFS" | "Apple_HFSX" | "48465300-0000-11AA-AA11-00306543ECAC" => Some("hfs"),
        "Apple_CoreStorage" | "53746F72-6167-11AA-AA11-00306543ECAC" => Some("corestorage"),
        _ => None,
    }
}

/// Queries `diskutil info -plist` concurrently for a deduplicated list of devices (max 8 in-flight).
async fn query_disk_info_batch(dev_ids: Vec<String>) -> HashMap<String, DiskutilInfoSummary> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = dev_ids
        .into_iter()
        .filter(|d| !d.is_empty() && seen.insert(d.clone()))
        .collect();
    if unique.is_empty() {
        return HashMap::new();
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let mut set = tokio::task::JoinSet::new();
    for dev_id in unique {
        let permit_sem = Arc::clone(&sem);
        set.spawn(async move {
            let _permit = permit_sem.acquire_owned().await.ok();
            let info = query_disk_info(&dev_id).await;
            (dev_id, info)
        });
    }

    let mut out = HashMap::new();
    while let Some(res) = set.join_next().await {
        if let Ok((dev_id, Some(info))) = res {
            out.insert(dev_id, info);
        }
    }
    out
}

/// Enumerates all physical disks, HFS+/CoreStorage partitions, and APFS containers/volumes.
pub async fn list_disks() -> Result<ListDisksResponse, DiskError> {
    list_disks_filtered(None).await
}

/// Enumerates disks and volumes, optionally restricting per-disk `diskutil info` queries
/// to `target_disk_id` when called by `mount_volumes` to avoid probing unrelated virtual disks.
async fn list_disks_filtered(target_disk_id: Option<&str>) -> Result<ListDisksResponse, DiskError> {
    let (list_res, apfs_res) = tokio::join!(
        run_diskutil_plist(&["list", "-plist"]),
        run_diskutil_plist(&["apfs", "list", "-plist"]),
    );

    let list_dict = list_res?;
    let parsed_list = parse_diskutil_list_dict(&list_dict);

    let apfs_dict = match apfs_res {
        Ok(d) => Some(d),
        Err(e) => {
            debug!("diskutil apfs list -plist returned error (possibly no APFS): {e}");
            None
        }
    };

    let containers = apfs_dict
        .as_ref()
        .map(|d| parse_apfs_list_dict(d, &parsed_list.apfs_vol_hints))
        .unwrap_or_default();

    let container_devs: HashSet<&str> = containers
        .iter()
        .map(|c| c.container_dev.as_str())
        .collect();

    let mut devs_to_query = Vec::new();
    for raw in &parsed_list.raw_disks {
        if raw.is_apfs_container_synth && container_devs.contains(raw.dev_id.as_str()) {
            continue;
        }
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&raw.dev_id, target) {
                continue;
            }
        }
        devs_to_query.push(raw.dev_id.clone());
        for part in &raw.partitions {
            if classify_partition_fs(&part.content) == Some("hfs") {
                devs_to_query.push(part.dev_id.clone());
            }
        }
    }

    let (info_map, cs_volumes) = if parsed_list.has_corestorage {
        let cs_fut = async {
            match run_diskutil_plist(&["cs", "list", "-plist"]).await {
                Ok(d) => parse_cs_list_dict(&d),
                Err(e) => {
                    warn!("CoreStorage detected but diskutil cs list failed: {e}");
                    Vec::new()
                }
            }
        };
        tokio::join!(query_disk_info_batch(devs_to_query), cs_fut)
    } else {
        (query_disk_info_batch(devs_to_query).await, Vec::new())
    };

    let disks = assemble_disks(
        &parsed_list,
        &container_devs,
        &cs_volumes,
        &info_map,
        target_disk_id,
    );

    Ok(ListDisksResponse { disks, containers })
}

fn assemble_disks(
    parsed_list: &ParsedDiskList,
    container_devs: &HashSet<&str>,
    cs_volumes: &[VolumeInfo],
    info_map: &HashMap<String, DiskutilInfoSummary>,
    target_disk_id: Option<&str>,
) -> Vec<DiskInfo> {
    let mut disks = Vec::new();
    for raw in &parsed_list.raw_disks {
        // Skip synthesized APFS container virtual whole disks if already listed under `containers`.
        if raw.is_apfs_container_synth && container_devs.contains(raw.dev_id.as_str()) {
            continue;
        }
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&raw.dev_id, target) {
                continue;
            }
        }

        let info = info_map.get(&raw.dev_id);
        let media_name = info
            .and_then(|i| i.media_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw.dev_id.clone());
        let size_bytes = info
            .and_then(|i| i.size_bytes)
            .filter(|&s| s > 0)
            .unwrap_or(raw.size_bytes);
        let sector_size = info.and_then(|i| i.sector_size).unwrap_or(512);
        let protocol = info
            .and_then(|i| i.protocol.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".to_string());
        let removable = info.and_then(|i| i.removable).unwrap_or(false);
        let internal = info.and_then(|i| i.internal).unwrap_or(false);
        let ejectable = info.and_then(|i| i.ejectable).unwrap_or(false);

        let mut partitions = Vec::new();
        for part in &raw.partitions {
            let Some(fs_type) = classify_partition_fs(&part.content) else {
                continue;
            };

            if fs_type == "hfs" {
                let pinfo = info_map.get(&part.dev_id);
                let name = pinfo
                    .and_then(|i| i.volume_name.clone())
                    .or_else(|| part.volume_name.clone())
                    .unwrap_or_else(|| part.dev_id.clone());
                let uuid = pinfo
                    .and_then(|i| i.volume_uuid.clone())
                    .or_else(|| part.volume_uuid.clone())
                    .unwrap_or_default();
                let mount_point = pinfo
                    .and_then(|i| i.mount_point.clone())
                    .or_else(|| part.mount_point.clone());
                let cap = pinfo
                    .and_then(|i| i.size_bytes)
                    .filter(|&s| s > 0)
                    .unwrap_or(part.size_bytes);
                let free = pinfo.and_then(|i| i.free_bytes).unwrap_or(0);
                let encrypted = pinfo.and_then(|i| i.encrypted).unwrap_or(false);
                let locked = pinfo.and_then(|i| i.locked).unwrap_or(false);

                partitions.push(VolumeInfo {
                    dev_id: part.dev_id.clone(),
                    name,
                    uuid,
                    fs_type: "hfs".to_string(),
                    role: "None".to_string(),
                    encrypted,
                    locked,
                    mount_point,
                    capacity_bytes: cap,
                    free_bytes: free,
                });
            } else if fs_type == "corestorage" {
                // Attach matching CS logical volumes if known, otherwise raw partition placeholder.
                if cs_volumes.is_empty() {
                    partitions.push(VolumeInfo {
                        dev_id: part.dev_id.clone(),
                        name: part
                            .volume_name
                            .clone()
                            .unwrap_or_else(|| part.dev_id.clone()),
                        uuid: part.volume_uuid.clone().unwrap_or_default(),
                        fs_type: "corestorage".to_string(),
                        role: "None".to_string(),
                        encrypted: false,
                        locked: false,
                        mount_point: part.mount_point.clone(),
                        capacity_bytes: part.size_bytes,
                        free_bytes: 0,
                    });
                } else {
                    for csv in cs_volumes {
                        partitions.push(csv.clone());
                    }
                }
            } else {
                // Apple_APFS physical container store partition
                partitions.push(VolumeInfo {
                    dev_id: part.dev_id.clone(),
                    name: part
                        .volume_name
                        .clone()
                        .unwrap_or_else(|| part.dev_id.clone()),
                    uuid: part.volume_uuid.clone().unwrap_or_default(),
                    fs_type: "apfs_container_store".to_string(),
                    role: "None".to_string(),
                    encrypted: false,
                    locked: false,
                    mount_point: part.mount_point.clone(),
                    capacity_bytes: part.size_bytes,
                    free_bytes: 0,
                });
            }
        }

        // Handle unpartitioned whole-disk HFS+ volumes if any
        if raw.partitions.is_empty() && classify_partition_fs(&raw.content) == Some("hfs") {
            partitions.push(VolumeInfo {
                dev_id: raw.dev_id.clone(),
                name: info
                    .and_then(|i| i.volume_name.clone())
                    .or_else(|| raw.volume_name.clone())
                    .unwrap_or_else(|| raw.dev_id.clone()),
                uuid: info
                    .and_then(|i| i.volume_uuid.clone())
                    .or_else(|| raw.volume_uuid.clone())
                    .unwrap_or_default(),
                fs_type: "hfs".to_string(),
                role: "None".to_string(),
                encrypted: info.and_then(|i| i.encrypted).unwrap_or(false),
                locked: info.and_then(|i| i.locked).unwrap_or(false),
                mount_point: info
                    .and_then(|i| i.mount_point.clone())
                    .or_else(|| raw.mount_point.clone()),
                capacity_bytes: size_bytes,
                free_bytes: info.and_then(|i| i.free_bytes).unwrap_or(0),
            });
        }

        disks.push(DiskInfo {
            dev_id: raw.dev_id.clone(),
            media_name,
            size_bytes,
            sector_size,
            protocol,
            removable,
            internal,
            ejectable,
            partitions,
        });
    }

    disks
}

fn unlock_cmd_args<'a>(dev_id: &'a str, nomount: bool) -> Vec<&'a str> {
    if nomount {
        vec!["apfs", "unlockVolume", dev_id, "-nomount", "-stdinpassphrase"]
    } else {
        vec!["apfs", "unlockVolume", dev_id, "-stdinpassphrase"]
    }
}

fn should_retry_unlock_without_nomount(combined_output: &str) -> bool {
    let lower = combined_output.to_ascii_lowercase();
    lower.contains("-nomount")
        && (lower.contains("unrecognized")
            || lower.contains("unknown")
            || lower.contains("invalid")
            || lower.contains("usage:"))
}

/// Unlocks an encrypted APFS (or CoreStorage) volume by piping the passphrase directly to
/// `diskutil apfs unlockVolume <dev> -nomount -stdinpassphrase`. Never logs the passphrase
/// and zeroizes all copies immediately.
pub async fn unlock_volume(req: &UnlockVolumeRequest) -> Result<UnlockVolumeResponse, DiskError> {
    let dev_id = normalize_dev_id(&req.dev_id);
    if dev_id.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "dev_id must not be empty",
        ));
    }

    let mut pass_buf = Zeroizing::new(req.passphrase.clone());
    let args = unlock_cmd_args(&dev_id, true);
    let mut result = run_unlock_cmd(&args, &mut pass_buf).await;
    pass_buf.zeroize();

    if let Ok(ref out) = result {
        if !out.status.success() {
            let combined = format!(
                "{} {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if should_retry_unlock_without_nomount(&combined) {
                warn!(
                    "diskutil apfs unlockVolume -nomount unrecognized for {}; retrying without -nomount",
                    dev_id
                );
                let mut retry_pass = Zeroizing::new(req.passphrase.clone());
                let fallback_args = unlock_cmd_args(&dev_id, false);
                result = run_unlock_cmd(&fallback_args, &mut retry_pass).await;
                retry_pass.zeroize();
            }
        }
    }

    match result {
        Ok(out) if out.status.success() => {
            if let Some(info) = query_disk_info(&dev_id).await {
                debug!(
                    "post-unlock diskutil info {}: locked={:?}, mount_point={:?}",
                    dev_id, info.locked, info.mount_point
                );
            }
            info!("unlocked APFS volume {} (nomount)", dev_id);
            Ok(UnlockVolumeResponse {
                dev_id,
                unlocked: true,
                message: Some("unlocked".to_string()),
            })
        }
        Ok(out) => {
            let combined = format!(
                "{} {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let lower = combined.to_ascii_lowercase();

            if lower.contains("already unlocked") || lower.contains("not locked") {
                info!("volume {} is already unlocked", dev_id);
                return Ok(UnlockVolumeResponse {
                    dev_id,
                    unlocked: true,
                    message: Some("already unlocked".to_string()),
                });
            }

            if lower.contains("passphrase incorrect")
                || lower.contains("incorrect passphrase")
                || lower.contains("authentication error")
                || lower.contains("wrong password")
                || lower.contains("-69595")
                || lower.contains("unable to unlock")
            {
                warn!("passphrase rejected for volume {}", dev_id);
                return Err(DiskError::new(
                    darwin_errno::EACCES,
                    format!("passphrase rejected for {dev_id}"),
                ));
            }

            if lower.contains("unable to find")
                || lower.contains("not an apfs")
                || lower.contains("invalid")
            {
                return Err(DiskError::new(
                    darwin_errno::EINVAL,
                    format!("invalid or unknown APFS volume {dev_id}: {}", combined.trim()),
                ));
            }

            Err(DiskError::new(
                darwin_errno::EIO,
                format!("diskutil unlockVolume {dev_id} failed: {}", combined.trim()),
            ))
        }
        Err(e) => Err(e),
    }
}

async fn run_unlock_cmd(
    args: &[&str],
    passphrase: &mut Zeroizing<Vec<u8>>,
) -> Result<std::process::Output, DiskError> {
    let mut child = Command::new(DISKUTIL_BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            DiskError::new(
                darwin_errno::EIO,
                format!("failed to spawn diskutil unlockVolume: {e}"),
            )
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        let write_res = stdin.write_all(passphrase.as_slice()).await;
        passphrase.zeroize();
        let flush_res = stdin.flush().await;
        drop(stdin);
        if let Err(e) = write_res.and(flush_res) {
            let _ = child.kill().await;
            return Err(DiskError::new(
                darwin_errno::EIO,
                format!("failed writing passphrase to diskutil stdin: {e}"),
            ));
        }
    } else {
        passphrase.zeroize();
    }

    child.wait_with_output().await.map_err(|e| {
        DiskError::new(
            darwin_errno::EIO,
            format!("failed waiting for diskutil unlockVolume: {e}"),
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

#[derive(Debug, Clone)]
struct CandidateVolume {
    disk_id: String,
    container_dev: Option<String>,
    vol: VolumeInfo,
}

/// Mounts APFS and HFS+ volumes on `req.disk_id` applying `read_only` (`rdonly`),
/// `ignore_permissions` (`noowners`), system role filtering, and optional `volume_filter`.
pub async fn mount_volumes(
    registry: &MountRegistry,
    req: &MountVolumesRequest,
) -> Result<MountVolumesResponse, DiskError> {
    let disk_id = normalize_dev_id(&req.disk_id);
    if disk_id.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "disk_id must not be empty",
        ));
    }

    let list = list_disks_filtered(Some(&disk_id)).await?;
    let mut candidates: Vec<CandidateVolume> = Vec::new();
    let mut saw_corestorage = false;

    // 1. Collect APFS volumes belonging to `disk_id` (either `container_dev == disk_id`
    //    or `physical_store` is a slice of `disk_id`).
    for container in &list.containers {
        let store_matches = container
            .physical_store
            .split(',')
            .any(|s| !s.is_empty() && dev_belongs_to_disk(s, &disk_id));
        let matches_container =
            normalize_dev_id(&container.container_dev) == disk_id || store_matches;
        if !matches_container {
            continue;
        }
        for vol in &container.volumes {
            candidates.push(CandidateVolume {
                disk_id: disk_id.clone(),
                container_dev: Some(container.container_dev.clone()),
                vol: vol.clone(),
            });
        }
    }

    // 2. Collect HFS+ and CoreStorage volumes from physical disk partitions.
    for disk in &list.disks {
        if !dev_belongs_to_disk(&disk.dev_id, &disk_id) {
            continue;
        }
        for part in &disk.partitions {
            match part.fs_type.as_str() {
                "hfs" => candidates.push(CandidateVolume {
                    disk_id: disk.dev_id.clone(),
                    container_dev: None,
                    vol: part.clone(),
                }),
                "corestorage" => {
                    saw_corestorage = true;
                }
                _ => {}
            }
        }
    }

    if candidates.is_empty() && saw_corestorage {
        return Err(DiskError::new(
            darwin_errno::ENOTSUP,
            "CoreStorage volumes are not supported in this Recovery environment; convert to APFS or mount on macOS",
        ));
    }

    // Filter by `volume_filter` or default APFS system-role exclusion.
    let selected: Vec<CandidateVolume> = match req.volume_filter.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(filter) => {
            let exact: Vec<CandidateVolume> = candidates
                .into_iter()
                .filter(|c| volume_matches_filter(&c.vol, filter))
                .collect();
            if exact.is_empty() {
                return Err(DiskError::new(
                    darwin_errno::ENOENT,
                    format!("volume matching filter '{filter}' not found on {disk_id}"),
                ));
            }
            exact
        }
        None => {
            let filtered: Vec<CandidateVolume> = candidates
                .into_iter()
                .filter(|c| c.vol.fs_type != "apfs" || !is_system_apfs_role(&c.vol.role))
                .collect();
            if filtered.is_empty() {
                return Err(DiskError::new(
                    darwin_errno::ENOENT,
                    format!("no mountable APFS or HFS+ data volumes found on {disk_id}"),
                ));
            }
            filtered
        }
    };

    // Fail early if any selected encrypted volume is still locked.
    if let Some(locked) = selected.iter().find(|c| c.vol.locked) {
        return Err(DiskError::new(
            darwin_errno::EACCES,
            format!(
                "volume {} ({}) is locked; unlock with OP_UNLOCK_VOLUME first",
                locked.vol.dev_id, locked.vol.name
            ),
        ));
    }

    let mut mounted_out = Vec::with_capacity(selected.len());
    for cand in selected {
        let vol_id = registry.allocate_vol_id();
        let mount_path = PathBuf::from(format!("{MOUNT_BASE_DIR}/vol_{vol_id}"));

        // Check both the earlier `list_disks` snapshot and fresh `diskutil info` in case
        // `diskarbitrationd` auto-mounted the volume in the meantime.
        let fresh_info = query_disk_info(&cand.vol.dev_id).await;
        if fresh_info.as_ref().and_then(|i| i.locked) == Some(true) {
            return Err(DiskError::new(
                darwin_errno::EACCES,
                format!(
                    "volume {} ({}) is locked; unlock with OP_UNLOCK_VOLUME first",
                    cand.vol.dev_id, cand.vol.name
                ),
            ));
        }
        let fresh_mp = fresh_info.and_then(|i| i.mount_point);
        let pre_mp = fresh_mp.or_else(|| cand.vol.mount_point.clone());
        if let Some(existing_mp) = pre_mp {
            ensure_unmounted(&cand.vol.dev_id, &existing_mp, cand.vol.encrypted).await?;
            if cand.vol.encrypted {
                if let Some(post_unmount) = query_disk_info(&cand.vol.dev_id).await {
                    if post_unmount.locked == Some(true) {
                        return Err(DiskError::new(
                            darwin_errno::EACCES,
                            format!(
                                "encrypted volume {} ({}) became locked after unmounting pre-existing mount at {}; re-unlock with OP_UNLOCK_VOLUME",
                                cand.vol.dev_id, cand.vol.name, existing_mp
                            ),
                        ));
                    }
                }
            }
        }

        let mp_create = mount_path.clone();
        tokio::task::spawn_blocking(move || std::fs::create_dir_all(&mp_create))
            .await
            .map_err(|e| {
                DiskError::new(
                    darwin_errno::EIO,
                    format!("create_dir_all task panicked: {e}"),
                )
            })?
            .map_err(|e| {
                DiskError::new(
                    darwin_errno::EIO,
                    format!("failed to create mount directory {}: {e}", mount_path.display()),
                )
            })?;

        let actual_path = mount_single_volume(
            &cand.vol.dev_id,
            &cand.vol.fs_type,
            &mount_path,
            req.read_only,
            req.ignore_permissions,
        )
        .await?;

        let post_info = query_disk_info(&cand.vol.dev_id).await;
        let block_size = post_info
            .as_ref()
            .and_then(|i| i.sector_size)
            .filter(|&b| b > 0)
            .unwrap_or(4096);
        let capacity_bytes = post_info
            .as_ref()
            .and_then(|i| i.size_bytes)
            .filter(|&s| s > 0)
            .unwrap_or(cand.vol.capacity_bytes);
        let free_bytes = post_info
            .as_ref()
            .and_then(|i| i.free_bytes)
            .unwrap_or(cand.vol.free_bytes);

        registry.register(ActiveMount {
            vol_id,
            disk_id: cand.disk_id.clone(),
            container_dev: cand.container_dev.clone(),
            dev_id: cand.vol.dev_id.clone(),
            name: cand.vol.name.clone(),
            uuid: cand.vol.uuid.clone(),
            fs_type: cand.vol.fs_type.clone(),
            role: cand.vol.role.clone(),
            mount_path: actual_path.clone(),
            read_only: req.read_only,
        });

        mounted_out.push(MountedVolume {
            vol_id,
            name: cand.vol.name,
            uuid: cand.vol.uuid,
            fs_type: cand.vol.fs_type,
            role: cand.vol.role,
            dev_id: cand.vol.dev_id,
            guest_mount_path: actual_path.to_string_lossy().into_owned(),
            capacity_bytes,
            free_bytes,
            block_size,
            read_only: req.read_only,
        });
    }

    Ok(MountVolumesResponse {
        volumes: mounted_out,
    })
}

/// Actively unmounts a pre-existing mount (e.g. auto-mounted by `diskarbitrationd`)
/// with retries until `diskutil info` reports `MountPoint` is gone.
/// When `prefer_umount` is true (e.g. encrypted APFS volume), tries `/sbin/umount` before
/// `diskutil unmount` so macOS avoids unnecessarily re-locking the volume.
async fn ensure_unmounted(
    dev_id: &str,
    initial_mount_point: &str,
    prefer_umount: bool,
) -> Result<(), DiskError> {
    let mut current_mp = Some(initial_mount_point.to_string());
    let dev_node = format!("/dev/{}", normalize_dev_id(dev_id));

    for attempt in 1..=5 {
        debug!(
            "unmounting pre-existing mount of {} (attempt {}/5, mp={:?}, prefer_umount={})",
            dev_id, attempt, current_mp, prefer_umount
        );

        let mut unmounted_ok = false;
        if prefer_umount {
            if let Some(ref mp) = current_mp {
                if let Ok(uout) = run_cmd(UMOUNT_BIN, &[mp]).await {
                    unmounted_ok = uout.status.success();
                }
            }
        }

        if !unmounted_ok {
            let out = run_cmd(DISKUTIL_BIN, &["unmount", dev_id]).await?;
            if !out.status.success() {
                let fout = run_cmd(DISKUTIL_BIN, &["unmount", "force", dev_id]).await?;
                if !fout.status.success() {
                    if let Some(ref mp) = current_mp {
                        let _ = run_cmd(UMOUNT_BIN, &["-f", mp]).await;
                    }
                    let _ = run_cmd(UMOUNT_BIN, &["-f", &dev_node]).await;
                }
            }
        }

        match query_disk_info(dev_id).await {
            Some(info) => {
                if info.mount_point.is_none() {
                    info!("unmounted pre-existing mount of {}", dev_id);
                    return Ok(());
                }
                current_mp = info.mount_point;
            }
            None => {
                // `diskutil info` unavailable; check if the old mount point is no longer active.
                if let Some(ref mp) = current_mp {
                    let mp_path = PathBuf::from(mp);
                    let active = tokio::task::spawn_blocking(move || is_mount_point_active(&mp_path))
                        .await
                        .unwrap_or(false);
                    if !active {
                        return Ok(());
                    }
                }
            }
        }

        if attempt < 5 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    Err(DiskError::new(
        darwin_errno::EBUSY,
        format!(
            "failed to unmount pre-existing mount of {dev_id} (at {:?}) after 5 attempts",
            current_mp
        ),
    ))
}

#[inline]
pub fn is_resource_busy_output(stdout: &[u8], stderr: &[u8]) -> bool {
    let s1 = String::from_utf8_lossy(stdout);
    let s2 = String::from_utf8_lossy(stderr);
    let combined = format!("{s1} {s2}").to_ascii_lowercase();
    combined.contains("resource busy") || combined.contains("ebusy")
}

#[inline]
pub fn paths_have_different_dev(mount_meta: &std::fs::Metadata, parent_meta: &std::fs::Metadata) -> bool {
    mount_meta.dev() != parent_meta.dev()
}

pub fn is_mount_point_active(mount_path: &Path) -> bool {
    let Ok(mount_meta) = std::fs::metadata(mount_path) else {
        return false;
    };
    let Some(parent) = mount_path.parent() else {
        return false;
    };
    let Ok(parent_meta) = std::fs::metadata(parent) else {
        return false;
    };
    paths_have_different_dev(&mount_meta, &parent_meta)
}

async fn verify_mounted_path(dev_id: &str, expected_mount_path: &Path) -> Option<PathBuf> {
    let expected_owned = expected_mount_path.to_path_buf();
    let expected_active =
        tokio::task::spawn_blocking(move || is_mount_point_active(&expected_owned))
            .await
            .unwrap_or(false);
    if expected_active {
        return Some(expected_mount_path.to_path_buf());
    }

    if let Some(info) = query_disk_info(dev_id).await {
        if let Some(mp) = info.mount_point {
            let mp_path = PathBuf::from(&mp);
            let mp_check = mp_path.clone();
            let active = tokio::task::spawn_blocking(move || is_mount_point_active(&mp_check))
                .await
                .unwrap_or(false);
            if active {
                return Some(mp_path);
            }
        }
    }

    None
}

async fn run_cmd_retry_busy(program: &str, args: &[&str]) -> Result<std::process::Output, DiskError> {
    for attempt in 1..=3 {
        let out = run_cmd(program, args).await?;
        if out.status.success() || !is_resource_busy_output(&out.stdout, &out.stderr) || attempt == 3
        {
            return Ok(out);
        }
        warn!(
            "{} {} returned Resource busy (attempt {}/3); retrying in 250ms",
            program,
            args.join(" "),
            attempt
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    unreachable!("loop returns on attempt == 3")
}

async fn mount_single_volume(
    dev_id: &str,
    fs_type: &str,
    mount_path: &Path,
    read_only: bool,
    ignore_permissions: bool,
) -> Result<PathBuf, DiskError> {
    let dev_node = format!("/dev/{}", normalize_dev_id(dev_id));
    let mnt_str = mount_path.to_string_lossy().into_owned();

    let mut opts = Vec::new();
    if read_only {
        opts.push("rdonly");
    }
    if ignore_permissions {
        opts.push("noowners");
    }
    let opt_str = opts.join(",");

    let fs = match fs_type {
        "hfs" => "hfs",
        _ => "apfs",
    };

    // Attempt 1: `/sbin/mount -t <fs> [-o rdonly,noowners] /dev/<dev> <mount_path>`
    let mut mount_args: Vec<&str> = vec!["-t", fs];
    if !opt_str.is_empty() {
        mount_args.push("-o");
        mount_args.push(&opt_str);
    }
    mount_args.push(&dev_node);
    mount_args.push(&mnt_str);

    if Path::new(MOUNT_BIN).exists() {
        let out = run_cmd_retry_busy(MOUNT_BIN, &mount_args).await?;
        if out.status.success() {
            if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
                info!(
                    "mounted {} ({}) via `mount -t {}` opts=[{}] at {}",
                    dev_node,
                    fs,
                    fs,
                    opt_str,
                    actual.display()
                );
                return Ok(actual);
            }
            warn!(
                "mount -t {} {} exited 0 but {} is not mounted; trying fallback",
                fs, dev_node, mnt_str
            );
        } else {
            warn!(
                "mount -t {} {} failed ({}): {}",
                fs,
                dev_node,
                opt_str,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    // Attempt 2: `/sbin/mount_apfs` or `/sbin/mount_hfs` directly
    let direct_bin = if fs == "hfs" {
        MOUNT_HFS_BIN
    } else {
        MOUNT_APFS_BIN
    };
    if Path::new(direct_bin).exists() {
        let mut direct_args: Vec<&str> = Vec::new();
        if !opt_str.is_empty() {
            direct_args.push("-o");
            direct_args.push(&opt_str);
        }
        direct_args.push(&dev_node);
        direct_args.push(&mnt_str);

        let out = run_cmd_retry_busy(direct_bin, &direct_args).await?;
        if out.status.success() {
            if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
                info!(
                    "mounted {} via {} opts=[{}] at {}",
                    dev_node,
                    direct_bin,
                    opt_str,
                    actual.display()
                );
                return Ok(actual);
            }
            warn!(
                "{} {} exited 0 but {} is not mounted; trying fallback",
                direct_bin, dev_node, mnt_str
            );
        } else {
            warn!(
                "{} {} failed ({}): {}",
                direct_bin,
                dev_node,
                opt_str,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    // Attempt 3: Fallback to `/usr/sbin/diskutil mount [readOnly] [-mountOptions noowners] -mountPoint <path> <dev>`
    let mut du_args: Vec<&str> = vec!["mount"];
    if read_only {
        du_args.push("readOnly");
    }
    if ignore_permissions {
        du_args.push("-mountOptions");
        du_args.push("noowners");
    }
    du_args.push("-mountPoint");
    du_args.push(&mnt_str);
    du_args.push(dev_id);

    let out = run_cmd_retry_busy(DISKUTIL_BIN, &du_args).await?;
    if out.status.success() {
        if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
            if actual != mount_path {
                warn!(
                    "diskutil mount -mountPoint {} mounted {} at {} instead",
                    mnt_str,
                    dev_id,
                    actual.display()
                );
            } else {
                info!(
                    "mounted {} via diskutil mount (read_only={}, noowners={}) at {}",
                    dev_id, read_only, ignore_permissions, mnt_str
                );
            }
            return Ok(actual);
        }
        warn!(
            "diskutil mount -mountPoint {} {} exited 0 as a no-op (not mounted); trying minimal diskutil mount",
            mnt_str, dev_id
        );
    } else {
        warn!(
            "diskutil mount -mountPoint {} {} failed: {}",
            mnt_str,
            dev_id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    // Attempt 4: Minimal `diskutil mount [readOnly] <dev>` (in case -mountOptions or -mountPoint
    // is unsupported in an older Recovery environment) and inspect resulting MountPoint.
    let mut min_args: Vec<&str> = vec!["mount"];
    if read_only {
        min_args.push("readOnly");
    }
    min_args.push(dev_id);

    let min_out = run_cmd_retry_busy(DISKUTIL_BIN, &min_args).await?;
    if min_out.status.success() {
        if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
            warn!(
                "mounted {} via fallback diskutil mount at {} (custom mountPoint/options unavailable)",
                dev_id,
                actual.display()
            );
            return Ok(actual);
        }
    }

    let err_msg = String::from_utf8_lossy(&min_out.stderr).trim().to_string();
    Err(DiskError::new(
        darwin_errno::EIO,
        format!("all mount strategies failed for {dev_id}: {err_msg}"),
    ))
}

/// Strictly unmounts all managed volumes, issues `libc::sync()`, runs `diskutil unmountDisk`
/// (mandatory exit 0), and performs best-effort `diskutil eject`.
pub async fn unmount_all(
    registry: &MountRegistry,
    req: &UnmountAllRequest,
) -> Result<UnmountAllResponse, DiskError> {
    let active = registry.snapshot();

    // Flush XNU unified buffer cache before unmounting.
    unsafe {
        libc::sync();
    }

    let mut unmounted_volumes = Vec::new();
    let mut warnings = Vec::new();
    let mut whole_disks: Vec<String> = Vec::new();
    let mut containers: Vec<String> = Vec::new();

    for m in &active {
        if !whole_disks.contains(&m.disk_id) {
            whole_disks.push(m.disk_id.clone());
        }
        if let Some(ref c) = m.container_dev {
            if !containers.contains(c) {
                containers.push(c.clone());
            }
        }

        let target = m.mount_path.to_string_lossy().into_owned();
        let mut ok = false;
        let out = run_cmd(DISKUTIL_BIN, &["unmount", &target]).await?;
        if out.status.success() {
            ok = true;
        } else if req.force {
            let force_out = run_cmd(DISKUTIL_BIN, &["unmount", "force", &target]).await?;
            if force_out.status.success() {
                ok = true;
            } else {
                let um_out = run_cmd(UMOUNT_BIN, &["-f", &target]).await?;
                if um_out.status.success() {
                    ok = true;
                }
            }
        }

        if ok {
            unmounted_volumes.push(m.dev_id.clone());
        } else {
            let msg = format!(
                "diskutil unmount {} returned non-zero: {}",
                m.dev_id,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            warn!("{}", msg);
            warnings.push(msg);
        }
    }

    // Mandatory `diskutil unmountDisk` on each involved container/physical disk.
    for c in &containers {
        let out = run_cmd(DISKUTIL_BIN, &["unmountDisk", c]).await?;
        if !out.status.success() && req.force {
            let fout = run_cmd(DISKUTIL_BIN, &["unmountDisk", "force", c]).await?;
            if !fout.status.success() {
                return Err(DiskError::new(
                    darwin_errno::EBUSY,
                    format!(
                        "diskutil unmountDisk force {c} failed: {}",
                        String::from_utf8_lossy(&fout.stderr).trim()
                    ),
                ));
            }
        } else if !out.status.success() {
            return Err(DiskError::new(
                darwin_errno::EBUSY,
                format!(
                    "diskutil unmountDisk {c} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
    }

    for disk in &whole_disks {
        let out = run_cmd(DISKUTIL_BIN, &["unmountDisk", disk]).await?;
        if !out.status.success() {
            if req.force {
                let fout = run_cmd(DISKUTIL_BIN, &["unmountDisk", "force", disk]).await?;
                if !fout.status.success() {
                    return Err(DiskError::new(
                        darwin_errno::EBUSY,
                        format!(
                            "diskutil unmountDisk force {disk} failed: {}",
                            String::from_utf8_lossy(&fout.stderr).trim()
                        ),
                    ));
                }
            } else {
                return Err(DiskError::new(
                    darwin_errno::EBUSY,
                    format!(
                        "diskutil unmountDisk {disk} failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                ));
            }
        }
    }

    // Best-effort `diskutil eject` after `unmountDisk` has succeeded.
    let mut eject_attempted = false;
    let mut eject_succeeded = false;
    if req.eject && !whole_disks.is_empty() {
        eject_attempted = true;
        let mut all_ejected = true;
        for disk in &whole_disks {
            let out = run_cmd(DISKUTIL_BIN, &["eject", disk]).await?;
            if !out.status.success() {
                all_ejected = false;
                let msg = format!(
                    "diskutil eject {disk} returned non-zero (best-effort on fixed/virtual bus): {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                warn!("{}", msg);
                warnings.push(msg);
            }
        }
        eject_succeeded = all_ejected;
    }

    // Final sync & clean registry
    unsafe {
        libc::sync();
    }
    registry.clear();

    Ok(UnmountAllResponse {
        unmounted_volumes,
        eject_attempted,
        eject_succeeded,
        warnings,
    })
}

/// Runs `/sbin/fsck_apfs -n [-l]` or `/sbin/fsck_hfs -n [-l]` and returns exit code + output.
pub async fn fsck_check(req: &FsckCheckRequest) -> Result<FsckCheckResponse, DiskError> {
    let dev = normalize_dev_id(&req.target_dev);
    if dev.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "target_dev must not be empty",
        ));
    }
    let dev_path = format!("/dev/{dev}");
    let fs_lower = req.fs_type.trim().to_ascii_lowercase();
    let bin = match fs_lower.as_str() {
        "apfs" | "" => FSCK_APFS_BIN,
        "hfs" | "hfs+" | "hfsx" => FSCK_HFS_BIN,
        other => {
            return Err(DiskError::new(
                darwin_errno::EINVAL,
                format!("unsupported fs_type for fsck_check: {other}"),
            ));
        }
    };

    let mut args = vec!["-n"];
    if req.live {
        args.push("-l");
    }
    args.push(&dev_path);

    let out = run_cmd(bin, &args).await?;
    let exit_code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, false) => format!("{}\n{}", stdout.trim_end(), stderr.trim_end()),
        (false, true) => stdout.trim_end().to_string(),
        (true, false) => stderr.trim_end().to_string(),
        (true, true) => String::new(),
    };

    Ok(FsckCheckResponse {
        exit_code,
        output: combined,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DISKUTIL_LIST_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>AllDisksAndPartitions</key>
    <array>
        <dict>
            <key>Content</key>
            <string>GUID_partition_scheme</string>
            <key>DeviceIdentifier</key>
            <string>disk2</string>
            <key>Partitions</key>
            <array>
                <dict>
                    <key>Content</key>
                    <string>EFI</string>
                    <key>DeviceIdentifier</key>
                    <string>disk2s1</string>
                    <key>Size</key>
                    <integer>209715200</integer>
                </dict>
                <dict>
                    <key>Content</key>
                    <string>Apple_APFS</string>
                    <key>DeviceIdentifier</key>
                    <string>disk2s2</string>
                    <key>Size</key>
                    <integer>10735304704</integer>
                </dict>
                <dict>
                    <key>Content</key>
                    <string>Apple_HFS</string>
                    <key>DeviceIdentifier</key>
                    <string>disk2s3</string>
                    <key>Size</key>
                    <integer>536870912</integer>
                    <key>VolumeName</key>
                    <string>OldHFS</string>
                    <key>VolumeUUID</key>
                    <string>AAAA-BBBB</string>
                </dict>
            </array>
            <key>Size</key>
            <integer>11481907200</integer>
        </dict>
        <dict>
            <key>APFSPhysicalStores</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key>
                    <string>disk2s2</string>
                </dict>
            </array>
            <key>APFSVolumes</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key>
                    <string>disk3s1</string>
                    <key>MountPoint</key>
                    <string>/Volumes/TestVault</string>
                    <key>Size</key>
                    <integer>10735304704</integer>
                    <key>VolumeName</key>
                    <string>TestVault</string>
                    <key>VolumeUUID</key>
                    <string>1111-2222</string>
                </dict>
            </array>
            <key>Content</key>
            <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
            <key>DeviceIdentifier</key>
            <string>disk3</string>
            <key>Size</key>
            <integer>10735304704</integer>
        </dict>
    </array>
</dict>
</plist>"#;

    const SAMPLE_APFS_LIST_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Containers</key>
    <array>
        <dict>
            <key>APFSContainerUUID</key>
            <string>CONT-UUID-1</string>
            <key>CapacityCeiling</key>
            <integer>10735304704</integer>
            <key>CapacityFree</key>
            <integer>8000000000</integer>
            <key>ContainerReference</key>
            <string>disk3</string>
            <key>DesignatedPhysicalStore</key>
            <string>disk2s2</string>
            <key>Volumes</key>
            <array>
                <dict>
                    <key>APFSVolumeUUID</key>
                    <string>1111-2222</string>
                    <key>DeviceIdentifier</key>
                    <string>disk3s1</string>
                    <key>Encryption</key>
                    <true/>
                    <key>Locked</key>
                    <false/>
                    <key>Name</key>
                    <string>TestVault</string>
                    <key>Roles</key>
                    <array>
                        <string>Data</string>
                    </array>
                </dict>
                <dict>
                    <key>APFSVolumeUUID</key>
                    <string>3333-4444</string>
                    <key>DeviceIdentifier</key>
                    <string>disk3s2</string>
                    <key>Encryption</key>
                    <false/>
                    <key>Locked</key>
                    <false/>
                    <key>Name</key>
                    <string>Preboot</string>
                    <key>Roles</key>
                    <array>
                        <string>Preboot</string>
                    </array>
                </dict>
            </array>
        </dict>
    </array>
</dict>
</plist>"#;

    #[test]
    fn parse_diskutil_and_apfs_plists() {
        let list_dict = parse_plist_dict(SAMPLE_DISKUTIL_LIST_PLIST).unwrap();
        let parsed_list = parse_diskutil_list_dict(&list_dict);
        assert_eq!(parsed_list.raw_disks.len(), 2);
        assert_eq!(parsed_list.raw_disks[0].dev_id, "disk2");
        assert_eq!(parsed_list.raw_disks[0].partitions.len(), 3);
        assert!(parsed_list.raw_disks[1].is_apfs_container_synth);
        assert_eq!(
            parsed_list.apfs_vol_hints["disk3s1"].mount_point.as_deref(),
            Some("/Volumes/TestVault")
        );

        let apfs_dict = parse_plist_dict(SAMPLE_APFS_LIST_PLIST).unwrap();
        let containers = parse_apfs_list_dict(&apfs_dict, &parsed_list.apfs_vol_hints);
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].container_dev, "disk3");
        assert_eq!(containers[0].physical_store, "disk2s2");
        assert_eq!(containers[0].volumes.len(), 2);

        let v0 = &containers[0].volumes[0];
        assert_eq!(v0.dev_id, "disk3s1");
        assert_eq!(v0.name, "TestVault");
        assert_eq!(v0.role, "Data");
        assert!(v0.encrypted);
        assert!(!v0.locked);
        assert_eq!(v0.mount_point.as_deref(), Some("/Volumes/TestVault"));
        assert!(!is_system_apfs_role(&v0.role));

        let v1 = &containers[0].volumes[1];
        assert_eq!(v1.role, "Preboot");
        assert!(is_system_apfs_role(&v1.role));
    }

    #[test]
    fn dev_matching_and_system_roles() {
        assert!(dev_belongs_to_disk("/dev/disk2s1", "disk2"));
        assert!(dev_belongs_to_disk("rdisk2s2", "/dev/disk2"));
        assert!(dev_belongs_to_disk("disk2", "disk2"));
        assert!(!dev_belongs_to_disk("disk10s1", "disk1"));
        assert!(!dev_belongs_to_disk("disk20", "disk2"));

        assert!(is_system_apfs_role("Preboot"));
        assert!(is_system_apfs_role("Recovery"));
        assert!(is_system_apfs_role("VM"));
        assert!(is_system_apfs_role("Update"));
        assert!(is_system_apfs_role("xART"));
        assert!(is_system_apfs_role("Hardware"));
        assert!(is_system_apfs_role("iSCPreboot"));
        assert!(is_system_apfs_role("System"));
        assert!(!is_system_apfs_role("None"));
        assert!(!is_system_apfs_role("Data"));
        assert!(!is_system_apfs_role("User"));
    }

    #[test]
    fn mount_point_active_and_resource_busy_checks() {
        // An ordinary subdirectory on the same filesystem shares st_dev with its parent.
        let pid = std::process::id();
        let base = std::path::PathBuf::from(format!(
            "/home/xxnuo/projects/anymacfs/.tmp/agent_mnt_test_{pid}"
        ));
        let sub = base.join("vol_1");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(!is_mount_point_active(&sub));
        assert!(!is_mount_point_active(&base.join("nonexistent")));
        let _ = std::fs::remove_dir_all(&base);

        // `paths_have_different_dev` directly compares st_dev of two metadata records.
        let root_meta = std::fs::metadata("/").unwrap();
        assert!(!paths_have_different_dev(&root_meta, &root_meta));

        assert!(is_resource_busy_output(b"", b"mount_hfs: Resource busy\n"));
        assert!(is_resource_busy_output(b"Volume failed: EBUSY", b""));
        assert!(!is_resource_busy_output(
            b"",
            b"mount_hfs: Operation not permitted"
        ));
    }

    #[test]
    fn unlock_args_and_nomount_fallback() {
        assert_eq!(
            unlock_cmd_args("disk3s1", true),
            vec!["apfs", "unlockVolume", "disk3s1", "-nomount", "-stdinpassphrase"]
        );
        assert_eq!(
            unlock_cmd_args("disk3s1", false),
            vec!["apfs", "unlockVolume", "disk3s1", "-stdinpassphrase"]
        );

        assert!(should_retry_unlock_without_nomount(
            "diskutil: unrecognized option -nomount"
        ));
        assert!(should_retry_unlock_without_nomount(
            "Usage: diskutil apfs unlockVolume ... unknown option -nomount"
        ));
        assert!(!should_retry_unlock_without_nomount(
            "Passphrase incorrect for disk3s1"
        ));
    }

    #[test]
    fn assemble_disks_preserves_order_and_filtering() {
        let list_dict = parse_plist_dict(SAMPLE_DISKUTIL_LIST_PLIST).unwrap();
        let parsed_list = parse_diskutil_list_dict(&list_dict);
        let apfs_dict = parse_plist_dict(SAMPLE_APFS_LIST_PLIST).unwrap();
        let containers = parse_apfs_list_dict(&apfs_dict, &parsed_list.apfs_vol_hints);
        let container_devs: HashSet<&str> = containers
            .iter()
            .map(|c| c.container_dev.as_str())
            .collect();

        let mut info_map = HashMap::new();
        info_map.insert(
            "disk2".to_string(),
            DiskutilInfoSummary {
                media_name: Some("QEMU HARDDISK".to_string()),
                protocol: Some("NVMe".to_string()),
                sector_size: Some(512),
                removable: Some(false),
                internal: Some(true),
                ejectable: Some(false),
                ..Default::default()
            },
        );
        info_map.insert(
            "disk2s3".to_string(),
            DiskutilInfoSummary {
                volume_name: Some("OldHFS".to_string()),
                free_bytes: Some(123_456),
                ..Default::default()
            },
        );

        let all = assemble_disks(&parsed_list, &container_devs, &[], &info_map, None);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].dev_id, "disk2");
        assert_eq!(all[0].media_name, "QEMU HARDDISK");
        assert_eq!(all[0].protocol, "NVMe");
        assert_eq!(all[0].partitions.len(), 2);
        assert_eq!(all[0].partitions[0].fs_type, "apfs_container_store");
        assert_eq!(all[0].partitions[1].fs_type, "hfs");
        assert_eq!(all[0].partitions[1].free_bytes, 123_456);

        let filtered = assemble_disks(&parsed_list, &container_devs, &[], &info_map, Some("disk9"));
        assert!(filtered.is_empty());
    }
}
