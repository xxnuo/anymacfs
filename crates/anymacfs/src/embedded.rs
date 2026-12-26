use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use thiserror::Error;

include!(concat!(env!("OUT_DIR"), "/webui_embedded.rs"));
include!(concat!(env!("OUT_DIR"), "/builtin_assets.rs"));
#[cfg(feature = "embedded-runtime")]
include!(concat!(env!("OUT_DIR"), "/runtime_bundle_meta.rs"));

#[allow(dead_code)]
const AMFSBNDL_MAGIC: [u8; 8] = *b"AMFSBNDL";
#[allow(dead_code)]
const AMFSBNDL_VERSION: u32 = 1;
#[allow(dead_code)]
const MAX_ARCHIVE_ENTRIES: u32 = 100_000;

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
const REQUIRED_RUNTIME_FILES: &[&str] = &[
    "bin/qemu-system-x86_64",
    "ovmf/OVMF_CODE.fd",
    "ovmf/OVMF_VARS.fd",
    "opencore/EFI/OC/OpenCore.efi",
    "guest/anymacfs-agent",
];

#[cfg(target_os = "windows")]
#[allow(dead_code)]
const REQUIRED_RUNTIME_FILES: &[&str] = &[
    "bin/qemu-system-x86_64.exe",
    "ovmf/OVMF_CODE.fd",
    "ovmf/OVMF_VARS.fd",
    "opencore/EFI/OC/OpenCore.efi",
    "guest/anymacfs-agent",
];

#[allow(dead_code)]
static RUNTIME_CACHE: OnceLock<RwLock<HashMap<PathBuf, PathBuf>>> = OnceLock::new();

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum EmbeddedError {
    #[error("embedded archive I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("invalid AMFSBNDL archive: {0}")]
    InvalidArchive(String),

    #[error("invalid entry path in AMFSBNDL archive: {0}")]
    InvalidPath(String),

    #[error("invalid bundle_id '{0}'")]
    InvalidBundleId(String),

    #[error("extracted runtime bundle is missing required file '{0}'")]
    MissingRequiredFile(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedRuntime {
    pub root: PathBuf,
    pub bundle_id: String,
}

#[allow(dead_code)]
pub fn has_embedded_webui() -> bool {
    !WEBUI_FILES.is_empty()
}

#[allow(dead_code)]
pub fn lookup_webui_file(rel_path: &str) -> Option<&'static [u8]> {
    let trimmed = rel_path.trim_start_matches('/');
    let key = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    WEBUI_FILES
        .iter()
        .find(|(path, _)| *path == key)
        .map(|(_, bytes)| *bytes)
}

#[allow(dead_code)]
fn validate_relative_archive_path(raw: &str) -> Result<PathBuf, EmbeddedError> {
    if raw.is_empty() {
        return Err(EmbeddedError::InvalidPath("empty path".into()));
    }
    if raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(EmbeddedError::InvalidPath(format!(
            "disallowed characters or leading slash in '{raw}'"
        )));
    }
    let p = Path::new(raw);
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(EmbeddedError::InvalidPath(format!(
                    "unsafe path component in '{raw}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(EmbeddedError::InvalidPath("empty normalized path".into()));
    }
    Ok(clean)
}

#[allow(dead_code)]
fn validate_bundle_id(bundle_id: &str) -> Result<(), EmbeddedError> {
    if bundle_id.is_empty()
        || bundle_id == "."
        || bundle_id == ".."
        || bundle_id.contains('/')
        || bundle_id.contains('\\')
        || bundle_id.contains('\0')
    {
        return Err(EmbeddedError::InvalidBundleId(bundle_id.to_string()));
    }
    Ok(())
}

#[allow(dead_code)]
fn read_u16_le<R: Read>(r: &mut R) -> Result<u16, EmbeddedError> {
    let mut buf = [0u8; 2];
    r.read_exact(&mut buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            EmbeddedError::InvalidArchive("unexpected EOF reading u16".into())
        } else {
            EmbeddedError::Io(e)
        }
    })?;
    Ok(u16::from_le_bytes(buf))
}

#[allow(dead_code)]
fn read_u32_le<R: Read>(r: &mut R) -> Result<u32, EmbeddedError> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            EmbeddedError::InvalidArchive("unexpected EOF reading u32".into())
        } else {
            EmbeddedError::Io(e)
        }
    })?;
    Ok(u32::from_le_bytes(buf))
}

#[allow(dead_code)]
fn read_u64_le<R: Read>(r: &mut R) -> Result<u64, EmbeddedError> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            EmbeddedError::InvalidArchive("unexpected EOF reading u64".into())
        } else {
            EmbeddedError::Io(e)
        }
    })?;
    Ok(u64::from_le_bytes(buf))
}

