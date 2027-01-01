use std::collections::BTreeMap;
use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::frame::ProtoError;

#[inline]
pub fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtoError> {
    Ok(serde_json::to_vec(value)?)
}

#[inline]
pub fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtoError> {
    Ok(serde_json::from_slice(bytes)?)
}

/// TCP connection channel role negotiated during `OP_AUTH`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChannelRole {
    Ctrl = 0,
    Meta = 1,
    Read = 2,
    Write = 3,
    Shell = 4,
}

impl ChannelRole {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for ChannelRole {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Ctrl),
            1 => Ok(Self::Meta),
            2 => Ok(Self::Read),
            3 => Ok(Self::Write),
            4 => Ok(Self::Shell),
            other => Err(ProtoError::InvalidChannelRole(other)),
        }
    }
}

/// `OP_AUTH` request payload: 32-byte shared `AGENT_TOKEN` + 1-byte `ChannelRole`.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthRequest {
    pub token: [u8; 32],
    pub role: ChannelRole,
}

impl AuthRequest {
    pub const ENCODED_LEN: usize = 33;

    pub fn new(token: [u8; 32], role: ChannelRole) -> Self {
        Self { token, role }
    }

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut buf = [0u8; Self::ENCODED_LEN];
        buf[..32].copy_from_slice(&self.token);
        buf[32] = self.role.as_u8();
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() != Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload(
                "OP_AUTH payload must be exactly 33 bytes",
            ));
        }
        let mut token = [0u8; 32];
        token.copy_from_slice(&bytes[..32]);
        let role = ChannelRole::try_from(bytes[32])?;
        Ok(Self { token, role })
    }
}

impl Zeroize for AuthRequest {
    fn zeroize(&mut self) {
        self.token.zeroize();
    }
}

