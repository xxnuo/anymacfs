pub mod bootimg;
pub mod chunklist;
pub mod recovery;
pub mod udif;

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, DmgError>;

#[derive(Debug, Error)]
pub enum DmgError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Plist error: {0}")]
    Plist(#[from] plist::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Hex decode error: {0}")]
    Hex(#[from] hex::FromHexError),

    #[error("Unsupported macOS version: {0}")]
    UnsupportedVersion(String),

    #[error("Apple Recovery protocol error: {0}")]
    RecoveryProtocol(String),

    #[error("ChunkList validation error: {0}")]
    ChunkList(String),

    #[error("UDIF DMG error: {0}")]
    Udif(String),

    #[error("Unsupported UDIF compression type: {0:#010x}")]
    UnsupportedCompression(u32),

    #[error("Boot image error: {0}")]
    BootImg(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MacOsVersion {
    Sequoia,
    Sonoma,
    Ventura,
}

impl MacOsVersion {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sequoia => "sequoia",
            Self::Sonoma => "sonoma",
            Self::Ventura => "ventura",
        }
    }

    pub const fn board_ids(self) -> &'static [&'static str] {
        match self {
            Self::Sequoia => &["Mac-937A206F2EE63C01", "Mac-7BA5B2D9E42DDD94"],
            Self::Sonoma => &["Mac-827FAC58A8FDFA22"],
            Self::Ventura => &["Mac-4B682C642B45593E"],
        }
    }

    pub const fn default_model(self) -> &'static str {
        match self {
            Self::Sequoia | Self::Sonoma | Self::Ventura => "iMacPro1,1",
        }
    }
}

impl fmt::Display for MacOsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MacOsVersion {
    type Err = DmgError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sequoia" | "15" | "macos15" => Ok(Self::Sequoia),
            "sonoma" | "14" | "macos14" => Ok(Self::Sonoma),
            "ventura" | "13" | "macos13" => Ok(Self::Ventura),
            other => Err(DmgError::UnsupportedVersion(other.to_string())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecoveryArtifacts {
    pub version: MacOsVersion,
    pub dmg_path: PathBuf,
    pub raw_path: Option<PathBuf>,
    pub chunklist_path: PathBuf,
    pub meta_path: PathBuf,
    pub meta: udif::PatchMeta,
}

pub use recovery::{ensure_recovery_raw, RawCacheMeta, RAW_CACHE_VERSION};
pub use udif::{extract_dmg_to_sparse_raw, RawExtractionMeta};

/// Ensures a verified, patched Recovery `BaseSystem.dmg` exists under `<cache_dir>/<version>/`.
///
/// If a valid cached DMG matching the current `PATCH_VERSION` already exists, returns it without
/// hitting the network. Otherwise downloads `.chunklist` and `BaseSystem.dmg` into
/// `<cache_dir>/.tmp/`, verifies ChunkList RSA-2048 signature and chunk SHA-256s, verifies UDIF
/// `koly` trailer, patches in-place, and atomically renames into `<cache_dir>/<version>/`.
pub async fn ensure_recovery_dmg(
    cache_dir: &Path,
    version: MacOsVersion,
) -> Result<RecoveryArtifacts> {
    recovery::ensure_recovery_dmg(cache_dir, version).await
}
