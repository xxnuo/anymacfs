#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anymacfs_dmg::MacOsVersion;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

use crate::config::RecoveryBus;
use crate::net::NetMode;

pub const VMSTATE_FILENAME: &str = "vmstate.zst";
pub const VMSTATE_BIN_FILENAME: &str = "vmstate.bin";
pub const RAM_FILENAME: &str = "ram.bin";
pub const OVMF_VARS_FILENAME: &str = "OVMF_VARS.fd";
pub const TOKEN_FILENAME: &str = "snapshot.token";
pub const META_FILENAME: &str = "snapshot.meta.json";

/// FAST_BOOT snapshot persistence & restore format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotMode {
    /// Guest RAM backed by read-only (`0444`) `ram.bin` mapped `MAP_PRIVATE` CoW
    /// (`share=off,readonly=on,rom=off`) + QMP `x-ignore-shared` (`vmstate.bin`, ~2.5 MiB).
    /// Restores in ~60-90 ms with zero streaming decompression.
    SharedRam,
    /// Uncompressed QEMU `file:vmstate.bin` paused-snapshot migration stream (used on Windows
    /// WHPX with patched QEMU 11.2+ `-accel whpx,kernel-irqchip=on,migration=on`).
    File,
    /// Legacy streaming zstd (`vmstate.zst`) fallback (`ANYMACFS_SNAPSHOT_MODE=zstd`).
    Zstd,
}

impl SnapshotMode {
    #[cfg(target_os = "windows")]
    pub const DEFAULT: Self = Self::File;
    #[cfg(not(target_os = "windows"))]
    pub const DEFAULT: Self = Self::SharedRam;

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SharedRam => "shared-ram",
            Self::File => "file",
            Self::Zstd => "zstd",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "shared-ram" | "shared" | "cow" | "ram" | "mmap" => Some(Self::SharedRam),
            "file" | "vmstate" => Some(Self::File),
            "zstd" | "stream" | "legacy" => Some(Self::Zstd),
            _ => None,
        }
    }

    /// Resolves effective snapshot mode from `ANYMACFS_SNAPSHOT_MODE` (defaults to `SharedRam`).
    pub fn selected() -> Self {
        std::env::var("ANYMACFS_SNAPSHOT_MODE")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(Self::DEFAULT)
    }
}

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("snapshot I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("snapshot metadata JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid snapshot token: {0}")]
    InvalidToken(String),

    #[error("zstd binary unavailable for FAST_BOOT snapshots: {0}")]
    ZstdUnavailable(String),

    #[error("snapshot migration failed: {0}")]
    MigrationFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub macos_version: MacOsVersion,
    pub cpu_cores: u32,
    pub ram_mib: u64,
    pub mac_address: String,
    pub boot_sig: String,
    pub net_kind: String,
    pub mtu: u32,
    pub agent_port: u16,
    pub recovery_bus: RecoveryBus,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_multi_queue: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qemu_version: Option<String>,
    /// Fingerprint of the guest-visible device layout (virtio-net queue sizes, hotplug disk bus,
    /// xhci/root-port topology). Snapshots written before this field existed deserialize to
    /// `None` and are rebuilt automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_layout: Option<String>,
    /// Guest `vhost-vsock-pci` CID baked into the snapshot (must match on restore so macOS
    /// `AppleVirtIOSocket` and host kernel agree on the guest CID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_cid: Option<u32>,
    /// Snapshot storage format (`shared-ram` vs `zstd`). Older snapshots without this field
    /// deserialize to `None` (treated as legacy `Zstd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_mode: Option<SnapshotMode>,
    /// Expected exact byte size of `ram.bin` when `snapshot_mode == Some(SharedRam)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram_bytes: Option<u64>,
    /// Logical sector size baked into the snapshot's pre-attached target `virtio-blk-pci`
    /// (`None` / `Some(512)` for standard 512B templates, `Some(4096)` for native 4Kn templates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_sector_size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotExpectation {
    pub macos_version: MacOsVersion,
    pub cpu_cores: u32,
    pub ram_mib: u64,
    pub mac_address: String,
    pub boot_sig: String,
    pub net_kind: String,
    pub mtu: u32,
    pub agent_port: u16,
    pub recovery_bus: RecoveryBus,
    pub net_multi_queue: Option<bool>,
    pub qemu_version: Option<String>,
    pub device_layout: Option<String>,
    pub vsock_cid: Option<u32>,
    pub snapshot_mode: SnapshotMode,
    pub target_logical_block_size: u32,
}

/// Bump whenever any guest-visible QEMU device parameter, baked-in agent binary, or pre-snapshot
/// guest warmup state changes. Old snapshots then fail validation and are rebuilt by a cold boot.
pub const DEVICE_LAYOUT_REV: u32 = 12;

fn is_unified_virtio_blk_swap_layout(device_layout: Option<&str>) -> bool {
    device_layout.is_some_and(|layout| {
        layout
            .split(';')
            .any(|part| part == "hotplug=virtio-blk-swap")
    })
}

/// Normalizes the snapshot target sector size for a hotplug bus.
/// Multi-slot `virtio-blk-swap` bakes both 512B (slots 0..12) and 4Kn (slots 12..16) into a
/// single snapshot template, so all sector sizes share `{ver}-{cores}c-{ram}m`.
pub fn normalize_snapshot_sector_size(hotplug_tag: &str, target_logical_block_size: u32) -> u32 {
    if hotplug_tag == "virtio-blk-swap" {
        512
    } else if target_logical_block_size > 512 {
        target_logical_block_size
    } else {
        512
    }
}

/// Builds the `device_layout` fingerprint for a net mode + hotplug bus tag.
pub fn device_layout_tag(net_mode: &NetMode, hotplug_tag: &str) -> String {
    let net = match net_mode {
        NetMode::Vsock { .. } => "vsock".to_string(),
        NetMode::Tap {
            multi_queue, vhost, ..
        } => format!("tap(mq={},vhost={})", u8::from(*multi_queue), u8::from(*vhost)),
        #[cfg(not(target_os = "linux"))]
        NetMode::Stream { mtu, .. } => format!("stream(mtu={mtu})"),
        NetMode::Slirp { .. } => "slirp".to_string(),
    };
    format!("rev{DEVICE_LAYOUT_REV};net={net};hotplug={hotplug_tag}")
}

