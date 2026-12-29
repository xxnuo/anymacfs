// SPDX-License-Identifier: Apache-2.0

//! Platform-independent helpers for WinFsp timestamp conversion, NTSTATUS mapping,
//! UTF-16 string conversion, path normalization, and lossless Windows filename sanitization.

use anymacfs_ro::RoError;

/// NTSTATUS type (`LONG` / `i32`).
pub type NTSTATUS = i32;

// Standard Windows NTSTATUS codes (verified against windows-sys 0.59 Win32::Foundation).
pub const STATUS_SUCCESS: NTSTATUS = 0x0000_0000u32 as i32;
pub const STATUS_BUFFER_OVERFLOW: NTSTATUS = 0x8000_0005u32 as i32;
pub const STATUS_NO_MORE_FILES: NTSTATUS = 0x8000_0006u32 as i32;
pub const STATUS_UNSUCCESSFUL: NTSTATUS = 0xC000_0001u32 as i32;
pub const STATUS_NOT_IMPLEMENTED: NTSTATUS = 0xC000_0002u32 as i32;
pub const STATUS_INVALID_HANDLE: NTSTATUS = 0xC000_0008u32 as i32;
pub const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000Du32 as i32;
pub const STATUS_END_OF_FILE: NTSTATUS = 0xC000_0011u32 as i32;
pub const STATUS_ACCESS_DENIED: NTSTATUS = 0xC000_0022u32 as i32;
pub const STATUS_BUFFER_TOO_SMALL: NTSTATUS = 0xC000_0023u32 as i32;
pub const STATUS_OBJECT_NAME_INVALID: NTSTATUS = 0xC000_0033u32 as i32;
pub const STATUS_OBJECT_NAME_NOT_FOUND: NTSTATUS = 0xC000_0034u32 as i32;
pub const STATUS_OBJECT_NAME_COLLISION: NTSTATUS = 0xC000_0035u32 as i32;
pub const STATUS_OBJECT_PATH_NOT_FOUND: NTSTATUS = 0xC000_003Au32 as i32;
pub const STATUS_SHARING_VIOLATION: NTSTATUS = 0xC000_0043u32 as i32;
pub const STATUS_DISK_FULL: NTSTATUS = 0xC000_007Fu32 as i32;
pub const STATUS_INSUFFICIENT_RESOURCES: NTSTATUS = 0xC000_009Au32 as i32;
pub const STATUS_MEDIA_WRITE_PROTECTED: NTSTATUS = 0xC000_00A2u32 as i32;
pub const STATUS_FILE_IS_A_DIRECTORY: NTSTATUS = 0xC000_00BAu32 as i32;
pub const STATUS_NOT_SUPPORTED: NTSTATUS = 0xC000_00BBu32 as i32;
pub const STATUS_INTERNAL_ERROR: NTSTATUS = 0xC000_00E5u32 as i32;
pub const STATUS_DIRECTORY_NOT_EMPTY: NTSTATUS = 0xC000_0101u32 as i32;
pub const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103u32 as i32;
pub const STATUS_TOO_MANY_OPENED_FILES: NTSTATUS = 0xC000_011Fu32 as i32;
pub const STATUS_CANNOT_DELETE: NTSTATUS = 0xC000_0121u32 as i32;
pub const STATUS_IO_DEVICE_ERROR: NTSTATUS = 0xC000_0185u32 as i32;

/// Seconds between Windows FILETIME epoch (`1601-01-01T00:00:00Z`) and Unix epoch (`1970-01-01T00:00:00Z`).
pub const FILETIME_UNIX_EPOCH_SECS: i128 = 11_644_473_600;
/// 100-nanosecond ticks per second.
pub const TICKS_PER_SEC: i128 = 10_000_000;
/// 100-nanosecond ticks between 1601-01-01 and 1970-01-01.
pub const FILETIME_UNIX_EPOCH_TICKS: i128 = FILETIME_UNIX_EPOCH_SECS * TICKS_PER_SEC;

/// Safety cap for scanning raw NUL-terminated UTF-16 pointers.
const MAX_UTF16_SCAN_UNITS: usize = 32_768;

