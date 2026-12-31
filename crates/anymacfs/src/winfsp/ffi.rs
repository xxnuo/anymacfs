// SPDX-License-Identifier: Apache-2.0

//! Pure-Rust, zero-GPL dynamic WinFsp C ABI bindings (`winfsp-x64.dll` / `winfsp-a64.dll`).
//!
//! All `#[repr(C)]` struct definitions and static 64-bit size/offset assertions are compiled on
//! every platform so ABI drift is caught even during Linux CI builds. Dynamic `LoadLibraryW`
//! loading and Win32 registry/drive-letter discovery are compiled under `#[cfg(target_os = "windows")]`,
//! with lightweight stubs provided on non-Windows targets.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::winfsp::util::NTSTATUS;

/// WinFsp kernel disk control device name (`L"WinFsp.Disk"`).
pub const FSP_FSCTL_DISK_DEVICE_NAME: &str = "WinFsp.Disk";
/// WinFsp kernel network control device name (`L"WinFsp.Net"`).
pub const FSP_FSCTL_NET_DEVICE_NAME: &str = "WinFsp.Net";

/// Number of `WCHAR` elements in `FSP_FSCTL_VOLUME_PARAMS::Prefix` (`192 * 2 = 384` bytes).
pub const FSP_FSCTL_VOLUME_PREFIX_WCHARS: usize = 192;
/// Number of `WCHAR` elements in `FSP_FSCTL_VOLUME_PARAMS::FileSystemName` (`16 * 2 = 32` bytes).
pub const FSP_FSCTL_VOLUME_FSNAME_WCHARS: usize = 16;
/// Number of `WCHAR` elements in `FSP_FILE_SYSTEM::VolumeName` (`(64 + 192) = 256` WCHARs = 512 bytes).
pub const FSP_FSCTL_VOLUME_NAME_MAX_WCHARS: usize = 256;
/// Total transaction kind entries in `FSP_FILE_SYSTEM::Operations` (`FspFsctlTransactKindCount`).
pub const FSP_FSCTL_TRANSACT_KIND_COUNT: usize = 22;

// `FSP_FSCTL_VOLUME_PARAMS::Flags` bit positions (from winfsp/fsctl.h).
pub const FSP_VOL_FLAG_CASE_SENSITIVE_SEARCH: u32 = 1 << 0;
pub const FSP_VOL_FLAG_CASE_PRESERVED_NAMES: u32 = 1 << 1;
pub const FSP_VOL_FLAG_UNICODE_ON_DISK: u32 = 1 << 2;
pub const FSP_VOL_FLAG_PERSISTENT_ACLS: u32 = 1 << 3;
pub const FSP_VOL_FLAG_REPARSE_POINTS: u32 = 1 << 4;
pub const FSP_VOL_FLAG_REPARSE_POINTS_ACCESS_CHECK: u32 = 1 << 5;
pub const FSP_VOL_FLAG_NAMED_STREAMS: u32 = 1 << 6;
pub const FSP_VOL_FLAG_HARD_LINKS: u32 = 1 << 7;
pub const FSP_VOL_FLAG_EXTENDED_ATTRIBUTES: u32 = 1 << 8;
pub const FSP_VOL_FLAG_READ_ONLY_VOLUME: u32 = 1 << 9;
pub const FSP_VOL_FLAG_POST_CLEANUP_WHEN_MODIFIED_ONLY: u32 = 1 << 10;
pub const FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_PATTERN: u32 = 1 << 11;
pub const FSP_VOL_FLAG_ALWAYS_USE_DOUBLE_BUFFERING: u32 = 1 << 12;
pub const FSP_VOL_FLAG_PASS_QUERY_DIRECTORY_FILE_NAME: u32 = 1 << 13;
pub const FSP_VOL_FLAG_FLUSH_AND_PURGE_ON_CLEANUP: u32 = 1 << 14;
pub const FSP_VOL_FLAG_DEVICE_CONTROL: u32 = 1 << 15;
pub const FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_USER_CONTEXT2: u32 = 1 << 16;
pub const FSP_VOL_FLAG_UM_FILE_CONTEXT_IS_FULL_CONTEXT: u32 = 1 << 17;
pub const FSP_VOL_FLAG_UM_NO_REPARSE_POINTS_DIR_CHECK: u32 = 1 << 18;
pub const FSP_VOL_FLAG_ALLOW_OPEN_IN_KERNEL_MODE: u32 = 1 << 24;
pub const FSP_VOL_FLAG_CASE_PRESERVED_EXTENDED_ATTRIBUTES: u32 = 1 << 25;
pub const FSP_VOL_FLAG_WSL_FEATURES: u32 = 1 << 26;
pub const FSP_VOL_FLAG_DIRECTORY_MARKER_AS_NEXT_OFFSET: u32 = 1 << 27;
pub const FSP_VOL_FLAG_SUPPORTS_POSIX_UNLINK_RENAME: u32 = 1 << 29;
pub const FSP_VOL_FLAG_POST_DISPOSITION_WHEN_NECESSARY_ONLY: u32 = 1 << 30;

