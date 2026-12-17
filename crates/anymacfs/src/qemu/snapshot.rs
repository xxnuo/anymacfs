use std::fs::{self, File, OpenOptions};
use std::io::Write;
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
pub const OVMF_VARS_FILENAME: &str = "OVMF_VARS.fd";
pub const TOKEN_FILENAME: &str = "snapshot.token";
pub const META_FILENAME: &str = "snapshot.meta.json";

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
}

/// Bump whenever any guest-visible QEMU device parameter that is part of the saved vmstate changes
/// (virtio-net queues/vectors/features, xhci/PCIe topology, ...). Old snapshots then fail
/// validation and are rebuilt by a cold boot.
pub const DEVICE_LAYOUT_REV: u32 = 2;

/// Builds the `device_layout` fingerprint for a net mode + hotplug bus tag.
pub fn device_layout_tag(net_mode: &NetMode, hotplug_tag: &str) -> String {
    let net = match net_mode {
        NetMode::Vsock { .. } => "vsock".to_string(),
        NetMode::Tap {
            multi_queue, vhost, ..
        } => format!("tap(mq={},vhost={})", u8::from(*multi_queue), u8::from(*vhost)),
        NetMode::Slirp { .. } => "slirp".to_string(),
    };
    format!("rev{DEVICE_LAYOUT_REV};net={net};hotplug={hotplug_tag}")
}

impl SnapshotExpectation {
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
        }
    }

    pub fn to_meta(&self) -> SnapshotMeta {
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
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPaths {
    pub dir: PathBuf,
    pub vmstate_zst: PathBuf,
    pub ovmf_vars: PathBuf,
    pub token: PathBuf,
    pub meta: PathBuf,
}

impl SnapshotPaths {
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self {
            vmstate_zst: dir.join(VMSTATE_FILENAME),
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
        NetMode::Slirp { .. } => "slirp",
    }
}

pub fn net_multi_queue_flag(mode: &NetMode) -> Option<bool> {
    match mode {
        NetMode::Tap { multi_queue, .. } => Some(*multi_queue),
        NetMode::Vsock { .. } | NetMode::Slirp { .. } => None,
    }
}

pub fn net_vsock_cid(mode: &NetMode) -> Option<u32> {
    match mode {
        NetMode::Vsock { cid, .. } => Some(*cid),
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

pub fn snapshot_dir(
    cache_dir: &Path,
    macos_version: MacOsVersion,
    cpu_cores: u32,
    ram_mib: u64,
) -> PathBuf {
    snapshots_root(cache_dir).join(format!(
        "{}-{cpu_cores}c-{ram_mib}m",
        macos_version.as_str()
    ))
}

pub fn validate_snapshot(dir: &Path, expected: &SnapshotExpectation) -> Result<SnapshotMeta, String> {
    if !dir.is_dir() {
        return Err(format!("snapshot directory missing: {}", dir.display()));
    }

    let paths = SnapshotPaths::from_dir(dir);

    for (label, path) in [
        (VMSTATE_FILENAME, &paths.vmstate_zst),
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

        let vmstate_bytes = fs::metadata(&paths.vmstate_zst)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);

        let complete_files = vmstate_bytes > 0
            && fs::metadata(&paths.ovmf_vars)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false)
            && fs::metadata(&paths.token)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false)
            && fs::metadata(&paths.meta)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false);

        let meta = fs::read(&paths.meta)
            .ok()
            .and_then(|b| serde_json::from_slice::<SnapshotMeta>(&b).ok());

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
    let mode = meta.permissions().mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Err(SnapshotError::InvalidToken(format!(
            "{} has insecure permissions {:04o} (expected 0600)",
            path.display(),
            mode
        )));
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
    let tmp_path = dir.join(format!("{TOKEN_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)?;
    file.write_all(token)?;
    file.sync_all()?;
    drop(file);

    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_path, dir.join(TOKEN_FILENAME))?;
    Ok(())
}

pub fn write_snapshot_meta_atomic(dir: &Path, meta: &SnapshotMeta) -> Result<(), SnapshotError> {
    fs::create_dir_all(dir)?;
    let tmp_path = dir.join(format!("{META_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    let bytes = serde_json::to_vec_pretty(meta)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp_path)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp_path, dir.join(META_FILENAME))?;
    Ok(())
}

pub fn copy_file_atomic(src: &Path, dst: &Path) -> Result<(), SnapshotError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = dst.with_extension(format!("tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    fs::copy(src, &tmp_path)?;
    let f = File::open(&tmp_path)?;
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
    let out = Command::new(qemu_bin)
        .arg("--version")
        .output()
        .ok()?;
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
        let mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = read_snapshot_token(&token_path).unwrap();
        assert_eq!(*loaded, token);

        // Overly permissive permissions must be rejected
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_snapshot_token(&token_path).is_err());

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

        // Permissive token permissions invalidate snapshot
        fs::set_permissions(dir.join(TOKEN_FILENAME), fs::Permissions::from_mode(0o640)).unwrap();
        assert!(!is_snapshot_valid(&dir, &exp));
        fs::set_permissions(dir.join(TOKEN_FILENAME), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(is_snapshot_valid(&dir, &exp));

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
}
