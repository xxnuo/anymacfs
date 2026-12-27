// SPDX-License-Identifier: Apache-2.0

use std::io;

use atlas_fs_core::error::Error as AtlasError;
use thiserror::Error;

pub type Result<T, E = RoError> = std::result::Result<T, E>;

/// Errors returned by the pure-Rust read-only engine.
#[derive(Debug, Error)]
pub enum RoError {
    /// Format, partition layout, encryption mode, or filesystem feature is not
    /// supported by the native read-only engine (eligible for VM fallback in `auto` mode).
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// Supplied passphrase or personal recovery key did not unlock the volume.
    #[error("wrong password or recovery key")]
    WrongPassword,

    /// Target encrypted volume is still locked and requires unlocking before mounting.
    #[error("volume '{volume}' is locked")]
    Locked { volume: String },

    /// Requested path, file, volume, snapshot, attribute, or handle was not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// Expected a directory inode.
    #[error("node {0} is not a directory")]
    NotADirectory(u64),

    /// Expected a non-directory inode.
    #[error("node {0} is a directory")]
    IsADirectory(u64),

    /// Attempted write or write-permission check on a read-only mount.
    #[error("read-only filesystem")]
    ReadOnly,

    /// Invalid argument or option.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// On-disk structure is corrupted or malformed.
    #[error("corrupt on-disk structure: {0}")]
    Corrupt(String),

    /// Access denied by host or volume permissions.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// Read or slice exceeded source bounds.
    #[error("out of bounds: offset={offset} len={len} size={size}")]
    OutOfBounds { offset: u64, len: u64, size: u64 },

    /// Attribute value exceeds caller-provided buffer size (`ERANGE`).
    #[error("buffer too small: needed {needed} bytes, max {max}")]
    BufferTooSmall { needed: usize, max: usize },

    /// Open handle table hit its configured upper bound (`EMFILE`).
    #[error("too many open file handles (limit {0})")]
    TooManyOpenFiles(usize),

