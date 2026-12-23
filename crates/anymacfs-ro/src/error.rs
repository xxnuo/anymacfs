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