/// Base of the Private Use Area block used for lossless Windows filename escaping.
const PUA_BASE: u32 = 0xF000;
/// Disjoint Private Use Area block used to escape the leading ASCII letter of Windows
/// reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
const PUA_RESERVED_BASE: u32 = 0xF100;

/// Returns `true` if an NTSTATUS value indicates success (`>= 0`).
#[inline]
pub const fn nt_success(status: NTSTATUS) -> bool {
    status >= 0
}

/// Converts a Unix timestamp (`secs`, `nsec`) to a Windows FILETIME (100ns ticks since 1601-01-01 UTC).
///
/// Timestamps earlier than 1601-01-01 UTC are clamped to `0`; values above `u64::MAX` saturate.
#[inline]
pub fn unix_to_filetime(secs: i64, nsec: u32) -> u64 {
    let clamped_nsec = nsec.min(999_999_999);
    let ticks = (i128::from(secs) + FILETIME_UNIX_EPOCH_SECS) * TICKS_PER_SEC
        + i128::from(clamped_nsec / 100);
    if ticks <= 0 {
        0
    } else if ticks >= i128::from(u64::MAX) {
        u64::MAX
    } else {
        ticks as u64
    }
}

/// Converts a Windows FILETIME (100ns ticks since 1601-01-01 UTC) to a Unix timestamp `(secs, nsec)`.
///
/// Uses Euclidean division so `nsec` is always normalized to `0..1_000_000_000`, even for dates
/// earlier than `1970-01-01T00:00:00Z`.
#[inline]
pub fn filetime_to_unix(ft: u64) -> (i64, u32) {
    let diff = i128::from(ft) - FILETIME_UNIX_EPOCH_TICKS;
    let secs = diff.div_euclid(TICKS_PER_SEC);
    let subsec_ticks = diff.rem_euclid(TICKS_PER_SEC) as u32;
    let secs_i64 = secs.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    (secs_i64, subsec_ticks * 100)
}

/// Maps a positive or negative POSIX/Linux `errno` value to the corresponding Windows `NTSTATUS`.
#[inline]
pub fn posix_errno_to_ntstatus(errno: i32) -> NTSTATUS {
    let code = errno.saturating_abs();
    match code {
        0 => STATUS_SUCCESS,
        1 => STATUS_ACCESS_DENIED,          // EPERM
        2 => STATUS_OBJECT_NAME_NOT_FOUND,  // ENOENT
        5 => STATUS_IO_DEVICE_ERROR,        // EIO
        9 => STATUS_INVALID_HANDLE,         // EBADF
        12 => STATUS_INSUFFICIENT_RESOURCES, // ENOMEM
        13 => STATUS_ACCESS_DENIED,         // EACCES
        16 => STATUS_SHARING_VIOLATION,     // EBUSY
        17 => STATUS_OBJECT_NAME_COLLISION, // EEXIST
        20 => STATUS_NOT_A_DIRECTORY,       // ENOTDIR
        21 => STATUS_FILE_IS_A_DIRECTORY,   // EISDIR
        22 => STATUS_INVALID_PARAMETER,     // EINVAL
        23 | 24 => STATUS_TOO_MANY_OPENED_FILES, // ENFILE | EMFILE
        28 => STATUS_DISK_FULL,             // ENOSPC
        30 => STATUS_MEDIA_WRITE_PROTECTED, // EROFS
        34 => STATUS_BUFFER_TOO_SMALL,      // ERANGE
        36 => STATUS_OBJECT_NAME_INVALID,   // ENAMETOOLONG
        38 | 95 => STATUS_NOT_SUPPORTED,    // ENOSYS | ENOTSUP / EOPNOTSUPP
        39 => STATUS_DIRECTORY_NOT_EMPTY,   // ENOTEMPTY
        _ => STATUS_UNSUCCESSFUL,
    }
}