impl SnapshotExpectation {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        macos_version: MacOsVersion,
        cpu_cores: u32,
        ram_mib: u64,
        mac_address: impl Into<String>,
        boot_sig: impl Into<String>,
        net_mode: &NetMode,
        agent_port: u16,
        recovery_bus: RecoveryBus,
        qemu_version: Option<String>,
        hotplug_tag: &str,
    ) -> Self {
        Self {
            macos_version,
            cpu_cores,
            ram_mib,
            mac_address: mac_address.into(),
            boot_sig: boot_sig.into(),
            net_kind: net_kind_str(net_mode).to_string(),
            mtu: net_mode.mtu(),
            agent_port,
            recovery_bus,
            net_multi_queue: net_multi_queue_flag(net_mode),
            qemu_version,
            device_layout: Some(device_layout_tag(net_mode, hotplug_tag)),
            vsock_cid: net_vsock_cid(net_mode),
            snapshot_mode: SnapshotMode::Zstd,
            target_logical_block_size: 512,
        }
    }

    pub fn with_snapshot_mode(mut self, mode: SnapshotMode) -> Self {
        self.snapshot_mode = mode;
        self
    }

    pub fn with_target_logical_block_size(mut self, sector_size: u32) -> Self {
        self.target_logical_block_size = if is_unified_virtio_blk_swap_layout(
            self.device_layout.as_deref(),
        ) {
            512
        } else if sector_size > 512 {
            sector_size
        } else {
            512
        };
        self
    }

    pub fn expected_ram_bytes(&self) -> u64 {
        self.ram_mib.saturating_mul(1024 * 1024)
    }

    pub fn to_meta(&self) -> SnapshotMeta {
        let ram_bytes = match self.snapshot_mode {
            SnapshotMode::SharedRam => Some(self.expected_ram_bytes()),
            SnapshotMode::File | SnapshotMode::Zstd => None,
        };
        let target_sector_size = if is_unified_virtio_blk_swap_layout(self.device_layout.as_deref()) {
            None
        } else if self.target_logical_block_size > 512 {
            Some(self.target_logical_block_size)
        } else {
            None
        };
        SnapshotMeta {
            macos_version: self.macos_version,
            cpu_cores: self.cpu_cores,
            ram_mib: self.ram_mib,
            mac_address: self.mac_address.clone(),
            boot_sig: self.boot_sig.clone(),
            net_kind: self.net_kind.clone(),
            mtu: self.mtu,
            agent_port: self.agent_port,
            recovery_bus: self.recovery_bus,
            created_at: format_utc_rfc3339(SystemTime::now()),
            net_multi_queue: self.net_multi_queue,
            qemu_version: self.qemu_version.clone(),
            device_layout: self.device_layout.clone(),
            vsock_cid: self.vsock_cid,
            snapshot_mode: Some(self.snapshot_mode),
            ram_bytes,
            target_sector_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPaths {
    pub dir: PathBuf,
    pub vmstate_zst: PathBuf,
    pub vmstate_bin: PathBuf,
    pub ram_bin: PathBuf,
    pub ovmf_vars: PathBuf,
    pub token: PathBuf,
    pub meta: PathBuf,
}

impl SnapshotPaths {
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self {
            vmstate_zst: dir.join(VMSTATE_FILENAME),
            vmstate_bin: dir.join(VMSTATE_BIN_FILENAME),
            ram_bin: dir.join(RAM_FILENAME),
            ovmf_vars: dir.join(OVMF_VARS_FILENAME),
            token: dir.join(TOKEN_FILENAME),
            meta: dir.join(META_FILENAME),
            dir,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub dir: PathBuf,
    pub dir_name: String,
    pub complete_files: bool,
    pub vmstate_bytes: u64,
    pub meta: Option<SnapshotMeta>,
}

pub fn net_kind_str(mode: &NetMode) -> &'static str {
    match mode {
        NetMode::Vsock { .. } => "vsock",
        NetMode::Tap { vhost: true, .. } => "tap+vhost",
        NetMode::Tap { vhost: false, .. } => "tap",
        #[cfg(not(target_os = "linux"))]
        NetMode::Stream { .. } => "usernet-stream",
        NetMode::Slirp { .. } => "slirp",
    }
}

pub fn net_multi_queue_flag(mode: &NetMode) -> Option<bool> {
    match mode {
        NetMode::Tap { multi_queue, .. } => Some(*multi_queue),
        #[cfg(not(target_os = "linux"))]
        NetMode::Stream { .. } => None,
        NetMode::Vsock { .. } | NetMode::Slirp { .. } => None,
    }
}

pub fn net_vsock_cid(mode: &NetMode) -> Option<u32> {
    match mode {
        NetMode::Vsock { cid, .. } => Some(*cid),
        #[cfg(not(target_os = "linux"))]
        NetMode::Stream { .. } => None,
        NetMode::Tap { .. } | NetMode::Slirp { .. } => None,
    }
}

/// Best-effort reads the `vsock_cid` saved in an existing snapshot's `snapshot.meta.json` so
/// `FAST_BOOT` restore can reserve the same CID before validating the snapshot.
pub fn peek_snapshot_vsock_cid(dir: &Path) -> Option<u32> {
    let paths = SnapshotPaths::from_dir(dir);
    let bytes = fs::read(&paths.meta).ok()?;
    let meta: SnapshotMeta = serde_json::from_slice(&bytes).ok()?;
    meta.vsock_cid
}

pub fn snapshots_root(cache_dir: &Path) -> PathBuf {
    cache_dir.join("snapshots")
}

#[allow(dead_code)]
pub fn snapshot_dir(
    cache_dir: &Path,
    macos_version: MacOsVersion,
    cpu_cores: u32,
    ram_mib: u64,
) -> PathBuf {
    snapshot_dir_for_sector_size(cache_dir, macos_version, cpu_cores, ram_mib, 512)
}

pub fn snapshot_dir_for_sector_size(
    cache_dir: &Path,
    macos_version: MacOsVersion,
    cpu_cores: u32,
    ram_mib: u64,
    target_logical_block_size: u32,
) -> PathBuf {
    if target_logical_block_size == 4096 {
        snapshots_root(cache_dir).join(format!(
            "{}-{cpu_cores}c-{ram_mib}m-4kn",
            macos_version.as_str()
        ))
    } else {
        snapshots_root(cache_dir).join(format!(
            "{}-{cpu_cores}c-{ram_mib}m",
            macos_version.as_str()
        ))
    }
}

/// Resolves the snapshot directory for a hotplug bus and target logical sector size.
/// Multi-slot `virtio-blk-swap` always normalizes to `512` so 512B and 4Kn share one template.
pub fn snapshot_dir_for_hotplug_bus(
    cache_dir: &Path,
    macos_version: MacOsVersion,
    cpu_cores: u32,
    ram_mib: u64,
    hotplug_tag: &str,
    target_logical_block_size: u32,
) -> PathBuf {
    let normalized = normalize_snapshot_sector_size(hotplug_tag, target_logical_block_size);
    snapshot_dir_for_sector_size(cache_dir, macos_version, cpu_cores, ram_mib, normalized)
}

/// Returns `true` unless `ANYMACFS_WEB_PREWARM=0` explicitly disables page-cache pre-warming.
pub fn web_prewarm_enabled() -> bool {
    std::env::var("ANYMACFS_WEB_PREWARM")
        .ok()
        .map(|v| v.trim() != "0")
        .unwrap_or(true)
}

/// Issues non-blocking `posix_fadvise(POSIX_FADV_WILLNEED)` hints for existing `vmstate.bin` and
/// `OVMF_VARS.fd` files under `<cache_dir>/snapshots/*` so subsequent `FAST_BOOT` restores hit
/// warm Linux page cache. Returns the number of files advised.
pub fn prewarm_snapshot_files(cache_dir: &Path) -> usize {
    if !web_prewarm_enabled() {
        return 0;
    }
    prewarm_snapshot_files_unconditional(cache_dir)
}

pub(crate) fn prewarm_snapshot_files_unconditional(cache_dir: &Path) -> usize {
    #[cfg(target_os = "linux")]
    {
        let root = snapshots_root(cache_dir);
        let Ok(entries) = fs::read_dir(&root) else {
            return 0;
        };
        let mut advised = 0usize;
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let paths = SnapshotPaths::from_dir(&dir);
            for target in [&paths.vmstate_bin, &paths.ovmf_vars] {
                let Ok(meta) = fs::metadata(target) else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 {
                    continue;
                }
                if let Ok(file) = File::open(target) {
                    let rc = unsafe {
                        libc::posix_fadvise(
                            file.as_raw_fd(),
                            0,
                            meta.len() as libc::off_t,
                            libc::POSIX_FADV_WILLNEED,
                        )
                    };
                    if rc == 0 {
                        advised += 1;
                    }
                }
            }
        }
        advised
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cache_dir;
        0
    }
}

pub fn validate_snapshot(dir: &Path, expected: &SnapshotExpectation) -> Result<SnapshotMeta, String> {
    if !dir.is_dir() {
        return Err(format!("snapshot directory missing: {}", dir.display()));
    }

    let paths = SnapshotPaths::from_dir(dir);

    for (label, path) in [
        (OVMF_VARS_FILENAME, &paths.ovmf_vars),
        (TOKEN_FILENAME, &paths.token),
        (META_FILENAME, &paths.meta),
    ] {
        let meta = fs::metadata(path).map_err(|e| format!("missing {label}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{label} is not a regular file"));
        }
        if meta.len() == 0 {
            return Err(format!("{label} is empty"));
        }
    }

    // Verify token file permissions (0600 or stricter) and valid 32-byte token.
    read_snapshot_token(&paths.token).map_err(|e| format!("invalid {TOKEN_FILENAME}: {e}"))?;

    let meta_bytes =
        fs::read(&paths.meta).map_err(|e| format!("failed reading {META_FILENAME}: {e}"))?;
    let meta: SnapshotMeta = serde_json::from_slice(&meta_bytes)
        .map_err(|e| format!("invalid {META_FILENAME} JSON: {e}"))?;

    let actual_mode = meta.snapshot_mode.unwrap_or(SnapshotMode::Zstd);
    if actual_mode != expected.snapshot_mode {
        return Err(format!(
            "snapshot_mode mismatch: snapshot={}, expected={}",
            actual_mode.as_str(),
            expected.snapshot_mode.as_str()
        ));
    }

    match expected.snapshot_mode {
        SnapshotMode::SharedRam => {
            let vmstate_meta = fs::metadata(&paths.vmstate_bin)
                .map_err(|e| format!("missing {VMSTATE_BIN_FILENAME}: {e}"))?;
            if !vmstate_meta.is_file() || vmstate_meta.len() == 0 {
                return Err(format!("{VMSTATE_BIN_FILENAME} is missing or empty"));
            }

            let ram_meta = fs::metadata(&paths.ram_bin)
                .map_err(|e| format!("missing {RAM_FILENAME}: {e}"))?;
            if !ram_meta.is_file() {
                return Err(format!("{RAM_FILENAME} is not a regular file"));
            }
            let expected_ram_bytes = expected.expected_ram_bytes();
            if ram_meta.len() != expected_ram_bytes {
                return Err(format!(
                    "{RAM_FILENAME} size mismatch: actual={} bytes, expected={} bytes",
                    ram_meta.len(),
                    expected_ram_bytes
                ));
            }
            if let Some(meta_ram_bytes) = meta.ram_bytes {
                if meta_ram_bytes != expected_ram_bytes {
                    return Err(format!(
                        "{RAM_FILENAME} metadata ram_bytes mismatch: meta={meta_ram_bytes}, expected={expected_ram_bytes}"
                    ));
                }
            }
            // Enforce read-only permissions (0444 or stricter) so cached ram.bin cannot be
            // accidentally mutated by a writable mapping.
            #[cfg(target_os = "linux")]
            {
                let ram_mode = ram_meta.permissions().mode() & 0o777;
                if (ram_mode & 0o222) != 0 {
                    return Err(format!(
                        "{RAM_FILENAME} has writable permissions {:04o} (expected read-only 0444)",
                        ram_mode
                    ));
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                if !ram_meta.permissions().readonly() {
                    return Err(format!(
                        "{RAM_FILENAME} is writable (expected read-only)"
                    ));
                }
            }
        }
        SnapshotMode::File => {
            let vmstate_meta = fs::metadata(&paths.vmstate_bin)
                .map_err(|e| format!("missing {VMSTATE_BIN_FILENAME}: {e}"))?;
            if !vmstate_meta.is_file() || vmstate_meta.len() == 0 {
                return Err(format!("{VMSTATE_BIN_FILENAME} is missing or empty"));
            }
        }
        SnapshotMode::Zstd => {
            let vmstate_meta = fs::metadata(&paths.vmstate_zst)
                .map_err(|e| format!("missing {VMSTATE_FILENAME}: {e}"))?;
            if !vmstate_meta.is_file() {
                return Err(format!("{VMSTATE_FILENAME} is not a regular file"));
            }
            if vmstate_meta.len() == 0 {
                return Err(format!("{VMSTATE_FILENAME} is empty"));
            }
        }
    }

    if meta.macos_version != expected.macos_version {
        return Err(format!(
            "macos_version mismatch: snapshot={}, expected={}",
            meta.macos_version, expected.macos_version
        ));
    }
    if meta.cpu_cores != expected.cpu_cores {
        return Err(format!(
            "cpu_cores mismatch: snapshot={}, expected={}",
            meta.cpu_cores, expected.cpu_cores
        ));
    }
    if meta.ram_mib != expected.ram_mib {
        return Err(format!(
            "ram_mib mismatch: snapshot={}, expected={}",
            meta.ram_mib, expected.ram_mib
        ));
    }
    if !meta.mac_address.eq_ignore_ascii_case(&expected.mac_address) {
        return Err(format!(
            "mac_address mismatch: snapshot={}, expected={}",
            meta.mac_address, expected.mac_address
        ));
    }
    if meta.boot_sig != expected.boot_sig {
        return Err("boot_sig mismatch (OpenCore/SMBIOS/config changed)".to_string());
    }
    if meta.net_kind != expected.net_kind {
        return Err(format!(
            "net_kind mismatch: snapshot={}, expected={}",
            meta.net_kind, expected.net_kind
        ));
    }
    if meta.mtu != expected.mtu {
        return Err(format!(
            "mtu mismatch: snapshot={}, expected={}",
            meta.mtu, expected.mtu
        ));
    }
    if meta.agent_port != expected.agent_port {
        return Err(format!(
            "agent_port mismatch: snapshot={}, expected={}",
            meta.agent_port, expected.agent_port
        ));
    }
    if meta.recovery_bus != expected.recovery_bus {
        return Err(format!(
            "recovery_bus mismatch: snapshot={:?}, expected={:?}",
            meta.recovery_bus, expected.recovery_bus
        ));
    }
    if let (Some(a), Some(b)) = (meta.net_multi_queue, expected.net_multi_queue) {
        if a != b {
            return Err(format!(
                "net_multi_queue mismatch: snapshot={a}, expected={b}"
            ));
        }
    }
    if expected.device_layout.is_some() && meta.device_layout != expected.device_layout {
        return Err(format!(
            "device_layout mismatch: snapshot={:?}, expected={:?}",
            meta.device_layout, expected.device_layout
        ));
    }
    if expected.vsock_cid != meta.vsock_cid {
        return Err(format!(
            "vsock_cid mismatch: snapshot={:?}, expected={:?}",
            meta.vsock_cid, expected.vsock_cid
        ));
    }
    if let (Some(ref a), Some(ref b)) = (&meta.qemu_version, &expected.qemu_version) {
        if a != b {
            return Err(format!("qemu_version mismatch: snapshot={a}, expected={b}"));
        }
    }
    let actual_sector_size = meta.target_sector_size.unwrap_or(512);
    let expected_sector_size = if is_unified_virtio_blk_swap_layout(expected.device_layout.as_deref())
    {
        512
    } else if expected.target_logical_block_size > 512 {
        expected.target_logical_block_size
    } else {
        512
    };
    if actual_sector_size != expected_sector_size {
        return Err(format!(
            "target_sector_size mismatch: snapshot={actual_sector_size}, expected={expected_sector_size}"
        ));
    }

    Ok(meta)
}

#[allow(dead_code)]
pub fn is_snapshot_valid(dir: &Path, expected: &SnapshotExpectation) -> bool {
    validate_snapshot(dir, expected).is_ok()
}

#[allow(dead_code)]
pub fn list_snapshots(cache_dir: &Path) -> Result<Vec<SnapshotInfo>, SnapshotError> {
    let root = snapshots_root(cache_dir);
    if !root.is_dir() {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let paths = SnapshotPaths::from_dir(&path);

        let meta = fs::read(&paths.meta)
            .ok()
            .and_then(|b| serde_json::from_slice::<SnapshotMeta>(&b).ok());

        let zst_bytes = fs::metadata(&paths.vmstate_zst)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        let bin_bytes = fs::metadata(&paths.vmstate_bin)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        let ram_bytes = fs::metadata(&paths.ram_bin)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);

        let snap_mode = meta.as_ref().and_then(|m| m.snapshot_mode);
        let (state_present, vmstate_bytes) = match snap_mode {
            Some(SnapshotMode::SharedRam) => (
                bin_bytes > 0 && ram_bytes > 0,
                bin_bytes.saturating_add(ram_bytes),
            ),
            Some(SnapshotMode::File) => (bin_bytes > 0, bin_bytes),
            Some(SnapshotMode::Zstd) => (zst_bytes > 0, zst_bytes),
            None => {
                if bin_bytes > 0 && ram_bytes > 0 {
                    (true, bin_bytes.saturating_add(ram_bytes))
                } else if bin_bytes > 0 {
                    (true, bin_bytes)
                } else {
                    (zst_bytes > 0, zst_bytes)
                }
            }
        };

        let complete_files = state_present
            && fs::metadata(&paths.ovmf_vars)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false)
            && fs::metadata(&paths.token)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false)
            && fs::metadata(&paths.meta)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false);

        entries.push(SnapshotInfo {
            dir: path,
            dir_name,
            complete_files,
            vmstate_bytes,
            meta,
        });
    }

    entries.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(entries)
}