impl Drop for AuthRequest {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for AuthRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthRequest")
            .field("token", &"<redacted>")
            .field("role", &self.role)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthResponse {
    pub accepted: bool,
    pub role: ChannelRole,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PingResponse {
    pub cpu_cores: u32,
    pub ram_bytes: u64,
    pub mtu: u32,
    #[serde(default)]
    pub sysctls: BTreeMap<String, String>,
    pub agent_version: String,
    pub kernel_release: String,
    #[serde(default)]
    pub en0_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RescanDisksResponse {
    #[serde(default)]
    pub probed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListDisksResponse {
    pub disks: Vec<DiskInfo>,
    #[serde(default)]
    pub containers: Vec<ApfsContainerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiskInfo {
    pub dev_id: String,
    pub media_name: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub protocol: String,
    pub removable: bool,
    pub internal: bool,
    pub ejectable: bool,
    #[serde(default)]
    pub partitions: Vec<VolumeInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApfsContainerInfo {
    pub container_dev: String,
    pub uuid: String,
    pub physical_store: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    #[serde(default)]
    pub volumes: Vec<VolumeInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeInfo {
    pub dev_id: String,
    pub name: String,
    pub uuid: String,
    /// e.g., `"apfs"`, `"hfs"`, `"corestorage"`
    pub fs_type: String,
    /// e.g., `"None"`, `"Data"`, `"User"`, `"System"`, `"Preboot"`, `"Recovery"`, `"VM"`, `"Update"`
    pub role: String,
    pub encrypted: bool,
    pub locked: bool,
    #[serde(default)]
    pub mount_point: Option<String>,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
}

/// `OP_UNLOCK_VOLUME` request holding `dev_id` and secret passphrase bytes.
/// Secret buffer is automatically zeroized on drop and redacted in `Debug`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnlockVolumeRequest {
    pub dev_id: String,
    pub passphrase: Vec<u8>,
}

impl UnlockVolumeRequest {
    pub fn new(dev_id: impl Into<String>, passphrase: Vec<u8>) -> Self {
        Self {
            dev_id: dev_id.into(),
            passphrase,
        }
    }

    /// Compact binary encoding: `[dev_id_len: u16 LE][dev_id UTF-8][passphrase bytes]`.
    pub fn encode_binary(&self) -> Result<Vec<u8>, ProtoError> {
        let dev_bytes = self.dev_id.as_bytes();
        let dev_len = u16::try_from(dev_bytes.len())
            .map_err(|_| ProtoError::MalformedPayload("dev_id exceeds u16::MAX"))?;
        let mut out = Vec::with_capacity(2 + dev_bytes.len() + self.passphrase.len());
        out.extend_from_slice(&dev_len.to_le_bytes());
        out.extend_from_slice(dev_bytes);
        out.extend_from_slice(&self.passphrase);
        Ok(out)
    }

    pub fn decode_binary(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() < 2 {
            return Err(ProtoError::MalformedPayload(
                "OP_UNLOCK_VOLUME payload shorter than 2 bytes",
            ));
        }
        let dev_len = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        if bytes.len() < 2 + dev_len {
            return Err(ProtoError::MalformedPayload(
                "OP_UNLOCK_VOLUME dev_id truncated",
            ));
        }
        let dev_id = std::str::from_utf8(&bytes[2..2 + dev_len])
            .map_err(|_| ProtoError::InvalidUtf8)?
            .to_owned();
        let passphrase = bytes[2 + dev_len..].to_vec();
        Ok(Self { dev_id, passphrase })
    }
}

impl Zeroize for UnlockVolumeRequest {
    fn zeroize(&mut self) {
        self.passphrase.zeroize();
    }
}

impl Drop for UnlockVolumeRequest {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for UnlockVolumeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnlockVolumeRequest")
            .field("dev_id", &self.dev_id)
            .field("passphrase", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnlockVolumeResponse {
    pub dev_id: String,
    pub unlocked: bool,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountVolumesRequest {
    pub disk_id: String,
    pub read_only: bool,
    pub ignore_permissions: bool,
    #[serde(default)]
    pub volume_filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountVolumesResponse {
    pub volumes: Vec<MountedVolume>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountedVolume {
    pub vol_id: u32,
    pub name: String,
    pub uuid: String,
    pub fs_type: String,
    pub role: String,
    pub dev_id: String,
    pub guest_mount_path: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub block_size: u32,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnmountAllRequest {
    #[serde(default)]
    pub force: bool,
    #[serde(default = "default_true")]
    pub eject: bool,
}

impl Default for UnmountAllRequest {
    fn default() -> Self {
        Self {
            force: false,
            eject: true,
        }
    }
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct UnmountAllResponse {
    #[serde(default)]
    pub unmounted_volumes: Vec<String>,
    pub eject_attempted: bool,
    pub eject_succeeded: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsckCheckRequest {
    pub target_dev: String,
    pub fs_type: String,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub repair: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsckCheckResponse {
    pub exit_code: i32,
    pub output: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub clean: bool,
    #[serde(default)]
    pub repaired: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellPtyOpen {
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub cmd: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellResize {
    pub cols: u16,
    pub rows: u16,
}

impl ShellResize {
    pub const ENCODED_LEN: usize = 4;

    #[inline]
    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..2].copy_from_slice(&self.cols.to_le_bytes());
        out[2..4].copy_from_slice(&self.rows.to_le_bytes());
        out
    }

    #[inline]
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() != Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload(
                "OP_SHELL_RESIZE payload must be 4 bytes",
            ));
        }
        Ok(Self {
            cols: u16::from_le_bytes([bytes[0], bytes[1]]),
            rows: u16::from_le_bytes([bytes[2], bytes[3]]),
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellExit {
    pub code: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApfsSnapshotInfo {
    pub name: String,
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub xid: Option<u64>,
    #[serde(default)]
    pub purgeable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListSnapshotsRequest {
    pub dev_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ListSnapshotsResponse {
    pub dev_id: String,
    #[serde(default)]
    pub snapshots: Vec<ApfsSnapshotInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateSnapshotRequest {
    pub dev_id: String,
    pub snapshot_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateSnapshotResponse {
    pub dev_id: String,
    pub snapshot_name: String,
    pub created: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountSnapshotRequest {
    pub dev_id: String,
    pub snapshot_name: String,
    #[serde(default)]
    pub ignore_permissions: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PrepareSnapshotResponse {
    pub synced: bool,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProbeDiskSlotRequest {
    pub serial_tag: String,
    #[serde(default)]
    pub clear_after_detach: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProbeDiskSlotResponse {
    #[serde(default)]
    pub disk_id: Option<String>,
    #[serde(default)]
    pub reprobed: bool,
    #[serde(default)]
    pub disk: Option<DiskInfo>,
    #[serde(default)]
    pub containers: Vec<ApfsContainerInfo>,
    #[serde(default)]
    pub hfs_volumes: Vec<VolumeInfo>,
    #[serde(default)]
    pub has_corestorage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnmountDiskRequest {
    pub disk_id: String,
    #[serde(default)]
    pub vol_ids: Vec<u32>,
    #[serde(default)]
    pub force: bool,
    #[serde(default = "default_true")]
    pub eject: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SyncVolumesRequest {
    #[serde(default)]
    pub vol_ids: Vec<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_request_roundtrip_and_redaction() {
        let token = [0xAB; 32];
        let req = AuthRequest::new(token, ChannelRole::Meta);
        let debug_str = format!("{req:?}");
        assert!(debug_str.contains("<redacted>"));
        assert!(!debug_str.contains("171"));

        let raw = req.encode();
        let decoded = AuthRequest::decode(&raw).unwrap();
        assert_eq!(decoded, req);

        let mut bad = raw;
        bad[32] = 99;
        assert!(matches!(
            AuthRequest::decode(&bad),
            Err(ProtoError::InvalidChannelRole(99))
        ));
    }

    #[test]
    fn unlock_volume_binary_and_debug_redaction() {
        let req = UnlockVolumeRequest::new("disk2s1", b"super-secret-pass".to_vec());
        let dbg = format!("{req:?}");
        assert!(dbg.contains("disk2s1"));
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("super-secret"));

        let bin = req.encode_binary().unwrap();
        let decoded = UnlockVolumeRequest::decode_binary(&bin).unwrap();
        assert_eq!(decoded.dev_id, "disk2s1");
        assert_eq!(decoded.passphrase, b"super-secret-pass");
    }

    #[test]
    fn control_json_roundtrips() {
        let mut sysctls = BTreeMap::new();
        sysctls.insert("kern.ipc.maxsockbuf".into(), "16777216".into());
        let ping = PingResponse {
            cpu_cores: 4,
            ram_bytes: 4 * 1024 * 1024 * 1024,
            mtu: 9000,
            sysctls,
            agent_version: "0.1.0".into(),
            kernel_release: "23.6.0".into(),
            en0_ip: Some("10.99.0.2".into()),
        };
        let raw = encode_json(&ping).unwrap();
        let ping2: PingResponse = decode_json(&raw).unwrap();
        assert_eq!(ping, ping2);

        let disks = ListDisksResponse {
            disks: vec![DiskInfo {
                dev_id: "disk2".into(),
                media_name: "Test SSD".into(),
                size_bytes: 1_073_741_824,
                sector_size: 512,
                protocol: "NVMe".into(),
                removable: true,
                internal: false,
                ejectable: true,
                partitions: vec![],
            }],
            containers: vec![ApfsContainerInfo {
                container_dev: "disk3".into(),
                uuid: "1111-2222".into(),
                physical_store: "disk2s2".into(),
                capacity_bytes: 1_000_000_000,
                free_bytes: 800_000_000,
                volumes: vec![VolumeInfo {
                    dev_id: "disk3s1".into(),
                    name: "TestVault".into(),
                    uuid: "3333-4444".into(),
                    fs_type: "apfs".into(),
                    role: "None".into(),
                    encrypted: true,
                    locked: true,
                    mount_point: None,
                    capacity_bytes: 1_000_000_000,
                    free_bytes: 800_000_000,
                }],
            }],
        };
        let raw_disks = encode_json(&disks).unwrap();
        let decoded_disks: ListDisksResponse = decode_json(&raw_disks).unwrap();
        assert_eq!(disks, decoded_disks);

        let rescan = RescanDisksResponse {
            probed: vec!["disk0".into()],
        };
        let raw_rescan = encode_json(&rescan).unwrap();
        let decoded_rescan: RescanDisksResponse = decode_json(&raw_rescan).unwrap();
        assert_eq!(rescan, decoded_rescan);

        let resize = ShellResize {
            cols: 120,
            rows: 40,
        };
        assert_eq!(
            ShellResize::decode(&resize.encode()).unwrap(),
            resize
        );
    }

    #[test]
    fn snapshot_control_json_roundtrips() {
        let list_req = ListSnapshotsRequest {
            dev_id: "disk3s1".into(),
        };
        assert_eq!(
            decode_json::<ListSnapshotsRequest>(&encode_json(&list_req).unwrap()).unwrap(),
            list_req
        );

        let list_resp = ListSnapshotsResponse {
            dev_id: "disk3s1".into(),
            snapshots: vec![
                ApfsSnapshotInfo {
                    name: "com.anymacfs.snap-1".into(),
                    uuid: "AAAA-BBBB-CCCC".into(),
                    xid: Some(42),
                    purgeable: Some(false),
                },
                ApfsSnapshotInfo {
                    name: "com.anymacfs.snap-2".into(),
                    uuid: String::new(),
                    xid: None,
                    purgeable: None,
                },
            ],
        };
        assert_eq!(
            decode_json::<ListSnapshotsResponse>(&encode_json(&list_resp).unwrap()).unwrap(),
            list_resp
        );

        // Verify serde defaults on optional/defaulted fields
        let minimal_list: ListSnapshotsResponse =
            decode_json(br#"{"dev_id":"disk3s1"}"#).unwrap();
        assert_eq!(
            minimal_list,
            ListSnapshotsResponse {
                dev_id: "disk3s1".into(),
                snapshots: vec![],
            }
        );
        let minimal_snap: ApfsSnapshotInfo =
            decode_json(br#"{"name":"snap-min"}"#).unwrap();
        assert_eq!(
            minimal_snap,
            ApfsSnapshotInfo {
                name: "snap-min".into(),
                uuid: String::new(),
                xid: None,
                purgeable: None,
            }
        );

        let create_req = CreateSnapshotRequest {
            dev_id: "disk3s1".into(),
            snapshot_name: "com.anymacfs.snap-3".into(),
        };
        assert_eq!(
            decode_json::<CreateSnapshotRequest>(&encode_json(&create_req).unwrap()).unwrap(),
            create_req
        );

        let create_resp = CreateSnapshotResponse {
            dev_id: "disk3s1".into(),
            snapshot_name: "com.anymacfs.snap-3".into(),
            created: true,
        };
        assert_eq!(
            decode_json::<CreateSnapshotResponse>(&encode_json(&create_resp).unwrap()).unwrap(),
            create_resp
        );

        let mount_req = MountSnapshotRequest {
            dev_id: "disk3s1".into(),
            snapshot_name: "com.anymacfs.snap-1".into(),
            ignore_permissions: true,
        };
        assert_eq!(
            decode_json::<MountSnapshotRequest>(&encode_json(&mount_req).unwrap()).unwrap(),
            mount_req
        );
        let mount_req_default: MountSnapshotRequest =
            decode_json(br#"{"dev_id":"disk3s1","snapshot_name":"snap-1"}"#).unwrap();
        assert!(!mount_req_default.ignore_permissions);

        let prep_resp = PrepareSnapshotResponse {
            synced: true,
            note: Some("flushed dirty pages".into()),
        };
        assert_eq!(
            decode_json::<PrepareSnapshotResponse>(&encode_json(&prep_resp).unwrap()).unwrap(),
            prep_resp
        );
        let prep_default: PrepareSnapshotResponse =
            decode_json(br#"{"synced":false}"#).unwrap();
        assert_eq!(prep_default, PrepareSnapshotResponse::default());
    }

    #[test]
    fn multi_disk_slot_control_json_roundtrips() {
        let probe_req = ProbeDiskSlotRequest {
            serial_tag: "ANYMACFS-S03".into(),
            clear_after_detach: true,
        };
        assert_eq!(
            decode_json::<ProbeDiskSlotRequest>(&encode_json(&probe_req).unwrap()).unwrap(),
            probe_req
        );
        let probe_req_min: ProbeDiskSlotRequest =
            decode_json(br#"{"serial_tag":"ANYMACFS-U16"}"#).unwrap();
        assert_eq!(probe_req_min.serial_tag, "ANYMACFS-U16");
        assert!(!probe_req_min.clear_after_detach);

        let probe_resp = ProbeDiskSlotResponse {
            disk_id: Some("disk4".into()),
            reprobed: true,
            disk: Some(DiskInfo {
                dev_id: "disk4".into(),
                media_name: "Apple Inc. ANYMACFS-S03 Media".into(),
                size_bytes: 1_073_741_824,
                sector_size: 512,
                protocol: "VirtIO".into(),
                removable: false,
                internal: false,
                ejectable: false,
                partitions: vec![],
            }),
            containers: vec![ApfsContainerInfo {
                container_dev: "disk5".into(),
                uuid: "AAAA-BBBB".into(),
                physical_store: "disk4s2".into(),
                capacity_bytes: 1_000_000_000,
                free_bytes: 500_000_000,
                volumes: vec![],
            }],
            hfs_volumes: vec![VolumeInfo {
                dev_id: "disk4s3".into(),
                name: "OldHFS".into(),
                uuid: "CCCC-DDDD".into(),
                fs_type: "hfs".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: None,
                capacity_bytes: 100_000,
                free_bytes: 50_000,
            }],
            has_corestorage: true,
        };
        assert_eq!(
            decode_json::<ProbeDiskSlotResponse>(&encode_json(&probe_resp).unwrap()).unwrap(),
            probe_resp
        );
        assert_eq!(
            decode_json::<ProbeDiskSlotResponse>(br#"{}"#).unwrap(),
            ProbeDiskSlotResponse::default()
        );

        let unmount_req = UnmountDiskRequest {
            disk_id: "disk4".into(),
            vol_ids: vec![2, 5],
            force: true,
            eject: false,
        };
        assert_eq!(
            decode_json::<UnmountDiskRequest>(&encode_json(&unmount_req).unwrap()).unwrap(),
            unmount_req
        );
        let unmount_min: UnmountDiskRequest = decode_json(br#"{"disk_id":"disk4"}"#).unwrap();
        assert_eq!(
            unmount_min,
            UnmountDiskRequest {
                disk_id: "disk4".into(),
                vol_ids: vec![],
                force: false,
                eject: true,
            }
        );

        let sync_req = SyncVolumesRequest {
            vol_ids: vec![1, 3, 7],
        };
        assert_eq!(
            decode_json::<SyncVolumesRequest>(&encode_json(&sync_req).unwrap()).unwrap(),
            sync_req
        );
        assert_eq!(
            decode_json::<SyncVolumesRequest>(br#"{}"#).unwrap(),
            SyncVolumesRequest::default()
        );
    }

    #[test]
    fn adversarial_channel_role_and_unlock_volume_malformed_inputs() {
        for invalid in [5u8, 6, 127, 255] {
            assert!(matches!(
                ChannelRole::try_from(invalid),
                Err(ProtoError::InvalidChannelRole(v)) if v == invalid
            ));
        }

        // AuthRequest truncated or oversized
        assert!(matches!(
            AuthRequest::decode(&[0u8; 0]),
            Err(ProtoError::MalformedPayload(_))
        ));
        assert!(matches!(
            AuthRequest::decode(&[0u8; 32]),
            Err(ProtoError::MalformedPayload(_))
        ));
        assert!(matches!(
            AuthRequest::decode(&[0u8; 34]),
            Err(ProtoError::MalformedPayload(_))
        ));

        // UnlockVolumeRequest binary malformed packets:
        // 1. < 2 bytes
        assert!(matches!(
            UnlockVolumeRequest::decode_binary(&[]),
            Err(ProtoError::MalformedPayload(_))
        ));
        assert!(matches!(
            UnlockVolumeRequest::decode_binary(&[0x01]),
            Err(ProtoError::MalformedPayload(_))
        ));
        // 2. dev_len exceeds remaining bytes (u16::MAX)
        assert!(matches!(
            UnlockVolumeRequest::decode_binary(&[0xFF, 0xFF, b'd', b'i']),
            Err(ProtoError::MalformedPayload(_))
        ));
        // 3. Invalid UTF-8 in dev_id
        assert!(matches!(
            UnlockVolumeRequest::decode_binary(&[0x03, 0x00, 0xFF, 0xFE, 0x80, b'p', b'w']),
            Err(ProtoError::InvalidUtf8)
        ));
    }

    #[test]
    fn unlock_volume_dev_id_length_boundary() {
        let max_req = UnlockVolumeRequest::new("d".repeat(u16::MAX as usize), b"pw".to_vec());
        let encoded = max_req.encode_binary().unwrap();
        let decoded = UnlockVolumeRequest::decode_binary(&encoded).unwrap();
        assert_eq!(decoded.dev_id.len(), u16::MAX as usize);
        assert_eq!(decoded.passphrase, b"pw");

        let too_long = UnlockVolumeRequest::new("d".repeat(u16::MAX as usize + 1), b"pw".to_vec());
        assert!(matches!(
            too_long.encode_binary(),
            Err(ProtoError::MalformedPayload(_))
        ));
    }

    #[test]
    fn shell_resize_decode_truncation_and_trailing_bytes() {
        for bad in [&[][..], &[1], &[1, 2], &[1, 2, 3], &[1, 2, 3, 4, 5], &[0; 8]] {
            assert!(
                matches!(ShellResize::decode(bad), Err(ProtoError::MalformedPayload(_))),
                "expected MalformedPayload for len {}",
                bad.len()
            );
        }
        let ok = ShellResize::decode(&[80, 0, 24, 0]).unwrap();
        assert_eq!(ok, ShellResize { cols: 80, rows: 24 });
    }

    #[test]
    fn fsck_check_json_backward_compat_and_full_roundtrip() {
        // Legacy request JSON without `live` / `repair`
        let legacy_req: FsckCheckRequest =
            decode_json(br#"{"target_dev":"disk3s1","fs_type":"apfs"}"#).unwrap();
        assert_eq!(
            legacy_req,
            FsckCheckRequest {
                target_dev: "disk3s1".into(),
                fs_type: "apfs".into(),
                live: false,
                repair: false,
            }
        );

        // Full request JSON with `repair: true`
        let full_req = FsckCheckRequest {
            target_dev: "disk4s2".into(),
            fs_type: "hfs+".into(),
            live: false,
            repair: true,
        };
        assert_eq!(
            decode_json::<FsckCheckRequest>(&encode_json(&full_req).unwrap()).unwrap(),
            full_req
        );

        // Legacy response JSON with only `exit_code` and `output`
        let legacy_resp: FsckCheckResponse =
            decode_json(br#"{"exit_code":0,"output":"The volume /dev/rdisk3s1 appears to be OK."}"#)
                .unwrap();
        assert_eq!(
            legacy_resp,
            FsckCheckResponse {
                exit_code: 0,
                output: "The volume /dev/rdisk3s1 appears to be OK.".into(),
                mode: String::new(),
                clean: false,
                repaired: false,
                summary: String::new(),
                duration_ms: 0,
            }
        );

        // Full response JSON with all extended fields
        let full_resp = FsckCheckResponse {
            exit_code: 0,
            output: "The volume /dev/rdisk4s2 was repaired successfully.".into(),
            mode: "repair".into(),
            clean: true,
            repaired: true,
            summary: "文件系统已成功修复，卷状态恢复正常".into(),
            duration_ms: 1420,
        };
        assert_eq!(
            decode_json::<FsckCheckResponse>(&encode_json(&full_resp).unwrap()).unwrap(),
            full_resp
        );
    }
}
