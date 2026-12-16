use std::env;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anymacfs_dmg::MacOsVersion;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid configuration value for {key}: {reason}")]
    InvalidValue { key: &'static str, reason: String },

    #[error("missing required setting: {0}")]
    MissingRequired(&'static str),

    #[error("failed reading KEY_FILE '{path}': {source}")]
    KeyFileIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Redacted, zeroized-on-drop secret string wrapper (used for `PASSPHRASE` and `WEB_TOKEN`).
#[derive(Clone, PartialEq, Eq, Default, Zeroize, ZeroizeOnDrop)]
pub struct SecretString(String);

#[allow(dead_code)]
impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn into_bytes(mut self) -> Vec<u8> {
        let out = self.0.as_bytes().to_vec();
        self.0.zeroize();
        out
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("<empty>")
        } else {
            f.write_str("<redacted>")
        }
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskBus {
    Auto,
    Nvme,
    VirtioBlk,
    Sata,
    Usb,
}

impl DiskBus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvme => "nvme",
            Self::VirtioBlk => "virtio-blk",
            Self::Sata => "sata",
            Self::Usb => "usb",
        }
    }

    /// Resolves `Auto` to the default high-throughput bus (`nvme` unless overridden after M1 benchmarks).
    pub const fn resolve_effective(self) -> Self {
        match self {
            Self::Auto => Self::Nvme,
            other => other,
        }
    }
}