#[allow(dead_code)]
pub fn clear_snapshots(
    cache_dir: &Path,
    macos_version: Option<MacOsVersion>,
) -> Result<usize, SnapshotError> {
    let root = snapshots_root(cache_dir);
    if !root.exists() {
        return Ok(0);
    }

    let mut removed = 0usize;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            if macos_version.is_none() {
                let _ = fs::remove_file(&path);
            }
            continue;
        }

        let should_remove = match macos_version {
            None => true,
            Some(ver) => {
                let name = entry.file_name().to_string_lossy().to_string();
                let prefix_match = name.starts_with(&format!("{}-", ver.as_str()));
                let meta_match = fs::read(path.join(META_FILENAME))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<SnapshotMeta>(&b).ok())
                    .is_some_and(|m| m.macos_version == ver);
                prefix_match || meta_match
            }
        };

        if should_remove {
            fs::remove_dir_all(&path)?;
            removed += 1;
        }
    }

    if macos_version.is_none() {
        let _ = fs::remove_dir(&root);
    }

    Ok(removed)
}

pub fn read_snapshot_token(path: &Path) -> Result<Zeroizing<[u8; 32]>, SnapshotError> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(SnapshotError::InvalidToken(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    #[cfg(target_os = "linux")]
    {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(SnapshotError::InvalidToken(format!(
                "{} has insecure permissions {:04o} (expected 0600)",
                path.display(),
                mode
            )));
        }
    }

    let raw = Zeroizing::new(fs::read(path)?);
    if raw.len() == 32 {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(&raw);
        return Ok(out);
    }

    if let Ok(text) = std::str::from_utf8(&raw) {
        let trimmed = text.trim();
        if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut decoded = Zeroizing::new(
                hex::decode(trimmed)
                    .map_err(|e| SnapshotError::InvalidToken(format!("hex decode error: {e}")))?,
            );
            if decoded.len() == 32 {
                let mut out = Zeroizing::new([0u8; 32]);
                out.copy_from_slice(&decoded);
                decoded.zeroize();
                return Ok(out);
            }
        }
    }

    Err(SnapshotError::InvalidToken(format!(
        "unexpected token length {} bytes (expected 32 raw bytes or 64 hex chars)",
        raw.len()
    )))
}