// `FSP_FSCTL_VOLUME_PARAMS::AdditionalFlags` bit positions.
pub const FSP_VOL_ADD_FLAG_VOLUME_INFO_TIMEOUT_VALID: u32 = 1 << 0;
pub const FSP_VOL_ADD_FLAG_DIR_INFO_TIMEOUT_VALID: u32 = 1 << 1;
pub const FSP_VOL_ADD_FLAG_SECURITY_TIMEOUT_VALID: u32 = 1 << 2;
pub const FSP_VOL_ADD_FLAG_STREAM_INFO_TIMEOUT_VALID: u32 = 1 << 3;
pub const FSP_VOL_ADD_FLAG_EA_TIMEOUT_VALID: u32 = 1 << 4;

// `Cleanup` flags (from winfsp/winfsp.h).
pub const FSP_CLEANUP_DELETE: u32 = 0x01;
pub const FSP_CLEANUP_SET_ALLOCATION_SIZE: u32 = 0x02;
pub const FSP_CLEANUP_SET_ARCHIVE_BIT: u32 = 0x10;
pub const FSP_CLEANUP_SET_LAST_ACCESS_TIME: u32 = 0x20;
pub const FSP_CLEANUP_SET_LAST_WRITE_TIME: u32 = 0x40;
pub const FSP_CLEANUP_SET_CHANGE_TIME: u32 = 0x80;

// `FSP_FILE_SYSTEM_OPERATION_GUARD_STRATEGY`.
pub const FSP_FILE_SYSTEM_OPERATION_GUARD_STRATEGY_FINE: i32 = 0;
pub const FSP_FILE_SYSTEM_OPERATION_GUARD_STRATEGY_COARSE: i32 = 1;

/// Exact C ABI layout of `FSP_FSCTL_VOLUME_PARAMS` (504 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FSP_FSCTL_VOLUME_PARAMS {
    pub Version: u16,
    pub SectorSize: u16,
    pub SectorsPerAllocationUnit: u16,
    pub MaxComponentLength: u16,
    pub VolumeCreationTime: u64,
    pub VolumeSerialNumber: u32,
    pub TransactTimeout: u32,
    pub IrpTimeout: u32,
    pub IrpCapacity: u32,
    pub FileInfoTimeout: u32,
    /// Packed 32-bit V0 flags bitfield (see `FSP_VOL_FLAG_*`).
    pub Flags: u32,
    pub Prefix: [u16; FSP_FSCTL_VOLUME_PREFIX_WCHARS],
    pub FileSystemName: [u16; FSP_FSCTL_VOLUME_FSNAME_WCHARS],
    // V1 extension fields (offset 456..504).
    /// Packed 32-bit V1 flags bitfield (see `FSP_VOL_ADD_FLAG_*`).
    pub AdditionalFlags: u32,
    pub VolumeInfoTimeout: u32,
    pub DirInfoTimeout: u32,
    pub SecurityTimeout: u32,
    pub StreamInfoTimeout: u32,
    pub EaTimeout: u32,
    pub FsextControlCode: u32,
    pub Reserved32: [u32; 1],
    pub Reserved64: [u64; 2],
}

impl Default for FSP_FSCTL_VOLUME_PARAMS {
    fn default() -> Self {
        let mut s: Self = unsafe { std::mem::zeroed() };
        s.Version = size_of::<Self>() as u16;
        s
    }
}

impl FSP_FSCTL_VOLUME_PARAMS {
    /// Copies a short ASCII/UTF-8 filesystem name (up to 15 UTF-16 code units + NUL) into `FileSystemName`.
    pub fn set_filesystem_name(&mut self, name: &str) {
        self.FileSystemName.fill(0);
        for (dst, unit) in self
            .FileSystemName
            .iter_mut()
            .take(FSP_FSCTL_VOLUME_FSNAME_WCHARS - 1)
            .zip(name.encode_utf16())
        {
            *dst = unit;
        }
    }
}

/// Exact C ABI layout of `FSP_FSCTL_VOLUME_INFO` (88 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FSP_FSCTL_VOLUME_INFO {
    pub TotalSize: u64,
    pub FreeSize: u64,
    pub VolumeLabelLength: u16,
    pub VolumeLabel: [u16; 32],
}

impl Default for FSP_FSCTL_VOLUME_INFO {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Exact C ABI layout of `FSP_FSCTL_FILE_INFO` (72 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FSP_FSCTL_FILE_INFO {
    pub FileAttributes: u32,
    pub ReparseTag: u32,
    pub AllocationSize: u64,
    pub FileSize: u64,
    pub CreationTime: u64,
    pub LastAccessTime: u64,
    pub LastWriteTime: u64,
    pub ChangeTime: u64,
    pub IndexNumber: u64,
    pub HardLinks: u32,
    pub EaSize: u32,
}

/// Exact C ABI layout of `FSP_FSCTL_OPEN_FILE_INFO`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FSP_FSCTL_OPEN_FILE_INFO {
    pub FileInfo: FSP_FSCTL_FILE_INFO,
    pub NormalizedName: *mut u16,
    pub NormalizedNameSize: u16,
}

/// Union tail of `FSP_FSCTL_DIR_INFO` (24 bytes, aligned to 8).
#[repr(C)]
#[derive(Clone, Copy)]
pub union FSP_FSCTL_DIR_INFO_PADDING {
    pub NextOffset: u64,
    pub Padding: [u8; 24],
}

impl Default for FSP_FSCTL_DIR_INFO_PADDING {
    fn default() -> Self {
        Self { Padding: [0u8; 24] }
    }
}

/// Exact C ABI layout of `FSP_FSCTL_DIR_INFO` (104 bytes header + trailing `WCHAR FileNameBuf[]`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FSP_FSCTL_DIR_INFO {
    pub Size: u16,
    pub FileInfo: FSP_FSCTL_FILE_INFO,
    pub Padding: FSP_FSCTL_DIR_INFO_PADDING,
    pub FileNameBuf: [u16; 0],
}