/// Maps an [`anymacfs_ro::RoError`] directly to a Windows `NTSTATUS`.
pub fn ro_error_to_ntstatus(err: &RoError) -> NTSTATUS {
    match err {
        RoError::NotFound(_) => STATUS_OBJECT_NAME_NOT_FOUND,
        RoError::NotADirectory(_) => STATUS_NOT_A_DIRECTORY,
        RoError::IsADirectory(_) => STATUS_FILE_IS_A_DIRECTORY,
        RoError::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
        RoError::WrongPassword | RoError::PermissionDenied(_) | RoError::Locked { .. } => {
            STATUS_ACCESS_DENIED
        }
        RoError::InvalidArgument(_) => STATUS_INVALID_PARAMETER,
        RoError::Unsupported(_) => STATUS_NOT_SUPPORTED,
        RoError::BufferTooSmall { .. } => STATUS_BUFFER_TOO_SMALL,
        RoError::TooManyOpenFiles(_) => STATUS_TOO_MANY_OPENED_FILES,
        RoError::Corrupt(_) | RoError::OutOfBounds { .. } => STATUS_IO_DEVICE_ERROR,
        RoError::Io(io_err) => match io_err.kind() {
            std::io::ErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => STATUS_ACCESS_DENIED,
            std::io::ErrorKind::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
                STATUS_INVALID_PARAMETER
            }
            std::io::ErrorKind::OutOfMemory => STATUS_INSUFFICIENT_RESOURCES,
            std::io::ErrorKind::Unsupported => STATUS_NOT_SUPPORTED,
            _ => STATUS_IO_DEVICE_ERROR,
        },
    }
}

/// Converts a NUL-terminated UTF-16 pointer into a Rust `String`.
///
/// Returns an empty `String` if `ptr` is null.
///
/// # Safety
/// If `ptr` is non-null, it must point to a valid NUL-terminated array of `u16` code units.
pub unsafe fn utf16_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < MAX_UTF16_SCAN_UNITS {
        if unsafe { *ptr.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf16_lossy(slice)
}

/// Converts a UTF-16 slice (stopping at the first NUL if present) into a Rust `String`.
pub fn utf16_slice_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len])
}

/// Encodes a Rust `&str` as a NUL-terminated UTF-16 `Vec<u16>`.
pub fn str_to_utf16_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Splits a WinFsp path (e.g. `"\\"`, `"\\dir\\file"`, `"/a/b/"`) into normalized path components.
///
/// Empty components and `"."` are skipped; `".."` pops the previous component if present.
pub fn normalize_winfsp_path(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for seg in raw.split(['\\', '/']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
            continue;
        }
        parts.push(seg.to_string());
    }
    parts
}

/// Returns `true` if `ch` is a forbidden Windows filename character (control chars or `<>:"/\|?*`).
#[inline]
fn is_forbidden_windows_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0001}'..='\u{001F}' | '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
    )
}

/// Returns `true` if `name` would be treated as a Windows reserved DOS device name
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, case-insensitive),
/// optionally followed by trailing spaces and/or a `.extension`.
#[inline]
fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let bytes = stem.as_bytes();
    match bytes.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            let digit = bytes[3];
            (b'1'..=b'9').contains(&digit)
                && (bytes[..3].eq_ignore_ascii_case(b"COM")
                    || bytes[..3].eq_ignore_ascii_case(b"LPT"))
        }
        _ => false,
    }
}

/// Sanitizes a single POSIX/macOS filename component for Windows by mapping characters forbidden
/// on Windows (`<>:"/\|?*`, ASCII control chars `0x01..=0x1F`) and any trailing spaces or dots
/// into Private Use Area code points (`U+F000 + ascii_code`), and escaping the leading ASCII
/// letter of Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`,
/// `LPT1`..`LPT9`, with or without extensions) into `U+F100 + ascii_code`.
///
/// The mapping is bijective for standard filenames and reversed by [`unsanitize_windows_name`].
/// Special entries `"."` and `".."` are returned unchanged.
pub fn sanitize_windows_name(name: &str) -> String {
    if name.is_empty() || name == "." || name == ".." {
        return name.to_string();
    }

    // Count trailing bytes that are ASCII space (' ') or dot ('.').
    let bytes = name.as_bytes();
    let mut trailing_start = bytes.len();
    while trailing_start > 0 && matches!(bytes[trailing_start - 1], b' ' | b'.') {
        trailing_start -= 1;
    }

    let is_reserved = is_windows_reserved_device_name(name);
    let needs_escape = is_reserved
        || trailing_start < bytes.len()
        || name[..trailing_start].chars().any(is_forbidden_windows_char);
    if !needs_escape {
        return name.to_string();
    }

    let mut out = String::with_capacity(name.len() + 8);
    for (idx, ch) in name[..trailing_start].chars().enumerate() {
        if idx == 0 && is_reserved {
            if let Some(mapped) = char::from_u32(PUA_RESERVED_BASE + (ch as u32)) {
                out.push(mapped);
            } else {
                out.push(ch);
            }
        } else if is_forbidden_windows_char(ch) {
            if let Some(mapped) = char::from_u32(PUA_BASE + (ch as u32)) {
                out.push(mapped);
            } else {
                out.push('_');
            }
        } else {
            out.push(ch);
        }
    }
    for &b in &bytes[trailing_start..] {
        if let Some(mapped) = char::from_u32(PUA_BASE + u32::from(b)) {
            out.push(mapped);
        } else {
            out.push('_');
        }
    }
    out
}