#[allow(dead_code)]
pub fn unpack_amfsbndl_zst(zst_bytes: &[u8], dest_dir: &Path) -> Result<(), EmbeddedError> {
    let mut decoder = zstd::stream::Decoder::new(Cursor::new(zst_bytes))?;

    let mut magic = [0u8; 8];
    decoder.read_exact(&mut magic).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            EmbeddedError::InvalidArchive("truncated AMFSBNDL header".into())
        } else {
            EmbeddedError::Io(e)
        }
    })?;
    if magic != AMFSBNDL_MAGIC {
        return Err(EmbeddedError::InvalidArchive(format!(
            "unexpected magic {magic:?} (expected AMFSBNDL)"
        )));
    }

    let version = read_u32_le(&mut decoder)?;
    if version != AMFSBNDL_VERSION {
        return Err(EmbeddedError::InvalidArchive(format!(
            "unsupported AMFSBNDL version {version} (expected {AMFSBNDL_VERSION})"
        )));
    }

    let entry_count = read_u32_le(&mut decoder)?;
    if entry_count > MAX_ARCHIVE_ENTRIES {
        return Err(EmbeddedError::InvalidArchive(format!(
            "entry_count {entry_count} exceeds limit {MAX_ARCHIVE_ENTRIES}"
        )));
    }

    const UNPACK_BUF_LEN: usize = 256 * 1024;
    let mut copy_buf = vec![0u8; UNPACK_BUF_LEN];
    let mut path_buf = Vec::new();

    for _ in 0..entry_count {
        let path_len = read_u16_le(&mut decoder)?;
        if path_len == 0 {
            return Err(EmbeddedError::InvalidPath("zero-length path".into()));
        }
        path_buf.resize(path_len as usize, 0);
        decoder.read_exact(&mut path_buf).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                EmbeddedError::InvalidArchive("unexpected EOF reading entry path".into())
            } else {
                EmbeddedError::Io(e)
            }
        })?;
        let path_str = std::str::from_utf8(&path_buf)
            .map_err(|e| EmbeddedError::InvalidPath(format!("non-UTF-8 path: {e}")))?;
        let rel_path = validate_relative_archive_path(path_str)?;

        let mode = read_u32_le(&mut decoder)?;
        let data_len = read_u64_le(&mut decoder)?;

        let target_path = dest_dir.join(&rel_path);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let effective_mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
        let mut out_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&target_path)?;

        let mut remaining = data_len;
        while remaining > 0 {
            let target = remaining.min(copy_buf.len() as u64) as usize;
            let mut filled = 0usize;
            while filled < target {
                match decoder.read(&mut copy_buf[filled..target]) {
                    Ok(0) => {
                        let copied = data_len - remaining + filled as u64;
                        return Err(EmbeddedError::InvalidArchive(format!(
                            "truncated entry '{path_str}': expected {data_len} bytes, got {copied}"
                        )));
                    }
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(EmbeddedError::Io(e)),
                }
            }
            out_file.write_all(&copy_buf[..filled])?;
            remaining -= filled as u64;
        }
        out_file.flush()?;
        drop(out_file);
        set_file_mode(&target_path, effective_mode)?;
    }

    let mut trailing = [0u8; 1];
    if decoder.read(&mut trailing)? != 0 {
        return Err(EmbeddedError::InvalidArchive(
            "unexpected trailing data after declared entries".into(),
        ));
    }

    Ok(())
}

#[allow(dead_code)]
fn is_extracted_ready(target_dir: &Path) -> bool {
    if !target_dir.join(".ready").is_file() {
        return false;
    }
    REQUIRED_RUNTIME_FILES
        .iter()
        .all(|rel| target_dir.join(rel).is_file())
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)
}

#[cfg(windows)]
fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_w: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if dst.exists() {
        let _ = fs::remove_file(dst);
        if fs::rename(src, dst).is_ok() {
            return Ok(());
        }
    }
    Err(err)
}

#[allow(dead_code)]
struct FileLockGuard {
    file: File,
}

#[cfg(unix)]
#[allow(dead_code)]
impl FileLockGuard {
    fn acquire_exclusive(path: &Path) -> Result<Self, EmbeddedError> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(EmbeddedError::Io(err));
        }
    }
}

#[cfg(unix)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
#[allow(dead_code)]
impl FileLockGuard {
    fn acquire_exclusive(path: &Path) -> Result<Self, EmbeddedError> {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok != 0 {
            Ok(Self { file })
        } else {
            Err(EmbeddedError::Io(io::Error::last_os_error()))
        }
    }
}