/// Exact C ABI layout of `FSP_FILE_SYSTEM_INTERFACE` (64 function pointers in exact `winfsp.h` order).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FSP_FILE_SYSTEM_INTERFACE {
    pub GetVolumeInfo: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            VolumeInfo: *mut FSP_FSCTL_VOLUME_INFO,
        ) -> NTSTATUS,
    >,
    pub SetVolumeLabel: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            VolumeLabel: *mut u16,
            VolumeInfo: *mut FSP_FSCTL_VOLUME_INFO,
        ) -> NTSTATUS,
    >,
    pub GetSecurityByName: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileName: *mut u16,
            PFileAttributes: *mut u32,
            SecurityDescriptor: *mut c_void,
            PSecurityDescriptorSize: *mut usize,
        ) -> NTSTATUS,
    >,
    pub Create: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileName: *mut u16,
            CreateOptions: u32,
            GrantedAccess: u32,
            FileAttributes: u32,
            SecurityDescriptor: *mut c_void,
            AllocationSize: u64,
            PFileContext: *mut *mut c_void,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub Open: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileName: *mut u16,
            CreateOptions: u32,
            GrantedAccess: u32,
            PFileContext: *mut *mut c_void,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub Overwrite: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileAttributes: u32,
            ReplaceFileAttributes: u8,
            AllocationSize: u64,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub Cleanup: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            Flags: u32,
        ),
    >,
    pub Close: Option<
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM, FileContext: *mut c_void),
    >,
    pub Read: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            Buffer: *mut c_void,
            Offset: u64,
            Length: u32,
            PBytesTransferred: *mut u32,
        ) -> NTSTATUS,
    >,
    pub Write: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            Buffer: *mut c_void,
            Offset: u64,
            Length: u32,
            WriteToEndOfFile: u8,
            ConstrainedIo: u8,
            PBytesTransferred: *mut u32,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub Flush: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub GetFileInfo: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub SetBasicInfo: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileAttributes: u32,
            CreationTime: u64,
            LastAccessTime: u64,
            LastWriteTime: u64,
            ChangeTime: u64,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub SetFileSize: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            NewSize: u64,
            SetAllocationSize: u8,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub CanDelete: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
        ) -> NTSTATUS,
    >,
    pub Rename: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            NewFileName: *mut u16,
            ReplaceIfExists: u8,
        ) -> NTSTATUS,
    >,
    pub GetSecurity: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            SecurityDescriptor: *mut c_void,
            PSecurityDescriptorSize: *mut usize,
        ) -> NTSTATUS,
    >,
    pub SetSecurity: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            SecurityInformation: u32,
            ModificationDescriptor: *mut c_void,
        ) -> NTSTATUS,
    >,
    pub ReadDirectory: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            Pattern: *mut u16,
            Marker: *mut u16,
            Buffer: *mut c_void,
            Length: u32,
            PBytesTransferred: *mut u32,
        ) -> NTSTATUS,
    >,
    pub ResolveReparsePoints: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileName: *mut u16,
            ReparsePointIndex: u32,
            ResolveLastPathComponent: u8,
            PIoStatus: *mut c_void,
            Buffer: *mut c_void,
            PSize: *mut usize,
        ) -> NTSTATUS,
    >,
    pub GetReparsePoint: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            Buffer: *mut c_void,
            PSize: *mut usize,
        ) -> NTSTATUS,
    >,
    pub SetReparsePoint: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            Buffer: *mut c_void,
            Size: usize,
        ) -> NTSTATUS,
    >,
    pub DeleteReparsePoint: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            Buffer: *mut c_void,
            Size: usize,
        ) -> NTSTATUS,
    >,
    pub GetStreamInfo: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            Buffer: *mut c_void,
            Length: u32,
            PBytesTransferred: *mut u32,
        ) -> NTSTATUS,
    >,
    pub GetDirInfoByName: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            DirInfo: *mut FSP_FSCTL_DIR_INFO,
        ) -> NTSTATUS,
    >,
    pub Control: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            ControlCode: u32,
            InputBuffer: *mut c_void,
            InputBufferLength: u32,
            OutputBuffer: *mut c_void,
            OutputBufferLength: u32,
            PBytesTransferred: *mut u32,
        ) -> NTSTATUS,
    >,
    pub SetDelete: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileName: *mut u16,
            DeleteFile: u8,
        ) -> NTSTATUS,
    >,
    pub CreateEx: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileName: *mut u16,
            CreateOptions: u32,
            GrantedAccess: u32,
            FileAttributes: u32,
            SecurityDescriptor: *mut c_void,
            AllocationSize: u64,
            ExtraBuffer: *mut c_void,
            ExtraLength: u32,
            ExtraBufferIsReparsePoint: u8,
            PFileContext: *mut *mut c_void,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub OverwriteEx: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            FileAttributes: u32,
            ReplaceFileAttributes: u8,
            AllocationSize: u64,
            Ea: *mut c_void,
            EaLength: u32,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub GetEa: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            Ea: *mut c_void,
            EaLength: u32,
            PBytesTransferred: *mut u32,
        ) -> NTSTATUS,
    >,
    pub SetEa: Option<
        unsafe extern "C" fn(
            FileSystem: *mut FSP_FILE_SYSTEM,
            FileContext: *mut c_void,
            Ea: *mut c_void,
            EaLength: u32,
            FileInfo: *mut FSP_FSCTL_FILE_INFO,
        ) -> NTSTATUS,
    >,
    pub Obsolete0: Option<unsafe extern "C" fn() -> NTSTATUS>,
    pub DispatcherStopped: Option<
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM, Normally: u8),
    >,
    pub Reserved: [Option<unsafe extern "C" fn() -> NTSTATUS>; 31],
}