/// Reverses [`sanitize_windows_name`], restoring Private Use Area mapped characters back to
/// their original POSIX/macOS ASCII characters.
pub fn unsanitize_windows_name(name: &str) -> String {
    let needs_unescape = name
        .chars()
        .any(|ch| is_mapped_pua_char(ch) || is_mapped_reserved_pua_char(ch));
    if !needs_unescape {
        return name.to_string();
    }

    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if is_mapped_pua_char(ch) {
            let orig = (ch as u32) - PUA_BASE;
            if let Some(c) = char::from_u32(orig) {
                out.push(c);
                continue;
            }
        } else if is_mapped_reserved_pua_char(ch) {
            let orig = (ch as u32) - PUA_RESERVED_BASE;
            if let Some(c) = char::from_u32(orig) {
                out.push(c);
                continue;
            }
        }
        out.push(ch);
    }
    out
}

#[inline]
fn is_mapped_pua_char(ch: char) -> bool {
    let cp = ch as u32;
    if !(PUA_BASE + 0x01..=PUA_BASE + 0x7C).contains(&cp) {
        return false;
    }
    let ascii = (cp - PUA_BASE) as u8;
    matches!(
        ascii,
        0x01..=0x1F | b' ' | b'.' | b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'
    )
}

#[inline]
fn is_mapped_reserved_pua_char(ch: char) -> bool {
    let cp = ch as u32;
    if !(PUA_RESERVED_BASE + u32::from(b'A')..=PUA_RESERVED_BASE + u32::from(b'z')).contains(&cp) {
        return false;
    }
    let ascii = (cp - PUA_RESERVED_BASE) as u8;
    matches!(
        ascii,
        b'C' | b'c' | b'P' | b'p' | b'A' | b'a' | b'N' | b'n' | b'L' | b'l'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_epoch_and_roundtrip() {
        // Unix epoch 1970-01-01T00:00:00Z -> 116444736000000000 ticks
        let unix_epoch_ft = unix_to_filetime(0, 0);
        assert_eq!(unix_epoch_ft, 116_444_736_000_000_000);
        assert_eq!(filetime_to_unix(unix_epoch_ft), (0, 0));

        // Windows epoch 1601-01-01T00:00:00Z -> 0 ticks
        let win_epoch_ft = unix_to_filetime(-11_644_473_600, 0);
        assert_eq!(win_epoch_ft, 0);
        assert_eq!(filetime_to_unix(0), (-11_644_473_600, 0));

        // Pre-1601 clamps to 0
        assert_eq!(unix_to_filetime(-20_000_000_000, 500), 0);

        // Modern timestamp with 100ns precision (2026-01-02T03:04:05.123456700Z)
        let secs = 1_767_323_045i64;
        let nsec = 123_456_789u32; // truncated to 100ns boundary -> 123_456_700
        let ft = unix_to_filetime(secs, nsec);
        assert_eq!(filetime_to_unix(ft), (secs, 123_456_700));

        // Pre-1970 timestamp (1969-12-31T23:59:59.500000000Z = -1s + 500ms)
        let pre_ft = unix_to_filetime(-1, 500_000_000);
        assert_eq!(filetime_to_unix(pre_ft), (-1, 500_000_000));
    }

    #[test]
    fn posix_errno_mapping() {
        assert_eq!(posix_errno_to_ntstatus(0), STATUS_SUCCESS);
        assert_eq!(posix_errno_to_ntstatus(2), STATUS_OBJECT_NAME_NOT_FOUND);
        assert_eq!(posix_errno_to_ntstatus(-2), STATUS_OBJECT_NAME_NOT_FOUND);
        assert_eq!(posix_errno_to_ntstatus(20), STATUS_NOT_A_DIRECTORY);
        assert_eq!(posix_errno_to_ntstatus(21), STATUS_FILE_IS_A_DIRECTORY);
        assert_eq!(posix_errno_to_ntstatus(17), STATUS_OBJECT_NAME_COLLISION);
        assert_eq!(posix_errno_to_ntstatus(13), STATUS_ACCESS_DENIED);
        assert_eq!(posix_errno_to_ntstatus(1), STATUS_ACCESS_DENIED);
        assert_eq!(posix_errno_to_ntstatus(30), STATUS_MEDIA_WRITE_PROTECTED);
        assert_eq!(posix_errno_to_ntstatus(28), STATUS_DISK_FULL);
        assert_eq!(posix_errno_to_ntstatus(39), STATUS_DIRECTORY_NOT_EMPTY);
        assert_eq!(posix_errno_to_ntstatus(22), STATUS_INVALID_PARAMETER);
        assert_eq!(posix_errno_to_ntstatus(9), STATUS_INVALID_HANDLE);
        assert_eq!(posix_errno_to_ntstatus(36), STATUS_OBJECT_NAME_INVALID);
        assert_eq!(posix_errno_to_ntstatus(5), STATUS_IO_DEVICE_ERROR);
        assert_eq!(posix_errno_to_ntstatus(38), STATUS_NOT_SUPPORTED);
        assert_eq!(posix_errno_to_ntstatus(95), STATUS_NOT_SUPPORTED);
        assert_eq!(posix_errno_to_ntstatus(12), STATUS_INSUFFICIENT_RESOURCES);
        assert_eq!(posix_errno_to_ntstatus(24), STATUS_TOO_MANY_OPENED_FILES);
        assert_eq!(posix_errno_to_ntstatus(34), STATUS_BUFFER_TOO_SMALL);
        assert_eq!(posix_errno_to_ntstatus(999), STATUS_UNSUCCESSFUL);
        assert!(nt_success(STATUS_SUCCESS));
        assert!(!nt_success(STATUS_OBJECT_NAME_NOT_FOUND));
    }

    #[test]
    fn ro_error_mapping() {
        assert_eq!(
            ro_error_to_ntstatus(&RoError::NotFound("x".into())),
            STATUS_OBJECT_NAME_NOT_FOUND
        );
        assert_eq!(
            ro_error_to_ntstatus(&RoError::NotADirectory(1)),
            STATUS_NOT_A_DIRECTORY
        );
        assert_eq!(
            ro_error_to_ntstatus(&RoError::IsADirectory(1)),
            STATUS_FILE_IS_A_DIRECTORY
        );
        assert_eq!(
            ro_error_to_ntstatus(&RoError::ReadOnly),
            STATUS_MEDIA_WRITE_PROTECTED
        );
        assert_eq!(
            ro_error_to_ntstatus(&RoError::PermissionDenied("no".into())),
            STATUS_ACCESS_DENIED
        );
        assert_eq!(
            ro_error_to_ntstatus(&RoError::Unsupported("x".into())),
            STATUS_NOT_SUPPORTED
        );
        assert_eq!(
            ro_error_to_ntstatus(&RoError::TooManyOpenFiles(4096)),
            STATUS_TOO_MANY_OPENED_FILES
        );
    }

    #[test]
    fn utf16_roundtrip_and_null_safety() {
        assert_eq!(unsafe { utf16_to_string(std::ptr::null()) }, "");

        let cases = ["", "hello", "中文文件名.txt", "emoji🚀test", r"\Users\Alice\Doc"];
        for s in cases {
            let buf = str_to_utf16_nul(s);
            assert_eq!(*buf.last().unwrap(), 0);
            let back = unsafe { utf16_to_string(buf.as_ptr()) };
            assert_eq!(back, s);
            assert_eq!(utf16_slice_to_string(&buf), s);
        }
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize_winfsp_path(""), Vec::<String>::new());
        assert_eq!(normalize_winfsp_path(r"\"), Vec::<String>::new());
        assert_eq!(normalize_winfsp_path("/"), Vec::<String>::new());
        assert_eq!(
            normalize_winfsp_path(r"\dir\file.txt"),
            vec!["dir", "file.txt"]
        );
        assert_eq!(
            normalize_winfsp_path(r"\\a\\.\b\..\c\"),
            vec!["a", "c"]
        );
        assert_eq!(
            normalize_winfsp_path(r"\..\..\foo\bar"),
            vec!["foo", "bar"]
        );
        assert_eq!(
            normalize_winfsp_path(r"\Macintosh HD\Users\文档"),
            vec!["Macintosh HD", "Users", "文档"]
        );
    }

    #[test]
    fn sanitize_and_unsanitize_windows_names_lossless() {
        // Normal names pass through unchanged
        assert_eq!(sanitize_windows_name("README.md"), "README.md");
        assert_eq!(sanitize_windows_name("."), ".");
        assert_eq!(sanitize_windows_name(".."), "..");
        assert_eq!(sanitize_windows_name(".DS_Store"), ".DS_Store");
        assert_eq!(sanitize_windows_name("foo bar.txt"), "foo bar.txt");

        // Forbidden characters and trailing spaces/dots are escaped and roundtrip losslessly
        let tricky = [
            "Icon\r",
            "a:b",
            "report 2026:01<draft>|v1?*.txt",
            "quote\"name",
            "trailing space ",
            "trailing spaces   ",
            "trailing dot.",
            "trailing mixed . . ",
            "a<b>c:d\"e|f?g*h",
            "ctrl\x01\x1fchar",
            "...",
            " ",
        ];
        for name in tricky {
            let safe = sanitize_windows_name(name);
            assert_ne!(safe, name, "expected '{name:?}' to be escaped");
            assert!(
                !safe.chars().any(is_forbidden_windows_char),
                "escaped '{safe:?}' still contains forbidden char"
            );
            assert!(
                !safe.ends_with(' ') && !safe.ends_with('.'),
                "escaped '{safe:?}' still ends with space or dot"
            );
            let restored = unsanitize_windows_name(&safe);
            assert_eq!(restored, name, "lossless roundtrip failed for '{name:?}'");
        }
    }

    #[test]
    fn sanitize_and_unsanitize_windows_reserved_device_names() {
        let reserved = [
            "CON",
            "con",
            "Con",
            "PRN",
            "prn",
            "AUX",
            "aux",
            "NUL",
            "nul",
            "NUL.txt",
            "con.log",
            "Com1.dat",
            "COM1",
            "com5",
            "COM9",
            "LPT1",
            "lpt4.bin",
            "LPT9",
            "aux.",
            "CON .txt",
            "PRN   ",
            "nul.tar.gz",
            "con.a:b",
        ];
        for name in reserved {
            let safe = sanitize_windows_name(name);
            assert_ne!(safe, name, "expected reserved name '{name:?}' to be escaped");
            assert!(
                !is_windows_reserved_device_name(&safe),
                "escaped '{safe:?}' still matches Windows reserved device name"
            );
            assert!(
                !safe.chars().any(is_forbidden_windows_char),
                "escaped '{safe:?}' still contains forbidden char"
            );
            assert!(
                !safe.ends_with(' ') && !safe.ends_with('.'),
                "escaped '{safe:?}' still ends with space or dot"
            );
            assert_eq!(
                unsanitize_windows_name(&safe),
                name,
                "lossless roundtrip failed for reserved name '{name:?}'"
            );
        }

        // Ordinary names sharing prefixes or out-of-range numbers must NOT be modified.
        let ordinary = [
            "console.txt",
            "null.txt",
            "COM10",
            "COM0",
            "LPT0",
            "LPT10.txt",
            ".con",
            "my_aux.txt",
            "CON_file",
            "PRN2",
        ];
        for name in ordinary {
            assert_eq!(
                sanitize_windows_name(name),
                name,
                "ordinary name '{name:?}' should pass through unchanged"
            );
            assert_eq!(unsanitize_windows_name(name), name);
        }
    }
}