pub fn write_snapshot_token_atomic(dir: &Path, token: &[u8; 32]) -> Result<(), SnapshotError> {
    fs::create_dir_all(dir)?;
    set_dir_nocow(dir);
    let tmp_path = dir.join(format!("{TOKEN_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    open_opts.mode(0o600);
    let mut file = open_opts.open(&tmp_path)?;
    file.write_all(token)?;
    file.sync_all()?;
    drop(file);

    #[cfg(target_os = "linux")]
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_path, dir.join(TOKEN_FILENAME))?;
    Ok(())
}

pub fn write_snapshot_meta_atomic(dir: &Path, meta: &SnapshotMeta) -> Result<(), SnapshotError> {
    fs::create_dir_all(dir)?;
    set_dir_nocow(dir);
    let tmp_path = dir.join(format!("{META_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    let bytes = serde_json::to_vec_pretty(meta)?;
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    open_opts.mode(0o644);
    let mut file = open_opts.open(&tmp_path)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp_path, dir.join(META_FILENAME))?;
    restore_snapshot_dir_ownership_if_root(dir);
    Ok(())
}

/// When running elevated as `root` (via `sudo`/`pkexec`) against a regular user's cache directory,
/// snapshot artifacts such as `snapshot.token` (`0600`) and `vmstate.bin` (`0600`) would otherwise
/// remain owned by `root:root`, blocking subsequent non-root runs from reading or refreshing the
/// user's own FAST_BOOT cache. Restore ownership of the snapshot directory and its files to the
/// cache owner when an invoking non-root user can be identified.
#[cfg(target_os = "linux")]
fn restore_snapshot_dir_ownership_if_root(dir: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    if unsafe { libc::geteuid() } != 0 {
        return;
    }

    let mut target_owner: Option<(u32, u32)> = None;
    for ancestor in dir.ancestors().skip(1).take(4) {
        if let Ok(meta) = fs::metadata(ancestor) {
            if meta.uid() != 0 {
                target_owner = Some((meta.uid(), meta.gid()));
                break;
            }
        }
    }
    if target_owner.is_none() {
        let uid_env = std::env::var("SUDO_UID")
            .ok()
            .or_else(|| std::env::var("ANYMACFS_ELEVATE_FROM_UID").ok())
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&u| u != 0);
        let gid_env = std::env::var("SUDO_GID")
            .ok()
            .or_else(|| std::env::var("ANYMACFS_ELEVATE_FROM_GID").ok())
            .and_then(|v| v.trim().parse::<u32>().ok());
        if let Some(uid) = uid_env {
            target_owner = Some((uid, gid_env.unwrap_or(uid)));
        }
    }

    let Some((uid, gid)) = target_owner else {
        return;
    };

    let chown_path = |p: &Path| {
        if let Ok(cstr) = CString::new(p.as_os_str().as_bytes()) {
            let _ = unsafe { libc::lchown(cstr.as_ptr(), uid, gid) };
        }
    };

    if let Some(parent) = dir.parent() {
        if fs::metadata(parent).map(|m| m.uid() == 0).unwrap_or(false) {
            chown_path(parent);
        }
    }
    chown_path(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            chown_path(&entry.path());
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn restore_snapshot_dir_ownership_if_root(_dir: &Path) {}

pub fn copy_file_atomic(src: &Path, dst: &Path) -> Result<(), SnapshotError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = dst.with_extension(format!("tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    fs::copy(src, &tmp_path)?;
    let f = fs::OpenOptions::new().read(true).write(true).open(&tmp_path)?;
    f.sync_all()?;
    drop(f);

    fs::rename(&tmp_path, dst)?;
    Ok(())
}

pub fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn build_save_migrate_uri_with_exe(exe: &Path, tmp_vmstate_path: &Path) -> String {
    format!(
        "exec:{} __internal-zstd --compress {}",
        shell_single_quote(&exe.to_string_lossy()),
        shell_single_quote(&tmp_vmstate_path.to_string_lossy())
    )
}

pub fn build_restore_incoming_uri_with_exe(exe: &Path, vmstate_path: &Path) -> String {
    format!(
        "exec:{} __internal-zstd --decompress {}",
        shell_single_quote(&exe.to_string_lossy()),
        shell_single_quote(&vmstate_path.to_string_lossy())
    )
}

pub fn build_save_migrate_uri(tmp_vmstate_path: &Path) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("anymacfs"));
    build_save_migrate_uri_with_exe(&exe, tmp_vmstate_path)
}

pub fn build_restore_incoming_uri(vmstate_path: &Path) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("anymacfs"));
    build_restore_incoming_uri_with_exe(&exe, vmstate_path)
}