impl FSP_FILE_SYSTEM_INTERFACE {
    pub const fn empty() -> Self {
        Self {
            GetVolumeInfo: None,
            SetVolumeLabel: None,
            GetSecurityByName: None,
            Create: None,
            Open: None,
            Overwrite: None,
            Cleanup: None,
            Close: None,
            Read: None,
            Write: None,
            Flush: None,
            GetFileInfo: None,
            SetBasicInfo: None,
            SetFileSize: None,
            CanDelete: None,
            Rename: None,
            GetSecurity: None,
            SetSecurity: None,
            ReadDirectory: None,
            ResolveReparsePoints: None,
            GetReparsePoint: None,
            SetReparsePoint: None,
            DeleteReparsePoint: None,
            GetStreamInfo: None,
            GetDirInfoByName: None,
            Control: None,
            SetDelete: None,
            CreateEx: None,
            OverwriteEx: None,
            GetEa: None,
            SetEa: None,
            Obsolete0: None,
            DispatcherStopped: None,
            Reserved: [None; 31],
        }
    }
}

/// Exact C ABI layout of `struct _FSP_FILE_SYSTEM` (792 bytes on 64-bit, 660 bytes on 32-bit).
#[repr(C)]
pub struct FSP_FILE_SYSTEM {
    pub Version: u16,
    pub UserContext: *mut c_void,
    pub VolumeName: [u16; FSP_FSCTL_VOLUME_NAME_MAX_WCHARS],
    pub VolumeHandle: *mut c_void,
    pub EnterOperation: *const c_void,
    pub LeaveOperation: *const c_void,
    pub Operations: [*const c_void; FSP_FSCTL_TRANSACT_KIND_COUNT],
    pub Interface: *const FSP_FILE_SYSTEM_INTERFACE,
    pub DispatcherThread: *mut c_void,
    pub DispatcherThreadCount: u32,
    pub DispatcherResult: NTSTATUS,
    pub MountPoint: *mut u16,
    pub MountHandle: *mut c_void,
    pub DebugLog: u32,
    pub OpGuardStrategy: i32,
    pub OpGuardLock: *mut c_void,
    pub UmFileContextIsUserContext2: u8,
    pub UmFileContextIsFullContext: u8,
    /// Packed `UINT16 UmNoReparsePointsDirCheck:1; UmReservedFlags:14; DispatcherStopping:1;`.
    pub UmFlagsAndStopping: u16,
}

