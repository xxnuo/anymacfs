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

impl FromStr for SecretString {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(s))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MountEngine {
    #[default]
    Auto,
    Native,
    Vm,
}

impl MountEngine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "native",
            Self::Vm => "vm",
        }
    }
}

impl fmt::Display for MountEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MountEngine {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "native" => Ok(Self::Native),
            "vm" => Ok(Self::Vm),
            other => Err(ConfigError::InvalidValue {
                key: "ENGINE",
                reason: format!("unsupported mount engine '{other}' (expected auto|native|vm)"),
            }),
        }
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

    /// Resolves `Auto` to the default high-throughput bus (`virtio-blk`).
    pub const fn resolve_effective(self) -> Self {
        match self {
            Self::Auto => Self::VirtioBlk,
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

    /// Automatically unmount and stop QEMU after SECS of FUSE inactivity (default: 300, 0 = disabled, env: IDLE_UNMOUNT_SECS)
    #[arg(long, global = true, value_name = "SECS")]
    pub idle_timeout: Option<u64>,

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

    /// Query disk health / SMART telemetry for a physical drive
    Health(HealthArgs),

    /// Mount an APFS/HFS+ block device or image onto a Linux FUSE3 mountpoint
    Mount(MountArgs),

    /// Cleanly unmount and eject a mounted APFS/HFS+ target
    Unmount(UnmountArgs),

    /// Toggle read-only / read-write access mode for a mounted volume via daemon IPC or Web API
    VolumeAccess(VolumeAccessArgs),

    /// Verify (online) or safely repair (offline unmount + fsck + remount) a mounted APFS/HFS+ volume
    Fsck(FsckArgs),

    /// Show status of a running anymacfs instance
    Status(StatusArgs),

    /// Start the WebUI and REST API server
    Web(WebArgs),

    /// Run the privileged local IPC background daemon (systemd / Windows Service)
    Daemon(DaemonArgs),

    /// Manage cached Apple Recovery DMGs, boot.img, and FAST_BOOT snapshots
    Cache(CacheArgs),

    /// Internal streaming zstd helper for QEMU snapshot save/restore
    #[command(name = "__internal-zstd", hide = true)]
    InternalZstd(InternalZstdArgs),
}

#[derive(Debug, Args, Default, Clone)]
#[group(required = true, multiple = false)]
pub struct InternalZstdArgs {
    /// Compress stdin stream to output file
    #[arg(long, value_name = "OUT")]
    pub compress: Option<PathBuf>,

    /// Decompress input file to stdout stream
    #[arg(long, value_name = "IN")]
    pub decompress: Option<PathBuf>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct ListArgs {
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,

    /// Optional disk image paths (.img, .raw, .qcow2, .dmg, .vmdk, .vhdx, .vhd, .iso, .cdr) to inspect alongside /sys/block
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct HealthArgs {
    /// Target block device path (e.g. /dev/nvme0n1, /dev/sda, \\.\PhysicalDrive0)
    pub device: String,

    /// Bypass 30s daemon cache and query hardware directly
    #[arg(long)]
    pub refresh: bool,

    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct MountArgs {
    /// Block device (/dev/sdX, /dev/nvmeXnY) or disk image (.img, .raw, .qcow2, .dmg, .vmdk, .vhdx, .vhd, .iso, .cdr)
    pub target: Option<String>,

    /// Linux FUSE3 mount point (default: ~/MacDrives or /mnt/apfs)
    pub mount_point: Option<PathBuf>,

    /// Mount engine: auto (try native read-only then fall back to VM), native (pure Rust RO, no VM), or vm (macOS microVM) (env: ENGINE)
    #[arg(long, value_enum)]
    pub engine: Option<MountEngine>,

    /// Mount strictly read-only across QEMU, macOS guest, and Linux FUSE3
    #[arg(long)]
    pub read_only: bool,

    /// Mark specific 1-based GPT partition index read-only while keeping other partitions writable (repeatable)
    #[arg(long = "read-only-partition", value_name = "SPEC", value_delimiter = ',')]
    pub read_only_partitions: Vec<u32>,

    /// Mark specific volume (name, UUID, or device like disk3s2) read-only while keeping other volumes writable (repeatable)
    #[arg(long = "read-only-volume", value_name = "SPEC")]
    pub read_only_volumes: Vec<String>,

    /// Specific APFS/HFS+ volume name or UUID to expose at root
    #[arg(long)]
    pub volume: Option<String>,

    /// APFS local snapshot name to mount strictly read-only (env: SNAPSHOT)
    #[arg(long, value_name = "NAME")]
    pub snapshot: Option<String>,

    /// FileVault passphrase file path
    #[arg(long)]
    pub key_file: Option<PathBuf>,

    /// FileVault passphrase (prefer PASSPHRASE env var or KEY_FILE to avoid process list exposure)
    #[arg(long)]
    pub passphrase: Option<SecretString>,

    /// Automatically pick the single connected external Apple disk when TARGET is omitted
    #[arg(long)]
    pub auto: bool,

    /// Automatically unmount conflicting non-system host partitions without interactive prompt
    #[arg(long)]
    pub auto_unmount_host: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct UnmountArgs {
    /// Mount point or target device path to unmount
    pub target_or_mount: Option<String>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct VolumeAccessArgs {
    /// Target mount session ID (optional when only one disk is mounted or --volume uniquely matches)
    #[arg(long = "mount-id", value_name = "ID")]
    pub mount_id: Option<String>,

    /// Target volume name, UUID, or guest device ID (e.g. "Data", UUID, or disk3s2)
    #[arg(long = "volume", alias = "device", value_name = "NAME_OR_UUID_OR_DEV")]
    pub volume: Option<String>,

    /// Target numeric volume ID (vol_id shown in `anymacfs status`)
    #[arg(long = "vol-id", value_name = "VOL_ID")]
    pub vol_id: Option<u32>,

    /// Switch the target volume to read-only (RO)
    #[arg(
        long = "read-only",
        conflicts_with = "read_write",
        required_unless_present = "read_write"
    )]
    pub read_only: bool,

    /// Switch the target volume to read-write (RW)
    #[arg(
        long = "read-write",
        conflicts_with = "read_only",
        required_unless_present = "read_only"
    )]
    pub read_write: bool,

    /// HTTP API base URL (e.g. http://127.0.0.1:8080); defaults to local daemon IPC
    #[arg(long = "api-url", value_name = "URL")]
    pub api_url: Option<String>,

    /// Optional Bearer token when connecting via --api-url (fallback: WEB_TOKEN env var)
    #[arg(long = "token", value_name = "TOKEN")]
    pub token: Option<SecretString>,

    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct FsckArgs {
    /// Target mount session ID (optional when only one disk is mounted or --device uniquely matches)
    #[arg(long = "mount-id", value_name = "ID")]
    pub mount_id: Option<String>,

    /// Target volume name, UUID, or guest device ID (e.g. "Data", UUID, or disk3s1)
    #[arg(long = "device", alias = "volume", value_name = "DEV")]
    pub device: Option<String>,

    /// Perform offline write repair (unmounts volume, runs fsck_apfs -y / fsck_hfs -fy, and remounts)
    #[arg(long)]
    pub repair: bool,

    /// Explicitly confirm offline repair (--repair)
    #[arg(long = "yes", short = 'y')]
    pub yes: bool,

    /// HTTP API base URL (e.g. http://127.0.0.1:8080); defaults to local daemon IPC
    #[arg(long = "api-url", value_name = "URL")]
    pub api_url: Option<String>,

    /// Optional Bearer token when connecting via --api-url (fallback: WEB_TOKEN env var)
    #[arg(long = "token", value_name = "TOKEN")]
    pub token: Option<SecretString>,

    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

impl FsckArgs {
    pub fn validate(&self) -> Result<(), String> {
        if self.repair && !self.yes {
            return Err(
                "离线修复 (--repair) 会短暂卸载卷并写入磁盘，请同时传入 --yes 显式确认"
                    .to_string(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Args, Default, Clone)]
pub struct StatusArgs {
    /// Output machine-readable JSON
    #[arg(long)]
    pub json: bool,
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

    /// Do not automatically open the desktop browser on startup (env: WEB_NO_OPEN)
    #[arg(long = "no-open")]
    pub no_open: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct DaemonArgs {
    /// Local IPC socket path on Unix or Named Pipe path on Windows
    #[arg(long)]
    pub socket: Option<String>,

    /// Run under the Windows Service Control Manager (SCM)
    #[arg(long = "windows-service")]
    pub windows_service: bool,

    /// Windows Service name when running with --windows-service (default: AnyMacFS)
    #[arg(long = "service-name")]
    pub service_name: Option<String>,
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

    /// Remove cached Recovery images or snapshots
    Clear {
        /// Clear entire CACHE_DIR contents (DMGs, boot.img, snapshots)
        #[arg(long)]
        all: bool,
    },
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
    pub engine: MountEngine,
    pub read_only: bool,
    pub read_only_partitions: Vec<u32>,
    pub read_only_volumes: Vec<String>,
    pub passphrase: Option<SecretString>,
    pub key_file: Option<PathBuf>,
    pub volume: Option<String>,
    pub snapshot: Option<String>,
    pub idle_timeout_secs: u64,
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
    pub web_no_open: bool,
    pub agent_mtu: u32,
    pub agent_port: u16,
    pub allow_shared_ro: bool,
    pub auto_unmount_host: bool,
    pub daemon: bool,
    pub probe_only: bool,
}

impl RuntimeConfig {
    /// Resolves runtime configuration from environment variables and CLI flags.
    pub fn from_env_and_cli(cli: &Cli, mount_args: Option<&MountArgs>) -> Result<Self, ConfigError> {
        let mount = mount_args.unwrap_or(&cli.default_mount);

        let container = is_container_env();
        let euid = current_euid();
        let egid = current_egid();

        let cache_dir = cli
            .cache_dir
            .clone()
            .or_else(|| env_nonempty("CACHE_DIR").map(PathBuf::from))
            .unwrap_or_else(|| resolve_default_cache_dir(container, euid, env_nonempty));

        let assets_dir = env_nonempty("ASSETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_assets_dir);

        let run_dir = env_nonempty("RUN_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| resolve_default_run_dir(container, euid, &cache_dir, env_nonempty));

        let target = mount
            .target
            .clone()
            .or_else(|| env_nonempty("TARGET"));

        let mount_point = mount
            .mount_point
            .clone()
            .or_else(|| env_nonempty("MOUNT_POINT").map(PathBuf::from))
            .unwrap_or_else(|| resolve_default_mount_point(container, euid, env_nonempty));

        let macos_version = if let Some(s) = env_nonempty("MACOS_VERSION") {
            MacOsVersion::from_str(&s).map_err(|e| ConfigError::InvalidValue {
                key: "MACOS_VERSION",
                reason: e.to_string(),
            })?
        } else {
            MacOsVersion::Sequoia
        };

        let puid = resolve_default_id("PUID", "SUDO_UID", container, euid)?;
        let pgid = resolve_default_id("PGID", "SUDO_GID", container, egid)?;

        let ignore_permissions = parse_env_bool("IGNORE_PERMISSIONS", true)?;

        let engine = match mount.engine {
            Some(e) => e,
            None => match env_nonempty("ENGINE") {
                Some(s) => <MountEngine as FromStr>::from_str(&s)?,
                None => MountEngine::Auto,
            },
        };

        let read_only =
            mount.read_only || parse_env_bool("READ_ONLY", false)? || engine == MountEngine::Native;

        let read_only_partitions = if !mount.read_only_partitions.is_empty() {
            let mut v = mount.read_only_partitions.clone();
            if v.contains(&0) {
                return Err(ConfigError::InvalidValue {
                    key: "READ_ONLY_PARTITIONS",
                    reason: "partition index must be >= 1 (1-based GPT partition index)".into(),
                });
            }
            v.sort_unstable();
            v.dedup();
            v
        } else if let Some(raw) = env_nonempty("READ_ONLY_PARTITIONS") {
            let mut v = Vec::new();
            for part in raw.split(',') {
                let s = part.trim();
                if s.is_empty() {
                    continue;
                }
                let idx = s.parse::<u32>().map_err(|_| ConfigError::InvalidValue {
                    key: "READ_ONLY_PARTITIONS",
                    reason: format!("invalid partition index '{s}' (expected positive integer)"),
                })?;
                if idx == 0 {
                    return Err(ConfigError::InvalidValue {
                        key: "READ_ONLY_PARTITIONS",
                        reason: "partition index must be >= 1 (1-based GPT partition index)".into(),
                    });
                }
                v.push(idx);
            }
            v.sort_unstable();
            v.dedup();
            v
        } else {
            Vec::new()
        };

        let read_only_volumes: Vec<String> = if !mount.read_only_volumes.is_empty() {
            mount
                .read_only_volumes
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else if let Some(raw) = env_nonempty("READ_ONLY_VOLUMES") {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            Vec::new()
        };

        let key_file = mount
            .key_file
            .clone()
            .or_else(|| env_nonempty("KEY_FILE").map(PathBuf::from));

        let passphrase = mount
            .passphrase
            .clone()
            .or_else(|| env_nonempty_raw("PASSPHRASE").map(SecretString::new));

        let volume = mount
            .volume
            .clone()
            .or_else(|| env_nonempty("VOLUME"));

        let snapshot = mount
            .snapshot
            .clone()
            .or_else(|| env_nonempty("SNAPSHOT"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let idle_timeout_secs = match cli.idle_timeout {
            Some(v) => v,
            None => parse_env_u64("IDLE_UNMOUNT_SECS", 300)?,
        };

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

        let disk_bus = if let Some(s) = env_nonempty("DISK_BUS") {
            <DiskBus as FromStr>::from_str(&s)?
        } else {
            DiskBus::Auto
        };

        let recovery_bus = if let Some(s) = env_nonempty("RECOVERY_BUS") {
            <RecoveryBus as FromStr>::from_str(&s)?
        } else {
            RecoveryBus::VirtioBlk
        };

        let fast_boot = parse_env_bool("FAST_BOOT", true)?;

        let debug = cli.debug || parse_env_bool("DEBUG", false)?;

        let web_enable = parse_env_bool("WEB_ENABLE", true)?;

        let web_port = parse_env_u16("WEB_PORT", 8080)?;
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
        let web_no_open = parse_env_bool("WEB_NO_OPEN", false)?;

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
        let auto_unmount_host =
            mount.auto_unmount_host || parse_env_bool("AUTO_UNMOUNT_HOST", false)?;

        Ok(Self {
            target,
            mount_point,
            macos_version,
            puid,
            pgid,
            ignore_permissions,
            engine,
            read_only,
            read_only_partitions,
            read_only_volumes,
            passphrase,
            key_file,
            volume,
            snapshot,
            idle_timeout_secs,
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
            web_no_open,
            agent_mtu,
            agent_port,
            allow_shared_ro,
            auto_unmount_host,
            daemon: false,
            probe_only: false,
        })
    }

    fn assets_dir_is_explicit(&self) -> bool {
        env_nonempty("ASSETS_DIR").is_some() || self.assets_dir != default_assets_dir()
    }

    fn extracted_runtime_root(&self) -> Option<PathBuf> {
        if let Some(r) = crate::embedded::ensure_runtime_extracted(&self.cache_dir)
            .ok()
            .flatten()
        {
            return Some(r.root);
        }
        find_latest_extracted_runtime_dir(&self.cache_dir)
    }

    pub fn ensure_runtime_ready(&self) -> Result<(), anyhow::Error> {
        crate::embedded::ensure_runtime_extracted(&self.cache_dir)?;
        Ok(())
    }

    pub fn resolve_qemu_bin(&self) -> PathBuf {
        if let Some(p) = env_nonempty("ANYMACFS_QEMU_BIN") {
            return PathBuf::from(p);
        }
        #[cfg(target_os = "windows")]
        let bin_rel = "bin/qemu-system-x86_64.exe";
        #[cfg(not(target_os = "windows"))]
        let bin_rel = "bin/qemu-system-x86_64";

        if self.assets_dir_is_explicit() {
            let candidate = self.assets_dir.join(bin_rel);
            if candidate.is_file() {
                return candidate;
            }
        }
        if let Some(root) = self.extracted_runtime_root() {
            let candidate = root.join(bin_rel);
            if candidate.is_file() {
                return candidate;
            }
        }
        #[cfg(target_os = "windows")]
        {
            for sys_bin in [
                r"C:\Program Files\qemu\qemu-system-x86_64.exe",
                r"C:\Program Files (x86)\qemu\qemu-system-x86_64.exe",
            ] {
                let p = Path::new(sys_bin);
                if p.is_file() {
                    return p.to_path_buf();
                }
            }
            PathBuf::from("qemu-system-x86_64.exe")
        }
        #[cfg(not(target_os = "windows"))]
        {
            let sys_bin = Path::new("/usr/local/bin/qemu-system-x86_64");
            if sys_bin.is_file() {
                return sys_bin.to_path_buf();
            }
            PathBuf::from("qemu-system-x86_64")
        }
    }

    pub fn resolve_qemu_datadir(&self) -> Option<PathBuf> {
        if let Some(p) = env_nonempty("ANYMACFS_QEMU_DATADIR") {
            let pb = PathBuf::from(p);
            if pb.is_dir() {
                return Some(pb);
            }
        }
        if self.assets_dir_is_explicit() {
            let dir = self.assets_dir.join("share/qemu");
            if dir.is_dir() {
                return Some(dir);
            }
        }
        if let Some(root) = self.extracted_runtime_root() {
            let dir = root.join("share/qemu");
            if dir.is_dir() {
                return Some(dir);
            }
        }
        #[cfg(target_os = "windows")]
        {
            for sys_dir in [
                r"C:\Program Files\qemu\share",
                r"C:\Program Files (x86)\qemu\share",
            ] {
                let p = Path::new(sys_dir);
                if p.is_dir() {
                    return Some(p.to_path_buf());
                }
            }
            None
        }
        #[cfg(not(target_os = "windows"))]
        {
            let sys_dir = Path::new("/usr/local/share/qemu");
            if sys_dir.is_dir() {
                return Some(sys_dir.to_path_buf());
            }
            None
        }
    }

    pub fn resolve_opencore_dir(&self) -> PathBuf {
        if self.assets_dir_is_explicit() && self.assets_dir.join("opencore/EFI").is_dir() {
            return self.assets_dir.join("opencore");
        }
        if let Some(root) = self.extracted_runtime_root() {
            let dir = root.join("opencore");
            if dir.is_dir() {
                return dir;
            }
        }
        self.assets_dir.join("opencore")
    }

    pub fn opencore_dir(&self) -> PathBuf {
        self.resolve_opencore_dir()
    }

    pub fn resolve_config_plist_tmpl(&self) -> Option<PathBuf> {
        if self
            .resolve_opencore_dir()
            .join("config.plist.tmpl")
            .is_file()
        {
            return None;
        }
        if crate::embedded::CONFIG_PLIST_TMPL.is_some() {
            return crate::embedded::ensure_builtin_assets(&self.cache_dir)
                .ok()
                .map(|d| d.join("config.plist.tmpl"));
        }
        None
    }

    pub fn resolve_ovmf_pair(
        &self,
    ) -> Result<crate::qemu::args::OvmfPair, crate::qemu::args::QemuArgsError> {
        if let (Some(code), Some(vars)) = (
            env_nonempty("ANYMACFS_OVMF_CODE"),
            env_nonempty("ANYMACFS_OVMF_VARS"),
        ) {
            let code_p = PathBuf::from(code);
            let vars_p = PathBuf::from(vars);
            if code_p.is_file() && vars_p.is_file() {
                return Ok(crate::qemu::args::OvmfPair {
                    code: code_p,
                    vars: vars_p,
                });
            }
        }
        if self.assets_dir_is_explicit() {
            let code_p = self.assets_dir.join("ovmf/OVMF_CODE.fd");
            let vars_p = self.assets_dir.join("ovmf/OVMF_VARS.fd");
            if code_p.is_file() && vars_p.is_file() {
                return Ok(crate::qemu::args::OvmfPair {
                    code: code_p,
                    vars: vars_p,
                });
            }
        }
        if let Some(root) = self.extracted_runtime_root() {
            let code_p = root.join("ovmf/OVMF_CODE.fd");
            let vars_p = root.join("ovmf/OVMF_VARS.fd");
            if code_p.is_file() && vars_p.is_file() {
                return Ok(crate::qemu::args::OvmfPair {
                    code: code_p,
                    vars: vars_p,
                });
            }
        }
        crate::qemu::args::find_ovmf_pair(&self.assets_dir)
    }

    pub fn resolve_launch_script(&self) -> PathBuf {
        let explicit_p = self.assets_dir.join("guest/launch.sh");
        if self.assets_dir_is_explicit() && explicit_p.is_file() {
            return explicit_p;
        }
        if let Some(root) = self.extracted_runtime_root() {
            let p = root.join("guest/launch.sh");
            if p.is_file() {
                return p;
            }
        }
        if explicit_p.is_file() {
            return explicit_p;
        }
        let repo_p = PathBuf::from("assets/guest/launch.sh");
        if repo_p.is_file() {
            return repo_p;
        }
        if crate::embedded::LAUNCH_SH.is_some() {
            if let Ok(dir) = crate::embedded::ensure_builtin_assets(&self.cache_dir) {
                let p = dir.join("launch.sh");
                if p.is_file() {
                    return p;
                }
            }
        }
        explicit_p
    }

    #[allow(dead_code)]
    pub fn launch_script_path(&self) -> PathBuf {
        self.resolve_launch_script()
    }

    pub fn resolve_agent_binary(&self) -> Option<PathBuf> {
        if let Some(p) = env_nonempty("ANYMACFS_AGENT_BIN") {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
        if self.assets_dir_is_explicit() {
            let explicit_p = self.assets_dir.join("guest/anymacfs-agent");
            if explicit_p.is_file() {
                return Some(explicit_p);
            }
        }
        if let Some(root) = self.extracted_runtime_root() {
            let p = root.join("guest/anymacfs-agent");
            if p.is_file() {
                return Some(p);
            }
        }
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

    #[allow(dead_code)]
    pub fn agent_binary_path(&self) -> Option<PathBuf> {
        self.resolve_agent_binary()
    }
}

fn find_latest_extracted_runtime_dir(cache_dir: &Path) -> Option<PathBuf> {
    let runtime_root = cache_dir.join("runtime");
    let entries = std::fs::read_dir(runtime_root).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join(".ready").is_file() || !path.join("opencore/EFI").is_dir() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(best_t, _)| mtime > *best_t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

pub fn current_euid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub fn current_egid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getegid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub fn is_container_env() -> bool {
    #[cfg(target_os = "windows")]
    {
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        Path::new("/.dockerenv").exists()
            || Path::new("/run/.containerenv").exists()
            || Path::new("/cache").exists()
    }
}

/// Returns `true` when hardware virtualization acceleration is available and accessible
/// (`/dev/kvm` R/W on Linux, Windows Hypervisor Platform `WHPX` on Windows).
pub fn probe_kvm_rw() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
    }
    #[cfg(target_os = "windows")]
    {
        probe_whpx_available()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
pub fn probe_whpx_available() -> bool {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let dll_name: Vec<u16> = "WinHvPlatform.dll\0".encode_utf16().collect();
    let hmod = unsafe { LoadLibraryW(dll_name.as_ptr()) };
    if hmod.is_null() {
        return false;
    }
    type WhvGetCapabilityFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;
    let proc = unsafe { GetProcAddress(hmod, b"WHvGetCapability\0".as_ptr()) };
    let present = if let Some(f) = proc {
        let whv_get_cap: WhvGetCapabilityFn = unsafe { std::mem::transmute(f) };
        // WHvCapabilityCodeHypervisorPresent = 0x00000000, buffer = u64 (BOOL in low 32 bits)
        let mut cap_buf: u64 = 0;
        let mut written: u32 = 0;
        let hr = unsafe {
            whv_get_cap(
                0,
                (&mut cap_buf as *mut u64).cast::<c_void>(),
                std::mem::size_of::<u64>() as u32,
                &mut written,
            )
        };
        hr >= 0 && (cap_buf & 0xFFFF_FFFF) != 0
    } else {
        false
    };
    unsafe {
        FreeLibrary(hmod);
    }
    present
}

/// Returns `true` when running in an interactive desktop GUI session
/// (X11/Wayland on Linux, non-Session-0 interactive user session on Windows).
pub fn has_desktop_gui_session() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
        }

        let mut session_id: u32 = 0;
        let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) };
        is_windows_interactive_session(ok != 0, session_id)
    }
    #[cfg(not(target_os = "windows"))]
    {
        !is_container_env()
            && (env_nonempty("WAYLAND_DISPLAY").is_some() || env_nonempty("DISPLAY").is_some())
    }
}

#[inline]
#[allow(dead_code)]
const fn is_windows_interactive_session(query_succeeded: bool, session_id: u32) -> bool {
    query_succeeded && session_id != 0
}

#[cfg(not(target_os = "windows"))]
fn resolve_desktop_user_info<F, L, U>(
    euid: u32,
    get_env: &F,
    lookup_home: L,
    lookup_uid: U,
) -> Option<(u32, u32, PathBuf)>
where
    F: Fn(&str) -> Option<String>,
    L: Fn(&str) -> Option<PathBuf>,
    U: Fn(u32) -> Option<(String, u32, PathBuf)>,
{
    if euid == 0 {
        if let Some(sudo_user) = get_env("SUDO_USER") {
            let trimmed = sudo_user.trim();
            if !trimmed.is_empty() && trimmed != "root" {
                if let Some(home) = lookup_home(trimmed) {
                    let uid = get_env("SUDO_UID")
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .unwrap_or(0);
                    let gid = get_env("SUDO_GID")
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .unwrap_or(uid);
                    return Some((uid, gid, home));
                }
            }
        }
        for key in ["PKEXEC_UID", "SUDO_UID"] {
            if let Some(raw) = get_env(key) {
                if let Ok(uid) = raw.trim().parse::<u32>() {
                    if uid != 0 {
                        if let Some((_name, gid, home)) = lookup_uid(uid) {
                            if !home.as_os_str().is_empty() {
                                return Some((uid, gid, home));
                            }
                        }
                    }
                }
            }
        }
        return None;
    }
    let home = get_env("HOME").map(PathBuf::from)?;
    Some((euid, euid, home))
}

fn lookup_passwd_uid(target_uid: u32, passwd_content: &str) -> Option<(String, u32, PathBuf)> {
    for line in passwd_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let name = fields.next()?;
        let _pw = fields.next()?;
        let uid: u32 = fields.next()?.parse().ok()?;
        if uid != target_uid {
            continue;
        }
        let gid: u32 = fields.next()?.parse().ok()?;
        let home = fields.nth(1)?.trim();
        if !home.is_empty() {
            return Some((name.to_string(), gid, PathBuf::from(home)));
        }
    }
    None
}

fn lookup_system_uid_info(uid: u32) -> Option<(String, u32, PathBuf)> {
    if let Ok(content) = std::fs::read_to_string("/etc/passwd") {
        if let Some(info) = lookup_passwd_uid(uid, &content) {
            return Some(info);
        }
    }
    None
}

fn resolve_default_id(
    primary_env: &'static str,
    sudo_env: &'static str,
    container_mode: bool,
    current_id: u32,
) -> Result<u32, ConfigError> {
    if let Some(raw) = env_nonempty(primary_env) {
        return raw.parse::<u32>().map_err(|e| ConfigError::InvalidValue {
            key: primary_env,
            reason: format!("invalid u32 '{raw}': {e}"),
        });
    }
    if container_mode {
        return Ok(0);
    }
    if let Some(raw) = env_nonempty(sudo_env) {
        return raw.parse::<u32>().map_err(|e| ConfigError::InvalidValue {
            key: sudo_env,
            reason: format!("invalid u32 '{raw}': {e}"),
        });
    }
    if let Some(raw) = env_nonempty("PKEXEC_UID") {
        if let Ok(uid) = raw.parse::<u32>() {
            if uid != 0 {
                if primary_env == "PUID" {
                    return Ok(uid);
                }
                if let Some((_name, gid, _home)) = lookup_system_uid_info(uid) {
                    return Ok(gid);
                }
                return Ok(uid);
            }
        }
    }
    Ok(current_id)
}

#[cfg(not(target_os = "windows"))]
fn resolve_default_cache_dir_with<F, L, U>(
    container_mode: bool,
    euid: u32,
    get_env: F,
    lookup_home: L,
    lookup_uid: U,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
    L: Fn(&str) -> Option<PathBuf>,
    U: Fn(u32) -> Option<(String, u32, PathBuf)>,
{
    if container_mode {
        return default_cache_dir();
    }
    if let Some(xdg) = get_env("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        let is_root_cache = euid == 0 && trimmed.starts_with("/root");
        if !trimmed.is_empty() && !is_root_cache {
            return PathBuf::from(trimmed).join("anymacfs");
        }
    }
    if let Some((_uid, _gid, user_home)) =
        resolve_desktop_user_info(euid, &get_env, lookup_home, lookup_uid)
    {
        return user_home.join(".cache").join("anymacfs");
    }
    if let Some(xdg) = get_env("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("anymacfs");
    }
    if let Some(home) = get_env("HOME") {
        return PathBuf::from(home).join(".cache").join("anymacfs");
    }
    PathBuf::from(".tmp/cache")
}

fn resolve_default_cache_dir<F>(container_mode: bool, euid: u32, get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(target_os = "windows")]
    {
        let _ = (container_mode, euid);
        if let Some(local) = get_env("LOCALAPPDATA") {
            return PathBuf::from(local).join("AnyMacFS").join("cache");
        }
        if let Some(profile) = get_env("USERPROFILE") {
            return PathBuf::from(profile).join(".cache").join("anymacfs");
        }
        PathBuf::from(".tmp/cache")
    }
    #[cfg(not(target_os = "windows"))]
    {
        resolve_default_cache_dir_with(
            container_mode,
            euid,
            get_env,
            lookup_system_user_home,
            lookup_system_uid_info,
        )
    }
}

fn resolve_default_run_dir<F>(
    container_mode: bool,
    euid: u32,
    cache_dir: &Path,
    get_env: F,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(target_os = "windows")]
    {
        let _ = (container_mode, euid);
        if let Some(local) = get_env("LOCALAPPDATA") {
            return PathBuf::from(local).join("AnyMacFS").join("run");
        }
        cache_dir.join("run")
    }
    #[cfg(not(target_os = "windows"))]
    {
        if container_mode {
            return default_run_dir();
        }
        if euid == 0 {
            return PathBuf::from("/run/anymacfs");
        }
        if let Some(xdg_rt) = get_env("XDG_RUNTIME_DIR") {
            return PathBuf::from(xdg_rt).join("anymacfs");
        }
        cache_dir.join("run")
    }
}

#[cfg(not(target_os = "windows"))]
fn lookup_passwd_home(username: &str, passwd_content: &str) -> Option<PathBuf> {
    for line in passwd_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let name = fields.next()?;
        if name != username {
            continue;
        }
        let home = fields.nth(4)?.trim();
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn lookup_system_user_home(username: &str) -> Option<PathBuf> {
    if let Ok(content) = std::fs::read_to_string("/etc/passwd") {
        if let Some(dir) = lookup_passwd_home(username, &content) {
            return Some(dir);
        }
    }
    let fallback = PathBuf::from("/home").join(username);
    if fallback.is_dir() {
        Some(fallback)
    } else {
        None
    }
}

#[cfg(not(target_os = "windows"))]
fn resolve_desktop_user_home<F, L>(euid: u32, get_env: &F, lookup_home: L) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
    L: Fn(&str) -> Option<PathBuf>,
{
    resolve_desktop_user_info(euid, get_env, lookup_home, lookup_system_uid_info)
        .map(|(_, _, home)| home)
}

#[cfg(not(target_os = "windows"))]
fn resolve_default_mount_point_with<F, L>(
    container_mode: bool,
    euid: u32,
    get_env: F,
    lookup_home: L,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
    L: Fn(&str) -> Option<PathBuf>,
{
    if container_mode {
        return PathBuf::from("/mnt/apfs");
    }
    if let Some(home) = resolve_desktop_user_home(euid, &get_env, lookup_home) {
        return home.join("MacDrives");
    }
    if euid == 0 {
        return PathBuf::from("/mnt/apfs");
    }
    if let Some(xdg_rt) = get_env("XDG_RUNTIME_DIR") {
        return PathBuf::from(xdg_rt).join("anymacfs").join("mnt");
    }
    PathBuf::from("./MacDrives")
}

fn resolve_default_mount_point<F>(container_mode: bool, euid: u32, get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    #[cfg(target_os = "windows")]
    {
        let _ = (container_mode, euid);
        if let Some(profile) = get_env("USERPROFILE") {
            return PathBuf::from(profile).join("MacDrives");
        }
        PathBuf::from("./MacDrives")
    }
    #[cfg(not(target_os = "windows"))]
    {
        resolve_default_mount_point_with(container_mode, euid, get_env, lookup_system_user_home)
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

#[cfg(not(target_os = "windows"))]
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

#[cfg(not(target_os = "windows"))]
fn default_run_dir() -> PathBuf {
    let sys_run = Path::new("/run");
    if sys_run.is_dir() && can_write_dir(sys_run) {
        PathBuf::from("/run/anymacfs")
    } else {
        PathBuf::from(".tmp/run")
    }
}

#[cfg(not(target_os = "windows"))]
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

fn parse_env_u64(name: &'static str, default: u64) -> Result<u64, ConfigError> {
    let Some(raw) = env_nonempty(name) else {
        return Ok(default);
    };
    raw.parse::<u64>().map_err(|e| ConfigError::InvalidValue {
        key: name,
        reason: format!("invalid u64 '{raw}': {e}"),
    })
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
        let cli = Cli::try_parse_from(["anymacfs", "cache", "clear", "--all"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Cache(CacheArgs {
                action: CacheAction::Clear { all: true }
            }))
        ));

        let cli2 = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--read-only",
            "--auto-unmount-host",
            "/tmp/test.img",
            "/mnt/test",
        ])
        .unwrap();
        let Some(Command::Mount(ref m)) = cli2.command else {
            panic!("expected mount");
        };
        let cfg = RuntimeConfig::from_env_and_cli(&cli2, Some(m)).unwrap();
        assert!(cfg.read_only);
        assert!(cfg.auto_unmount_host);
        assert_eq!(cfg.target.as_deref(), Some("/tmp/test.img"));
        assert_eq!(cfg.mount_point, PathBuf::from("/mnt/test"));

        let cli_web = Cli::try_parse_from(["anymacfs", "web", "--port", "9090", "--no-open"]).unwrap();
        assert!(matches!(
            cli_web.command,
            Some(Command::Web(WebArgs {
                port: Some(9090),
                no_open: true,
                ..
            }))
        ));

        // Removed flags and subcommands must be rejected (bare names no longer match any subcommand).
        for removed_sub in ["probe", "bench", "shell", "serve", "app"] {
            let parsed = Cli::try_parse_from(["anymacfs", removed_sub]).unwrap();
            assert!(
                parsed.command.is_none(),
                "expected '{removed_sub}' not to match any subcommand, got {:?}",
                parsed.command
            );
        }
        for removed_flags in [
            vec!["anymacfs", "cache", "pull"],
            vec!["anymacfs", "mount", "--disk-bus", "virtio-blk", "a.img"],
            vec!["anymacfs", "mount", "--probe-only", "a.img"],
            vec!["anymacfs", "web", "--browser"],
            vec!["anymacfs", "web", "--web-port", "8080"],
        ] {
            assert!(
                Cli::try_parse_from(&removed_flags).is_err(),
                "expected removed CLI invocation to fail: {removed_flags:?}"
            );
        }

        let cli5 = Cli::try_parse_from(["anymacfs", "__internal-zstd", "--compress", "/tmp/a.zst"]).unwrap();
        assert!(matches!(
            cli5.command,
            Some(Command::InternalZstd(InternalZstdArgs {
                compress: Some(_),
                decompress: None,
            }))
        ));

        let cli6 = Cli::try_parse_from(["anymacfs", "__internal-zstd", "--decompress", "/tmp/a.zst"]).unwrap();
        assert!(matches!(
            cli6.command,
            Some(Command::InternalZstd(InternalZstdArgs {
                compress: None,
                decompress: Some(_),
            }))
        ));

        assert!(Cli::try_parse_from(["anymacfs", "__internal-zstd"]).is_err());
        assert!(Cli::try_parse_from([
            "anymacfs",
            "__internal-zstd",
            "--compress",
            "a",
            "--decompress",
            "b"
        ])
        .is_err());
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn xdg_and_container_default_path_resolution() {
        let env_full = |k: &str| -> Option<String> {
            match k {
                "XDG_CACHE_HOME" => Some("/home/u/.xdg-cache".into()),
                "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
                "HOME" => Some("/home/u".into()),
                _ => None,
            }
        };
        let env_home_only = |k: &str| -> Option<String> {
            match k {
                "HOME" => Some("/home/u".into()),
                _ => None,
            }
        };
        let env_none = |_: &str| -> Option<String> { None };

        // Container defaults
        assert_eq!(
            resolve_default_mount_point(true, 1000, env_full),
            PathBuf::from("/mnt/apfs")
        );
        assert_eq!(
            resolve_default_cache_dir(true, 1000, env_full),
            default_cache_dir()
        );
        assert_eq!(
            resolve_default_run_dir(true, 1000, Path::new("/cache"), env_full),
            default_run_dir()
        );

        // Native non-root with XDG & HOME => ~/MacDrives
        let native_cache = resolve_default_cache_dir(false, 1000, env_full);
        assert_eq!(native_cache, PathBuf::from("/home/u/.xdg-cache/anymacfs"));
        assert_eq!(
            resolve_default_run_dir(false, 1000, &native_cache, env_full),
            PathBuf::from("/run/user/1000/anymacfs")
        );
        assert_eq!(
            resolve_default_mount_point(false, 1000, env_full),
            PathBuf::from("/home/u/MacDrives")
        );

        // Native non-root without XDG (HOME fallback) => ~/MacDrives
        let home_cache = resolve_default_cache_dir(false, 1000, env_home_only);
        assert_eq!(home_cache, PathBuf::from("/home/u/.cache/anymacfs"));
        assert_eq!(
            resolve_default_run_dir(false, 1000, &home_cache, env_home_only),
            PathBuf::from("/home/u/.cache/anymacfs/run")
        );
        assert_eq!(
            resolve_default_mount_point(false, 1000, env_home_only),
            PathBuf::from("/home/u/MacDrives")
        );

        // Native non-root without XDG or HOME
        let bare_cache = resolve_default_cache_dir(false, 1000, env_none);
        assert_eq!(bare_cache, PathBuf::from(".tmp/cache"));
        assert_eq!(
            resolve_default_run_dir(false, 1000, &bare_cache, env_none),
            PathBuf::from(".tmp/cache/run")
        );
        assert_eq!(
            resolve_default_mount_point(false, 1000, env_none),
            PathBuf::from("./MacDrives")
        );

        // Native sudo desktop user (euid=0, SUDO_USER=alice, HOME=/root) => /home/alice/.cache/anymacfs & MacDrives
        let env_sudo = |k: &str| -> Option<String> {
            match k {
                "SUDO_USER" => Some("alice".into()),
                "HOME" => Some("/root".into()),
                "XDG_CACHE_HOME" => Some("/root/.cache".into()),
                _ => None,
            }
        };
        let passwd = "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000::/home/alice:/bin/zsh\n";
        assert_eq!(
            resolve_default_cache_dir_with(
                false,
                0,
                env_sudo,
                |u| lookup_passwd_home(u, passwd),
                |uid| lookup_passwd_uid(uid, passwd),
            ),
            PathBuf::from("/home/alice/.cache/anymacfs")
        );
        assert_eq!(
            resolve_default_mount_point_with(false, 0, env_sudo, |u| {
                lookup_passwd_home(u, passwd)
            }),
            PathBuf::from("/home/alice/MacDrives")
        );

        // Native pkexec desktop user (euid=0, PKEXEC_UID=1000, HOME=/root) => /home/alice/.cache/anymacfs
        let env_pkexec = |k: &str| -> Option<String> {
            match k {
                "PKEXEC_UID" => Some("1000".into()),
                "HOME" => Some("/root".into()),
                _ => None,
            }
        };
        assert_eq!(
            resolve_default_cache_dir_with(
                false,
                0,
                env_pkexec,
                |u| lookup_passwd_home(u, passwd),
                |uid| lookup_passwd_uid(uid, passwd),
            ),
            PathBuf::from("/home/alice/.cache/anymacfs")
        );

        // Native pure root without SUDO_USER => /mnt/apfs
        assert_eq!(
            resolve_default_run_dir(false, 0, &native_cache, env_full),
            PathBuf::from("/run/anymacfs")
        );
        assert_eq!(
            resolve_default_mount_point(false, 0, env_full),
            PathBuf::from("/mnt/apfs")
        );
    }

    #[test]
    fn fast_boot_defaults_true_and_auto_parses() {
        let cli_default = Cli::try_parse_from(["anymacfs"]).unwrap();
        let cfg_default = RuntimeConfig::from_env_and_cli(&cli_default, None).unwrap();
        if env_nonempty("FAST_BOOT").is_none() {
            assert!(cfg_default.fast_boot);
        }

        let cli_auto = Cli::try_parse_from(["anymacfs", "mount", "--auto"]).unwrap();
        let Some(Command::Mount(ref m_auto)) = cli_auto.command else {
            panic!("expected mount");
        };
        assert!(m_auto.auto);

        let cli_no_open = Cli::try_parse_from(["anymacfs", "web", "--no-open"]).unwrap();
        let Some(Command::Web(ref w)) = cli_no_open.command else {
            panic!("expected web");
        };
        assert!(w.no_open);
    }

    #[test]
    fn runtime_config_native_uid_gid_matches_process_when_not_container() {
        let cli = Cli::try_parse_from(["anymacfs"]).unwrap();
        let cfg = RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        if is_container_env() {
            assert_eq!(cfg.mount_point, PathBuf::from("/mnt/apfs"));
        } else {
            let expected_uid = env_nonempty("PUID")
                .or_else(|| env_nonempty("SUDO_UID"))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_else(current_euid);
            let expected_gid = env_nonempty("PGID")
                .or_else(|| env_nonempty("SUDO_GID"))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_else(current_egid);
            assert_eq!(cfg.puid, expected_uid);
            assert_eq!(cfg.pgid, expected_gid);
        }
    }

    #[test]
    fn mount_args_redacts_passphrase_in_debug() {
        let cli = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--passphrase",
            "cli-secret-pass",
            "/tmp/test.img",
            "/mnt/test",
        ])
        .unwrap();
        let dbg = format!("{cli:?}");
        assert!(!dbg.contains("cli-secret-pass"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn cli_snapshot_and_idle_timeout_flags_parse() {
        let cli = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--snapshot",
            "r3_snap_1",
            "--idle-timeout",
            "300",
            ".tmp/test.img",
            ".tmp/mnt",
        ])
        .unwrap();
        let Some(Command::Mount(ref m)) = cli.command else {
            panic!("expected mount");
        };
        let cfg = RuntimeConfig::from_env_and_cli(&cli, Some(m)).unwrap();
        assert_eq!(cfg.snapshot.as_deref(), Some("r3_snap_1"));
        assert_eq!(cfg.idle_timeout_secs, 300);

        let cli_web = Cli::try_parse_from(["anymacfs", "web", "--idle-timeout", "900"]).unwrap();
        let cfg_web = RuntimeConfig::from_env_and_cli(&cli_web, None).unwrap();
        assert_eq!(cfg_web.snapshot, None);
        assert_eq!(cfg_web.idle_timeout_secs, 900);

        let cli_default = Cli::try_parse_from(["anymacfs", "web"]).unwrap();
        let cfg_default = RuntimeConfig::from_env_and_cli(&cli_default, None).unwrap();
        if env_nonempty("IDLE_UNMOUNT_SECS").is_none() {
            assert_eq!(cfg_default.idle_timeout_secs, 300);
        }

        let cli_zero = Cli::try_parse_from(["anymacfs", "web", "--idle-timeout", "0"]).unwrap();
        let cfg_zero = RuntimeConfig::from_env_and_cli(&cli_zero, None).unwrap();
        assert_eq!(cfg_zero.idle_timeout_secs, 0);
    }

    #[test]
    fn mount_engine_parsing_and_native_forces_read_only() {
        assert_eq!(MountEngine::default(), MountEngine::Auto);
        assert_eq!(<MountEngine as FromStr>::from_str("auto").unwrap(), MountEngine::Auto);
        assert_eq!(<MountEngine as FromStr>::from_str("NATIVE").unwrap(), MountEngine::Native);
        assert_eq!(<MountEngine as FromStr>::from_str(" vm ").unwrap(), MountEngine::Vm);
        assert!(<MountEngine as FromStr>::from_str("qemu").is_err());

        assert_eq!(serde_json::to_string(&MountEngine::Auto).unwrap(), "\"auto\"");
        assert_eq!(serde_json::to_string(&MountEngine::Native).unwrap(), "\"native\"");
        assert_eq!(serde_json::to_string(&MountEngine::Vm).unwrap(), "\"vm\"");

        let cli_native = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--engine",
            "native",
            ".tmp/test.img",
            ".tmp/mnt",
        ])
        .unwrap();
        let Some(Command::Mount(ref m_native)) = cli_native.command else {
            panic!("expected mount");
        };
        let cfg_native = RuntimeConfig::from_env_and_cli(&cli_native, Some(m_native)).unwrap();
        assert_eq!(cfg_native.engine, MountEngine::Native);
        assert!(cfg_native.read_only);

        let cli_vm = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--engine",
            "vm",
            ".tmp/test.img",
            ".tmp/mnt",
        ])
        .unwrap();
        let Some(Command::Mount(ref m_vm)) = cli_vm.command else {
            panic!("expected mount");
        };
        let cfg_vm = RuntimeConfig::from_env_and_cli(&cli_vm, Some(m_vm)).unwrap();
        assert_eq!(cfg_vm.engine, MountEngine::Vm);
        if env_nonempty("READ_ONLY").is_none() {
            assert!(!cfg_vm.read_only);
        }

        let cli_auto = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--engine",
            "auto",
            ".tmp/test.img",
            ".tmp/mnt",
        ])
        .unwrap();
        let Some(Command::Mount(ref m_auto)) = cli_auto.command else {
            panic!("expected mount");
        };
        let cfg_auto = RuntimeConfig::from_env_and_cli(&cli_auto, Some(m_auto)).unwrap();
        assert_eq!(cfg_auto.engine, MountEngine::Auto);
    }

    #[test]
    fn windows_interactive_session_classification_rejects_session_zero() {
        assert!(!is_windows_interactive_session(false, 0));
        assert!(!is_windows_interactive_session(false, 1));
        assert!(!is_windows_interactive_session(true, 0));
        assert!(is_windows_interactive_session(true, 1));
        assert!(is_windows_interactive_session(true, 2));

        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::System::Threading::GetCurrentProcessId;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
            }
            let mut sid: u32 = 0;
            let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
            assert_ne!(ok, 0);
            assert_eq!(has_desktop_gui_session(), sid != 0);
        }
    }

    #[test]
    fn mount_args_parses_repeatable_read_only_partitions_and_volumes() {
        let cli = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--engine",
            "vm",
            "--read-only-partition",
            "3",
            "--read-only-partition",
            "2,3",
            "--read-only-volume",
            "UUID-A",
            "--read-only-volume",
            "disk3s2",
            "--read-only-volume",
            "Macintosh HD",
            ".tmp/test.img",
            ".tmp/mnt",
        ])
        .unwrap();

        let Some(Command::Mount(ref m)) = cli.command else {
            panic!("expected mount subcommand");
        };
        assert_eq!(m.read_only_partitions, vec![3, 2, 3]);
        assert_eq!(
            m.read_only_volumes,
            vec!["UUID-A", "disk3s2", "Macintosh HD"]
        );

        let cfg = RuntimeConfig::from_env_and_cli(&cli, Some(m)).unwrap();
        assert_eq!(cfg.read_only_partitions, vec![2, 3]);
        assert_eq!(
            cfg.read_only_volumes,
            vec!["UUID-A", "disk3s2", "Macintosh HD"]
        );

        // Zero partition index must be rejected (GPT partitions are 1-based).
        let cli_zero = Cli::try_parse_from([
            "anymacfs",
            "mount",
            "--read-only-partition",
            "0",
            ".tmp/test.img",
        ])
        .unwrap();
        let Some(Command::Mount(ref m_zero)) = cli_zero.command else {
            panic!("expected mount subcommand");
        };
        assert!(RuntimeConfig::from_env_and_cli(&cli_zero, Some(m_zero)).is_err());
    }

    #[test]
    fn volume_access_subcommand_parses_and_enforces_mutually_exclusive_flags() {
        let cli_ro = Cli::try_parse_from([
            "anymacfs",
            "volume-access",
            "--mount-id",
            "m-1",
            "--volume",
            "UUID-A",
            "--read-only",
        ])
        .unwrap();
        let Some(Command::VolumeAccess(ref args_ro)) = cli_ro.command else {
            panic!("expected volume-access");
        };
        assert_eq!(args_ro.mount_id.as_deref(), Some("m-1"));
        assert_eq!(args_ro.volume.as_deref(), Some("UUID-A"));
        assert!(args_ro.read_only);
        assert!(!args_ro.read_write);

        // Optional --mount-id omitted, --device alias, --api-url, --read-write, --json
        let cli_rw = Cli::try_parse_from([
            "anymacfs",
            "volume-access",
            "--device",
            "disk3s2",
            "--read-write",
            "--api-url",
            "http://127.0.0.1:8080",
            "--json",
        ])
        .unwrap();
        let Some(Command::VolumeAccess(ref args_rw)) = cli_rw.command else {
            panic!("expected volume-access");
        };
        assert_eq!(args_rw.mount_id, None);
        assert_eq!(args_rw.volume.as_deref(), Some("disk3s2"));
        assert!(!args_rw.read_only);
        assert!(args_rw.read_write);
        assert_eq!(args_rw.api_url.as_deref(), Some("http://127.0.0.1:8080"));
        assert!(args_rw.json);

        // Both --read-only and --read-write must be rejected as mutually exclusive.
        assert!(Cli::try_parse_from([
            "anymacfs",
            "volume-access",
            "--volume",
            "disk3s2",
            "--read-only",
            "--read-write",
        ])
        .is_err());

        // Neither --read-only nor --read-write must be rejected.
        assert!(Cli::try_parse_from([
            "anymacfs",
            "volume-access",
            "--volume",
            "disk3s2",
        ])
        .is_err());
    }

    #[test]
    fn health_subcommand_parses_device_refresh_and_json() {
        let cli = Cli::try_parse_from(["anymacfs", "health", "/dev/nvme0n1"]).unwrap();
        let Some(Command::Health(ref args)) = cli.command else {
            panic!("expected health subcommand");
        };
        assert_eq!(args.device, "/dev/nvme0n1");
        assert!(!args.refresh);
        assert!(!args.json);

        let cli_full = Cli::try_parse_from([
            "anymacfs",
            "health",
            r"\\.\PhysicalDrive0",
            "--refresh",
            "--json",
        ])
        .unwrap();
        let Some(Command::Health(ref args_full)) = cli_full.command else {
            panic!("expected health subcommand");
        };
        assert_eq!(args_full.device, r"\\.\PhysicalDrive0");
        assert!(args_full.refresh);
        assert!(args_full.json);

        // Missing required positional device must fail.
        assert!(Cli::try_parse_from(["anymacfs", "health"]).is_err());
    }

    #[test]
    fn fsck_subcommand_parses_and_requires_yes_for_repair() {
        // Default verify mode
        let cli_verify = Cli::try_parse_from([
            "anymacfs",
            "fsck",
            "--mount-id",
            "m-1",
            "--device",
            "disk3s1",
        ])
        .unwrap();
        let Some(Command::Fsck(ref args_verify)) = cli_verify.command else {
            panic!("expected fsck subcommand");
        };
        assert_eq!(args_verify.mount_id.as_deref(), Some("m-1"));
        assert_eq!(args_verify.device.as_deref(), Some("disk3s1"));
        assert!(!args_verify.repair);
        assert!(!args_verify.yes);
        assert!(args_verify.validate().is_ok());

        // Repair without --yes must fail validation
        let cli_repair_no_yes = Cli::try_parse_from([
            "anymacfs",
            "fsck",
            "--device",
            "disk3s1",
            "--repair",
        ])
        .unwrap();
        let Some(Command::Fsck(ref args_no_yes)) = cli_repair_no_yes.command else {
            panic!("expected fsck subcommand");
        };
        assert!(args_no_yes.repair);
        assert!(!args_no_yes.yes);
        assert!(args_no_yes.validate().is_err());

        // Repair with --yes, --api-url, --token, --json passes validation
        let cli_repair_ok = Cli::try_parse_from([
            "anymacfs",
            "fsck",
            "--device",
            "disk3s1",
            "--repair",
            "--yes",
            "--api-url",
            "http://127.0.0.1:8080",
            "--token",
            "secret-tok",
            "--json",
        ])
        .unwrap();
        let Some(Command::Fsck(ref args_ok)) = cli_repair_ok.command else {
            panic!("expected fsck subcommand");
        };
        assert!(args_ok.repair);
        assert!(args_ok.yes);
        assert_eq!(args_ok.api_url.as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(
            args_ok.token.as_ref().map(|t| t.expose()),
            Some("secret-tok")
        );
        assert!(args_ok.json);
        assert!(args_ok.validate().is_ok());
    }
}