/// Builds a QEMU `file:` migration URI for `vmstate.bin` save/restore (normalizing Windows
/// backslashes to forward slashes so QEMU's QAPI URI parser accepts the path cleanly).
pub fn build_file_migrate_uri(vmstate_bin_path: &Path) -> String {
    #[cfg(target_os = "windows")]
    {
        format!("file:{}", vmstate_bin_path.to_string_lossy().replace('\\', "/"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("file:{}", vmstate_bin_path.display())
    }
}

/// Best-effort sets `FS_NOCOW_FL` (`chattr +C`) on `dir` so newly created `ram.bin` avoids
/// multi-GiB copy-on-write write amplification on btrfs. Silently ignored on other filesystems.
pub fn set_dir_nocow(dir: &Path) {
    crate::disk::try_set_nocow(dir);
}

fn lock_file_readonly(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o444))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms)
    }
}

fn remove_possibly_readonly(path: &Path) {
    #[cfg(not(target_os = "linux"))]
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
    let _ = fs::remove_file(path);
}

/// Verifies `tmp_ram` size, flushes it to disk, locks permissions to `0444`, and atomically
/// renames it to `dst_ram`. Caller MUST have already terminated the `share=on` QEMU process.
pub fn finalize_ram_file_readonly(
    tmp_ram: &Path,
    dst_ram: &Path,
    expected_bytes: u64,
) -> Result<(), SnapshotError> {
    let meta = fs::metadata(tmp_ram)?;
    if !meta.is_file() || meta.len() != expected_bytes {
        return Err(SnapshotError::MigrationFailed(format!(
            "temporary RAM snapshot {} has size {} bytes (expected {} bytes)",
            tmp_ram.display(),
            meta.len(),
            expected_bytes
        )));
    }
    let f = fs::OpenOptions::new().read(true).write(true).open(tmp_ram)?;
    f.sync_all()?;
    drop(f);

    lock_file_readonly(tmp_ram)?;
    remove_possibly_readonly(dst_ram);
    fs::rename(tmp_ram, dst_ram)?;
    Ok(())
}

/// Fast zero check for sparse RAM dumping (checks 16 bytes per iteration via `u128`).
fn is_all_zero(buf: &[u8]) -> bool {
    let (prefix, aligned, suffix) = unsafe { buf.align_to::<u128>() };
    prefix.iter().all(|&b| b == 0)
        && aligned.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// Probes available writable bytes on `dir` using POSIX `statvfs(2)`.
/// Returns `None` if `dir` does not exist, is mounted read-only, or on non-Linux hosts.
pub fn probe_dir_avail_bytes(dir: &Path) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let c_path = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc != 0 {
            return None;
        }
        if (st.f_flag & libc::ST_RDONLY) != 0 {
            return None;
        }
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        None
    }
}

/// Sequentially copies `expected_bytes` from `src` (starting at offset 0) into `tmp_ram`, skipping
/// all-zero chunks sparsely via `seek` + `set_len`, then `fsync`, `chmod 0444`, and atomically
/// renames `tmp_ram` to `dst_ram`. Returns `(written_bytes, sparse_zero_bytes)`.
pub fn copy_sparse_to_readonly(
    src: &mut File,
    tmp_ram: &Path,
    dst_ram: &Path,
    expected_bytes: u64,
) -> Result<(u64, u64), SnapshotError> {
    // 1 MiB chunks give fast sequential I/O while keeping sparse zero-hole granularity tight.
    const CHUNK_SIZE: usize = 1024 * 1024;

    src.seek(SeekFrom::Start(0))?;
    remove_possibly_readonly(tmp_ram);
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    open_opts.mode(0o644);
    let mut dst = open_opts.open(tmp_ram)?;

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut total_read: u64 = 0;
    let mut written_bytes: u64 = 0;
    let mut sparse_zero_bytes: u64 = 0;
    let mut pending_zero_skip: u64 = 0;

    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match src.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(SnapshotError::Io(e)),
            }
        }
        if filled == 0 {
            break;
        }

        let slice = &buf[..filled];
        total_read = total_read.saturating_add(filled as u64);
        if total_read > expected_bytes {
            return Err(SnapshotError::MigrationFailed(format!(
                "staged RAM read exceeded expected size ({total_read} > {expected_bytes} bytes)"
            )));
        }

        if is_all_zero(slice) {
            pending_zero_skip = pending_zero_skip.saturating_add(filled as u64);
            sparse_zero_bytes = sparse_zero_bytes.saturating_add(filled as u64);
        } else {
            if pending_zero_skip > 0 {
                dst.seek(SeekFrom::Current(pending_zero_skip as i64))?;
                pending_zero_skip = 0;
            }
            dst.write_all(slice)?;
            written_bytes = written_bytes.saturating_add(filled as u64);
        }
    }

    if total_read != expected_bytes {
        return Err(SnapshotError::MigrationFailed(format!(
            "staged RAM copy truncated: read {total_read} bytes, expected {expected_bytes} bytes"
        )));
    }

    dst.set_len(expected_bytes)?;
    dst.sync_all()?;
    drop(dst);

    lock_file_readonly(tmp_ram)?;
    remove_possibly_readonly(dst_ram);
    fs::rename(tmp_ram, dst_ram)?;

    Ok((written_bytes, sparse_zero_bytes))
}

/// Copies a staged tmpfs RAM file (`src_ram`) sparsely into `tmp_ram` -> `0444` `dst_ram`.
pub fn copy_staged_ram_to_readonly(
    src_ram: &Path,
    tmp_ram: &Path,
    dst_ram: &Path,
    expected_bytes: u64,
) -> Result<(u64, u64), SnapshotError> {
    let mut src = File::open(src_ram)?;
    copy_sparse_to_readonly(&mut src, tmp_ram, dst_ram, expected_bytes)
}

/// Validates that an `x-ignore-shared` `vmstate.bin` did not silently include guest RAM.
/// A genuine `x-ignore-shared` vmstate is ~2-10 MiB; anything >= `ram_bytes / 2` (for RAM >= 64 MiB)
/// proves QEMU did not ignore the RAMBlock (e.g. missing `RAM_NAMED_FILE`).
pub fn validate_x_ignore_shared_vmstate_size(
    vmstate_bytes: u64,
    expected_ram_bytes: u64,
) -> Result<(), SnapshotError> {
    if vmstate_bytes == 0 {
        return Err(SnapshotError::MigrationFailed(
            "x-ignore-shared snapshot produced an empty vmstate.bin file".into(),
        ));
    }
    let max_expected = (expected_ram_bytes / 2).max(64 * 1024 * 1024);
    if expected_ram_bytes >= 64 * 1024 * 1024 && vmstate_bytes >= max_expected {
        return Err(SnapshotError::MigrationFailed(format!(
            "x-ignore-shared vmstate.bin is unexpectedly large ({} MiB for {} MiB RAM); QEMU did not ignore RAMBlock",
            vmstate_bytes / (1024 * 1024),
            expected_ram_bytes / (1024 * 1024)
        )));
    }
    Ok(())
}

pub fn check_zstd_available() -> Result<(), SnapshotError> {
    let exe = std::env::current_exe().map_err(|e| {
        SnapshotError::ZstdUnavailable(format!("failed resolving current executable: {e}"))
    })?;
    if !exe.is_file() {
        return Err(SnapshotError::ZstdUnavailable(format!(
            "current executable is not a regular file: {}",
            exe.display()
        )));
    }
    Ok(())
}