#[cfg(windows)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        unsafe {
            let _ = UnlockFileEx(
                self.file.as_raw_handle() as HANDLE,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            );
        }
    }
}

#[allow(dead_code)]
struct StagingCleanupGuard {
    dir: Option<PathBuf>,
}

#[allow(dead_code)]
impl StagingCleanupGuard {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn disarm(&mut self) {
        self.dir = None;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        if let Some(ref dir) = self.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn write_file_with_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<(), EmbeddedError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    set_file_mode(&tmp, mode)?;
    replace_file(&tmp, path)?;
    Ok(())
}

#[allow(dead_code)]
pub fn ensure_bundle_extracted_from_bytes(
    cache_dir: &Path,
    bundle_id: &str,
    zst_bytes: &[u8],
) -> Result<ExtractedRuntime, EmbeddedError> {
    validate_bundle_id(bundle_id)?;

    let runtime_root = cache_dir.join("runtime");
    let target_dir = runtime_root.join(bundle_id);

    if is_extracted_ready(&target_dir) {
        return Ok(ExtractedRuntime {
            root: target_dir,
            bundle_id: bundle_id.to_string(),
        });
    }

    fs::create_dir_all(&runtime_root)?;
    let lock_path = runtime_root.join(format!(".{bundle_id}.lock"));
    let _lock = FileLockGuard::acquire_exclusive(&lock_path)?;

    // Double-check after acquiring lock in case another process finished extraction.
    if is_extracted_ready(&target_dir) {
        return Ok(ExtractedRuntime {
            root: target_dir,
            bundle_id: bundle_id.to_string(),
        });
    }

    let staging_dir = runtime_root.join(format!(".tmp-{bundle_id}-{}", std::process::id()));
    if staging_dir.exists() {
        fs::remove_dir_all(&staging_dir)?;
    }
    fs::create_dir_all(&staging_dir)?;
    let mut cleanup_guard = StagingCleanupGuard::new(staging_dir.clone());

    unpack_amfsbndl_zst(zst_bytes, &staging_dir)?;

    let launch_dst = staging_dir.join("guest/launch.sh");
    if !launch_dst.is_file() {
        if let Some(bytes) = LAUNCH_SH {
            write_file_with_mode(&launch_dst, bytes, 0o755)?;
        }
    }

    let config_dst = staging_dir.join("opencore/config.plist.tmpl");
    if !config_dst.is_file() {
        if let Some(bytes) = CONFIG_PLIST_TMPL {
            write_file_with_mode(&config_dst, bytes, 0o644)?;
        }
    }

    for rel in REQUIRED_RUNTIME_FILES {
        if !staging_dir.join(rel).is_file() {
            return Err(EmbeddedError::MissingRequiredFile((*rel).to_string()));
        }
    }

    write_file_with_mode(&staging_dir.join(".ready"), format!("{bundle_id}\n").as_bytes(), 0o644)?;

    if target_dir.exists() {
        fs::remove_dir_all(&target_dir)?;
    }
    fs::rename(&staging_dir, &target_dir)?;
    cleanup_guard.disarm();

    Ok(ExtractedRuntime {
        root: target_dir,
        bundle_id: bundle_id.to_string(),
    })
}

#[allow(dead_code)]
fn ensure_bundle_extracted_cached(
    cache_dir: &Path,
    bundle_id: &str,
    zst_bytes: &[u8],
) -> Result<ExtractedRuntime, EmbeddedError> {
    let cache_map = RUNTIME_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache_map.read() {
        if let Some(cached_root) = guard.get(cache_dir) {
            if cached_root.file_name() == Some(OsStr::new(bundle_id)) {
                return Ok(ExtractedRuntime {
                    root: cached_root.clone(),
                    bundle_id: bundle_id.to_string(),
                });
            }
        }
    }

    let extracted = ensure_bundle_extracted_from_bytes(cache_dir, bundle_id, zst_bytes)?;
    if let Ok(mut guard) = cache_map.write() {
        guard.insert(cache_dir.to_path_buf(), extracted.root.clone());
    }
    Ok(extracted)
}

pub fn ensure_runtime_extracted(
    cache_dir: &Path,
) -> Result<Option<ExtractedRuntime>, EmbeddedError> {
    #[cfg(feature = "embedded-runtime")]
    {
        ensure_bundle_extracted_cached(cache_dir, RUNTIME_BUNDLE_ID, RUNTIME_BUNDLE).map(Some)
    }
    #[cfg(not(feature = "embedded-runtime"))]
    {
        let _ = cache_dir;
        Ok(None)
    }
}

pub fn ensure_builtin_assets(cache_dir: &Path) -> Result<PathBuf, EmbeddedError> {
    let dir = cache_dir.join("runtime").join("builtin");
    fs::create_dir_all(&dir)?;

    if let Some(bytes) = LAUNCH_SH {
        let launch_dst = dir.join("launch.sh");
        if !launch_dst.is_file() {
            write_file_with_mode(&launch_dst, bytes, 0o755)?;
        }
    }
    if let Some(bytes) = CONFIG_PLIST_TMPL {
        let cfg_dst = dir.join("config.plist.tmpl");
        if !cfg_dst.is_file() {
            write_file_with_mode(&cfg_dst, bytes, 0o644)?;
        }
    }

    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tmp_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("test-embedded-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pack_amfsbndl_zst(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&AMFSBNDL_MAGIC);
        raw.extend_from_slice(&AMFSBNDL_VERSION.to_le_bytes());
        raw.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (path, mode, data) in entries {
            let pb = path.as_bytes();
            raw.extend_from_slice(&(pb.len() as u16).to_le_bytes());
            raw.extend_from_slice(pb);
            raw.extend_from_slice(&mode.to_le_bytes());
            raw.extend_from_slice(&(data.len() as u64).to_le_bytes());
            raw.extend_from_slice(data);
        }
        zstd::encode_all(Cursor::new(raw), 1).unwrap()
    }

    fn sample_runtime_entries() -> Vec<(&'static str, u32, &'static [u8])> {
        #[cfg(not(target_os = "windows"))]
        let qemu_bin = "bin/qemu-system-x86_64";
        #[cfg(target_os = "windows")]
        let qemu_bin = "bin/qemu-system-x86_64.exe";
        vec![
            (qemu_bin, 0o755, b"ELF_QEMU_BINARY"),
            ("share/qemu/bios-256k.bin", 0o644, b"BIOS_DATA"),
            ("ovmf/OVMF_CODE.fd", 0o644, b"OVMF_CODE_DATA"),
            ("ovmf/OVMF_VARS.fd", 0o644, b"OVMF_VARS_DATA"),
            ("opencore/EFI/OC/OpenCore.efi", 0o644, b"OC_EFI"),
            ("guest/anymacfs-agent", 0o755, b"MACHO_AGENT"),
        ]
    }

    #[test]
    fn amfsbndl_pack_unpack_roundtrip_preserves_modes_and_bytes() {
        let tmp = test_tmp_dir("roundtrip");
        let dest = tmp.join("out");
        fs::create_dir_all(&dest).unwrap();

        let entries = sample_runtime_entries();
        let zst = pack_amfsbndl_zst(&entries);
        unpack_amfsbndl_zst(&zst, &dest).unwrap();

        for (rel, expected_mode, expected_bytes) in entries {
            let p = dest.join(rel);
            assert!(p.is_file(), "missing {rel}");
            assert_eq!(fs::read(&p).unwrap(), expected_bytes);
            #[cfg(unix)]
            {
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, expected_mode, "wrong mode for {rel}");
            }
            #[cfg(not(unix))]
            let _ = expected_mode;
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn amfsbndl_rejects_path_traversal_and_invalid_archives() {
        let tmp = test_tmp_dir("traversal");
        for bad_path in [
            "",
            "/etc/passwd",
            "../escape",
            "bin/../../escape",
            "./bin/qemu",
            "bin\\qemu",
            "bin/a\0b",
        ] {
            let zst = pack_amfsbndl_zst(&[(bad_path, 0o644, b"nope")]);
            let dest = tmp.join("dest");
            fs::create_dir_all(&dest).unwrap();
            let err = unpack_amfsbndl_zst(&zst, &dest).unwrap_err();
            assert!(
                matches!(err, EmbeddedError::InvalidPath(_)),
                "expected InvalidPath for {bad_path:?}, got {err:?}"
            );
        }

        // Bad magic
        let bad_magic = zstd::encode_all(Cursor::new(b"BADMAGIC\x01\0\0\0\0\0\0\0"), 1).unwrap();
        assert!(matches!(
            unpack_amfsbndl_zst(&bad_magic, &tmp),
            Err(EmbeddedError::InvalidArchive(_))
        ));

        // Bad version
        let bad_ver = zstd::encode_all(Cursor::new(b"AMFSBNDL\x02\0\0\0\0\0\0\0"), 1).unwrap();
        assert!(matches!(
            unpack_amfsbndl_zst(&bad_ver, &tmp),
            Err(EmbeddedError::InvalidArchive(_))
        ));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_bundle_ready_fast_path_reuses_without_reunpacking() {
        let tmp = test_tmp_dir("ready-fastpath");
        let zst = pack_amfsbndl_zst(&sample_runtime_entries());

        let first = ensure_bundle_extracted_from_bytes(&tmp, "deadbeef01", &zst).unwrap();
        assert_eq!(first.root, tmp.join("runtime/deadbeef01"));
        assert!(first.root.join(".ready").is_file());
        assert!(first.root.join(REQUIRED_RUNTIME_FILES[0]).is_file());

        // Fast path must return immediately based on .ready + required files without reading zst bytes.
        let second =
            ensure_bundle_extracted_from_bytes(&tmp, "deadbeef01", b"corrupted-not-zstd").unwrap();
        assert_eq!(second.root, first.root);

        // If a required file is removed, fast path invalidates and falls back to slow path.
        fs::remove_file(first.root.join("guest/anymacfs-agent")).unwrap();
        assert!(
            ensure_bundle_extracted_from_bytes(&tmp, "deadbeef01", b"corrupted-not-zstd").is_err()
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn oncelock_runtime_cache_returns_in_memory_without_disk_restat() {
        let tmp = test_tmp_dir("oncelock-cache");
        let zst = pack_amfsbndl_zst(&sample_runtime_entries());

        let first = ensure_bundle_extracted_cached(&tmp, "cacheid123", &zst).unwrap();
        assert!(first.root.join(".ready").is_file());

        // Remove .ready on disk to prove the second call hits the OnceLock in-memory cache directly.
        fs::remove_file(first.root.join(".ready")).unwrap();
        let second =
            ensure_bundle_extracted_cached(&tmp, "cacheid123", b"corrupted-not-zstd").unwrap();
        assert_eq!(second.root, first.root);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_builtin_assets_materializes_when_present() {
        let tmp = test_tmp_dir("builtin-assets");
        let dir = ensure_builtin_assets(&tmp).unwrap();
        assert_eq!(dir, tmp.join("runtime/builtin"));
        if LAUNCH_SH.is_some() {
            let p = dir.join("launch.sh");
            assert!(p.is_file());
            #[cfg(unix)]
            assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o755);
        }
        if CONFIG_PLIST_TMPL.is_some() {
            let p = dir.join("config.plist.tmpl");
            assert!(p.is_file());
            #[cfg(unix)]
            assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o644);
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn amfsbndl_large_multi_buffer_and_empty_entry_roundtrip() {
        let tmp = test_tmp_dir("large-buf");
        let dest = tmp.join("out");
        fs::create_dir_all(&dest).unwrap();

        // 600 KiB payload exercises multiple 256 KiB buffer iterations plus tail write.
        let large: Vec<u8> = (0..(600 * 1024 + 137))
            .map(|i| ((i * 31 + 17) % 251) as u8)
            .collect();
        let zst = pack_amfsbndl_zst(&[
            ("bin/large.bin", 0o755, &large),
            ("share/empty.txt", 0o644, b""),
        ]);
        unpack_amfsbndl_zst(&zst, &dest).unwrap();

        assert_eq!(fs::read(dest.join("bin/large.bin")).unwrap(), large);
        assert!(fs::read(dest.join("share/empty.txt")).unwrap().is_empty());

        // Truncated payload must return InvalidArchive.
        let mut raw_trunc = Vec::new();
        raw_trunc.extend_from_slice(&AMFSBNDL_MAGIC);
        raw_trunc.extend_from_slice(&AMFSBNDL_VERSION.to_le_bytes());
        raw_trunc.extend_from_slice(&1u32.to_le_bytes());
        let p = b"bin/trunc.bin";
        raw_trunc.extend_from_slice(&(p.len() as u16).to_le_bytes());
        raw_trunc.extend_from_slice(p);
        raw_trunc.extend_from_slice(&0o644u32.to_le_bytes());
        raw_trunc.extend_from_slice(&(1024u64).to_le_bytes());
        raw_trunc.extend_from_slice(&[0xAA; 100]);
        let trunc_zst = zstd::encode_all(Cursor::new(raw_trunc), 1).unwrap();
        let dest2 = tmp.join("trunc");
        fs::create_dir_all(&dest2).unwrap();
        assert!(matches!(
            unpack_amfsbndl_zst(&trunc_zst, &dest2),
            Err(EmbeddedError::InvalidArchive(_))
        ));

        let _ = fs::remove_dir_all(&tmp);
    }
}