    /// Underlying host I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

impl RoError {
    /// Convert this error to a positive POSIX errno value suitable for FUSE replies.
    pub fn to_errno(&self) -> i32 {
        match self {
            RoError::Unsupported(_) => ENOTSUP,
            RoError::WrongPassword | RoError::PermissionDenied(_) => EACCES,
            RoError::Locked { .. } => EACCES,
            RoError::NotFound(_) => ENOENT,
            RoError::NotADirectory(_) => ENOTDIR,
            RoError::IsADirectory(_) => EISDIR,
            RoError::ReadOnly => EROFS,
            RoError::InvalidArgument(_) => EINVAL,
            RoError::Corrupt(_) | RoError::OutOfBounds { .. } => EIO,
            RoError::BufferTooSmall { .. } => ERANGE,
            RoError::TooManyOpenFiles(_) => EMFILE,
            RoError::Io(e) => e.raw_os_error().unwrap_or(EIO),
        }
    }
}

#[cfg(target_os = "linux")]
const ENOENT: i32 = libc::ENOENT;
#[cfg(target_os = "linux")]
const EIO: i32 = libc::EIO;
#[cfg(target_os = "linux")]
const EACCES: i32 = libc::EACCES;
#[cfg(target_os = "linux")]
const ENOTDIR: i32 = libc::ENOTDIR;
#[cfg(target_os = "linux")]
const EISDIR: i32 = libc::EISDIR;
#[cfg(target_os = "linux")]
const EINVAL: i32 = libc::EINVAL;
#[cfg(target_os = "linux")]
const EMFILE: i32 = libc::EMFILE;
#[cfg(target_os = "linux")]
const EROFS: i32 = libc::EROFS;
#[cfg(target_os = "linux")]
const ERANGE: i32 = libc::ERANGE;
#[cfg(target_os = "linux")]
const ENOTSUP: i32 = libc::ENOTSUP;

#[cfg(not(target_os = "linux"))]
const ENOENT: i32 = 2;
#[cfg(not(target_os = "linux"))]
const EIO: i32 = 5;
#[cfg(not(target_os = "linux"))]
const EACCES: i32 = 13;
#[cfg(not(target_os = "linux"))]
const ENOTDIR: i32 = 20;
#[cfg(not(target_os = "linux"))]
const EISDIR: i32 = 21;
#[cfg(not(target_os = "linux"))]
const EINVAL: i32 = 22;
#[cfg(not(target_os = "linux"))]
const EMFILE: i32 = 24;
#[cfg(not(target_os = "linux"))]
const EROFS: i32 = 30;
#[cfg(not(target_os = "linux"))]
const ERANGE: i32 = 34;
#[cfg(not(target_os = "linux"))]
const ENOTSUP: i32 = 95;

impl From<AtlasError> for RoError {
    fn from(err: AtlasError) -> Self {
        match err {
            AtlasError::Unsupported(msg) => RoError::Unsupported(msg.into_owned()),
            AtlasError::WrongPassword => RoError::WrongPassword,
            AtlasError::PasswordRequired => RoError::Locked {
                volume: String::new(),
            },
            AtlasError::NotFound { node } => RoError::NotFound(format!("node {node}")),
            AtlasError::NotADirectory { node } => RoError::NotADirectory(node),
            AtlasError::IsADirectory { node } => RoError::IsADirectory(node),
            AtlasError::NoSuchStream { node } => {
                RoError::NotFound(format!("stream on node {node}"))
            }
            AtlasError::AccessDenied { context } => RoError::PermissionDenied(context.to_string()),
            AtlasError::OutOfBounds { offset, len, size } => {
                RoError::OutOfBounds { offset, len, size }
            }
            AtlasError::Corrupt(c) => RoError::Corrupt(c.to_string()),
            AtlasError::ReadOnly { .. } => RoError::ReadOnly,
            AtlasError::Io { source, .. } => RoError::Io(source),
            other => RoError::Corrupt(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_fs_core::error::{CorruptKind, Corruption, IoContext, Location};

    #[test]
    fn to_errno_covers_all_ro_error_variants() {
        assert_eq!(RoError::Unsupported("x".into()).to_errno(), ENOTSUP);
        assert_eq!(RoError::WrongPassword.to_errno(), EACCES);
        assert_eq!(
            RoError::Locked {
                volume: "Data".into()
            }
            .to_errno(),
            EACCES
        );
        assert_eq!(RoError::NotFound("x".into()).to_errno(), ENOENT);
        assert_eq!(RoError::NotADirectory(42).to_errno(), ENOTDIR);
        assert_eq!(RoError::IsADirectory(42).to_errno(), EISDIR);
        assert_eq!(RoError::ReadOnly.to_errno(), EROFS);
        assert_eq!(RoError::InvalidArgument("x".into()).to_errno(), EINVAL);
        assert_eq!(RoError::Corrupt("x".into()).to_errno(), EIO);
        assert_eq!(RoError::PermissionDenied("x".into()).to_errno(), EACCES);
        assert_eq!(
            RoError::OutOfBounds {
                offset: 10,
                len: 5,
                size: 12
            }
            .to_errno(),
            EIO
        );
        assert_eq!(
            RoError::BufferTooSmall { needed: 64, max: 8 }.to_errno(),
            ERANGE
        );
        assert_eq!(RoError::TooManyOpenFiles(4096).to_errno(), EMFILE);
        assert_eq!(
            RoError::Io(io::Error::from_raw_os_error(16)).to_errno(),
            16
        );
        assert_eq!(RoError::Io(io::Error::other("synthetic")).to_errno(), EIO);
    }

    #[test]
    fn from_atlas_error_maps_all_variants() {
        assert!(matches!(
            RoError::from(AtlasError::unsupported("lzvn")),
            RoError::Unsupported(s) if s == "lzvn"
        ));
        assert!(matches!(
            RoError::from(AtlasError::WrongPassword),
            RoError::WrongPassword
        ));
        assert!(matches!(
            RoError::from(AtlasError::PasswordRequired),
            RoError::Locked { volume } if volume.is_empty()
        ));
        assert!(matches!(
            RoError::from(AtlasError::NotFound { node: 9 }),
            RoError::NotFound(s) if s.contains("9")
        ));
        assert!(matches!(
            RoError::from(AtlasError::NotADirectory { node: 10 }),
            RoError::NotADirectory(10)
        ));
        assert!(matches!(
            RoError::from(AtlasError::IsADirectory { node: 11 }),
            RoError::IsADirectory(11)
        ));
        assert!(matches!(
            RoError::from(AtlasError::NoSuchStream { node: 12 }),
            RoError::NotFound(s) if s.contains("12")
        ));
        assert!(matches!(
            RoError::from(AtlasError::AccessDenied {
                context: IoContext::Read { offset: 0, len: 512 }
            }),
            RoError::PermissionDenied(_)
        ));
        assert!(matches!(
            RoError::from(AtlasError::OutOfBounds {
                offset: 100,
                len: 50,
                size: 120
            }),
            RoError::OutOfBounds {
                offset: 100,
                len: 50,
                size: 120
            }
        ));
        let corrupt = Corruption::new(
            "btree",
            Location::Block(3),
            CorruptKind::Other("bad magic"),
        );
        assert!(matches!(
            RoError::from(AtlasError::Corrupt(corrupt)),
            RoError::Corrupt(s) if s.contains("bad magic")
        ));
        assert!(matches!(
            RoError::from(AtlasError::ReadOnly {
                reason: "locked".into()
            }),
            RoError::ReadOnly
        ));
        assert!(matches!(
            RoError::from(AtlasError::Io {
                context: IoContext::Read { offset: 0, len: 16 },
                source: io::Error::other("disk error")
            }),
            RoError::Io(_)
        ));
        // Unmapped AtlasError variants fall back to RoError::Corrupt
        assert!(matches!(
            RoError::from(AtlasError::InvalidCursor),
            RoError::Corrupt(_)
        ));
        assert!(matches!(
            RoError::from(AtlasError::NotEmpty),
            RoError::Corrupt(_)
        ));
    }
}
