// SPDX-License-Identifier: Apache-2.0

//! Pure-Rust, zero-GPL WinFsp integration module for Windows read-only mounts.
//!
//! - [`util`]: cross-platform FILETIME conversion, POSIX-to-NTSTATUS mapping, UTF-16 helpers,
//!   path normalization, and lossless Windows filename sanitization.
//! - [`ffi`]: exact `#[repr(C)]` WinFsp C ABI structs (with static size/offset assertions),
//!   dynamic `LoadLibraryW` binding for `winfsp-x64.dll`, installation probe (`detect_winfsp`),
//!   and free drive-letter discovery.
//! - [`ro`]: (`#[cfg(target_os = "windows")]`) read-only WinFsp filesystem engine backed by
//!   `anymacfs_ro::RoVfs`.

pub(crate) mod core;
pub mod ffi;
#[cfg(target_os = "windows")]
pub mod ro;
#[cfg(target_os = "windows")]
pub mod rw;
pub mod util;

pub use ffi::{
    detect_winfsp, format_winfsp_version, pick_free_drive_letter, pick_free_drive_letter_from_mask,
    WinFspStatus,
};
#[cfg(target_os = "windows")]
pub use ffi::WinFspLibrary;
#[cfg(target_os = "windows")]
pub use ro::{mount_and_serve_ro, FuseStats, WinFspRoSession, WinFspSessionHandle};
#[cfg(target_os = "windows")]
pub use rw::{mount_and_serve as mount_and_serve_rw, WinFspRwFs, WinFspRwHandle};
pub use util::{
    filetime_to_unix, normalize_winfsp_path, nt_success, posix_errno_to_ntstatus,
    ro_error_to_ntstatus, sanitize_windows_name, str_to_utf16_nul, unix_to_filetime,
    unsanitize_windows_name, utf16_slice_to_string, utf16_to_string, NTSTATUS,
};