pub fn probe_qemu_version(qemu_bin: &Path) -> Option<String> {
    let mut cmd = Command::new(qemu_bin);
    cmd.arg("--version");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

pub fn format_utc_rfc3339(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (epoch 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tmp_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("test-snapshot-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_expectation() -> SnapshotExpectation {
        SnapshotExpectation {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            boot_sig: "deadbeef1234".into(),
            net_kind: "tap+vhost".into(),
            mtu: 9000,
            agent_port: 19999,
            recovery_bus: RecoveryBus::VirtioBlk,
            net_multi_queue: Some(true),
            qemu_version: Some("QEMU emulator version 11.1.4".into()),
            device_layout: Some("rev2;net=tap(mq=1,vhost=1);hotplug=test".into()),
            vsock_cid: None,
            snapshot_mode: SnapshotMode::Zstd,
            target_logical_block_size: 512,
        }
    }

    fn write_valid_snapshot(dir: &Path, exp: &SnapshotExpectation, token: &[u8; 32]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(VMSTATE_FILENAME), b"zstd-vmstate-bytes").unwrap();
        fs::write(dir.join(OVMF_VARS_FILENAME), b"ovmf-vars-bytes").unwrap();
        write_snapshot_token_atomic(dir, token).unwrap();
        write_snapshot_meta_atomic(dir, &exp.to_meta()).unwrap();
    }

    #[test]
    fn snapshot_dir_formats_expected_layout() {
        let cache = Path::new("/cache");
        assert_eq!(
            snapshot_dir(cache, MacOsVersion::Sequoia, 4, 4096),
            PathBuf::from("/cache/snapshots/sequoia-4c-4096m")
        );
        assert_eq!(
            snapshot_dir(cache, MacOsVersion::Sonoma, 8, 8192),
            PathBuf::from("/cache/snapshots/sonoma-8c-8192m")
        );
        assert_eq!(
            snapshot_dir(cache, MacOsVersion::Ventura, 2, 2048),
            PathBuf::from("/cache/snapshots/ventura-2c-2048m")
        );
    }

    #[test]
    fn write_snapshot_token_sets_0600_permissions_and_roundtrips() {
        let tmp = test_tmp_dir("token-perms");
        let token = [0x5Au8; 32];
        write_snapshot_token_atomic(&tmp, &token).unwrap();

        let token_path = tmp.join(TOKEN_FILENAME);
        #[cfg(target_os = "linux")]
        {
            let mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = read_snapshot_token(&token_path).unwrap();
        assert_eq!(*loaded, token);

        // Overly permissive permissions must be rejected on Linux
        #[cfg(target_os = "linux")]
        {
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_snapshot_token(&token_path).is_err());
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn snapshot_meta_validation_checks_all_fields_and_token_permissions() {
        let tmp = test_tmp_dir("validate");
        let exp = sample_expectation();
        let dir = snapshot_dir(&tmp, exp.macos_version, exp.cpu_cores, exp.ram_mib);
        let token = [0x33u8; 32];

        assert!(!is_snapshot_valid(&dir, &exp));

        write_valid_snapshot(&dir, &exp, &token);
        assert!(is_snapshot_valid(&dir, &exp));

        // Case-insensitive MAC address match succeeds
        let mut mac_lower = exp.clone();
        mac_lower.mac_address = "00:16:cb:11:22:33".into();
        assert!(is_snapshot_valid(&dir, &mac_lower));

        // Mismatch on any critical field invalidates snapshot
        let mut bad = exp.clone();
        bad.macos_version = MacOsVersion::Sonoma;
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.cpu_cores = 8;
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.ram_mib = 8192;
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.mac_address = "00:16:CB:99:88:77".into();
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.boot_sig = "changed-sig".into();
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.net_kind = "slirp".into();
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.mtu = 1500;
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.agent_port = 29999;
        assert!(!is_snapshot_valid(&dir, &bad));

        let mut bad = exp.clone();
        bad.recovery_bus = RecoveryBus::Sata;
        assert!(!is_snapshot_valid(&dir, &bad));

        // Permissive token permissions invalidate snapshot on Linux
        #[cfg(target_os = "linux")]
        {
            fs::set_permissions(dir.join(TOKEN_FILENAME), fs::Permissions::from_mode(0o640))
                .unwrap();
            assert!(!is_snapshot_valid(&dir, &exp));
            fs::set_permissions(dir.join(TOKEN_FILENAME), fs::Permissions::from_mode(0o600))
                .unwrap();
            assert!(is_snapshot_valid(&dir, &exp));
        }

        // Empty vmstate.zst invalidates snapshot
        fs::write(dir.join(VMSTATE_FILENAME), b"").unwrap();
        assert!(!is_snapshot_valid(&dir, &exp));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn list_and_clear_snapshots_filters_by_version_or_all() {
        let tmp = test_tmp_dir("list-clear");
        let seq = sample_expectation();
        let mut son = sample_expectation();
        son.macos_version = MacOsVersion::Sonoma;

        let seq_dir = snapshot_dir(&tmp, seq.macos_version, seq.cpu_cores, seq.ram_mib);
        let son_dir = snapshot_dir(&tmp, son.macos_version, son.cpu_cores, son.ram_mib);
        write_valid_snapshot(&seq_dir, &seq, &[0x11u8; 32]);
        write_valid_snapshot(&son_dir, &son, &[0x22u8; 32]);

        let listed = list_snapshots(&tmp).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].dir_name, "sequoia-4c-4096m");
        assert!(listed[0].complete_files);
        assert_eq!(listed[1].dir_name, "sonoma-4c-4096m");
        assert!(listed[1].complete_files);

        // Clear only Sonoma
        let removed_son = clear_snapshots(&tmp, Some(MacOsVersion::Sonoma)).unwrap();
        assert_eq!(removed_son, 1);
        assert!(!son_dir.exists());
        assert!(seq_dir.exists());

        // Clear all remaining
        let removed_all = clear_snapshots(&tmp, None).unwrap();
        assert_eq!(removed_all, 1);
        assert!(list_snapshots(&tmp).unwrap().is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn shell_quoting_and_zstd_uris() {
        let exe = Path::new("/opt/bin/anymacfs");
        assert_eq!(
            build_save_migrate_uri_with_exe(exe, Path::new("/cache/snapshots/a/vmstate.zst.tmp")),
            "exec:'/opt/bin/anymacfs' __internal-zstd --compress '/cache/snapshots/a/vmstate.zst.tmp'"
        );
        assert_eq!(
            build_restore_incoming_uri_with_exe(exe, Path::new("/cache/snapshots/a'b/vmstate.zst")),
            "exec:'/opt/bin/anymacfs' __internal-zstd --decompress '/cache/snapshots/a'\\''b/vmstate.zst'"
        );

        let quoted_exe = Path::new("/tmp/it's/anymacfs");
        assert_eq!(
            build_save_migrate_uri_with_exe(quoted_exe, Path::new("/tmp/out.zst")),
            "exec:'/tmp/it'\\''s/anymacfs' __internal-zstd --compress '/tmp/out.zst'"
        );
        assert!(check_zstd_available().is_ok());
    }

    #[test]
    fn builtin_zstd_stream_roundtrip() {
        use std::io::{BufReader, BufWriter, Cursor};

        let tmp = test_tmp_dir("zstd-roundtrip");
        let zst_path = tmp.join("state.zst");
        let payload = b"anymacfs-vmstate-payload-".repeat(4096);

        {
            let file = File::create(&zst_path).unwrap();
            let mut encoder = zstd::stream::Encoder::new(BufWriter::new(file), 1).unwrap();
            let _ = encoder.multithread(2);
            std::io::copy(&mut Cursor::new(&payload), &mut encoder).unwrap();
            let mut inner = encoder.finish().unwrap();
            inner.flush().unwrap();
            inner.get_ref().sync_all().unwrap();
        }

        let mut decoded = Vec::new();
        {
            let file = File::open(&zst_path).unwrap();
            let mut decoder = zstd::stream::Decoder::new(BufReader::new(file)).unwrap();
            std::io::copy(&mut decoder, &mut decoded).unwrap();
        }
        assert_eq!(decoded, payload);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn utc_rfc3339_formatting_epoch_and_known_date() {
        assert_eq!(format_utc_rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let ts = UNIX_EPOCH + std::time::Duration::from_secs(1_735_689_600);
        assert_eq!(format_utc_rfc3339(ts), "2025-01-01T00:00:00Z");
    }

    #[test]
    fn validate_rejects_legacy_or_mismatched_device_layout() {
        let tmp = test_tmp_dir("device-layout");
        let token = [0x42u8; 32];
        let mut legacy = sample_expectation();
        legacy.device_layout = None;
        write_valid_snapshot(&tmp, &legacy, &token);

        let expected = sample_expectation();
        let err = validate_snapshot(&tmp, &expected).unwrap_err();
        assert!(err.contains("device_layout"), "unexpected error: {err}");

        let mut other = expected.clone();
        other.device_layout = Some("rev2;net=tap(mq=1,vhost=1);hotplug=nvme-rp".into());
        write_valid_snapshot(&tmp, &other, &token);
        let err2 = validate_snapshot(&tmp, &expected).unwrap_err();
        assert!(err2.contains("device_layout"), "unexpected error: {err2}");

        write_valid_snapshot(&tmp, &expected, &token);
        assert!(validate_snapshot(&tmp, &expected).is_ok());

        // Vsock CID tracking & mismatch rejection + peek_snapshot_vsock_cid
        let mut vsock_exp = expected.clone();
        vsock_exp.net_kind = "vsock".into();
        vsock_exp.mtu = 0;
        vsock_exp.net_multi_queue = None;
        vsock_exp.device_layout = Some("rev2;net=vsock;hotplug=qemu-xhci".into());
        vsock_exp.vsock_cid = Some(100);
        write_valid_snapshot(&tmp, &vsock_exp, &token);
        assert_eq!(peek_snapshot_vsock_cid(&tmp), Some(100));
        assert!(validate_snapshot(&tmp, &vsock_exp).is_ok());

        let mut other_cid = vsock_exp.clone();
        other_cid.vsock_cid = Some(101);
        let err3 = validate_snapshot(&tmp, &other_cid).unwrap_err();
        assert!(err3.contains("vsock_cid"), "unexpected error: {err3}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn shared_ram_snapshot_validation_and_finalize_enforce_immutability() {
        let tmp = test_tmp_dir("shared-ram");
        let token = [0x77u8; 32];

        let mut exp = sample_expectation();
        exp.ram_mib = 1; // 1 MiB for fast unit test
        exp.net_kind = "vsock".into();
        exp.mtu = 0;
        exp.net_multi_queue = None;
        exp.vsock_cid = Some(100);
        exp.snapshot_mode = SnapshotMode::SharedRam;
        exp.device_layout = Some(device_layout_tag(
            &NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            "virtio-blk-swap",
        ));

        let snap_dir = snapshot_dir(&tmp, exp.macos_version, exp.cpu_cores, exp.ram_mib);
        fs::create_dir_all(&snap_dir).unwrap();
        let paths = SnapshotPaths::from_dir(&snap_dir);

        // Finalize ram.bin atomically with 0444 permissions
        let tmp_ram = snap_dir.join("ram.bin.tmp");
        fs::write(&tmp_ram, vec![0xABu8; 1024 * 1024]).unwrap();
        finalize_ram_file_readonly(&tmp_ram, &paths.ram_bin, 1024 * 1024).unwrap();
        assert!(!tmp_ram.exists());
        #[cfg(target_os = "linux")]
        assert_eq!(
            fs::metadata(&paths.ram_bin).unwrap().permissions().mode() & 0o777,
            0o444
        );
        #[cfg(not(target_os = "linux"))]
        assert!(fs::metadata(&paths.ram_bin).unwrap().permissions().readonly());

        fs::write(&paths.vmstate_bin, b"qemu-vmstate-bin").unwrap();
        fs::write(&paths.ovmf_vars, b"ovmf-vars").unwrap();
        write_snapshot_token_atomic(&snap_dir, &token).unwrap();
        write_snapshot_meta_atomic(&snap_dir, &exp.to_meta()).unwrap();

        assert!(validate_snapshot(&snap_dir, &exp).is_ok());

        // list_snapshots recognizes SharedRam snapshots and sums vmstate.bin + ram.bin
        let listed = list_snapshots(&tmp).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].complete_files);
        assert_eq!(listed[0].vmstate_bytes, 1024 * 1024 + 16);

        // Expecting Zstd against a SharedRam snapshot must fail cleanly
        let mut zstd_exp = exp.clone();
        zstd_exp.snapshot_mode = SnapshotMode::Zstd;
        let err_mode = validate_snapshot(&snap_dir, &zstd_exp).unwrap_err();
        assert!(err_mode.contains("snapshot_mode"), "unexpected: {err_mode}");

        // Writable ram.bin must be rejected (protects against CoW mutation bugs)
        #[cfg(target_os = "linux")]
        fs::set_permissions(&paths.ram_bin, fs::Permissions::from_mode(0o644)).unwrap();
        #[cfg(not(target_os = "linux"))]
        {
            let mut perms = fs::metadata(&paths.ram_bin).unwrap().permissions();
            perms.set_readonly(false);
            fs::set_permissions(&paths.ram_bin, perms).unwrap();
        }
        let err_perm = validate_snapshot(&snap_dir, &exp).unwrap_err();
        assert!(err_perm.contains("writable"), "unexpected: {err_perm}");

        // Wrong ram.bin size must be rejected
        fs::write(&paths.ram_bin, b"too-short").unwrap();
        lock_file_readonly(&paths.ram_bin).unwrap();
        let err_sz = validate_snapshot(&snap_dir, &exp).unwrap_err();
        assert!(err_sz.contains("size mismatch"), "unexpected: {err_sz}");

        #[cfg(target_os = "windows")]
        assert_eq!(SnapshotMode::DEFAULT, SnapshotMode::File);
        #[cfg(not(target_os = "windows"))]
        assert_eq!(SnapshotMode::DEFAULT, SnapshotMode::SharedRam);
        assert_eq!(SnapshotMode::parse("file"), Some(SnapshotMode::File));
        assert_eq!(SnapshotMode::parse("zstd"), Some(SnapshotMode::Zstd));
        assert_eq!(
            SnapshotMode::parse("shared-ram"),
            Some(SnapshotMode::SharedRam)
        );
        assert_eq!(
            build_file_migrate_uri(Path::new("/cache/snap/vmstate.bin")),
            "file:/cache/snap/vmstate.bin"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn copy_staged_ram_skips_zero_holes_locks_0444_and_guards_vmstate_size() {
        let tmp = test_tmp_dir("staged-ram-sparse");
        let total = 4 * 1024 * 1024u64; // 4 MiB: [0..1M zero] [1M..2M data] [2M..4M zero]

        let staged = tmp.join("staged-ram.bin");
        let mut expected = vec![0u8; total as usize];
        for (i, b) in expected[1024 * 1024..2 * 1024 * 1024].iter_mut().enumerate() {
            *b = ((i % 251) as u8).wrapping_add(1);
        }
        fs::write(&staged, &expected).unwrap();

        let tmp_ram = tmp.join("ram.bin.tmp");
        let dst_ram = tmp.join("ram.bin");
        let (written, skipped) =
            copy_staged_ram_to_readonly(&staged, &tmp_ram, &dst_ram, total).unwrap();

        assert_eq!(written, 1024 * 1024);
        assert_eq!(skipped, 3 * 1024 * 1024);
        assert!(!tmp_ram.exists());
        #[cfg(target_os = "linux")]
        assert_eq!(
            fs::metadata(&dst_ram).unwrap().permissions().mode() & 0o777,
            0o444
        );
        #[cfg(not(target_os = "linux"))]
        assert!(fs::metadata(&dst_ram).unwrap().permissions().readonly());
        let dumped = fs::read(&dst_ram).unwrap();
        assert_eq!(dumped.len(), total as usize);
        assert_eq!(dumped, expected);

        // Guard rejects multi-GiB vmstate.bin (catches missing RAM_NAMED_FILE regressions)
        let four_gib = 4 * 1024 * 1024 * 1024u64;
        assert!(validate_x_ignore_shared_vmstate_size(2_500_000, four_gib).is_ok());
        assert!(validate_x_ignore_shared_vmstate_size(0, four_gib).is_err());
        assert!(validate_x_ignore_shared_vmstate_size(3_500_000_000, four_gib).is_err());
        #[cfg(target_os = "linux")]
        assert!(probe_dir_avail_bytes(&tmp).unwrap_or(0) > 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn snapshot_dir_and_validation_support_dedicated_4kn_template() {
        let cache = Path::new("/cache");
        assert_eq!(
            snapshot_dir_for_sector_size(cache, MacOsVersion::Sequoia, 4, 4096, 512),
            PathBuf::from("/cache/snapshots/sequoia-4c-4096m")
        );
        assert_eq!(
            snapshot_dir_for_sector_size(cache, MacOsVersion::Sequoia, 4, 4096, 4096),
            PathBuf::from("/cache/snapshots/sequoia-4c-4096m-4kn")
        );

        let tmp = test_tmp_dir("4kn-validate");
        let token = [0x99u8; 32];

        // 512B expectation serializes target_sector_size as None (omitted) for backwards compat.
        let exp_512 = sample_expectation().with_target_logical_block_size(512);
        assert_eq!(exp_512.to_meta().target_sector_size, None);
        let dir_512 = snapshot_dir_for_sector_size(&tmp, exp_512.macos_version, exp_512.cpu_cores, exp_512.ram_mib, 512);
        write_valid_snapshot(&dir_512, &exp_512, &token);
        assert!(validate_snapshot(&dir_512, &exp_512).is_ok());

        // 4Kn expectation rejects a 512B snapshot and vice versa.
        let exp_4kn = sample_expectation().with_target_logical_block_size(4096);
        assert_eq!(exp_4kn.to_meta().target_sector_size, Some(4096));
        let err_mismatch = validate_snapshot(&dir_512, &exp_4kn).unwrap_err();
        assert!(
            err_mismatch.contains("target_sector_size"),
            "unexpected error: {err_mismatch}"
        );

        let dir_4kn = snapshot_dir_for_sector_size(&tmp, exp_4kn.macos_version, exp_4kn.cpu_cores, exp_4kn.ram_mib, 4096);
        write_valid_snapshot(&dir_4kn, &exp_4kn, &token);
        assert!(validate_snapshot(&dir_4kn, &exp_4kn).is_ok());
        assert!(validate_snapshot(&dir_4kn, &exp_512).is_err());

        // clear_snapshots(Some(Sequoia)) removes both 512B and -4kn templates.
        let removed = clear_snapshots(&tmp, Some(MacOsVersion::Sequoia)).unwrap();
        assert_eq!(removed, 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn virtio_blk_swap_unifies_512_and_4kn_into_single_snapshot_template() {
        assert_eq!(DEVICE_LAYOUT_REV, 12);
        let cache = Path::new("/cache");
        assert_eq!(
            normalize_snapshot_sector_size("virtio-blk-swap", 512),
            512
        );
        assert_eq!(
            normalize_snapshot_sector_size("virtio-blk-swap", 4096),
            512
        );
        assert_eq!(normalize_snapshot_sector_size("usb-storage", 4096), 4096);
        assert_eq!(
            snapshot_dir_for_hotplug_bus(
                cache,
                MacOsVersion::Sequoia,
                4,
                4096,
                "virtio-blk-swap",
                4096,
            ),
            PathBuf::from("/cache/snapshots/sequoia-4c-4096m")
        );
        assert_eq!(
            snapshot_dir_for_hotplug_bus(
                cache,
                MacOsVersion::Sequoia,
                4,
                4096,
                "usb-storage",
                4096,
            ),
            PathBuf::from("/cache/snapshots/sequoia-4c-4096m-4kn")
        );

        let tmp = test_tmp_dir("vblk-swap-unified");
        let token = [0xA5u8; 32];
        let net = NetMode::Vsock {
            cid: 100,
            port: 19999,
        };
        let exp_512 = SnapshotExpectation::new(
            MacOsVersion::Sequoia,
            4,
            4096,
            "00:16:CB:11:22:33",
            "deadbeef1234",
            &net,
            19999,
            RecoveryBus::VirtioBlk,
            Some("QEMU emulator version 10.2.4".into()),
            "virtio-blk-swap",
        )
        .with_target_logical_block_size(512);
        let exp_4kn = SnapshotExpectation::new(
            MacOsVersion::Sequoia,
            4,
            4096,
            "00:16:CB:11:22:33",
            "deadbeef1234",
            &net,
            19999,
            RecoveryBus::VirtioBlk,
            Some("QEMU emulator version 10.2.4".into()),
            "virtio-blk-swap",
        )
        .with_target_logical_block_size(4096);

        assert_eq!(exp_4kn.target_logical_block_size, 512);
        assert_eq!(exp_4kn.to_meta().target_sector_size, None);

        // Even if constructed directly with 4096, virtio-blk-swap still normalizes to 512.
        let mut raw_4kn = exp_512.clone();
        raw_4kn.target_logical_block_size = 4096;
        assert_eq!(raw_4kn.to_meta().target_sector_size, None);

        let dir = snapshot_dir_for_hotplug_bus(
            &tmp,
            exp_512.macos_version,
            exp_512.cpu_cores,
            exp_512.ram_mib,
            "virtio-blk-swap",
            4096,
        );
        write_valid_snapshot(&dir, &exp_512, &token);
        assert!(validate_snapshot(&dir, &exp_512).is_ok());
        assert!(validate_snapshot(&dir, &exp_4kn).is_ok());
        assert!(validate_snapshot(&dir, &raw_4kn).is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prewarm_snapshot_files_advises_existing_vmstate_bin_and_ovmf_vars() {
        let tmp = test_tmp_dir("prewarm");
        assert_eq!(prewarm_snapshot_files_unconditional(&tmp), 0);

        let dir_512 = snapshot_dir_for_sector_size(&tmp, MacOsVersion::Sequoia, 4, 4096, 512);
        let dir_4kn = snapshot_dir_for_sector_size(&tmp, MacOsVersion::Sequoia, 4, 4096, 4096);
        fs::create_dir_all(&dir_512).unwrap();
        fs::create_dir_all(&dir_4kn).unwrap();

        fs::write(dir_512.join(VMSTATE_BIN_FILENAME), b"vmstate-512").unwrap();
        fs::write(dir_512.join(OVMF_VARS_FILENAME), b"ovmf-512").unwrap();
        fs::write(dir_4kn.join(VMSTATE_BIN_FILENAME), b"vmstate-4kn").unwrap();
        // Empty OVMF_VARS.fd in 4kn dir should be skipped.
        fs::write(dir_4kn.join(OVMF_VARS_FILENAME), b"").unwrap();

        let advised = prewarm_snapshot_files_unconditional(&tmp);
        assert_eq!(advised, 3);

        let _ = fs::remove_dir_all(&tmp);
    }
}