// Compile-time ABI size and field-offset assertions verified against winfsp.h and fsctl.h.
const _: () = {
    assert!(size_of::<FSP_FSCTL_VOLUME_PARAMS>() == 504);
    assert!(offset_of!(FSP_FSCTL_VOLUME_PARAMS, Flags) == 36);
    assert!(offset_of!(FSP_FSCTL_VOLUME_PARAMS, Prefix) == 40);
    assert!(offset_of!(FSP_FSCTL_VOLUME_PARAMS, FileSystemName) == 424);
    assert!(offset_of!(FSP_FSCTL_VOLUME_PARAMS, AdditionalFlags) == 456);
    assert!(offset_of!(FSP_FSCTL_VOLUME_PARAMS, Reserved64) == 488);

    assert!(size_of::<FSP_FSCTL_VOLUME_INFO>() == 88);
    assert!(offset_of!(FSP_FSCTL_VOLUME_INFO, VolumeLabelLength) == 16);
    assert!(offset_of!(FSP_FSCTL_VOLUME_INFO, VolumeLabel) == 18);

    assert!(size_of::<FSP_FSCTL_FILE_INFO>() == 72);
    assert!(offset_of!(FSP_FSCTL_FILE_INFO, FileSize) == 16);
    assert!(offset_of!(FSP_FSCTL_FILE_INFO, IndexNumber) == 56);

    assert!(size_of::<FSP_FSCTL_DIR_INFO>() == 104);
    assert!(offset_of!(FSP_FSCTL_DIR_INFO, Size) == 0);
    assert!(offset_of!(FSP_FSCTL_DIR_INFO, FileInfo) == 8);
    assert!(offset_of!(FSP_FSCTL_DIR_INFO, Padding) == 80);
    assert!(offset_of!(FSP_FSCTL_DIR_INFO, FileNameBuf) == 104);

    assert!(size_of::<FSP_FILE_SYSTEM_INTERFACE>() == 64 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, GetVolumeInfo) == 0);
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, GetSecurityByName) == 2 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, Open) == 4 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, Read) == 8 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, ReadDirectory) == 18 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, GetDirInfoByName) == 24 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, DispatcherStopped) == 32 * size_of::<*const c_void>());
    assert!(offset_of!(FSP_FILE_SYSTEM_INTERFACE, Reserved) == 33 * size_of::<*const c_void>());
};

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<FSP_FILE_SYSTEM_INTERFACE>() == 512);
    assert!(size_of::<FSP_FILE_SYSTEM>() == 792);
    assert!(offset_of!(FSP_FILE_SYSTEM, Version) == 0);
    assert!(offset_of!(FSP_FILE_SYSTEM, UserContext) == 8);
    assert!(offset_of!(FSP_FILE_SYSTEM, VolumeName) == 16);
    assert!(offset_of!(FSP_FILE_SYSTEM, VolumeHandle) == 528);
    assert!(offset_of!(FSP_FILE_SYSTEM, Operations) == 552);
    assert!(offset_of!(FSP_FILE_SYSTEM, Interface) == 728);
    assert!(offset_of!(FSP_FILE_SYSTEM, MountPoint) == 752);
    assert!(offset_of!(FSP_FILE_SYSTEM, OpGuardStrategy) == 772);
    assert!(offset_of!(FSP_FILE_SYSTEM, UmFileContextIsUserContext2) == 784);
};

#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(size_of::<FSP_FILE_SYSTEM>() == 660);
    assert!(offset_of!(FSP_FILE_SYSTEM, Version) == 0);
    assert!(offset_of!(FSP_FILE_SYSTEM, UserContext) == 4);
};

/// Availability and version probe result for the WinFsp runtime DLL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WinFspStatus {
    pub installed: bool,
    pub dll_path: Option<PathBuf>,
    pub version: Option<String>,
    pub error: Option<String>,
}

/// Formats a packed WinFsp `UINT32` version (`major << 16 | minor`) as `"major.minor"`.
pub fn format_winfsp_version(raw: u32) -> String {
    let major = (raw >> 16) & 0xFFFF;
    let minor = raw & 0xFFFF;
    format!("{major}.{minor}")
}