impl fmt::Display for DiskBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DiskBus {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "nvme" => Ok(Self::Nvme),
            "virtio-blk" | "virtio" | "virtio_blk" => Ok(Self::VirtioBlk),
            "sata" | "ahci" | "ide" => Ok(Self::Sata),
            "usb" | "xhci" => Ok(Self::Usb),
            other => Err(ConfigError::InvalidValue {
                key: "DISK_BUS",
                reason: format!("unsupported disk bus '{other}' (expected auto|nvme|virtio-blk|sata|usb)"),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecoveryBus {
    VirtioBlk,
    Sata,
}

impl Default for RecoveryBus {
    fn default() -> Self {
        Self::VirtioBlk
    }
}

impl FromStr for RecoveryBus {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "virtio-blk" | "virtio" => Ok(Self::VirtioBlk),
            "sata" | "ahci" | "ide" => Ok(Self::Sata),
            other => Err(ConfigError::InvalidValue {
                key: "RECOVERY_BUS",
                reason: format!("unsupported recovery bus '{other}' (expected virtio-blk|sata)"),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MacOsVersionArg {
    Sequoia,
    Sonoma,
    Ventura,
}

impl From<MacOsVersionArg> for MacOsVersion {
    fn from(v: MacOsVersionArg) -> Self {
        match v {
            MacOsVersionArg::Sequoia => MacOsVersion::Sequoia,
            MacOsVersionArg::Sonoma => MacOsVersion::Sonoma,
            MacOsVersionArg::Ventura => MacOsVersion::Ventura,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "anymacfs",
    version,
    about = "Linux headless APFS/HFS+ mount orchestrator via macOS Recovery + QEMU/KVM + FUSE3",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Increase diagnostic logging (equivalent to DEBUG=true)
    #[arg(long, global = true)]
    pub debug: bool,

    /// Cache directory for Apple Recovery DMGs, boot.img, and snapshots (env: CACHE_DIR)
    #[arg(long, global = true)]
    pub cache_dir: Option<PathBuf>,

    /// Assets directory containing opencore/, ovmf/, guest/launch.sh (env: ASSETS_DIR)
    #[arg(long, global = true)]
    pub assets_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Default mount arguments when no subcommand is given
    #[command(flatten)]
    pub default_mount: MountArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Scan host block devices and image files for APFS/HFS+/CoreStorage partitions (no VM boot)
    List(ListArgs),

    /// Mount an APFS/HFS+ block device or image onto a Linux FUSE3 mountpoint
    Mount(MountArgs),

    /// Cleanly unmount and eject a mounted APFS/HFS+ target
    Unmount(UnmountArgs),

    /// Show status of a running anymacfs instance
    Status(StatusArgs),

    /// Attach an interactive shell to the running container or macOS Recovery guest
    Shell(ShellArgs),

    /// Start the WebUI / REST API / Web Terminal management server
    #[command(visible_alias = "serve")]
    Web(WebArgs),

    /// Manage cached Apple Recovery DMGs, boot.img, and FAST_BOOT snapshots
    Cache(CacheArgs),

    /// Run built-in I/O and boot latency benchmarks
    Bench(BenchArgs),

    /// M1 PoC probe: pull/verify Recovery DMG, boot headless VM, run OP_AUTH + OP_PING + OP_LIST_DISKS + OP_SHUTDOWN
    Probe(ProbeArgs),
}

#[derive(Debug, Args, Default, Clone)]
pub struct ListArgs {
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,

    /// Optional raw/qcow2 image paths to inspect alongside /sys/block
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct MountArgs {
    /// Block device (/dev/sdX, /dev/nvmeXnY) or disk image (.img, .raw, .qcow2)
    pub target: Option<String>,

    /// Linux FUSE3 mount point (default: /mnt/apfs)
    pub mount_point: Option<PathBuf>,

    /// Mount strictly read-only across QEMU, macOS guest, and Linux FUSE3
    #[arg(long)]
    pub read_only: bool,

    /// Ignore macOS ownership/permissions and map all files to PUID/PGID (default: true)
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub ignore_permissions: Option<bool>,

    /// Host UID mapped when IGNORE_PERMISSIONS=true
    #[arg(long)]
    pub puid: Option<u32>,

    /// Host GID mapped when IGNORE_PERMISSIONS=true
    #[arg(long)]
    pub pgid: Option<u32>,

    /// Specific APFS/HFS+ volume name or UUID to expose at root
    #[arg(long)]
    pub volume: Option<String>,

    /// FileVault passphrase file path
    #[arg(long)]
    pub key_file: Option<PathBuf>,

    /// FileVault passphrase (prefer PASSPHRASE env var or KEY_FILE to avoid process list exposure)
    #[arg(long)]
    pub passphrase: Option<String>,

    /// macOS Recovery release (sequoia | sonoma | ventura)
    #[arg(long, value_enum)]
    pub macos_version: Option<MacOsVersionArg>,

    /// Target disk bus inside QEMU (auto | nvme | virtio-blk | sata | usb)
    #[arg(long, value_enum)]
    pub disk_bus: Option<DiskBus>,

    /// Recovery DMG / OpenCore boot disk bus inside QEMU (virtio-blk | sata)
    #[arg(long, value_enum)]
    pub recovery_bus: Option<RecoveryBus>,

    /// Enable FAST_BOOT QMP snapshot restore + USB hotplug
    #[arg(long)]
    pub fast_boot: bool,

    /// Disable embedded WebUI server
    #[arg(long)]
    pub no_web: bool,

    /// Embedded WebUI HTTP listen port
    #[arg(long)]
    pub web_port: Option<u16>,

    /// Run in daemon/background mode
    #[arg(long)]
    pub daemon: bool,

    /// M1 PoC mode: boot Recovery VM, run OP_AUTH + OP_PING + OP_LIST_DISKS, then OP_SHUTDOWN without starting FUSE
    #[arg(long)]
    pub probe_only: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct UnmountArgs {
    /// Mount point or target device path to unmount
    pub target_or_mount: Option<String>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct StatusArgs {
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct ShellArgs {
    /// Attach to container shell instead of macOS Recovery guest shell
    #[arg(long)]
    pub container: bool,

    /// Optional non-interactive command to execute
    #[arg(long)]
    pub cmd: Option<String>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct WebArgs {
    /// HTTP bind address (env: WEB_BIND)
    #[arg(long)]
    pub bind: Option<IpAddr>,

    /// HTTP listen port (env: WEB_PORT)
    #[arg(long)]
    pub port: Option<u16>,

    /// Disable bearer token authentication (env: WEB_NO_AUTH)
    #[arg(long)]
    pub no_auth: bool,
}

#[derive(Debug, Args, Clone)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub action: CacheAction,
}

#[derive(Debug, Subcommand, Clone)]
pub enum CacheAction {
    /// Show cached Recovery DMGs, OpenCore boot.img, and snapshots
    Status,

    /// Download, CNKL-verify, UDIF-patch Recovery DMG, and build boot.img
    Pull {
        /// macOS Recovery release to pull
        #[arg(long, value_enum)]
        macos_version: Option<MacOsVersionArg>,

        /// Also boot headless VM to probe OP_PING + OP_LIST_DISKS + OP_SHUTDOWN
        #[arg(long)]
        probe_only: bool,
    },

    /// Remove cached Recovery images or snapshots
    Clear {
        /// Specific macOS version to clear (omit with --all to clear everything)
        #[arg(long, value_enum)]
        macos_version: Option<MacOsVersionArg>,

        /// Clear entire CACHE_DIR contents (DMGs, boot.img, snapshots)
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Args, Clone)]
pub struct BenchArgs {
    /// Target mounted directory path (defaults to MOUNT_POINT)
    pub target: Option<String>,

    /// Sequential read/write test size in MiB
    #[arg(long = "seq-mb", default_value_t = 256)]
    pub seq_mb: usize,

    /// Number of 4 KiB random read/write IOs
    #[arg(long = "rand-ios", default_value_t = 2048)]
    pub rand_ios: usize,

    /// Number of metadata create/stat/unlink files
    #[arg(long = "meta-files", default_value_t = 10_000)]
    pub meta_files: usize,

    /// Output benchmark report as JSON
    #[arg(long)]
    pub json: bool,
}

impl Default for BenchArgs {
    fn default() -> Self {
        Self {
            target: None,
            seq_mb: 256,
            rand_ios: 2048,
            meta_files: 10_000,
            json: false,
        }
    }
}

#[derive(Debug, Args, Default, Clone)]
pub struct ProbeArgs {
    /// Optional target disk/image to pass through during OP_LIST_DISKS probe
    pub target: Option<String>,

    /// macOS Recovery release (sequoia | sonoma | ventura)
    #[arg(long, value_enum)]
    pub macos_version: Option<MacOsVersionArg>,

    /// Target disk bus inside QEMU
    #[arg(long, value_enum)]
    pub disk_bus: Option<DiskBus>,

    /// Recovery DMG bus inside QEMU (virtio-blk | sata)
    #[arg(long, value_enum)]
    pub recovery_bus: Option<RecoveryBus>,

    /// Mount target strictly read-only during probe
    #[arg(long)]
    pub read_only: bool,
}

/// Fully resolved runtime configuration merged from CLI flags and environment variables.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub target: Option<String>,
    pub mount_point: PathBuf,
    pub macos_version: MacOsVersion,
    pub puid: u32,
    pub pgid: u32,
    pub ignore_permissions: bool,
    pub read_only: bool,
    pub passphrase: Option<SecretString>,
    pub key_file: Option<PathBuf>,
    pub volume: Option<String>,
    pub cpu_cores: u32,
    pub ram_mib: u64,
    pub disk_bus: DiskBus,
    pub recovery_bus: RecoveryBus,
    pub fast_boot: bool,
    pub cache_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub run_dir: PathBuf,
    pub debug: bool,
    pub web_enable: bool,
    pub web_port: u16,
    pub web_bind: IpAddr,
    pub web_token: Option<SecretString>,
    pub web_no_auth: bool,
    pub agent_mtu: u32,
    pub agent_port: u16,
    pub allow_shared_ro: bool,
    pub daemon: bool,
    pub probe_only: bool,
}

impl RuntimeConfig {
    /// Resolves runtime configuration from environment variables and CLI flags.
    pub fn from_env_and_cli(cli: &Cli, mount_args: Option<&MountArgs>) -> Result<Self, ConfigError> {
        let mount = mount_args.unwrap_or(&cli.default_mount);

        let target = mount
            .target
            .clone()
            .or_else(|| env_nonempty("TARGET"));

        let mount_point = mount
            .mount_point
            .clone()
            .or_else(|| env_nonempty("MOUNT_POINT").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/mnt/apfs"));

        let macos_version = if let Some(v) = mount.macos_version {
            v.into()
        } else if let Some(s) = env_nonempty("MACOS_VERSION") {
            MacOsVersion::from_str(&s).map_err(|e| ConfigError::InvalidValue {
                key: "MACOS_VERSION",
                reason: e.to_string(),
            })?
        } else {
            MacOsVersion::Sequoia
        };

        let puid = match mount.puid {
            Some(v) => v,
            None => parse_env_u32("PUID", 0)?,
        };
        let pgid = match mount.pgid {
            Some(v) => v,
            None => parse_env_u32("PGID", 0)?,
        };

        let ignore_permissions = match mount.ignore_permissions {
            Some(v) => v,
            None => parse_env_bool("IGNORE_PERMISSIONS", true)?,
        };

        let read_only = mount.read_only || parse_env_bool("READ_ONLY", false)?;

        let key_file = mount
            .key_file
            .clone()
            .or_else(|| env_nonempty("KEY_FILE").map(PathBuf::from));

        let passphrase = mount
            .passphrase
            .clone()
            .or_else(|| env_nonempty_raw("PASSPHRASE"))
            .map(SecretString::new);

        let volume = mount
            .volume
            .clone()
            .or_else(|| env_nonempty("VOLUME"));

        let cpu_cores = parse_env_u32("CPU_CORES", 4)?;
        if !(1..=64).contains(&cpu_cores) {
            return Err(ConfigError::InvalidValue {
                key: "CPU_CORES",
                reason: format!("CPU_CORES={cpu_cores} out of range 1..=64"),
            });
        }

        let ram_mib = match env_nonempty("RAM_SIZE") {
            Some(s) => parse_ram_size_mib(&s)?,
            None => 4096,
        };
        if ram_mib < 1024 {
            return Err(ConfigError::InvalidValue {
                key: "RAM_SIZE",
                reason: format!("RAM_SIZE ({ram_mib} MiB) must be at least 1024 MiB for macOS Recovery"),
            });
        }

        let disk_bus = if let Some(b) = mount.disk_bus {
            b
        } else if let Some(s) = env_nonempty("DISK_BUS") {
            <DiskBus as FromStr>::from_str(&s)?
        } else {
            DiskBus::Auto
        };

        let recovery_bus = if let Some(b) = mount.recovery_bus {
            b
        } else if let Some(s) = env_nonempty("RECOVERY_BUS") {
            <RecoveryBus as FromStr>::from_str(&s)?
        } else {
            RecoveryBus::VirtioBlk
        };

        let fast_boot = mount.fast_boot || parse_env_bool("FAST_BOOT", false)?;

        let cache_dir = cli
            .cache_dir
            .clone()
            .or_else(|| env_nonempty("CACHE_DIR").map(PathBuf::from))
            .unwrap_or_else(default_cache_dir);

        let assets_dir = cli
            .assets_dir
            .clone()
            .or_else(|| env_nonempty("ASSETS_DIR").map(PathBuf::from))
            .unwrap_or_else(default_assets_dir);

        let run_dir = env_nonempty("RUN_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_run_dir);

        let debug = cli.debug || parse_env_bool("DEBUG", false)?;

        let web_enable = if mount.no_web {
            false
        } else {
            parse_env_bool("WEB_ENABLE", true)?
        };

        let web_port = match mount.web_port {
            Some(p) => p,
            None => parse_env_u16("WEB_PORT", 8080)?,
        };
        if web_port == 0 {
            return Err(ConfigError::InvalidValue {
                key: "WEB_PORT",
                reason: "port must be 1..=65535".into(),
            });
        }

        let web_bind = match env_nonempty("WEB_BIND") {
            Some(s) => IpAddr::from_str(&s).map_err(|e| ConfigError::InvalidValue {
                key: "WEB_BIND",
                reason: format!("invalid IP address '{s}': {e}"),
            })?,
            None => IpAddr::from([127, 0, 0, 1]),
        };

        let web_token = env_nonempty_raw("WEB_TOKEN").map(SecretString::new);
        let web_no_auth = parse_env_bool("WEB_NO_AUTH", false)?;

        let agent_mtu = parse_env_u32("AGENT_MTU", 9000)?;
        if !(576..=9000).contains(&agent_mtu) {
            return Err(ConfigError::InvalidValue {
                key: "AGENT_MTU",
                reason: format!("AGENT_MTU={agent_mtu} out of range 576..=9000"),
            });
        }

        let agent_port = parse_env_u16("AGENT_PORT", 19999)?;
        if agent_port == 0 {
            return Err(ConfigError::InvalidValue {
                key: "AGENT_PORT",
                reason: "port must be 1..=65535".into(),
            });
        }

        let allow_shared_ro = parse_env_bool("ALLOW_SHARED_RO", false)?;

        Ok(Self {
            target,
            mount_point,
            macos_version,
            puid,
            pgid,
            ignore_permissions,
            read_only,
            passphrase,
            key_file,
            volume,
            cpu_cores,
            ram_mib,
            disk_bus,
            recovery_bus,
            fast_boot,
            cache_dir,
            assets_dir,
            run_dir,
            debug,
            web_enable,
            web_port,
            web_bind,
            web_token,
            web_no_auth,
            agent_mtu,
            agent_port,
            allow_shared_ro,
            daemon: mount.daemon,
            probe_only: mount.probe_only,
        })
    }

    /// Resolves passphrase bytes following SPEC.md §4.1 precedence:
    /// (1) `KEY_FILE` (strips single trailing `\r\n` or `\n` for text passphrase files)
    /// (2) `PASSPHRASE` env/CLI
    #[allow(dead_code)]
    pub fn load_passphrase_from_config(&self) -> Result<Option<SecretString>, ConfigError> {
        if let Some(ref key_path) = self.key_file {
            let mut raw = std::fs::read_to_string(key_path).map_err(|source| ConfigError::KeyFileIo {
                path: key_path.clone(),
                source,
            })?;
            if raw.ends_with('\n') {
                raw.pop();
                if raw.ends_with('\r') {
                    raw.pop();
                }
            }
            return Ok(Some(SecretString::new(raw)));
        }
        Ok(self.passphrase.clone())
    }

    pub fn opencore_dir(&self) -> PathBuf {
        self.assets_dir.join("opencore")
    }

    pub fn launch_script_path(&self) -> PathBuf {
        let p = self.assets_dir.join("guest").join("launch.sh");
        if p.is_file() {
            p
        } else {
            PathBuf::from("assets/guest/launch.sh")
        }
    }

    pub fn agent_binary_path(&self) -> Option<PathBuf> {
        let candidates = [
            self.assets_dir.join("guest").join("anymacfs-agent"),
            self.assets_dir.join("anymacfs-agent"),
            PathBuf::from("/usr/local/bin/anymacfs-agent"),
            PathBuf::from("/usr/local/share/anymacfs/guest/anymacfs-agent"),
            PathBuf::from("target/x86_64-apple-darwin.13.0/release/anymacfs-agent"),
            PathBuf::from("target/x86_64-apple-darwin/release/anymacfs-agent"),
        ];
        candidates.into_iter().find(|p| p.is_file())
    }
}

pub fn parse_ram_size_mib(raw: &str) -> Result<u64, ConfigError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(ConfigError::InvalidValue {
            key: "RAM_SIZE",
            reason: "empty string".into(),
        });
    }
    let lower = s.to_ascii_lowercase();
    let (num_str, mult_mib) = if let Some(n) = lower.strip_suffix("gib").or_else(|| lower.strip_suffix('g')) {
        (n.trim(), 1024u64)
    } else if let Some(n) = lower.strip_suffix("mib").or_else(|| lower.strip_suffix('m')) {
        (n.trim(), 1u64)
    } else {
        (lower.as_str(), 1u64)
    };

    let val = num_str.parse::<u64>().map_err(|e| ConfigError::InvalidValue {
        key: "RAM_SIZE",
        reason: format!("invalid size '{raw}': {e}"),
    })?;
    val.checked_mul(mult_mib).ok_or_else(|| ConfigError::InvalidValue {
        key: "RAM_SIZE",
        reason: format!("size overflow '{raw}'"),
    })
}

fn default_cache_dir() -> PathBuf {
    let container_cache = Path::new("/cache");
    if container_cache.is_dir() {
        container_cache.to_path_buf()
    } else {
        PathBuf::from(".tmp/cache")
    }
}

fn default_assets_dir() -> PathBuf {
    let sys_assets = Path::new("/usr/local/share/anymacfs");
    if sys_assets.is_dir() {
        sys_assets.to_path_buf()
    } else {
        PathBuf::from("assets")
    }
}

fn default_run_dir() -> PathBuf {
    let sys_run = Path::new("/run");
    if sys_run.is_dir() && can_write_dir(sys_run) {
        PathBuf::from("/run/anymacfs")
    } else {
        PathBuf::from(".tmp/run")
    }
}

fn can_write_dir(dir: &Path) -> bool {
    let probe = dir.join(format!(".anymacfs-probe-{}", std::process::id()));
    if std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok()
    {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_nonempty_raw(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.is_empty())
}

fn parse_env_bool(name: &'static str, default: bool) -> Result<bool, ConfigError> {
    let Some(raw) = env_nonempty(name) else {
        return Ok(default);
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "y" => Ok(true),
        "0" | "false" | "no" | "off" | "n" => Ok(false),
        _ => Err(ConfigError::InvalidValue {
            key: name,
            reason: format!("expected boolean (true|false|1|0), got '{raw}'"),
        }),
    }
}

fn parse_env_u32(name: &'static str, default: u32) -> Result<u32, ConfigError> {
    let Some(raw) = env_nonempty(name) else {
        return Ok(default);
    };
    raw.parse::<u32>().map_err(|e| ConfigError::InvalidValue {
        key: name,
        reason: format!("invalid u32 '{raw}': {e}"),
    })
}

fn parse_env_u16(name: &'static str, default: u16) -> Result<u16, ConfigError> {
    let Some(raw) = env_nonempty(name) else {
        return Ok(default);
    };
    raw.parse::<u16>().map_err(|e| ConfigError::InvalidValue {
        key: name,
        reason: format!("invalid u16 '{raw}': {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_redacts_debug_and_display() {
        let secret = SecretString::new("my-super-secret-passphrase");
        let dbg = format!("{secret:?}");
        let disp = format!("{secret}");
        assert_eq!(dbg, "<redacted>");
        assert_eq!(disp, "<redacted>");
        assert!(!dbg.contains("super-secret"));
        assert!(!disp.contains("super-secret"));

        let empty = SecretString::default();
        assert_eq!(format!("{empty:?}"), "<empty>");
    }

    #[test]
    fn runtime_config_redacts_secrets_in_debug() {
        let cli = Cli::try_parse_from(["anymacfs", "mount", "/dev/sdb", "/mnt/apfs"]).unwrap();
        let mut cfg = RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.passphrase = Some(SecretString::new("hunter2-secret"));
        cfg.web_token = Some(SecretString::new("tok-very-secret"));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("hunter2-secret"));
        assert!(!dbg.contains("tok-very-secret"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn ram_size_parsing() {
        assert_eq!(parse_ram_size_mib("4G").unwrap(), 4096);
        assert_eq!(parse_ram_size_mib("8GiB").unwrap(), 8192);
        assert_eq!(parse_ram_size_mib("2048M").unwrap(), 2048);
        assert_eq!(parse_ram_size_mib("4096").unwrap(), 4096);
        assert!(parse_ram_size_mib("abc").is_err());
    }

    #[test]
    fn cli_subcommands_parse_without_env_conflict() {
        let cli = Cli::try_parse_from(["anymacfs", "cache", "pull", "--macos-version", "sonoma"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Cache(CacheArgs {
                action: CacheAction::Pull { .. }
            }))
        ));

        let cli2 = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--read-only",
            "--probe-only",
            "--disk-bus",
            "virtio-blk",
            "/tmp/test.img",
            "/mnt/test",
        ])
        .unwrap();
        let Some(Command::Mount(ref m)) = cli2.command else {
            panic!("expected mount");
        };
        let cfg = RuntimeConfig::from_env_and_cli(&cli2, Some(m)).unwrap();
        assert!(cfg.read_only);
        assert!(cfg.probe_only);
        assert_eq!(cfg.disk_bus, DiskBus::VirtioBlk);
        assert_eq!(cfg.target.as_deref(), Some("/tmp/test.img"));
        assert_eq!(cfg.mount_point, PathBuf::from("/mnt/test"));

        let cli3 = Cli::try_parse_from(["anymacfs", "serve"]).unwrap();
        assert!(matches!(cli3.command, Some(Command::Web(_))));
    }
}