/// Picks an unused Windows drive letter from a `GetLogicalDrives()` bitmask.
///
/// Avoids `A:`, `B:`, and `C:`. Scans `M:`..=`Z:` first, then falls back to `L:` down to `D:`.
pub fn pick_free_drive_letter_from_mask(mask: u32) -> Option<String> {
    // Prefer M: ..= Z:
    for idx in 12u8..=25u8 {
        if (mask & (1u32 << idx)) == 0 {
            let letter = (b'A' + idx) as char;
            return Some(format!("{letter}:"));
        }
    }
    // Fallback L: down to D: (skipping A:, B:, C:)
    for idx in (3u8..=11u8).rev() {
        if (mask & (1u32 << idx)) == 0 {
            let letter = (b'A' + idx) as char;
            return Some(format!("{letter}:"));
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
pub fn detect_winfsp() -> WinFspStatus {
    WinFspStatus {
        installed: false,
        dll_path: None,
        version: None,
        error: Some("WinFsp is only supported on Windows".to_string()),
    }
}

#[cfg(not(target_os = "windows"))]
pub fn pick_free_drive_letter() -> Option<String> {
    None
}

// ============================================================================
// Windows dynamic loader (`LoadLibraryW` + `GetProcAddress`)
// ============================================================================

#[cfg(target_os = "windows")]
mod imp {
    use super::*;

    use std::ffi::CStr;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{FreeLibrary, GetLastError, ERROR_SUCCESS, HMODULE};
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetProcAddress, LoadLibraryW,
    };
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
    };

    use crate::winfsp::util::{nt_success, str_to_utf16_nul, utf16_slice_to_string};

    #[cfg(target_arch = "aarch64")]
    const WINFSP_DLL_NAME: &str = "winfsp-a64.dll";
    #[cfg(target_arch = "x86")]
    const WINFSP_DLL_NAME: &str = "winfsp-x86.dll";
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86")))]
    const WINFSP_DLL_NAME: &str = "winfsp-x64.dll";

    pub type FnFspFileSystemPreflight =
        unsafe extern "C" fn(DevicePath: *mut u16, MountPoint: *mut u16) -> NTSTATUS;
    pub type FnFspFileSystemCreate = unsafe extern "C" fn(
        DevicePath: *mut u16,
        VolumeParams: *const FSP_FSCTL_VOLUME_PARAMS,
        Interface: *const FSP_FILE_SYSTEM_INTERFACE,
        PFileSystem: *mut *mut FSP_FILE_SYSTEM,
    ) -> NTSTATUS;
    pub type FnFspFileSystemDelete = unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM);
    pub type FnFspFileSystemSetMountPoint =
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM, MountPoint: *mut u16) -> NTSTATUS;
    pub type FnFspFileSystemSetMountPointEx = unsafe extern "C" fn(
        FileSystem: *mut FSP_FILE_SYSTEM,
        MountPoint: *mut u16,
        SecurityDescriptor: *mut c_void,
    ) -> NTSTATUS;
    pub type FnFspFileSystemRemoveMountPoint =
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM);
    pub type FnFspFileSystemStartDispatcher =
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM, ThreadCount: u32) -> NTSTATUS;
    pub type FnFspFileSystemStopDispatcher =
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM);
    pub type FnFspFileSystemAddDirInfo = unsafe extern "C" fn(
        DirInfo: *mut FSP_FSCTL_DIR_INFO,
        Buffer: *mut c_void,
        Length: u32,
        PBytesTransferred: *mut u32,
    ) -> u8;
    pub type FnFspFileSystemMountPointF =
        unsafe extern "C" fn(FileSystem: *mut FSP_FILE_SYSTEM) -> *mut u16;
    pub type FnFspFileSystemOperationProcessIdF = unsafe extern "C" fn() -> u32;
    pub type FnFspFsctlServiceVersion = unsafe extern "C" fn(PVersion: *mut u32) -> NTSTATUS;
    pub type FnFspVersion = unsafe extern "C" fn(PVersion: *mut u32) -> NTSTATUS;

    /// Dynamically loaded `winfsp-x64.dll` (or architecture equivalent) handle and bound entry points.
    pub struct WinFspLibrary {
        module: HMODULE,
        dll_path: PathBuf,
        pub fsp_file_system_preflight: FnFspFileSystemPreflight,
        pub fsp_file_system_create: FnFspFileSystemCreate,
        pub fsp_file_system_delete: FnFspFileSystemDelete,
        pub fsp_file_system_set_mount_point: FnFspFileSystemSetMountPoint,
        pub fsp_file_system_set_mount_point_ex: Option<FnFspFileSystemSetMountPointEx>,
        pub fsp_file_system_remove_mount_point: FnFspFileSystemRemoveMountPoint,
        pub fsp_file_system_start_dispatcher: FnFspFileSystemStartDispatcher,
        pub fsp_file_system_stop_dispatcher: FnFspFileSystemStopDispatcher,
        pub fsp_file_system_add_dir_info: FnFspFileSystemAddDirInfo,
        pub fsp_file_system_mount_point_f: FnFspFileSystemMountPointF,
        pub fsp_file_system_operation_process_id_f: Option<FnFspFileSystemOperationProcessIdF>,
        pub fsp_fsctl_service_version: FnFspFsctlServiceVersion,
        pub fsp_version: Option<FnFspVersion>,
    }

    // SAFETY: The WinFsp HMODULE and its resolved function pointers are immutable process-global
    // values safe to share across threads; Drop frees the module only once all Arc clones drop.
    unsafe impl Send for WinFspLibrary {}
    unsafe impl Sync for WinFspLibrary {}

    impl Drop for WinFspLibrary {
        fn drop(&mut self) {
            if !self.module.is_null() {
                unsafe {
                    FreeLibrary(self.module);
                }
                self.module = std::ptr::null_mut();
            }
        }
    }

    impl WinFspLibrary {
        /// Dynamically loads WinFsp using the standard discovery order:
        /// 1. `HKLM\SOFTWARE\WinFsp\InstallDir` + `bin\winfsp-x64.dll`
        /// 2. `HKLM\SOFTWARE\WOW6432Node\WinFsp\InstallDir` + `bin\winfsp-x64.dll`
        /// 3. `C:\Program Files (x86)\WinFsp\bin\winfsp-x64.dll`
        /// 4. `C:\Program Files\WinFsp\bin\winfsp-x64.dll`
        /// 5. Direct `"winfsp-x64.dll"` via standard DLL search path
        pub fn load() -> Result<Self, String> {
            let candidates = collect_dll_candidates();
            let mut last_err = 0u32;
            let mut loaded: Option<(HMODULE, PathBuf)> = None;

            for candidate in &candidates {
                let wide = str_to_utf16_nul(&candidate.to_string_lossy());
                let module = unsafe { LoadLibraryW(wide.as_ptr()) };
                if !module.is_null() {
                    let resolved = query_module_path(module).unwrap_or_else(|| candidate.clone());
                    loaded = Some((module, resolved));
                    break;
                }
                last_err = unsafe { GetLastError() };
            }

            let Some((module, dll_path)) = loaded else {
                return Err(format!(
                    "WinFsp runtime DLL ({WINFSP_DLL_NAME}) not found (last Win32 error={last_err}); \
                     install WinFsp from https://winfsp.dev"
                ));
            };

            let result = (|| -> Result<Self, String> {
                let fsp_file_system_preflight: FnFspFileSystemPreflight =
                    unsafe { resolve_proc(module, c"FspFileSystemPreflight")? };
                let fsp_file_system_create: FnFspFileSystemCreate =
                    unsafe { resolve_proc(module, c"FspFileSystemCreate")? };
                let fsp_file_system_delete: FnFspFileSystemDelete =
                    unsafe { resolve_proc(module, c"FspFileSystemDelete")? };
                let fsp_file_system_set_mount_point: FnFspFileSystemSetMountPoint =
                    unsafe { resolve_proc(module, c"FspFileSystemSetMountPoint")? };
                let fsp_file_system_set_mount_point_ex: Option<FnFspFileSystemSetMountPointEx> =
                    unsafe { resolve_proc(module, c"FspFileSystemSetMountPointEx").ok() };
                let fsp_file_system_remove_mount_point: FnFspFileSystemRemoveMountPoint =
                    unsafe { resolve_proc(module, c"FspFileSystemRemoveMountPoint")? };
                let fsp_file_system_start_dispatcher: FnFspFileSystemStartDispatcher =
                    unsafe { resolve_proc(module, c"FspFileSystemStartDispatcher")? };
                let fsp_file_system_stop_dispatcher: FnFspFileSystemStopDispatcher =
                    unsafe { resolve_proc(module, c"FspFileSystemStopDispatcher")? };
                let fsp_file_system_add_dir_info: FnFspFileSystemAddDirInfo =
                    unsafe { resolve_proc(module, c"FspFileSystemAddDirInfo")? };
                let fsp_file_system_mount_point_f: FnFspFileSystemMountPointF =
                    unsafe { resolve_proc(module, c"FspFileSystemMountPointF")? };
                let fsp_file_system_operation_process_id_f: Option<FnFspFileSystemOperationProcessIdF> =
                    unsafe { resolve_proc(module, c"FspFileSystemOperationProcessIdF").ok() };
                let fsp_fsctl_service_version: FnFspFsctlServiceVersion =
                    unsafe { resolve_proc(module, c"FspFsctlServiceVersion")? };
                let fsp_version: Option<FnFspVersion> =
                    unsafe { resolve_proc(module, c"FspVersion").ok() };

                Ok(Self {
                    module,
                    dll_path,
                    fsp_file_system_preflight,
                    fsp_file_system_create,
                    fsp_file_system_delete,
                    fsp_file_system_set_mount_point,
                    fsp_file_system_set_mount_point_ex,
                    fsp_file_system_remove_mount_point,
                    fsp_file_system_start_dispatcher,
                    fsp_file_system_stop_dispatcher,
                    fsp_file_system_add_dir_info,
                    fsp_file_system_mount_point_f,
                    fsp_file_system_operation_process_id_f,
                    fsp_fsctl_service_version,
                    fsp_version,
                })
            })();

            if result.is_err() {
                unsafe {
                    FreeLibrary(module);
                }
            }
            result
        }

        pub fn dll_path(&self) -> &Path {
            &self.dll_path
        }

        /// Sets the mount point for `fs_ptr`, passing `security_descriptor` via
        /// `FspFileSystemSetMountPointEx` when available in the loaded WinFsp DLL and
        /// seamlessly falling back to `FspFileSystemSetMountPoint` on older DLLs.
        ///
        /// # Safety
        /// `fs_ptr` and `mount_point` must be valid pointers accepted by WinFsp.
        #[inline]
        pub unsafe fn set_mount_point_with_sd(
            &self,
            fs_ptr: *mut FSP_FILE_SYSTEM,
            mount_point: *mut u16,
            security_descriptor: Option<&[u8]>,
        ) -> NTSTATUS {
            if let (Some(set_ex), Some(sd)) = (
                self.fsp_file_system_set_mount_point_ex,
                security_descriptor.filter(|b| !b.is_empty()),
            ) {
                unsafe { set_ex(fs_ptr, mount_point, sd.as_ptr() as *mut c_void) }
            } else {
                unsafe { (self.fsp_file_system_set_mount_point)(fs_ptr, mount_point) }
            }
        }

        /// Returns the originating Windows process ID for the current WinFsp callback thread,
        /// or `0` if unavailable.
        #[inline]
        pub fn current_operation_pid(&self) -> u32 {
            match self.fsp_file_system_operation_process_id_f {
                Some(f) => unsafe { f() },
                None => 0,
            }
        }

        /// Queries the WinFsp service or DLL version string (e.g. `"2.0"`).
        pub fn query_version(&self) -> Option<String> {
            let mut ver: u32 = 0;
            let st = unsafe { (self.fsp_fsctl_service_version)(&mut ver) };
            if nt_success(st) && ver != 0 {
                return Some(format_winfsp_version(ver));
            }
            if let Some(fsp_version) = self.fsp_version {
                let mut dll_ver: u32 = 0;
                let st2 = unsafe { fsp_version(&mut dll_ver) };
                if nt_success(st2) && dll_ver != 0 {
                    return Some(format_winfsp_version(dll_ver));
                }
            }
            None
        }
    }

    unsafe fn resolve_proc<T: Copy>(module: HMODULE, name: &CStr) -> Result<T, String> {
        let proc = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
        let Some(func) = proc else {
            return Err(format!(
                "missing WinFsp export '{}' in {WINFSP_DLL_NAME}",
                name.to_string_lossy()
            ));
        };
        Ok(unsafe { std::mem::transmute_copy(&func) })
    }

    fn read_registry_install_dir(subkey: &str) -> Option<PathBuf> {
        let subkey_w = str_to_utf16_nul(subkey);
        let value_w = str_to_utf16_nul("InstallDir");
        let mut buf = vec![0u16; 512];
        let mut cb_data = (buf.len() * size_of::<u16>()) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey_w.as_ptr(),
                value_w.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut cb_data,
            )
        };
        if rc != ERROR_SUCCESS || cb_data < 2 {
            return None;
        }
        let s = utf16_slice_to_string(&buf);
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }

    fn collect_dll_candidates() -> Vec<PathBuf> {
        let mut out = Vec::with_capacity(5);
        if let Some(dir) = read_registry_install_dir(r"SOFTWARE\WinFsp") {
            out.push(dir.join("bin").join(WINFSP_DLL_NAME));
        }
        if let Some(dir) = read_registry_install_dir(r"SOFTWARE\WOW6432Node\WinFsp") {
            let p = dir.join("bin").join(WINFSP_DLL_NAME);
            if !out.contains(&p) {
                out.push(p);
            }
        }
        for fixed in [
            format!(r"C:\Program Files (x86)\WinFsp\bin\{WINFSP_DLL_NAME}"),
            format!(r"C:\Program Files\WinFsp\bin\{WINFSP_DLL_NAME}"),
        ] {
            let p = PathBuf::from(fixed);
            if !out.contains(&p) {
                out.push(p);
            }
        }
        out.push(PathBuf::from(WINFSP_DLL_NAME));
        out
    }

    fn query_module_path(module: HMODULE) -> Option<PathBuf> {
        let mut buf = vec![0u16; 1024];
        let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 || (len as usize) >= buf.len() {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len as usize]);
        Some(PathBuf::from(s))
    }

    pub fn detect_winfsp() -> WinFspStatus {
        match WinFspLibrary::load() {
            Ok(lib) => {
                let version = lib.query_version();
                let dll_path = Some(lib.dll_path().to_path_buf());
                WinFspStatus {
                    installed: true,
                    dll_path,
                    version,
                    error: None,
                }
            }
            Err(err) => WinFspStatus {
                installed: false,
                dll_path: None,
                version: None,
                error: Some(err),
            },
        }
    }

    pub fn pick_free_drive_letter() -> Option<String> {
        let mask = unsafe { GetLogicalDrives() };
        pick_free_drive_letter_from_mask(mask)
    }
}

#[cfg(target_os = "windows")]
pub use imp::{detect_winfsp, pick_free_drive_letter, WinFspLibrary};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_struct_sizes_match_winfsp_headers() {
        assert_eq!(size_of::<FSP_FSCTL_VOLUME_PARAMS>(), 504);
        assert_eq!(size_of::<FSP_FSCTL_VOLUME_INFO>(), 88);
        assert_eq!(size_of::<FSP_FSCTL_FILE_INFO>(), 72);
        assert_eq!(size_of::<FSP_FSCTL_DIR_INFO>(), 104);
        assert_eq!(
            size_of::<FSP_FILE_SYSTEM_INTERFACE>(),
            64 * size_of::<*const c_void>()
        );
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<FSP_FILE_SYSTEM>(), 792);
            assert_eq!(offset_of!(FSP_FILE_SYSTEM, Version), 0);
            assert_eq!(offset_of!(FSP_FILE_SYSTEM, UserContext), 8);
        }
    }

    #[test]
    fn volume_params_default_sets_version_and_fsname() {
        let mut p = FSP_FSCTL_VOLUME_PARAMS::default();
        assert_eq!(p.Version, 504);
        p.set_filesystem_name("AnyMacFS");
        assert_eq!(p.FileSystemName[0], b'A' as u16);
        assert_eq!(p.FileSystemName[7], b'S' as u16);
        assert_eq!(p.FileSystemName[8], 0);
    }

    #[test]
    fn drive_letter_picker_avoids_abc_and_prefers_m_to_z() {
        // Only C: occupied -> picks M:
        let only_c = 1u32 << 2;
        assert_eq!(pick_free_drive_letter_from_mask(only_c).as_deref(), Some("M:"));

        // C:, M:, N: occupied -> picks O:
        let c_m_n = (1u32 << 2) | (1u32 << 12) | (1u32 << 13);
        assert_eq!(pick_free_drive_letter_from_mask(c_m_n).as_deref(), Some("O:"));

        // All M..=Z occupied -> falls back to L:
        let m_to_z = ((1u32 << 26) - 1) ^ ((1u32 << 12) - 1);
        assert_eq!(pick_free_drive_letter_from_mask(m_to_z).as_deref(), Some("L:"));

        // All D..=Z occupied (even if A:, B:, C: are free) -> None
        let d_to_z = ((1u32 << 26) - 1) ^ 0b111;
        assert_eq!(pick_free_drive_letter_from_mask(d_to_z), None);
    }

    #[test]
    fn format_version_string() {
        assert_eq!(format_winfsp_version(0x0002_0000), "2.0");
        assert_eq!(format_winfsp_version(0x0002_0001), "2.1");
    }
}
