use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anymacfs_proto::control::{
    ApfsContainerInfo, ApfsSnapshotInfo, CreateSnapshotRequest, CreateSnapshotResponse, DiskInfo,
    FsckCheckRequest, FsckCheckResponse, ListDisksResponse, ListSnapshotsRequest,
    ListSnapshotsResponse, MountSnapshotRequest, MountVolumesRequest, MountVolumesResponse,
    MountedVolume, PrepareSnapshotResponse, ProbeDiskSlotRequest, ProbeDiskSlotResponse,
    RescanDisksResponse, UnmountAllRequest, UnmountAllResponse, UnmountDiskRequest,
    UnlockVolumeRequest, UnlockVolumeResponse, VolumeInfo,
};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::fs_ops::FsState;

const DISKUTIL_BIN: &str = "/usr/sbin/diskutil";
const IOREG_BIN: &str = "/usr/sbin/ioreg";
const MOUNT_BIN: &str = "/sbin/mount";
const MOUNT_APFS_BIN: &str = "/sbin/mount_apfs";
const MOUNT_HFS_BIN: &str = "/sbin/mount_hfs";
const MOUNT_EXFAT_BIN: &str = "/sbin/mount_exfat";
const MOUNT_MSDOS_BIN: &str = "/sbin/mount_msdos";
const MOUNT_NTFS_BIN: &str = "/sbin/mount_ntfs";
const MOUNT_CD9660_BIN: &str = "/sbin/mount_cd9660";
const MOUNT_UDF_BIN: &str = "/sbin/mount_udf";
const NTFS_UNSUPPORTED_MSG: &str =
    "当前 macOS Recovery 镜像未内置 mount_ntfs，无法挂载 NTFS 分区；请直接用 Linux 原生挂载";
const UMOUNT_BIN: &str = "/sbin/umount";
const FSCK_APFS_BIN: &str = "/sbin/fsck_apfs";
const FSCK_HFS_BIN: &str = "/sbin/fsck_hfs";
const FSCK_VERIFY_TIMEOUT: Duration = Duration::from_secs(180);
const FSCK_REPAIR_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(target_os = "macos")]
const PURGE_BIN: &str = "/usr/sbin/purge";
const MOUNT_BASE_DIR: &str = "/Volumes/anymacfs_mnt";
const SNAPSHOT_MOUNT_BASE_DIR: &str = "/Volumes/anymacfs";
const TARGET_SERIAL_MARKER: &str = "ANYMACFS-TGT";
const LIST_CACHE_TTL: Duration = Duration::from_millis(1500);

/// Darwin errno constants (always mapped cleanly before returning to wire/host).
#[allow(dead_code)]
pub mod darwin_errno {
    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EACCES: i32 = 13;
    pub const EBUSY: i32 = 16;
    pub const EINVAL: i32 = 22;
    pub const EROFS: i32 = 30;
    pub const ENOTSUP: i32 = 45;
    pub const ETIMEDOUT: i32 = 60;
    pub const ENOSYS: i32 = 78;
}

/// Structured error carrying a Darwin `errno` and a sanitized message (never containing secrets).
#[derive(Debug, Clone)]
pub struct DiskError {
    pub darwin_errno: i32,
    pub message: String,
}

impl DiskError {
    pub fn new(darwin_errno: i32, message: impl Into<String>) -> Self {
        Self {
            darwin_errno,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DiskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "errno {}: {}", self.darwin_errno, self.message)
    }
}

impl std::error::Error for DiskError {}

/// Active mounted volume metadata tracked by the agent for `fs_ops` and `unmount_all`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ActiveMount {
    pub vol_id: u32,
    pub disk_id: String,
    pub container_dev: Option<String>,
    pub dev_id: String,
    pub name: String,
    pub uuid: String,
    pub fs_type: String,
    pub role: String,
    pub mount_path: PathBuf,
    pub read_only: bool,
    pub disk_ejectable: bool,
}

#[derive(Debug, Default)]
struct RegistryInner {
    next_vol_id: u32,
    mounts: Vec<ActiveMount>,
    by_vol_id: HashMap<u32, PathBuf>,
}

/// Thread-safe registry of currently mounted volumes managed by `anymacfs-agent`.
#[derive(Debug, Default)]
pub struct MountRegistry {
    inner: RwLock<RegistryInner>,
}

impl MountRegistry {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(RegistryInner {
                next_vol_id: 1,
                mounts: Vec::new(),
                by_vol_id: HashMap::new(),
            }),
        }
    }

    pub fn allocate_vol_id(&self) -> u32 {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        let id = guard.next_vol_id.max(1);
        guard.next_vol_id = id.saturating_add(1);
        id
    }

    pub fn register(&self, mount: ActiveMount) {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        guard
            .by_vol_id
            .insert(mount.vol_id, mount.mount_path.clone());
        guard.mounts.retain(|m| m.vol_id != mount.vol_id && m.dev_id != mount.dev_id);
        guard.mounts.push(mount);
    }

    #[allow(dead_code)]
    pub fn get_mount_path(&self, vol_id: u32) -> Option<PathBuf> {
        let guard = self.inner.read().expect("mount registry lock poisoned");
        guard.by_vol_id.get(&vol_id).cloned()
    }

    pub fn snapshot(&self) -> Vec<ActiveMount> {
        let guard = self.inner.read().expect("mount registry lock poisoned");
        guard.mounts.clone()
    }

    pub fn clear(&self) {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        guard.mounts.clear();
        guard.by_vol_id.clear();
    }

    /// Removes and returns only active mounts belonging to `disk_id` or listed in `vol_ids`,
    /// preserving `next_vol_id` monotonicity and leaving all other mounted disks untouched.
    pub fn remove_disk_mounts(&self, disk_id: &str, vol_ids: &[u32]) -> Vec<ActiveMount> {
        let mut guard = self.inner.write().expect("mount registry lock poisoned");
        let norm_disk = normalize_dev_id(disk_id);
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(guard.mounts.len());
        let old_mounts = std::mem::take(&mut guard.mounts);
        for m in old_mounts {
            let disk_match = !norm_disk.is_empty() && dev_belongs_to_disk(&m.disk_id, &norm_disk);
            let vol_match = vol_ids.contains(&m.vol_id);
            if disk_match || vol_match {
                guard.by_vol_id.remove(&m.vol_id);
                removed.push(m);
            } else {
                kept.push(m);
            }
        }
        for &id in vol_ids {
            guard.by_vol_id.remove(&id);
        }
        guard.mounts = kept;
        removed
    }
}

/// Normalize device identifier like `/dev/disk2`, `/dev/rdisk2`, `rdisk2s1` -> `disk2` / `disk2s1`.
pub fn normalize_dev_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_dev = trimmed.strip_prefix("/dev/").unwrap_or(trimmed);
    if let Some(rest) = no_dev.strip_prefix("rdisk") {
        format!("disk{rest}")
    } else {
        no_dev.to_string()
    }
}

/// Returns `true` if `dev_id` is `disk_id` itself or a partition slice of it (`disk2s1` belongs to `disk2`,
/// while `disk10s1` does NOT belong to `disk1`).
pub fn dev_belongs_to_disk(dev_id: &str, disk_id: &str) -> bool {
    let dev = normalize_dev_id(dev_id);
    let disk = normalize_dev_id(disk_id);
    if dev == disk {
        return true;
    }
    dev.strip_prefix(&disk)
        .is_some_and(|rest| rest.starts_with('s'))
}

/// Returns `true` if the APFS role is an internal macOS system role that should be skipped by default.
pub fn is_system_apfs_role(role: &str) -> bool {
    role.split(',').any(|part| {
        matches!(
            part.trim().to_ascii_lowercase().as_str(),
            "preboot"
                | "recovery"
                | "vm"
                | "update"
                | "xart"
                | "hardware"
                | "iscpreboot"
                | "system"
        )
    })
}

async fn run_cmd(program: &str, args: &[&str]) -> Result<std::process::Output, DiskError> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| DiskError::new(darwin_errno::EIO, format!("failed to spawn {program}: {e}")))
}

async fn run_cmd_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<std::process::Output, DiskError> {
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| DiskError::new(darwin_errno::EIO, format!("failed to spawn {program}: {e}")))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(DiskError::new(
            darwin_errno::EIO,
            format!("failed waiting for {program}: {e}"),
        )),
        Err(_) => Err(DiskError::new(
            darwin_errno::ETIMEDOUT,
            format!("{program} timed out after {}s", timeout.as_secs()),
        )),
    }
}

async fn run_diskutil_plist(args: &[&str]) -> Result<plist::Dictionary, DiskError> {
    let out = run_cmd(DISKUTIL_BIN, args).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(DiskError::new(
            darwin_errno::EIO,
            format!("diskutil {} failed ({:?}): {}", args.join(" "), out.status.code(), stderr),
        ));
    }
    parse_plist_dict(&out.stdout)
}

pub fn parse_plist_dict(xml_bytes: &[u8]) -> Result<plist::Dictionary, DiskError> {
    let val = plist::Value::from_reader(Cursor::new(xml_bytes)).map_err(|e| {
        DiskError::new(
            darwin_errno::EIO,
            format!("failed to parse diskutil plist XML: {e}"),
        )
    })?;
    val.into_dictionary().ok_or_else(|| {
        DiskError::new(
            darwin_errno::EIO,
            "diskutil plist root is not a dictionary",
        )
    })
}

pub fn parse_plist_array(xml_bytes: &[u8]) -> Result<Vec<plist::Value>, DiskError> {
    let val = plist::Value::from_reader(Cursor::new(xml_bytes)).map_err(|e| {
        DiskError::new(
            darwin_errno::EIO,
            format!("failed to parse ioreg plist XML: {e}"),
        )
    })?;
    val.into_array().ok_or_else(|| {
        DiskError::new(darwin_errno::EIO, "ioreg plist root is not an array")
    })
}

/// Live mounted filesystem metadata obtained in-process via `getfsstat(2)` / `statfs(2)`.
#[derive(Debug, Clone, Default)]
pub struct LiveMountInfo {
    pub mount_point: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    #[allow(dead_code)]
    pub block_size: u32,
    #[allow(dead_code)]
    pub read_only: bool,
}

#[cfg(target_os = "macos")]
fn cstr_from_cchar_buf(buf: &[libc::c_char]) -> String {
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Returns all currently mounted block devices keyed by normalized `dev_id` (e.g. `"disk21s1"`).
#[cfg(target_os = "macos")]
pub fn query_live_mounts() -> HashMap<String, LiveMountInfo> {
    let mut out = HashMap::new();
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return out;
    }
    let cap = (count as usize).saturating_add(8);
    let mut entries: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; cap];
    let bufsize = (entries.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
    let got = unsafe { libc::getfsstat(entries.as_mut_ptr(), bufsize, libc::MNT_NOWAIT) };
    if got <= 0 {
        return out;
    }
    for st in &entries[..(got as usize).min(entries.len())] {
        let from = cstr_from_cchar_buf(&st.f_mntfromname);
        if !from.starts_with("/dev/disk") && !from.starts_with("/dev/rdisk") {
            continue;
        }
        let dev_id = normalize_dev_id(&from);
        let mount_point = cstr_from_cchar_buf(&st.f_mntonname);
        if dev_id.is_empty() || mount_point.is_empty() {
            continue;
        }
        let bsize = if st.f_bsize > 0 { st.f_bsize } else { 4096 };
        let capacity_bytes = st.f_blocks.saturating_mul(bsize as u64);
        let free_blocks = if st.f_bavail > 0 || st.f_bfree == 0 {
            st.f_bavail
        } else {
            st.f_bfree
        };
        let free_bytes = free_blocks.saturating_mul(bsize as u64);
        let read_only = (st.f_flags & (libc::MNT_RDONLY as u32)) != 0;
        out.insert(
            dev_id,
            LiveMountInfo {
                mount_point,
                capacity_bytes,
                free_bytes,
                block_size: bsize,
                read_only,
            },
        );
    }
    out
}

#[cfg(not(target_os = "macos"))]
pub fn query_live_mounts() -> HashMap<String, LiveMountInfo> {
    HashMap::new()
}

/// Queries `(block_size, capacity_bytes, free_bytes)` directly from `statfs(2)` in <0.1ms.
#[cfg(target_os = "macos")]
pub fn query_mounted_statfs(path: &Path) -> Option<(u32, u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bsize = if st.f_bsize > 0 { st.f_bsize } else { 4096 };
    let cap = st.f_blocks.saturating_mul(bsize as u64);
    let free = st.f_bavail.saturating_mul(bsize as u64);
    Some((bsize, cap, free))
}

#[cfg(not(target_os = "macos"))]
pub fn query_mounted_statfs(path: &Path) -> Option<(u32, u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let bsize = u32::try_from(st.f_bsize).ok().filter(|&b| b > 0).unwrap_or(4096);
    let cap = (st.f_blocks as u64).saturating_mul(bsize as u64);
    let free = (st.f_bavail as u64).saturating_mul(bsize as u64);
    Some((bsize, cap, free))
}

/// Zero-SDK-dependency macOS IOKit + CoreFoundation loader via `dlopen`/`dlsym`.
/// Used to locate `ANYMACFS-TGT` `IOMedia` nodes in <1ms without spawning `ioreg`/`diskutil`.
#[cfg(target_os = "macos")]
mod iokit_dyn {
    use std::ffi::CStr;
    use std::sync::OnceLock;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    // kIORegistryIterateRecursively (1) | kIORegistryIterateParents (2)
    const K_IO_REGISTRY_ITERATE_PARENTS: u32 = 3;
    const APFS_CONTAINER_GUID: &str = "EF57347C-0000-11AA-AA11-00306543ECAC";
    const APFS_VOLUME_GUID: &str = "41504653-0000-11AA-AA11-00306543ECAC";

    type FnIOServiceMatching = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
    type FnIOServiceGetMatchingServices =
        unsafe extern "C" fn(u32, *mut libc::c_void, *mut u32) -> i32;
    type FnIOIteratorNext = unsafe extern "C" fn(u32) -> u32;
    type FnIOObjectRelease = unsafe extern "C" fn(u32) -> i32;
    type FnIOObjectGetClass = unsafe extern "C" fn(u32, *mut libc::c_char) -> i32;
    type FnIORegistryEntryGetName = unsafe extern "C" fn(u32, *mut libc::c_char) -> i32;
    type FnIORegistryEntryCreateCFProperty =
        unsafe extern "C" fn(u32, *const libc::c_void, *const libc::c_void, u32) -> *const libc::c_void;
    type FnIORegistryEntrySearchCFProperty = unsafe extern "C" fn(
        u32,
        *const libc::c_char,
        *const libc::c_void,
        *const libc::c_void,
        u32,
    ) -> *const libc::c_void;
    type FnCFStringCreateWithCString =
        unsafe extern "C" fn(*const libc::c_void, *const libc::c_char, u32) -> *const libc::c_void;
    type FnCFStringGetCString =
        unsafe extern "C" fn(*const libc::c_void, *mut libc::c_char, libc::c_long, u32) -> u8;
    type FnCFGetTypeID = unsafe extern "C" fn(*const libc::c_void) -> libc::c_ulong;
    type FnCFStringGetTypeID = unsafe extern "C" fn() -> libc::c_ulong;
    type FnCFRelease = unsafe extern "C" fn(*const libc::c_void);

    struct IoKitFns {
        io_service_matching: FnIOServiceMatching,
        io_service_get_matching_services: FnIOServiceGetMatchingServices,
        io_iterator_next: FnIOIteratorNext,
        io_object_release: FnIOObjectRelease,
        io_object_get_class: FnIOObjectGetClass,
        io_registry_entry_get_name: FnIORegistryEntryGetName,
        io_registry_entry_create_cf_property: FnIORegistryEntryCreateCFProperty,
        io_registry_entry_search_cf_property: FnIORegistryEntrySearchCFProperty,
        cf_string_create_with_cstring: FnCFStringCreateWithCString,
        cf_string_get_cstring: FnCFStringGetCString,
        cf_get_type_id: FnCFGetTypeID,
        cf_string_get_type_id: FnCFStringGetTypeID,
        cf_release: FnCFRelease,
    }

    // SAFETY: Function pointers loaded from immutable dyld system frameworks are Sync + Send.
    unsafe impl Send for IoKitFns {}
    unsafe impl Sync for IoKitFns {}

    static IOKIT: OnceLock<Option<IoKitFns>> = OnceLock::new();

    unsafe fn load_sym<T>(handle: *mut libc::c_void, name: &CStr) -> Option<T> {
        let ptr = libc::dlsym(handle, name.as_ptr());
        if ptr.is_null() {
            return None;
        }
        Some(std::mem::transmute_copy(&ptr))
    }

    fn get_fns() -> Option<&'static IoKitFns> {
        IOKIT
            .get_or_init(|| unsafe {
                let io = libc::dlopen(
                    c"/System/Library/Frameworks/IOKit.framework/IOKit".as_ptr(),
                    libc::RTLD_LAZY,
                );
                let cf = libc::dlopen(
                    c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(),
                    libc::RTLD_LAZY,
                );
                if io.is_null() || cf.is_null() {
                    return None;
                }
                Some(IoKitFns {
                    io_service_matching: load_sym(io, c"IOServiceMatching")?,
                    io_service_get_matching_services: load_sym(
                        io,
                        c"IOServiceGetMatchingServices",
                    )?,
                    io_iterator_next: load_sym(io, c"IOIteratorNext")?,
                    io_object_release: load_sym(io, c"IOObjectRelease")?,
                    io_object_get_class: load_sym(io, c"IOObjectGetClass")?,
                    io_registry_entry_get_name: load_sym(io, c"IORegistryEntryGetName")?,
                    io_registry_entry_create_cf_property: load_sym(
                        io,
                        c"IORegistryEntryCreateCFProperty",
                    )?,
                    io_registry_entry_search_cf_property: load_sym(
                        io,
                        c"IORegistryEntrySearchCFProperty",
                    )?,
                    cf_string_create_with_cstring: load_sym(cf, c"CFStringCreateWithCString")?,
                    cf_string_get_cstring: load_sym(cf, c"CFStringGetCString")?,
                    cf_get_type_id: load_sym(cf, c"CFGetTypeID")?,
                    cf_string_get_type_id: load_sym(cf, c"CFStringGetTypeID")?,
                    cf_release: load_sym(cf, c"CFRelease")?,
                })
            })
            .as_ref()
    }

    unsafe fn cf_value_to_string(
        fns: &IoKitFns,
        val: *const libc::c_void,
        cf_str_tid: libc::c_ulong,
    ) -> Option<String> {
        if val.is_null() {
            return None;
        }
        let result = if (fns.cf_get_type_id)(val) == cf_str_tid {
            let mut buf = [0 as libc::c_char; 256];
            if (fns.cf_string_get_cstring)(
                val,
                buf.as_mut_ptr(),
                buf.len() as libc::c_long,
                K_CF_STRING_ENCODING_UTF8,
            ) != 0
            {
                Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
            } else {
                None
            }
        } else {
            None
        };
        (fns.cf_release)(val);
        result
    }

    fn find_whole_disks_matching_inner(serial_tag: &str, search_parents: bool) -> Option<Vec<String>> {
        let fns = get_fns()?;
        let mut name_matches = Vec::new();
        let mut parent_matches = Vec::new();
        unsafe {
            let matching = (fns.io_service_matching)(c"IOMedia".as_ptr());
            if matching.is_null() {
                return None;
            }
            let mut iter: u32 = 0;
            // IOServiceGetMatchingServices consumes one reference to `matching`.
            let kr = (fns.io_service_get_matching_services)(0, matching, &mut iter);
            if kr != 0 || iter == 0 {
                return Some(name_matches);
            }
            let bsd_key = (fns.cf_string_create_with_cstring)(
                std::ptr::null(),
                c"BSD Name".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let content_key = (fns.cf_string_create_with_cstring)(
                std::ptr::null(),
                c"Content".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let serial_keys = if search_parents {
                [
                    (fns.cf_string_create_with_cstring)(
                        std::ptr::null(),
                        c"USB Serial Number".as_ptr(),
                        K_CF_STRING_ENCODING_UTF8,
                    ),
                    (fns.cf_string_create_with_cstring)(
                        std::ptr::null(),
                        c"kUSBSerialNumberString".as_ptr(),
                        K_CF_STRING_ENCODING_UTF8,
                    ),
                    (fns.cf_string_create_with_cstring)(
                        std::ptr::null(),
                        c"Serial Number".as_ptr(),
                        K_CF_STRING_ENCODING_UTF8,
                    ),
                ]
            } else {
                [std::ptr::null(); 3]
            };
            let cf_str_tid = (fns.cf_string_get_type_id)();

            loop {
                let svc = (fns.io_iterator_next)(iter);
                if svc == 0 {
                    break;
                }
                let mut class_buf = [0 as libc::c_char; 128];
                let class_ok = (fns.io_object_get_class)(svc, class_buf.as_mut_ptr()) == 0;
                let skip_class = if class_ok {
                    let cls = CStr::from_ptr(class_buf.as_ptr()).to_string_lossy();
                    cls.starts_with("AppleAPFS") || cls.starts_with("CoreStorage")
                } else {
                    false
                };

                let mut skip_content = false;
                if !skip_class && !content_key.is_null() {
                    let content_val = (fns.io_registry_entry_create_cf_property)(
                        svc,
                        content_key,
                        std::ptr::null(),
                        0,
                    );
                    if let Some(content) = cf_value_to_string(fns, content_val, cf_str_tid) {
                        if content.eq_ignore_ascii_case(APFS_CONTAINER_GUID)
                            || content.eq_ignore_ascii_case(APFS_VOLUME_GUID)
                        {
                            skip_content = true;
                        }
                    }
                }

                if !skip_class && !skip_content && !bsd_key.is_null() {
                    let bsd_val = (fns.io_registry_entry_create_cf_property)(
                        svc,
                        bsd_key,
                        std::ptr::null(),
                        0,
                    );
                    if let Some(raw_bsd) = cf_value_to_string(fns, bsd_val, cf_str_tid) {
                        let bsd = super::normalize_dev_id(&raw_bsd);
                        if super::is_whole_disk_dev_id(&bsd) {
                            let mut name_buf = [0 as libc::c_char; 128];
                            let matched_name = (fns.io_registry_entry_get_name)(
                                svc,
                                name_buf.as_mut_ptr(),
                            ) == 0
                                && super::contains_serial_tag(
                                    &CStr::from_ptr(name_buf.as_ptr()).to_string_lossy(),
                                    serial_tag,
                                );

                            if matched_name {
                                if !name_matches.contains(&bsd) {
                                    name_matches.push(bsd);
                                }
                            } else if search_parents {
                                let mut matched_parent = false;
                                for &skey in &serial_keys {
                                    if skey.is_null() {
                                        continue;
                                    }
                                    let prop = (fns.io_registry_entry_search_cf_property)(
                                        svc,
                                        c"IOService".as_ptr(),
                                        skey,
                                        std::ptr::null(),
                                        K_IO_REGISTRY_ITERATE_PARENTS,
                                    );
                                    if let Some(serial) = cf_value_to_string(fns, prop, cf_str_tid)
                                    {
                                        if super::contains_serial_tag(&serial, serial_tag) {
                                            matched_parent = true;
                                            break;
                                        }
                                    }
                                }
                                if matched_parent && !parent_matches.contains(&bsd) {
                                    parent_matches.push(bsd);
                                }
                            }
                        }
                    }
                }
                let _ = (fns.io_object_release)(svc);
            }

            for skey in serial_keys {
                if !skey.is_null() {
                    (fns.cf_release)(skey);
                }
            }
            if !content_key.is_null() {
                (fns.cf_release)(content_key);
            }
            if !bsd_key.is_null() {
                (fns.cf_release)(bsd_key);
            }
            let _ = (fns.io_object_release)(iter);
        }
        for bsd in parent_matches {
            if !name_matches.contains(&bsd) {
                name_matches.push(bsd);
            }
        }
        Some(name_matches)
    }

    /// Finds whole-disk BSD names (e.g. `["disk0"]`) whose `IOMedia` registry name matches
    /// `needle` on a word boundary in <1ms.
    pub fn find_whole_disks_matching_name(needle: &str) -> Option<Vec<String>> {
        find_whole_disks_matching_inner(needle, false)
    }

    /// Finds whole-disk BSD names matching `serial_tag` via either `IOMedia` registry name
    /// (`virtio-blk-pci`) or parent-chain serial properties (`usb-storage`).
    pub fn find_whole_disks_matching_serial(serial_tag: &str) -> Option<Vec<String>> {
        find_whole_disks_matching_inner(serial_tag, true)
    }
}

/// Returns `true` if `haystack` contains `serial_tag` (ASCII case-insensitive) on a serial
/// token boundary so `"ANYMACFS-S01"` never matches `"ANYMACFS-S010"` or `"ANYMACFS-S01-2"`.
pub fn contains_serial_tag(haystack: &str, serial_tag: &str) -> bool {
    let tag = serial_tag.trim();
    if tag.is_empty() {
        return false;
    }
    let hay = haystack.as_bytes();
    let needle = tag.as_bytes();
    if needle.len() > hay.len() {
        return false;
    }
    let is_serial_char = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let last_start = hay.len() - needle.len();
    for start in 0..=last_start {
        if !hay[start..start + needle.len()].eq_ignore_ascii_case(needle) {
            continue;
        }
        let left_ok = start == 0 || !is_serial_char(hay[start - 1]);
        let end = start + needle.len();
        let right_ok = end == hay.len() || !is_serial_char(hay[end]);
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

fn is_physical_whole_disk_media_dict(d: &plist::Dictionary) -> Option<String> {
    let bsd = dict_str(d, "BSD Name").map(|s| normalize_dev_id(&s))?;
    if !is_whole_disk_dev_id(&bsd) {
        return None;
    }
    if !dict_bool(d, "Whole").unwrap_or(false) {
        return None;
    }
    let io_class = dict_str(d, "IOObjectClass").unwrap_or_default();
    if io_class.starts_with("AppleAPFS") || io_class.starts_with("CoreStorage") {
        return None;
    }
    let content = dict_str(d, "Content").unwrap_or_default();
    if content.eq_ignore_ascii_case("EF57347C-0000-11AA-AA11-00306543ECAC")
        || content.eq_ignore_ascii_case("41504653-0000-11AA-AA11-00306543ECAC")
    {
        return None;
    }
    Some(bsd)
}

fn dict_matches_serial_tag(d: &plist::Dictionary, serial_tag: &str) -> bool {
    if let Some(name) = dict_str(d, "IORegistryEntryName") {
        if contains_serial_tag(&name, serial_tag) {
            return true;
        }
    }
    for key in [
        "USB Serial Number",
        "kUSBSerialNumberString",
        "Serial Number",
    ] {
        if let Some(val) = dict_str(d, key) {
            if contains_serial_tag(&val, serial_tag) {
                return true;
            }
        }
    }
    if let Some(chars) = d.get("Device Characteristics").and_then(|v| v.as_dictionary()) {
        if let Some(val) = dict_str(chars, "Serial Number") {
            if contains_serial_tag(&val, serial_tag) {
                return true;
            }
        }
    }
    false
}

fn find_whole_disk_in_ioreg_node(
    d: &plist::Dictionary,
    serial_tag: &str,
    ancestor_matched: bool,
) -> Option<String> {
    let matched_here = ancestor_matched || dict_matches_serial_tag(d, serial_tag);
    if matched_here {
        if let Some(bsd) = is_physical_whole_disk_media_dict(d) {
            return Some(bsd);
        }
    }
    if let Some(children) = dict_array(d, "IORegistryEntryChildren") {
        for child in children {
            if let Some(cd) = child.as_dictionary() {
                if let Some(found) = find_whole_disk_in_ioreg_node(cd, serial_tag, matched_here) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Pure plist helper finding a physical whole-disk BSD id matching `serial_tag` either directly
/// on the `IOMedia` node (`virtio-blk-pci`) or on any ancestor node (`usb-storage`).
pub fn find_whole_disk_in_ioreg_plist(
    xml_bytes: &[u8],
    serial_tag: &str,
) -> Result<Option<String>, DiskError> {
    let nodes = parse_plist_array(xml_bytes)?;
    for node in &nodes {
        if let Some(d) = node.as_dictionary() {
            if let Some(found) = find_whole_disk_in_ioreg_node(d, serial_tag, false) {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// Locates the physical whole-disk BSD id (`"diskN"`) matching `serial_tag` via fast IOKit
/// lookup (including parent-chain serial properties for `usb-storage`), falling back to `ioreg`.
pub async fn find_whole_disk_by_serial_tag(serial_tag: &str) -> Option<String> {
    let tag = serial_tag.trim().to_string();
    if tag.is_empty() {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let tag_io = tag.clone();
        if let Ok(Some(matches)) =
            tokio::task::spawn_blocking(move || iokit_dyn::find_whole_disks_matching_serial(&tag_io))
                .await
        {
            if let Some(first) = matches.into_iter().next() {
                return Some(first);
            }
        }
    }
    if Path::new(IOREG_BIN).exists() {
        for cls in [
            "IOMedia",
            "IOUSBHostDevice",
            "IOUSBDevice",
            "IOBlockStorageDevice",
        ] {
            if let Ok(out) = run_cmd(IOREG_BIN, &["-lw0", "-r", "-c", cls, "-a"]).await {
                if out.status.success() {
                    if let Ok(Some(found)) = find_whole_disk_in_ioreg_plist(&out.stdout, &tag) {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

/// Extracts `ProbeDiskSlotResponse` containing only the disk, linked APFS containers,
/// HFS+ partitions, and CoreStorage flag belonging to `disk_id`.
pub fn extract_probe_disk_response(
    list: &ListDisksResponse,
    disk_id: &str,
    reprobed: bool,
) -> ProbeDiskSlotResponse {
    let norm_id = normalize_dev_id(disk_id);
    let disk = list
        .disks
        .iter()
        .find(|d| normalize_dev_id(&d.dev_id) == norm_id)
        .cloned();
    let containers: Vec<ApfsContainerInfo> = list
        .containers
        .iter()
        .filter(|c| {
            c.physical_store
                .split(',')
                .any(|s| !s.trim().is_empty() && dev_belongs_to_disk(s, &norm_id))
        })
        .cloned()
        .collect();
    let hfs_volumes: Vec<VolumeInfo> = disk
        .as_ref()
        .map(|d| {
            d.partitions
                .iter()
                .filter(|p| is_mountable_partition_fs(&p.fs_type))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let has_corestorage = disk
        .as_ref()
        .is_some_and(|d| d.partitions.iter().any(|p| p.fs_type == "corestorage"));

    ProbeDiskSlotResponse {
        disk_id: Some(norm_id),
        reprobed,
        disk,
        containers,
        hfs_volumes,
        has_corestorage,
    }
}

fn expected_apfs_store_count(disk: Option<&DiskInfo>) -> usize {
    disk.map(|d| {
        d.partitions
            .iter()
            .filter(|p| matches!(p.fs_type.as_str(), "apfs_container_store" | "apfs"))
            .count()
    })
    .unwrap_or(0)
}

fn probe_disk_response_is_ready(resp: &ProbeDiskSlotResponse) -> bool {
    let expected_apfs = expected_apfs_store_count(resp.disk.as_ref());
    if expected_apfs > 0 {
        return resp.containers.len() >= expected_apfs
            && resp.containers.iter().all(|c| !c.volumes.is_empty());
    }
    (!resp.containers.is_empty() && resp.containers.iter().all(|c| !c.volumes.is_empty()))
        || !resp.hfs_volumes.is_empty()
        || resp.has_corestorage
}

fn dev_node_path(dev_id: &str) -> String {
    format!("/dev/{}", normalize_dev_id(dev_id))
}

/// Explicit `OP_PROBE_DISK_SLOT` RPC handler: finds a whole disk matching `req.serial_tag`,
/// runs `reprobe_raw_disk`, and either returns immediately on `clear_after_detach` or polls
/// `list_disks()` until APFS/HFS+/CoreStorage metadata for that disk is synthesized.
pub async fn probe_disk_slot(
    req: &ProbeDiskSlotRequest,
) -> Result<ProbeDiskSlotResponse, DiskError> {
    let serial_tag = req.serial_tag.trim();
    if serial_tag.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "serial_tag must not be empty",
        ));
    }

    invalidate_list_cache();

    // Poll up to 6s (50ms -> 150ms) to locate the whole-disk dev_id (needed for usb-storage).
    let find_deadline = Instant::now() + Duration::from_secs(6);
    let mut find_delay = Duration::from_millis(50);
    let disk_id = loop {
        if let Some(found) = find_whole_disk_by_serial_tag(serial_tag).await {
            break found;
        }
        let now = Instant::now();
        if now >= find_deadline {
            return Ok(ProbeDiskSlotResponse::default());
        }
        tokio::time::sleep(find_delay.min(find_deadline - now)).await;
        find_delay = (find_delay + Duration::from_millis(25)).min(Duration::from_millis(150));
    };

    let dev_for_reprobe = disk_id.clone();
    let reprobed = tokio::task::spawn_blocking(move || reprobe_raw_disk(&dev_for_reprobe))
        .await
        .map_err(|e| DiskError::new(darwin_errno::EIO, format!("reprobe task panicked: {e}")))??;

    invalidate_list_cache();

    if req.clear_after_detach {
        return Ok(ProbeDiskSlotResponse {
            disk_id: Some(disk_id),
            reprobed,
            ..Default::default()
        });
    }

    // Poll list_disks() up to 10s (80ms -> 200ms) until volumes/partitions appear for `disk_id`.
    let poll_deadline = Instant::now() + Duration::from_secs(10);
    let mut poll_delay = Duration::from_millis(80);
    let mut last_resp: Option<ProbeDiskSlotResponse> = None;
    let mut last_err: Option<DiskError> = None;

    loop {
        match list_disks().await {
            Ok(list) => {
                let resp = extract_probe_disk_response(&list, &disk_id, reprobed);
                if probe_disk_response_is_ready(&resp) {
                    return Ok(resp);
                }
                last_resp = Some(resp);
            }
            Err(e) => {
                debug!("probe_disk_slot({}) list_disks error: {}", disk_id, e);
                last_err = Some(e);
            }
        }
        let now = Instant::now();
        if now >= poll_deadline {
            if let Some(resp) = last_resp {
                return Ok(resp);
            }
            return Err(last_err.unwrap_or_else(|| {
                DiskError::new(
                    darwin_errno::EIO,
                    format!("timed out waiting for disk {disk_id} metadata"),
                )
            }));
        }
        tokio::time::sleep(poll_delay.min(poll_deadline - now)).await;
        poll_delay = (poll_delay + Duration::from_millis(30)).min(Duration::from_millis(200));
    }
}

/// Returns `true` if `dev_id` is a whole-disk BSD identifier like `"disk0"` (not a slice `"disk0s1"`).
pub fn is_whole_disk_dev_id(dev_id: &str) -> bool {
    let Some(rest) = dev_id.strip_prefix("disk") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

/// Derives parent whole-disk id from a partition or volume id (`"disk21s1"` -> `Some("disk21")`).
pub fn parent_whole_disk_id(dev_id: &str) -> Option<String> {
    let norm = normalize_dev_id(dev_id);
    let rest = norm.strip_prefix("disk")?;
    let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 {
        return None;
    }
    Some(format!("disk{}", &rest[..digits_end]))
}

/// Triggers XNU `IOMediaBSDClient::close()` synchronous partition + APFS reprobe on a
/// swapped `virtio-blk-pci` whole disk (`open("/dev/r<diskN>", O_RDWR); close(fd);`).
/// Writes 0 bytes; succeeds even on host `readonly=on` because snapshot `IOMedia` is writable.
pub fn reprobe_raw_disk(dev_id: &str) -> Result<bool, DiskError> {
    let norm = normalize_dev_id(dev_id);
    if !is_whole_disk_dev_id(&norm) {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            format!("cannot reprobe non-whole-disk identifier: {dev_id}"),
        ));
    }
    let rpath = format!("/dev/r{norm}");
    let c_path = std::ffi::CString::new(rpath.as_str()).map_err(|_| {
        DiskError::new(darwin_errno::EINVAL, format!("invalid raw disk path: {rpath}"))
    })?;
    let mut fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::EROFS || raw == libc::EACCES {
            fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        }
        if fd < 0 {
            let err2 = std::io::Error::last_os_error();
            debug!("reprobe_raw_disk({}) open failed: {}", rpath, err2);
            return Ok(false);
        }
    }
    let t0 = Instant::now();
    unsafe {
        libc::close(fd);
    }
    info!(
        "reprobed raw disk {} via open(O_RDWR)+close() in {:.1}ms",
        rpath,
        t0.elapsed().as_secs_f64() * 1000.0
    );
    Ok(true)
}

#[cfg(target_os = "macos")]
fn disk_has_dev_slices(dev_id: &str) -> bool {
    let norm = normalize_dev_id(dev_id);
    Path::new(&format!("/dev/{norm}s1")).exists() || Path::new(&format!("/dev/{norm}s2")).exists()
}

/// Pre-probes any unpartitioned `ANYMACFS-TGT` whole disk in <1ms (IOKit) + 9-88ms (`open+close`)
/// BEFORE spawning `ioreg`, so `OP_LIST_DISKS` only needs a single `ioreg` pass.
async fn pre_probe_unpartitioned_target_disks(
    live_mounts: &HashMap<String, LiveMountInfo>,
) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        let mounted_keys: HashSet<String> = live_mounts.keys().cloned().collect();
        tokio::task::spawn_blocking(move || {
            let mut probed = Vec::new();
            let Some(candidates) = iokit_dyn::find_whole_disks_matching_name(TARGET_SERIAL_MARKER)
            else {
                return probed;
            };
            for dev_id in candidates {
                if mounted_keys.contains(&dev_id) || disk_has_dev_slices(&dev_id) {
                    continue;
                }
                if matches!(reprobe_raw_disk(&dev_id), Ok(true)) {
                    probed.push(dev_id);
                }
            }
            probed
        })
        .await
        .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = live_mounts;
        Vec::new()
    }
}

/// Explicit `OP_RESCAN_DISKS` RPC handler: reprobes any unpartitioned `ANYMACFS-TGT` whole disk.
pub async fn rescan_disks() -> Result<RescanDisksResponse, DiskError> {
    invalidate_list_cache();
    let live_mounts = tokio::task::spawn_blocking(query_live_mounts)
        .await
        .unwrap_or_default();
    let mut probed = pre_probe_unpartitioned_target_disks(&live_mounts).await;
    if probed.is_empty() {
        // Fallback if IOKit dlopen didn't locate it: inspect ioreg XML once.
        if let Ok(parsed) = query_ioreg_iomedia(&live_mounts).await {
            for d in &parsed.disks {
                if contains_serial_tag(&d.media_name, TARGET_SERIAL_MARKER)
                    && !d.has_any_partition
                    && classify_partition_fs(&d.content).is_none()
                    && !live_mounts.contains_key(&d.dev_id)
                {
                    let dev = d.dev_id.clone();
                    if tokio::task::spawn_blocking(move || reprobe_raw_disk(&dev))
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        == Some(true)
                    {
                        probed.push(d.dev_id.clone());
                    }
                }
            }
        }
    }
    Ok(RescanDisksResponse { probed })
}

struct CachedDiskList {
    fetched_at: Instant,
    response: ListDisksResponse,
}

static LAST_DISK_LIST: OnceLock<StdMutex<Option<CachedDiskList>>> = OnceLock::new();

fn list_cache() -> &'static StdMutex<Option<CachedDiskList>> {
    LAST_DISK_LIST.get_or_init(|| StdMutex::new(None))
}

pub fn invalidate_list_cache() {
    if let Ok(mut guard) = list_cache().lock() {
        *guard = None;
    }
}

fn store_list_cache(resp: &ListDisksResponse) {
    if let Ok(mut guard) = list_cache().lock() {
        *guard = Some(CachedDiskList {
            fetched_at: Instant::now(),
            response: resp.clone(),
        });
    }
}

/// Returns a freshly cached `ListDisksResponse` for `mount_volumes` when `OP_LIST_DISKS` ran
/// within `LIST_CACHE_TTL` and the target disk already has at least one unlocked mountable volume.
fn take_fresh_cached_list_for_mount(disk_id: &str) -> Option<ListDisksResponse> {
    let mut guard = list_cache().lock().ok()?;
    let cached = guard.take()?;
    if cached.fetched_at.elapsed() > LIST_CACHE_TTL {
        return None;
    }
    let matching_containers: Vec<&ApfsContainerInfo> = cached
        .response
        .containers
        .iter()
        .filter(|c| {
            let store_matches = c
                .physical_store
                .split(',')
                .any(|s| !s.is_empty() && dev_belongs_to_disk(s, disk_id));
            normalize_dev_id(&c.container_dev) == disk_id || store_matches
        })
        .collect();
    let expected_apfs = expected_apfs_store_count(
        cached
            .response
            .disks
            .iter()
            .find(|d| dev_belongs_to_disk(&d.dev_id, disk_id)),
    );
    let has_target_apfs = if expected_apfs > 0 {
        matching_containers.len() >= expected_apfs
            && matching_containers.iter().all(|c| !c.volumes.is_empty())
    } else {
        !matching_containers.is_empty()
            && matching_containers.iter().all(|c| !c.volumes.is_empty())
    };
    let has_target_hfs = cached.response.disks.iter().any(|d| {
        dev_belongs_to_disk(&d.dev_id, disk_id)
            && d.partitions
                .iter()
                .any(|p| is_mountable_partition_fs(&p.fs_type))
    });
    if !has_target_apfs && !has_target_hfs {
        return None;
    }
    // Never serve a cached snapshot if any volume on `disk_id` was marked locked (might have been unlocked externally).
    let any_locked = cached
        .response
        .containers
        .iter()
        .filter(|c| {
            c.physical_store
                .split(',')
                .any(|s| !s.is_empty() && dev_belongs_to_disk(s, disk_id))
                || normalize_dev_id(&c.container_dev) == disk_id
        })
        .flat_map(|c| c.volumes.iter())
        .any(|v| v.locked)
        || cached
            .response
            .disks
            .iter()
            .filter(|d| dev_belongs_to_disk(&d.dev_id, disk_id))
            .flat_map(|d| d.partitions.iter())
            .any(|p| p.locked);
    if any_locked {
        return None;
    }
    Some(cached.response)
}

fn dict_str(d: &plist::Dictionary, key: &str) -> Option<String> {
    d.get(key)
        .and_then(|v| v.as_string())
        .map(|s| s.to_string())
}

fn dict_u64(d: &plist::Dictionary, key: &str) -> Option<u64> {
    d.get(key).and_then(|v| {
        v.as_unsigned_integer()
            .or_else(|| v.as_signed_integer().and_then(|i| u64::try_from(i).ok()))
    })
}

fn dict_u32(d: &plist::Dictionary, key: &str) -> Option<u32> {
    dict_u64(d, key).and_then(|v| u32::try_from(v).ok())
}

fn dict_bool(d: &plist::Dictionary, key: &str) -> Option<bool> {
    d.get(key).and_then(|v| v.as_boolean())
}

fn dict_array<'a>(d: &'a plist::Dictionary, key: &str) -> Option<&'a [plist::Value]> {
    d.get(key).and_then(|v| v.as_array()).map(|v| v.as_slice())
}

#[derive(Debug, Default)]
struct DiskutilInfoSummary {
    media_name: Option<String>,
    size_bytes: Option<u64>,
    free_bytes: Option<u64>,
    sector_size: Option<u32>,
    protocol: Option<String>,
    removable: Option<bool>,
    internal: Option<bool>,
    ejectable: Option<bool>,
    volume_name: Option<String>,
    volume_uuid: Option<String>,
    mount_point: Option<String>,
    filesystem_type: Option<String>,
    encrypted: Option<bool>,
    locked: Option<bool>,
}

fn parse_diskutil_info_dict(d: &plist::Dictionary) -> DiskutilInfoSummary {
    let size_bytes = dict_u64(d, "TotalSize")
        .or_else(|| dict_u64(d, "Size"))
        .or_else(|| dict_u64(d, "VolumeSize"));
    let free_bytes = dict_u64(d, "FreeSpace")
        .or_else(|| dict_u64(d, "APFSContainerFree"))
        .or_else(|| dict_u64(d, "AvailableSpace"));
    let removable = dict_bool(d, "RemovableMedia")
        .or_else(|| dict_bool(d, "Removable"))
        .or_else(|| dict_bool(d, "RemovableMediaOrExternalDevice"));
    let ejectable = dict_bool(d, "Ejectable").or_else(|| dict_bool(d, "EjectableOnly"));
    let mount_point = dict_str(d, "MountPoint").filter(|s| !s.is_empty());
    let filesystem_type = dict_str(d, "FilesystemType")
        .or_else(|| dict_str(d, "FilesystemName"))
        .filter(|s| !s.is_empty());
    let encrypted = dict_bool(d, "Encrypted").or_else(|| dict_bool(d, "Encryption"));

    DiskutilInfoSummary {
        media_name: dict_str(d, "MediaName").or_else(|| dict_str(d, "IORegistryEntryName")),
        size_bytes,
        free_bytes,
        sector_size: dict_u32(d, "DeviceBlockSize"),
        protocol: dict_str(d, "BusProtocol"),
        removable,
        internal: dict_bool(d, "Internal"),
        ejectable,
        volume_name: dict_str(d, "VolumeName"),
        volume_uuid: dict_str(d, "VolumeUUID"),
        mount_point,
        filesystem_type,
        encrypted,
        locked: dict_bool(d, "Locked"),
    }
}

async fn query_disk_info(dev_id: &str) -> Option<DiskutilInfoSummary> {
    match run_diskutil_plist(&["info", "-plist", dev_id]).await {
        Ok(dict) => Some(parse_diskutil_info_dict(&dict)),
        Err(e) => {
            debug!("diskutil info -plist {} failed: {}", dev_id, e);
            None
        }
    }
}

#[derive(Debug, Default)]
pub struct ListEntryMeta {
    pub mount_point: Option<String>,
    pub size_bytes: Option<u64>,
    pub volume_name: Option<String>,
    pub volume_uuid: Option<String>,
}

/// Pure plist parser for `diskutil apfs list -plist` output.
pub fn parse_apfs_list_dict(
    dict: &plist::Dictionary,
    apfs_vol_hints: &HashMap<String, ListEntryMeta>,
) -> Vec<ApfsContainerInfo> {
    let mut containers = Vec::new();
    let Some(arr) = dict_array(dict, "Containers") else {
        return containers;
    };

    for item in arr {
        let Some(cd) = item.as_dictionary() else {
            continue;
        };
        let container_dev = dict_str(cd, "ContainerReference").unwrap_or_default();
        let uuid = dict_str(cd, "APFSContainerUUID").unwrap_or_default();
        let mut physical_store = dict_str(cd, "DesignatedPhysicalStore").unwrap_or_default();
        if physical_store.is_empty() {
            if let Some(stores) = dict_array(cd, "PhysicalStores") {
                physical_store = stores
                    .iter()
                    .filter_map(|s| s.as_dictionary())
                    .filter_map(|s| dict_str(s, "DeviceIdentifier"))
                    .collect::<Vec<_>>()
                    .join(",");
            }
        }
        let capacity_bytes = dict_u64(cd, "CapacityCeiling").unwrap_or(0);
        let free_bytes = dict_u64(cd, "CapacityFree").unwrap_or(0);

        let mut volumes = Vec::new();
        if let Some(vols) = dict_array(cd, "Volumes") {
            for v in vols {
                let Some(vd) = v.as_dictionary() else {
                    continue;
                };
                let dev_id = dict_str(vd, "DeviceIdentifier").unwrap_or_default();
                if dev_id.is_empty() {
                    continue;
                }
                let hint = apfs_vol_hints.get(&dev_id);
                let name = dict_str(vd, "Name")
                    .filter(|s| !s.is_empty())
                    .or_else(|| hint.and_then(|h| h.volume_name.clone()))
                    .unwrap_or_else(|| dev_id.clone());
                let vol_uuid = dict_str(vd, "APFSVolumeUUID")
                    .or_else(|| hint.and_then(|h| h.volume_uuid.clone()))
                    .unwrap_or_default();

                let roles_vec: Vec<String> = dict_array(vd, "Roles")
                    .map(|r| {
                        r.iter()
                            .filter_map(|rv| rv.as_string())
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let role = if roles_vec.is_empty() {
                    "None".to_string()
                } else {
                    roles_vec.join(",")
                };

                let encrypted = dict_bool(vd, "Encryption")
                    .or_else(|| dict_bool(vd, "FileVault"))
                    .unwrap_or(false);
                let locked = dict_bool(vd, "Locked").unwrap_or(false);
                let mount_point = dict_str(vd, "MountPoint")
                    .filter(|s| !s.is_empty())
                    .or_else(|| hint.and_then(|h| h.mount_point.clone()));
                let vol_capacity = dict_u64(vd, "CapacityQuota")
                    .filter(|&c| c > 0)
                    .or_else(|| hint.and_then(|h| h.size_bytes))
                    .unwrap_or(capacity_bytes);

                volumes.push(VolumeInfo {
                    dev_id,
                    name,
                    uuid: vol_uuid,
                    fs_type: "apfs".to_string(),
                    role,
                    encrypted,
                    locked,
                    mount_point,
                    capacity_bytes: vol_capacity,
                    free_bytes,
                });
            }
        }

        containers.push(ApfsContainerInfo {
            container_dev,
            uuid,
            physical_store,
            capacity_bytes,
            free_bytes,
            volumes,
        });
    }

    containers
}

/// Pure parser for `diskutil cs list -plist` logical volumes.
pub fn parse_cs_list_dict(dict: &plist::Dictionary) -> Vec<VolumeInfo> {
    let mut out = Vec::new();
    let Some(lvgs) = dict_array(dict, "CoreStorageLogicalVolumeGroups") else {
        return out;
    };
    for lvg in lvgs {
        let Some(lvg_d) = lvg.as_dictionary() else {
            continue;
        };
        let Some(lvfs) = dict_array(lvg_d, "CoreStorageLogicalVolumeFamilies") else {
            continue;
        };
        for lvf in lvfs {
            let Some(lvf_d) = lvf.as_dictionary() else {
                continue;
            };
            let family_encrypted = dict_bool(lvf_d, "CoreStorageEncrypted")
                .or_else(|| {
                    dict_str(lvf_d, "CoreStorageEncryptionType")
                        .map(|s| !s.eq_ignore_ascii_case("None") && !s.is_empty())
                })
                .unwrap_or(false);
            let Some(lvs) = dict_array(lvf_d, "CoreStorageLogicalVolumes") else {
                continue;
            };
            for lv in lvs {
                let Some(lv_d) = lv.as_dictionary() else {
                    continue;
                };
                let dev_id = dict_str(lv_d, "DeviceIdentifier").unwrap_or_default();
                let uuid = dict_str(lv_d, "CoreStorageUUID").unwrap_or_default();
                let name = dict_str(lv_d, "VolumeName").unwrap_or_else(|| {
                    if dev_id.is_empty() {
                        uuid.clone()
                    } else {
                        dev_id.clone()
                    }
                });
                let size = dict_u64(lv_d, "Size").unwrap_or(0);
                let locked = dict_bool(lv_d, "Locked")
                    .or_else(|| {
                        dict_str(lv_d, "CoreStorageEncryptionStatus")
                            .map(|s| s.eq_ignore_ascii_case("Locked"))
                    })
                    .unwrap_or(false);
                let mount_point = dict_str(lv_d, "MountPoint").filter(|s| !s.is_empty());

                out.push(VolumeInfo {
                    dev_id,
                    name,
                    uuid,
                    fs_type: "corestorage".to_string(),
                    role: "None".to_string(),
                    encrypted: family_encrypted,
                    locked,
                    mount_point,
                    capacity_bytes: size,
                    free_bytes: 0,
                });
            }
        }
    }
    out
}

/// Extracted raw entries from `diskutil list -plist` before async `diskutil info` enrichment.
#[derive(Debug, Default)]
pub struct ParsedDiskList {
    pub raw_disks: Vec<RawDiskEntry>,
    pub apfs_vol_hints: HashMap<String, ListEntryMeta>,
    pub has_corestorage: bool,
}

#[derive(Debug)]
pub struct RawDiskEntry {
    pub dev_id: String,
    pub size_bytes: u64,
    pub content: String,
    pub is_apfs_container_synth: bool,
    pub volume_name: Option<String>,
    pub volume_uuid: Option<String>,
    pub mount_point: Option<String>,
    pub partitions: Vec<RawPartitionEntry>,
}

#[derive(Debug)]
pub struct RawPartitionEntry {
    pub dev_id: String,
    pub content: String,
    pub size_bytes: u64,
    pub volume_name: Option<String>,
    pub volume_uuid: Option<String>,
    pub mount_point: Option<String>,
}

pub fn parse_diskutil_list_dict(dict: &plist::Dictionary) -> ParsedDiskList {
    let mut parsed = ParsedDiskList::default();
    let Some(all) = dict_array(dict, "AllDisksAndPartitions") else {
        return parsed;
    };

    for entry in all {
        let Some(d) = entry.as_dictionary() else {
            continue;
        };
        let dev_id = dict_str(d, "DeviceIdentifier").unwrap_or_default();
        if dev_id.is_empty() {
            continue;
        }
        let size_bytes = dict_u64(d, "Size").unwrap_or(0);
        let content = dict_str(d, "Content").unwrap_or_default();

        // Collect APFS synthesized volume hints (mount points, sizes) for merging with `diskutil apfs list`
        let is_apfs_container_synth = dict_array(d, "APFSVolumes").is_some()
            || content == "EF57347C-0000-11AA-AA11-00306543ECAC";
        if let Some(apfs_vols) = dict_array(d, "APFSVolumes") {
            for av in apfs_vols {
                if let Some(avd) = av.as_dictionary() {
                    if let Some(vdev) = dict_str(avd, "DeviceIdentifier") {
                        parsed.apfs_vol_hints.insert(
                            vdev,
                            ListEntryMeta {
                                mount_point: dict_str(avd, "MountPoint").filter(|s| !s.is_empty()),
                                size_bytes: dict_u64(avd, "Size"),
                                volume_name: dict_str(avd, "VolumeName").filter(|s| !s.is_empty()),
                                volume_uuid: dict_str(avd, "VolumeUUID").filter(|s| !s.is_empty()),
                            },
                        );
                    }
                }
            }
        }

        let mut partitions = Vec::new();
        if let Some(parts) = dict_array(d, "Partitions") {
            for p in parts {
                let Some(pd) = p.as_dictionary() else {
                    continue;
                };
                let pdev = dict_str(pd, "DeviceIdentifier").unwrap_or_default();
                if pdev.is_empty() {
                    continue;
                }
                let pcontent = dict_str(pd, "Content").unwrap_or_default();
                if pcontent == "Apple_CoreStorage" {
                    parsed.has_corestorage = true;
                }
                partitions.push(RawPartitionEntry {
                    dev_id: pdev,
                    content: pcontent,
                    size_bytes: dict_u64(pd, "Size").unwrap_or(0),
                    volume_name: dict_str(pd, "VolumeName").filter(|s| !s.is_empty()),
                    volume_uuid: dict_str(pd, "VolumeUUID").filter(|s| !s.is_empty()),
                    mount_point: dict_str(pd, "MountPoint").filter(|s| !s.is_empty()),
                });
            }
        }

        if content == "Apple_CoreStorage" {
            parsed.has_corestorage = true;
        }

        parsed.raw_disks.push(RawDiskEntry {
            dev_id,
            size_bytes,
            content,
            is_apfs_container_synth,
            volume_name: dict_str(d, "VolumeName").filter(|s| !s.is_empty()),
            volume_uuid: dict_str(d, "VolumeUUID").filter(|s| !s.is_empty()),
            mount_point: dict_str(d, "MountPoint").filter(|s| !s.is_empty()),
            partitions,
        });
    }

    parsed
}

fn is_mountable_partition_fs(fs_type: &str) -> bool {
    matches!(fs_type, "hfs" | "exfat" | "msdos" | "ntfs" | "cd9660" | "udf")
}

fn is_secondary_non_apple_fs(fs_type: &str) -> bool {
    matches!(fs_type, "exfat" | "msdos" | "ntfs")
}

fn normalize_basic_data_fs(fs_type: &str) -> Option<&'static str> {
    let lower = fs_type.trim().to_ascii_lowercase();
    if lower == "exfat" || lower.contains("exfat") {
        Some("exfat")
    } else if matches!(lower.as_str(), "msdos" | "fat32" | "fat16" | "fat12")
        || lower.starts_with("ms-dos")
        || lower.starts_with("dos_fat")
        || lower.starts_with("fat")
    {
        Some("msdos")
    } else if lower == "ntfs" || lower.contains("ntfs") {
        Some("ntfs")
    } else if lower == "cd9660"
        || lower == "iso9660"
        || lower == "iso 9660"
        || lower.contains("cd9660")
        || lower.contains("iso9660")
        || lower.contains("iso 9660")
    {
        Some("cd9660")
    } else if lower == "udf" || lower == "universal disk format" || lower.contains("udf") {
        Some("udf")
    } else {
        None
    }
}

fn normalize_bare_disk_fs(fs_type: &str) -> Option<&'static str> {
    let lower = fs_type.trim().to_ascii_lowercase();
    if lower == "hfs" || lower == "hfs+" || lower == "hfsx" || lower.contains("mac os extended") {
        Some("hfs")
    } else {
        normalize_basic_data_fs(fs_type)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartitionScheme {
    Gpt,
    Mbr,
    Apm,
}

fn classify_partition_scheme(content: &str, io_class: &str) -> Option<PartitionScheme> {
    if content.eq_ignore_ascii_case("GUID_partition_scheme")
        || io_class == "IOGUIDPartitionScheme"
    {
        Some(PartitionScheme::Gpt)
    } else if content.eq_ignore_ascii_case("FDisk_partition_scheme")
        || io_class == "IOFDiskPartitionScheme"
    {
        Some(PartitionScheme::Mbr)
    } else if content.eq_ignore_ascii_case("Apple_partition_scheme")
        || io_class == "IOApplePartitionScheme"
    {
        Some(PartitionScheme::Apm)
    } else {
        None
    }
}

fn is_reserved_efi_or_boot_vol_name(name: &str) -> bool {
    matches!(name.trim().to_ascii_uppercase().as_str(), "EFI" | "OPENCORE")
}

fn classify_partition_fs(content: &str) -> Option<&'static str> {
    if content.eq_ignore_ascii_case("Apple_APFS")
        || content.eq_ignore_ascii_case("EF57347C-0000-11AA-AA11-00306543ECAC")
        || content.eq_ignore_ascii_case("7C3457EF-0000-11AA-AA11-00306543ECAC")
    {
        Some("apfs")
    } else if content.eq_ignore_ascii_case("Apple_HFS")
        || content.eq_ignore_ascii_case("Apple_HFSX")
        || content.eq_ignore_ascii_case("48465300-0000-11AA-AA11-00306543ECAC")
    {
        Some("hfs")
    } else if content.eq_ignore_ascii_case("Apple_CoreStorage")
        || content.eq_ignore_ascii_case("53746F72-6167-11AA-AA11-00306543ECAC")
    {
        Some("corestorage")
    } else if content.eq_ignore_ascii_case("Apple_ISO")
        || content.eq_ignore_ascii_case("CD_ROM_Mode_1")
        || content.eq_ignore_ascii_case("CD_ROM_Mode_2")
        || content.eq_ignore_ascii_case("CD_ROM_Mode_2_Form_1")
        || content.eq_ignore_ascii_case("CD_ROM_Mode_2_Form_2")
        || content.eq_ignore_ascii_case("cd9660")
        || content.eq_ignore_ascii_case("iso9660")
    {
        Some("cd9660")
    } else if content.eq_ignore_ascii_case("Apple_UDF")
        || content.eq_ignore_ascii_case("UDF")
        || content.eq_ignore_ascii_case("udf")
    {
        Some("udf")
    } else if content.eq_ignore_ascii_case("Microsoft Basic Data")
        || content.eq_ignore_ascii_case("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7")
        || content.eq_ignore_ascii_case("Windows_NTFS")
        || content.eq_ignore_ascii_case("DOS_FAT_32")
        || content.eq_ignore_ascii_case("DOS_FAT_16")
        || content.eq_ignore_ascii_case("DOS_FAT_12")
        || content.eq_ignore_ascii_case("Windows_FAT_32")
        || content.eq_ignore_ascii_case("Windows_FAT_16")
    {
        Some("basic_data")
    } else {
        None
    }
}

/// Maps Apple APFS `RoleValue` integer (from `ioreg` `AppleAPFSVolume`) to role string(s)
/// matching `diskutil apfs list -plist` `Roles`.
pub fn apfs_role_from_value(role_val: u64) -> String {
    match role_val {
        0 => "None".to_string(),
        0x0001 => "System".to_string(),
        0x0002 => "User".to_string(),
        0x0004 => "Recovery".to_string(),
        0x0008 => "VM".to_string(),
        0x0010 => "Preboot".to_string(),
        0x0020 => "Installer".to_string(),
        0x0040 => "Data".to_string(),
        0x0080 => "Baseband".to_string(),
        0x00C0 => "Update".to_string(),
        0x0100 => "xART".to_string(),
        0x0140 => "Hardware".to_string(),
        0x0180 => "Backup".to_string(),
        0x0200 => "Sidecar".to_string(),
        0x0240 => "Enterprise".to_string(),
        0x0280 => "Prelogin".to_string(),
        0x02C0 => "iSCPreboot".to_string(),
        other => {
            // Handle rare bitmask combinations of base roles (< 0x100).
            let mut roles = Vec::new();
            for (bit, name) in [
                (0x0001u64, "System"),
                (0x0002, "User"),
                (0x0004, "Recovery"),
                (0x0008, "VM"),
                (0x0010, "Preboot"),
                (0x0020, "Installer"),
                (0x0040, "Data"),
                (0x0080, "Baseband"),
            ] {
                if (other & bit) != 0 {
                    roles.push(name);
                }
            }
            if roles.is_empty() {
                format!("Role(0x{other:x})")
            } else {
                roles.join(",")
            }
        }
    }
}

fn infer_protocol_from_media_name(media_name: &str, removable: bool, ejectable: bool) -> String {
    let lower = media_name.to_ascii_lowercase();
    if lower.contains("apple disk image") || lower == "disk image" || lower.contains("ram disk") {
        "Disk Image".to_string()
    } else if lower.contains("anymacfs-tgt") || lower.contains("virtio") {
        "PCI".to_string()
    } else if lower.contains("nvme") {
        "NVMe".to_string()
    } else if lower.contains("usb") {
        "USB".to_string()
    } else if lower.contains("sata") || lower.contains("ahci") {
        "SATA".to_string()
    } else if lower.contains("qemu") && (removable || ejectable) {
        "USB".to_string()
    } else {
        "Unknown".to_string()
    }
}

fn is_system_mount_point(mp: Option<&str>) -> bool {
    let Some(mp) = mp.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    mp == "/" || mp.starts_with("/System/Volumes/") || mp.starts_with("/private/var/")
}

#[derive(Debug, Clone)]
pub struct IoregDiskEntry {
    pub dev_id: String,
    pub media_name: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub protocol: String,
    pub removable: bool,
    pub internal: bool,
    pub ejectable: bool,
    pub content: String,
    pub has_any_partition: bool,
    pub partitions: Vec<VolumeInfo>,
}

#[derive(Debug, Default)]
pub struct ParsedIoregMedia {
    pub disks: Vec<IoregDiskEntry>,
    pub containers: Vec<ApfsContainerInfo>,
    pub has_corestorage: bool,
}

#[derive(Default)]
struct IoregWalkState {
    disks: Vec<IoregDiskEntry>,
    disk_idx: HashMap<String, usize>,
    containers: Vec<ApfsContainerInfo>,
    cont_idx: HashMap<String, usize>,
    has_corestorage: bool,
}

impl IoregWalkState {
    fn ensure_container(&mut self, container_dev: &str) -> usize {
        if let Some(&i) = self.cont_idx.get(container_dev) {
            return i;
        }
        let i = self.containers.len();
        self.containers.push(ApfsContainerInfo {
            container_dev: container_dev.to_string(),
            uuid: String::new(),
            physical_store: String::new(),
            capacity_bytes: 0,
            free_bytes: 0,
            volumes: Vec::new(),
        });
        self.cont_idx.insert(container_dev.to_string(), i);
        i
    }

    fn ensure_disk(&mut self, dev_id: &str) -> usize {
        if let Some(&i) = self.disk_idx.get(dev_id) {
            return i;
        }
        let i = self.disks.len();
        self.disks.push(IoregDiskEntry {
            dev_id: dev_id.to_string(),
            media_name: dev_id.to_string(),
            size_bytes: 0,
            sector_size: 512,
            protocol: "Unknown".to_string(),
            removable: false,
            internal: false,
            ejectable: false,
            content: String::new(),
            has_any_partition: false,
            partitions: Vec::new(),
        });
        self.disk_idx.insert(dev_id.to_string(), i);
        i
    }

    fn upsert_partition(&mut self, whole_dev: &str, vol: VolumeInfo) {
        let di = self.ensure_disk(whole_dev);
        self.disks[di].has_any_partition = true;
        if let Some(existing) = self.disks[di]
            .partitions
            .iter_mut()
            .find(|p| p.dev_id == vol.dev_id)
        {
            if existing.mount_point.is_none() {
                existing.mount_point = vol.mount_point;
            }
            if existing.uuid.is_empty() {
                existing.uuid = vol.uuid;
            }
            if existing.capacity_bytes == 0 {
                existing.capacity_bytes = vol.capacity_bytes;
            }
            if existing.free_bytes == 0 {
                existing.free_bytes = vol.free_bytes;
            }
        } else {
            self.disks[di].partitions.push(vol);
        }
    }

    fn walk_node(
        &mut self,
        d: &plist::Dictionary,
        anc_whole: Option<&str>,
        anc_store: Option<&str>,
        anc_container: Option<&str>,
        anc_scheme_uuid: Option<&str>,
        live_mounts: &HashMap<String, LiveMountInfo>,
    ) {
        let io_class = dict_str(d, "IOObjectClass").unwrap_or_default();
        let entry_name = dict_str(d, "IORegistryEntryName").unwrap_or_default();
        let bsd_name = dict_str(d, "BSD Name")
            .map(|s| normalize_dev_id(&s))
            .unwrap_or_default();
        let content = dict_str(d, "Content").unwrap_or_default();
        let whole = dict_bool(d, "Whole").unwrap_or(false);

        let mut next_whole = anc_whole.map(str::to_string);
        let mut next_store = anc_store.map(str::to_string);
        let mut next_container = anc_container.map(str::to_string);
        let mut next_scheme_uuid = anc_scheme_uuid.map(str::to_string);

        if matches!(
            classify_partition_scheme(&content, &io_class),
            Some(PartitionScheme::Apm)
        ) {
            if let Some(whole_dev) = anc_whole {
                let di = self.ensure_disk(whole_dev);
                self.disks[di].has_any_partition = true;
                if self.disks[di].content.is_empty() {
                    self.disks[di].content = "Apple_partition_scheme".to_string();
                }
            }
        }

        if io_class == "AppleAPFSContainerScheme" {
            if let Some(u) = dict_str(d, "UUID")
                .or_else(|| dict_str(d, "ContainerUUID"))
                .filter(|s| !s.is_empty())
            {
                next_scheme_uuid = Some(u);
            }
            // Bare unpartitioned APFS block devices (e.g. `/dev/loop0p2` or `/dev/sdb3` without
            // outer GPT) attach `AppleAPFSContainerScheme` directly under the whole-disk `IOMedia`,
            // sometimes with an empty `Content` property. Propagate `anc_whole` as `next_store`
            // and record the `apfs_container_store` on that disk.
            if next_store.is_none() {
                if let Some(whole_dev) = anc_whole {
                    let di = self.ensure_disk(whole_dev);
                    let size_bytes = self.disks[di].size_bytes;
                    let media_name = self.disks[di].media_name.clone();
                    let live = live_mounts.get(whole_dev);
                    self.upsert_partition(
                        whole_dev,
                        VolumeInfo {
                            dev_id: whole_dev.to_string(),
                            name: media_name,
                            uuid: next_scheme_uuid.clone().unwrap_or_default(),
                            fs_type: "apfs_container_store".to_string(),
                            role: "None".to_string(),
                            encrypted: false,
                            locked: false,
                            mount_point: live.map(|l| l.mount_point.clone()),
                            capacity_bytes: size_bytes,
                            free_bytes: 0,
                        },
                    );
                    next_store = Some(whole_dev.to_string());
                }
            }
        }

        let is_apfs_volume = io_class == "AppleAPFSVolume"
            || content.eq_ignore_ascii_case("41504653-0000-11AA-AA11-00306543ECAC");
        let is_apfs_container = !is_apfs_volume
            && (io_class == "AppleAPFSContainer"
                || content.eq_ignore_ascii_case("EF57347C-0000-11AA-AA11-00306543ECAC"));

        if is_apfs_volume && !bsd_name.is_empty() {
            let cont_dev = anc_container
                .map(str::to_string)
                .or_else(|| parent_whole_disk_id(&bsd_name))
                .unwrap_or_default();
            if !cont_dev.is_empty() {
                let ci = self.ensure_container(&cont_dev);
                let live = live_mounts.get(&bsd_name);
                let name = dict_str(d, "FullName")
                    .filter(|s| !s.is_empty())
                    .or_else(|| dict_str(d, "Name").filter(|s| !s.is_empty()))
                    .or_else(|| {
                        if !entry_name.is_empty() && entry_name != "AppleAPFSVolume" {
                            Some(entry_name.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| bsd_name.clone());
                let uuid = dict_str(d, "UUID")
                    .or_else(|| dict_str(d, "APFSVolumeUUID"))
                    .unwrap_or_default();
                let role = if let Some(arr) = dict_array(d, "Role").or_else(|| dict_array(d, "Roles")) {
                    let parts: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_string().map(str::to_string))
                        .collect();
                    if parts.is_empty() {
                        apfs_role_from_value(dict_u64(d, "RoleValue").unwrap_or(0))
                    } else {
                        parts.join(",")
                    }
                } else if let Some(s) = dict_str(d, "Role").filter(|s| !s.is_empty()) {
                    s
                } else {
                    apfs_role_from_value(dict_u64(d, "RoleValue").unwrap_or(0))
                };
                let encrypted = dict_bool(d, "Encrypted")
                    .or_else(|| dict_bool(d, "FileVault"))
                    .unwrap_or(false);
                let locked = dict_bool(d, "Locked").unwrap_or(false);
                let size_raw = dict_u64(d, "Size").unwrap_or(0);
                let cont_cap = self.containers[ci].capacity_bytes;
                let capacity_bytes = if size_raw > 0 {
                    size_raw
                } else if let Some(lm) = live {
                    lm.capacity_bytes
                } else {
                    cont_cap
                };
                let free_bytes = live
                    .map(|lm| lm.free_bytes)
                    .unwrap_or(self.containers[ci].free_bytes);
                let mount_point = live.map(|lm| lm.mount_point.clone());

                let vol = VolumeInfo {
                    dev_id: bsd_name.clone(),
                    name,
                    uuid,
                    fs_type: "apfs".to_string(),
                    role,
                    encrypted,
                    locked,
                    mount_point,
                    capacity_bytes,
                    free_bytes,
                };
                if let Some(existing) = self.containers[ci]
                    .volumes
                    .iter_mut()
                    .find(|v| v.dev_id == vol.dev_id)
                {
                    if existing.uuid.is_empty() {
                        existing.uuid = vol.uuid;
                    }
                    if existing.mount_point.is_none() {
                        existing.mount_point = vol.mount_point;
                    }
                    if existing.capacity_bytes == 0 {
                        existing.capacity_bytes = vol.capacity_bytes;
                    }
                    if existing.free_bytes == 0 {
                        existing.free_bytes = vol.free_bytes;
                    }
                    existing.encrypted |= vol.encrypted;
                    existing.locked |= vol.locked;
                } else {
                    self.containers[ci].volumes.push(vol);
                }
            }
        } else if is_apfs_container && !bsd_name.is_empty() {
            let ci = self.ensure_container(&bsd_name);
            let uuid = dict_str(d, "UUID")
                .or_else(|| dict_str(d, "ContainerUUID"))
                .filter(|s| !s.is_empty())
                .or_else(|| anc_scheme_uuid.map(str::to_string))
                .unwrap_or_default();
            let size = dict_u64(d, "Size").unwrap_or(0);
            let c = &mut self.containers[ci];
            if c.uuid.is_empty() && !uuid.is_empty() {
                c.uuid = uuid;
            }
            if c.capacity_bytes == 0 && size > 0 {
                c.capacity_bytes = size;
            }
            if let Some(store) = anc_store {
                if !store.is_empty() {
                    if c.physical_store.is_empty() {
                        c.physical_store = store.to_string();
                    } else if !c.physical_store.split(',').any(|s| s == store) {
                        c.physical_store.push(',');
                        c.physical_store.push_str(store);
                    }
                }
            }
            next_container = Some(bsd_name);
        } else if whole && is_whole_disk_dev_id(&bsd_name) {
            let di = self.ensure_disk(&bsd_name);
            let media_name = if !entry_name.is_empty() {
                entry_name.clone()
            } else {
                bsd_name.clone()
            };
            let size_bytes = dict_u64(d, "Size").unwrap_or(0);
            let sector_size = dict_u32(d, "Preferred Block Size")
                .or_else(|| dict_u32(d, "Logical Block Size"))
                .filter(|&b| b > 0)
                .unwrap_or(512);
            let removable = dict_bool(d, "Removable").unwrap_or(false);
            let ejectable = dict_bool(d, "Ejectable").unwrap_or(false);
            let protocol = infer_protocol_from_media_name(&media_name, removable, ejectable);
            let internal = !removable && !ejectable && protocol != "Disk Image";

            let entry = &mut self.disks[di];
            entry.media_name = media_name;
            if size_bytes > 0 {
                entry.size_bytes = size_bytes;
            }
            entry.sector_size = sector_size;
            entry.protocol = protocol;
            entry.removable = removable;
            entry.internal = internal;
            entry.ejectable = ejectable;
            if !content.is_empty() {
                entry.content = content.clone();
            }

            // Whole-disk unpartitioned APFS / HFS+ / ISO9660 / UDF / CoreStorage media
            if let Some(fs_type) = classify_partition_fs(&content) {
                let live = live_mounts.get(&bsd_name);
                if fs_type == "apfs" {
                    self.upsert_partition(
                        &bsd_name,
                        VolumeInfo {
                            dev_id: bsd_name.clone(),
                            name: if !entry_name.is_empty() {
                                entry_name.clone()
                            } else {
                                bsd_name.clone()
                            },
                            uuid: dict_str(d, "UUID").unwrap_or_default(),
                            fs_type: "apfs_container_store".to_string(),
                            role: "None".to_string(),
                            encrypted: false,
                            locked: false,
                            mount_point: live.map(|l| l.mount_point.clone()),
                            capacity_bytes: size_bytes,
                            free_bytes: 0,
                        },
                    );
                    next_store = Some(bsd_name.clone());
                } else if matches!(fs_type, "hfs" | "cd9660" | "udf") {
                    self.upsert_partition(
                        &bsd_name,
                        VolumeInfo {
                            dev_id: bsd_name.clone(),
                            name: if !entry_name.is_empty() {
                                entry_name.clone()
                            } else {
                                bsd_name.clone()
                            },
                            uuid: dict_str(d, "UUID").unwrap_or_default(),
                            fs_type: fs_type.to_string(),
                            role: "None".to_string(),
                            encrypted: false,
                            locked: false,
                            mount_point: live.map(|l| l.mount_point.clone()),
                            capacity_bytes: live
                                .map(|l| l.capacity_bytes)
                                .filter(|&s| s > 0)
                                .unwrap_or(size_bytes),
                            free_bytes: live.map(|l| l.free_bytes).unwrap_or(0),
                        },
                    );
                } else if fs_type == "corestorage" {
                    self.has_corestorage = true;
                }
            }
            next_whole = Some(bsd_name);
        } else if !whole && !bsd_name.is_empty() && bsd_name.starts_with("disk") {
            let parent_whole = anc_whole
                .map(str::to_string)
                .or_else(|| parent_whole_disk_id(&bsd_name));
            if let Some(pw) = parent_whole {
                let di = self.ensure_disk(&pw);
                self.disks[di].has_any_partition = true;

                let size_bytes = dict_u64(d, "Size").unwrap_or(0);
                let uuid = dict_str(d, "UUID").unwrap_or_default();
                let live = live_mounts.get(&bsd_name);

                match classify_partition_fs(&content) {
                    Some("apfs") => {
                        self.upsert_partition(
                            &pw,
                            VolumeInfo {
                                dev_id: bsd_name.clone(),
                                name: if !entry_name.is_empty() {
                                    entry_name.clone()
                                } else {
                                    bsd_name.clone()
                                },
                                uuid,
                                fs_type: "apfs_container_store".to_string(),
                                role: "None".to_string(),
                                encrypted: false,
                                locked: false,
                                mount_point: live.map(|l| l.mount_point.clone()),
                                capacity_bytes: size_bytes,
                                free_bytes: 0,
                            },
                        );
                        next_store = Some(bsd_name);
                    }
                    Some(fs @ ("hfs" | "cd9660" | "udf")) => {
                        self.upsert_partition(
                            &pw,
                            VolumeInfo {
                                dev_id: bsd_name.clone(),
                                name: if !entry_name.is_empty() {
                                    entry_name.clone()
                                } else {
                                    bsd_name.clone()
                                },
                                uuid,
                                fs_type: fs.to_string(),
                                role: "None".to_string(),
                                encrypted: false,
                                locked: false,
                                mount_point: live.map(|l| l.mount_point.clone()),
                                capacity_bytes: live
                                    .map(|l| l.capacity_bytes)
                                    .filter(|&s| s > 0)
                                    .unwrap_or(size_bytes),
                                free_bytes: live.map(|l| l.free_bytes).unwrap_or(0),
                            },
                        );
                    }
                    Some("corestorage") => {
                        self.has_corestorage = true;
                        self.upsert_partition(
                            &pw,
                            VolumeInfo {
                                dev_id: bsd_name.clone(),
                                name: if !entry_name.is_empty() {
                                    entry_name.clone()
                                } else {
                                    bsd_name.clone()
                                },
                                uuid,
                                fs_type: "corestorage".to_string(),
                                role: "None".to_string(),
                                encrypted: false,
                                locked: false,
                                mount_point: live.map(|l| l.mount_point.clone()),
                                capacity_bytes: size_bytes,
                                free_bytes: 0,
                            },
                        );
                    }
                    Some("basic_data") => {
                        self.upsert_partition(
                            &pw,
                            VolumeInfo {
                                dev_id: bsd_name.clone(),
                                name: if !entry_name.is_empty() {
                                    entry_name.clone()
                                } else {
                                    bsd_name.clone()
                                },
                                uuid,
                                fs_type: "basic_data".to_string(),
                                role: "None".to_string(),
                                encrypted: false,
                                locked: false,
                                mount_point: live.map(|l| l.mount_point.clone()),
                                capacity_bytes: live
                                    .map(|l| l.capacity_bytes)
                                    .filter(|&s| s > 0)
                                    .unwrap_or(size_bytes),
                                free_bytes: live.map(|l| l.free_bytes).unwrap_or(0),
                            },
                        );
                    }
                    _ => {}
                }
            }
        }

        if let Some(children) = dict_array(d, "IORegistryEntryChildren") {
            for ch in children {
                if let Some(cd) = ch.as_dictionary() {
                    self.walk_node(
                        cd,
                        next_whole.as_deref(),
                        next_store.as_deref(),
                        next_container.as_deref(),
                        next_scheme_uuid.as_deref(),
                        live_mounts,
                    );
                }
            }
        }
    }
}

/// Pure XML plist parser for `ioreg -lw0 -r -c IOMedia -a`, enriched with in-process `getfsstat`
/// mount points and space metrics (0 `diskutil` calls on APFS disks).
pub fn parse_ioreg_iomedia_plist(
    xml_bytes: &[u8],
    live_mounts: &HashMap<String, LiveMountInfo>,
) -> Result<ParsedIoregMedia, DiskError> {
    let nodes = parse_plist_array(xml_bytes)?;
    let mut state = IoregWalkState::default();
    for node in &nodes {
        if let Some(d) = node.as_dictionary() {
            state.walk_node(d, None, None, None, None, live_mounts);
        }
    }

    // Filter out any synthesized APFS container dev_ids that may also have been recorded as disks.
    let cont_devs: HashSet<String> = state
        .containers
        .iter()
        .map(|c| c.container_dev.clone())
        .collect();
    state.disks.retain(|d| !cont_devs.contains(&d.dev_id));

    Ok(ParsedIoregMedia {
        disks: state.disks,
        containers: state.containers,
        has_corestorage: state.has_corestorage,
    })
}

async fn query_ioreg_iomedia(
    live_mounts: &HashMap<String, LiveMountInfo>,
) -> Result<ParsedIoregMedia, DiskError> {
    let out = run_cmd(IOREG_BIN, &["-lw0", "-r", "-c", "IOMedia", "-a"]).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(DiskError::new(
            darwin_errno::EIO,
            format!("ioreg IOMedia failed ({:?}): {}", out.status.code(), stderr),
        ));
    }
    parse_ioreg_iomedia_plist(&out.stdout, live_mounts)
}

/// Queries `diskutil info -plist` concurrently for a deduplicated list of devices (max 8 in-flight).
async fn query_disk_info_batch(dev_ids: Vec<String>) -> HashMap<String, DiskutilInfoSummary> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = dev_ids
        .into_iter()
        .filter(|d| !d.is_empty() && seen.insert(d.clone()))
        .collect();
    if unique.is_empty() {
        return HashMap::new();
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let mut set = tokio::task::JoinSet::new();
    for dev_id in unique {
        let permit_sem = Arc::clone(&sem);
        set.spawn(async move {
            let _permit = permit_sem.acquire_owned().await.ok();
            let info = query_disk_info(&dev_id).await;
            (dev_id, info)
        });
    }

    let mut out = HashMap::new();
    while let Some(res) = set.join_next().await {
        if let Ok((dev_id, Some(info))) = res {
            out.insert(dev_id, info);
        }
    }
    out
}

/// Enumerates all physical disks, HFS+/CoreStorage partitions, and APFS containers/volumes.
///
/// Fast path:
/// 1. Locates any unpartitioned `ANYMACFS-TGT` `virtio-blk-pci` whole disk via `dlopen(IOKit)` (<1ms)
///    and triggers synchronous XNU partition+APFS reprobe via `open("/dev/r<disk>", O_RDWR); close()`.
/// 2. Parses a single `ioreg -lw0 -r -c IOMedia -a` (~220ms) + in-process `getfsstat(2)` (<0.1ms),
///    completely avoiding `diskutil`'s multi-second `diskarbitrationd` storm on APFS disks.
/// 3. Falls back cleanly to `diskutil` for CoreStorage, non-system HFS+ label enrichment, or if
///    `ioreg` is unavailable.
pub async fn list_disks() -> Result<ListDisksResponse, DiskError> {
    let resp = list_disks_filtered(None).await?;
    store_list_cache(&resp);
    Ok(resp)
}

async fn list_disks_filtered(target_disk_id: Option<&str>) -> Result<ListDisksResponse, DiskError> {
    let live_mounts = tokio::task::spawn_blocking(query_live_mounts)
        .await
        .unwrap_or_default();

    // 1. Stateless pre-probe for swapped `ANYMACFS-TGT` virtio-blk placeholder (before first ioreg).
    let mut reprobed_devs = if target_disk_id.is_none() {
        pre_probe_unpartitioned_target_disks(&live_mounts).await
    } else {
        Vec::new()
    };

    // 2. Fast single-call ioreg discovery (avoids 20+ diskutil info spawns and diskarbitrationd stalls).
    if Path::new(IOREG_BIN).exists() {
        match list_disks_via_ioreg(target_disk_id, &live_mounts, &mut reprobed_devs).await {
            Ok(resp) if !resp.disks.is_empty() || !resp.containers.is_empty() => {
                return Ok(resp);
            }
            Ok(_) => {
                debug!("ioreg returned empty disk list; falling back to diskutil");
            }
            Err(e) => {
                warn!("ioreg disk discovery failed ({e}); falling back to diskutil");
            }
        }
    }

    list_disks_via_diskutil(target_disk_id).await
}

fn is_bare_whole_disk_candidate(
    d: &IoregDiskEntry,
    containers: &[ApfsContainerInfo],
    live_mounts: &HashMap<String, LiveMountInfo>,
) -> bool {
    if d.protocol == "Disk Image" {
        return false;
    }
    if !d.content.trim().is_empty() || d.has_any_partition || !d.partitions.is_empty() {
        return false;
    }
    if d.size_bytes == 0 {
        return false;
    }
    let has_container = containers.iter().any(|c| {
        c.container_dev == d.dev_id
            || c.physical_store
                .split(',')
                .any(|s| !s.is_empty() && dev_belongs_to_disk(s, &d.dev_id))
    });
    if has_container {
        return false;
    }
    if live_mounts
        .get(&d.dev_id)
        .is_some_and(|lm| is_system_mount_point(Some(&lm.mount_point)))
    {
        return false;
    }
    true
}

#[cfg(target_os = "macos")]
const SUPERBLOCK_PROBE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuperblockProbe {
    pub fs_type: &'static str,
    pub volume_label: Option<String>,
}

fn is_disk_or_slice_dev_id(dev_id: &str) -> bool {
    let Some(rest) = dev_id.strip_prefix("disk") else {
        return false;
    };
    let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 {
        return false;
    }
    let tail = &rest[digits_end..];
    if tail.is_empty() {
        return true;
    }
    let Some(slice) = tail.strip_prefix('s') else {
        return false;
    };
    !slice.is_empty() && slice.bytes().all(|b| b.is_ascii_digit())
}

fn is_mbr_partition_sector(buf: &[u8]) -> bool {
    if buf.len() < 512 || buf[510] != 0x55 || buf[511] != 0xAA {
        return false;
    }
    let mut has_active_partition = false;
    let mut has_protective_gpt = false;
    for i in 0..4 {
        let off = 446 + i * 16;
        let status = buf[off];
        if status != 0x00 && status != 0x80 {
            return false;
        }
        let part_type = buf[off + 4];
        let lba_start = u32::from_le_bytes([
            buf[off + 8],
            buf[off + 9],
            buf[off + 10],
            buf[off + 11],
        ]);
        let sector_count = u32::from_le_bytes([
            buf[off + 12],
            buf[off + 13],
            buf[off + 14],
            buf[off + 15],
        ]);
        if part_type == 0xEE {
            has_protective_gpt = true;
        } else if part_type != 0 {
            if lba_start > 0 && sector_count > 0 {
                has_active_partition = true;
            } else {
                return false;
            }
        } else if lba_start != 0 || sector_count != 0 {
            return false;
        }
    }
    has_protective_gpt || has_active_partition
}

fn is_valid_fat_bpb(buf: &[u8]) -> bool {
    if buf.len() < 512 {
        return false;
    }
    let bytes_per_sector = u16::from_le_bytes([buf[11], buf[12]]);
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        return false;
    }
    let sectors_per_cluster = buf[13];
    if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
        return false;
    }
    let reserved_sectors = u16::from_le_bytes([buf[14], buf[15]]);
    if reserved_sectors == 0 {
        return false;
    }
    let num_fats = buf[16];
    if !(1..=2).contains(&num_fats) {
        return false;
    }
    buf[21] >= 0xF0
}

/// Probes raw superblock header bytes (up to 64 KiB) to identify the filesystem type
/// without relying on potentially stale `diskutil info` metadata after `virtio-blk-swap`.
pub fn probe_superblock_fs(buf: &[u8]) -> Option<&'static str> {
    if buf.len() >= 512 && buf[510] == 0x55 && buf[511] == 0xAA {
        let oem = &buf[3..11];
        if oem == b"EXFAT   " {
            return Some("exfat");
        }
        if oem == b"NTFS    " {
            return Some("ntfs");
        }
        if !is_mbr_partition_sector(buf) {
            let has_fat_label = &buf[82..90] == b"FAT32   "
                || &buf[54..62] == b"FAT16   "
                || &buf[54..62] == b"FAT12   ";
            if has_fat_label || is_valid_fat_bpb(buf) {
                return Some("msdos");
            }
        }
    }

    if buf.len() >= 1028 {
        let sig = &buf[1024..1026];
        let version = u16::from_be_bytes([buf[1026], buf[1027]]);
        if matches!((sig, version), (b"H+" | b"HX", 4 | 5)) {
            return Some("hfs");
        }
    }

    // Prioritize UDF over ISO9660 on hybrid discs (supports both BEA01 at 0x8000 and after CD001).
    let max_desc = buf.len().min(0x10000);
    if max_desc >= 0x8806 {
        let mut bea_off = None;
        let mut off = 0x8000;
        while off + 6 <= max_desc {
            if &buf[off + 1..off + 6] == b"BEA01" {
                bea_off = Some(off);
                break;
            }
            off += 2048;
        }
        if let Some(start) = bea_off {
            let mut nsr_off = start + 2048;
            while nsr_off + 6 <= max_desc {
                let id = &buf[nsr_off + 1..nsr_off + 6];
                if id == b"NSR02" || id == b"NSR03" {
                    return Some("udf");
                }
                nsr_off += 2048;
            }
        }
    }

    for off in [0x8000usize, 0x8800, 0x9000] {
        if off + 6 <= buf.len() && &buf[off + 1..off + 6] == b"CD001" {
            return Some("cd9660");
        }
    }

    None
}

/// Extracts the ASCII volume label from an ISO9660 Primary Volume Descriptor (`0x8028..0x8048`).
pub fn probe_iso9660_volume_label(buf: &[u8]) -> Option<String> {
    for off in [0x8000usize, 0x8800, 0x9000] {
        if off + 0x48 <= buf.len() && buf[off] == 0x01 && &buf[off + 1..off + 6] == b"CD001" {
            let raw = &buf[off + 0x28..off + 0x48];
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let label = String::from_utf8_lossy(&raw[..end]).trim().to_string();
            if !label.is_empty() {
                return Some(label);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn read_raw_device_header(dev_id: &str) -> Option<Vec<u8>> {
    let norm = normalize_dev_id(dev_id);
    if !is_disk_or_slice_dev_id(&norm) {
        return None;
    }
    let rpath = format!("/dev/r{norm}");
    let c_path = std::ffi::CString::new(rpath.as_str()).ok()?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        debug!(
            "superblock probe open({}) failed: {}",
            rpath,
            std::io::Error::last_os_error()
        );
        return None;
    }

    let mut result = None;
    for chunk_size in [SUPERBLOCK_PROBE_BYTES, 4096usize, 2048usize] {
        let _ = unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
        let mut buf = Vec::with_capacity(SUPERBLOCK_PROBE_BYTES);
        let mut scratch = vec![0u8; chunk_size];
        let mut failed = false;
        while buf.len() < SUPERBLOCK_PROBE_BYTES {
            let to_read = chunk_size.min(SUPERBLOCK_PROBE_BYTES - buf.len());
            let n = unsafe {
                libc::read(
                    fd,
                    scratch.as_mut_ptr().cast::<libc::c_void>(),
                    to_read,
                )
            };
            if n > 0 {
                buf.extend_from_slice(&scratch[..n as usize]);
                if (n as usize) < to_read {
                    break;
                }
            } else if n == 0 {
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if buf.is_empty() {
                    debug!(
                        "superblock probe read({}, chunk={}) failed: {}",
                        rpath, chunk_size, err
                    );
                    failed = true;
                }
                break;
            }
        }
        if !buf.is_empty() {
            result = Some(buf);
            break;
        }
        if !failed {
            break;
        }
    }
    unsafe {
        libc::close(fd);
    }
    result
}

#[cfg(target_os = "macos")]
fn probe_superblock_for_dev(dev_id: &str) -> Option<SuperblockProbe> {
    let buf = read_raw_device_header(dev_id)?;
    let fs_type = probe_superblock_fs(&buf)?;
    let volume_label = if fs_type == "cd9660" {
        probe_iso9660_volume_label(&buf)
    } else {
        None
    };
    Some(SuperblockProbe {
        fs_type,
        volume_label,
    })
}

#[cfg(not(target_os = "macos"))]
fn probe_superblock_for_dev(_dev_id: &str) -> Option<SuperblockProbe> {
    None
}

async fn query_superblock_batch(dev_ids: Vec<String>) -> HashMap<String, SuperblockProbe> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = dev_ids
        .into_iter()
        .filter(|d| !d.is_empty() && seen.insert(d.clone()))
        .collect();
    if unique.is_empty() {
        return HashMap::new();
    }
    tokio::task::spawn_blocking(move || {
        let mut out = HashMap::new();
        for dev_id in unique {
            if let Some(sb) = probe_superblock_for_dev(&dev_id) {
                debug!(
                    "superblock probe {} -> fs_type={} label={:?}",
                    dev_id, sb.fs_type, sb.volume_label
                );
                out.insert(dev_id, sb);
            }
        }
        out
    })
    .await
    .unwrap_or_default()
}

fn resolve_basic_data_fs(
    info: Option<&DiskutilInfoSummary>,
    superblock: Option<&SuperblockProbe>,
) -> Option<&'static str> {
    if let Some(sb) = superblock {
        if normalize_basic_data_fs(sb.fs_type).is_some() {
            return Some(sb.fs_type);
        }
    }
    info.and_then(|i| i.filesystem_type.as_deref())
        .and_then(normalize_basic_data_fs)
}

fn resolve_bare_disk_fs(
    info: Option<&DiskutilInfoSummary>,
    superblock: Option<&SuperblockProbe>,
) -> Option<&'static str> {
    if let Some(sb) = superblock {
        if normalize_bare_disk_fs(sb.fs_type).is_some() {
            return Some(sb.fs_type);
        }
    }
    info.and_then(|i| i.filesystem_type.as_deref())
        .and_then(normalize_bare_disk_fs)
}

fn apply_basic_data_probe(
    p: &mut VolumeInfo,
    info: Option<&DiskutilInfoSummary>,
    superblock: Option<&SuperblockProbe>,
) -> bool {
    let Some(norm_fs) = resolve_basic_data_fs(info, superblock) else {
        return false;
    };
    let candidate_name = info
        .and_then(|i| i.volume_name.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&p.name);
    if is_reserved_efi_or_boot_vol_name(candidate_name) {
        return false;
    }
    p.fs_type = norm_fs.to_string();
    if let Some(info) = info {
        if let Some(ref vn) = info.volume_name {
            if !vn.trim().is_empty() {
                p.name = vn.clone();
            }
        }
        if let Some(ref vu) = info.volume_uuid {
            if !vu.is_empty() {
                p.uuid = vu.clone();
            }
        }
        if let Some(ref mp) = info.mount_point {
            p.mount_point = Some(mp.clone());
        }
        if let Some(sz) = info.size_bytes.filter(|&s| s > 0) {
            p.capacity_bytes = sz;
        }
        if let Some(fr) = info.free_bytes {
            p.free_bytes = fr;
        }
    }
    if (p.name.trim().is_empty() || p.name == p.dev_id)
        && superblock.and_then(|s| s.volume_label.as_ref()).is_some()
    {
        if let Some(label) = superblock.and_then(|s| s.volume_label.as_ref()) {
            p.name = label.clone();
        }
    }
    true
}

fn build_bare_whole_disk_volume(
    dev_id: &str,
    media_name: &str,
    size_bytes: u64,
    info: Option<&DiskutilInfoSummary>,
    superblock: Option<&SuperblockProbe>,
    live_mounts: &HashMap<String, LiveMountInfo>,
) -> Option<VolumeInfo> {
    let norm_fs = resolve_bare_disk_fs(info, superblock)?;
    let live = live_mounts.get(dev_id);
    let name = info
        .and_then(|i| i.volume_name.as_deref())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            superblock
                .and_then(|s| s.volume_label.as_deref())
                .filter(|s| !s.trim().is_empty())
        })
        .map(str::to_string)
        .unwrap_or_else(|| {
            if !media_name.trim().is_empty() {
                media_name.to_string()
            } else {
                dev_id.to_string()
            }
        });
    let uuid = info
        .and_then(|i| i.volume_uuid.clone())
        .unwrap_or_default();
    let mount_point = info
        .and_then(|i| i.mount_point.clone())
        .or_else(|| live.map(|l| l.mount_point.clone()));
    let capacity_bytes = info
        .and_then(|i| i.size_bytes)
        .filter(|&s| s > 0)
        .or_else(|| live.map(|l| l.capacity_bytes).filter(|&s| s > 0))
        .unwrap_or(size_bytes);
    let free_bytes = info
        .and_then(|i| i.free_bytes)
        .or_else(|| live.map(|l| l.free_bytes))
        .unwrap_or(0);
    Some(VolumeInfo {
        dev_id: dev_id.to_string(),
        name,
        uuid,
        fs_type: norm_fs.to_string(),
        role: "None".to_string(),
        encrypted: info.and_then(|i| i.encrypted).unwrap_or(false),
        locked: info.and_then(|i| i.locked).unwrap_or(false),
        mount_point,
        capacity_bytes,
        free_bytes,
    })
}

async fn list_disks_via_ioreg(
    target_disk_id: Option<&str>,
    initial_live_mounts: &HashMap<String, LiveMountInfo>,
    reprobed_devs: &mut Vec<String>,
) -> Result<ListDisksResponse, DiskError> {
    let mut live_mounts = initial_live_mounts.clone();
    let mut parsed = query_ioreg_iomedia(&live_mounts).await?;

    // Fallback reprobe check if IOKit dlopen didn't pre-probe an unpartitioned ANYMACFS-TGT disk.
    if target_disk_id.is_none() {
        let mut newly_probed = false;
        for d in &parsed.disks {
            if contains_serial_tag(&d.media_name, TARGET_SERIAL_MARKER)
                && !d.has_any_partition
                && classify_partition_fs(&d.content).is_none()
                && !live_mounts.contains_key(&d.dev_id)
                && !reprobed_devs.contains(&d.dev_id)
            {
                let dev = d.dev_id.clone();
                if tokio::task::spawn_blocking(move || reprobe_raw_disk(&dev))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    == Some(true)
                {
                    reprobed_devs.push(d.dev_id.clone());
                    newly_probed = true;
                }
            }
        }
        if newly_probed {
            live_mounts = tokio::task::spawn_blocking(query_live_mounts)
                .await
                .unwrap_or_default();
            parsed = query_ioreg_iomedia(&live_mounts).await?;
        }
    }

    // If we just reprobed a target disk that now shows an APFS store partition (`disk0s2`)
    // whose synthesized AppleAPFSContainer hasn't finished attaching yet, briefly wait and re-scan.
    if !reprobed_devs.is_empty() {
        for delay_ms in [50u64, 100, 150] {
            let needs_apfs_wait = reprobed_devs.iter().any(|rd| {
                let has_store = parsed.disks.iter().any(|d| {
                    d.dev_id == *rd
                        && d.partitions
                            .iter()
                            .any(|p| p.fs_type == "apfs_container_store")
                });
                let has_container = parsed.containers.iter().any(|c| {
                    c.physical_store
                        .split(',')
                        .any(|s| !s.is_empty() && dev_belongs_to_disk(s, rd))
                        && !c.volumes.is_empty()
                });
                has_store && !has_container
            });
            if !needs_apfs_wait {
                break;
            }
            debug!(
                "waiting {}ms for synthesized APFS container after raw disk reprobe",
                delay_ms
            );
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            live_mounts = tokio::task::spawn_blocking(query_live_mounts)
                .await
                .unwrap_or_default();
            parsed = query_ioreg_iomedia(&live_mounts).await?;
        }
    }

    // Safety fallback: if a non-system disk has an `apfs_container_store` partition with no linked
    // APFS container in `ioreg` (or a container lacks `physical_store`), enrich containers via
    // `diskutil apfs list -plist` so unusual APFS/Fusion layouts never fail.
    let unlinked_apfs_store = parsed.disks.iter().any(|d| {
        if d.protocol == "Disk Image" {
            return false;
        }
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&d.dev_id, target) {
                return false;
            }
        }
        d.partitions
            .iter()
            .filter(|p| p.fs_type == "apfs_container_store")
            .any(|p| {
                !parsed.containers.iter().any(|c| {
                    c.physical_store
                        .split(',')
                        .any(|s| normalize_dev_id(s) == p.dev_id)
                })
            })
    });
    let container_missing_store = parsed
        .containers
        .iter()
        .any(|c| c.physical_store.is_empty());

    let mut containers = parsed.containers;
    if unlinked_apfs_store || container_missing_store {
        debug!(
            "ioreg APFS container link incomplete (unlinked={}, missing_store={}); enriching via diskutil apfs list",
            unlinked_apfs_store, container_missing_store
        );
        if let Ok(apfs_dict) = run_diskutil_plist(&["apfs", "list", "-plist"]).await {
            let mut hints: HashMap<String, ListEntryMeta> = HashMap::new();
            for (dev, lm) in &live_mounts {
                hints.insert(
                    dev.clone(),
                    ListEntryMeta {
                        mount_point: Some(lm.mount_point.clone()),
                        size_bytes: Some(lm.capacity_bytes),
                        volume_name: None,
                        volume_uuid: None,
                    },
                );
            }
            let du_containers = parse_apfs_list_dict(&apfs_dict, &hints);
            if !du_containers.is_empty() {
                containers = du_containers;
            }
        }
    }

    // Only run `diskutil info` for non-system HFS+ / ISO9660 / UDF / Microsoft Basic Data partitions
    // and unpartitioned bare whole disks (`Content == ""`). For bare whole disks and `basic_data`
    // partitions, also probe raw `/dev/rdisk*` superblock magic in parallel so stale
    // `diskarbitrationd` metadata after `virtio-blk-swap` never misclassifies or hides volumes.
    let mut parts_to_enrich = Vec::new();
    let mut devs_to_probe_sb = Vec::new();
    for d in &parsed.disks {
        if d.protocol == "Disk Image" {
            continue;
        }
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&d.dev_id, target) {
                continue;
            }
        }
        if is_bare_whole_disk_candidate(d, &containers, &live_mounts) {
            parts_to_enrich.push(d.dev_id.clone());
            devs_to_probe_sb.push(d.dev_id.clone());
            continue;
        }
        let disk_is_system = d
            .partitions
            .iter()
            .any(|p| is_system_mount_point(p.mount_point.as_deref()));
        if disk_is_system {
            continue;
        }
        for p in &d.partitions {
            if matches!(p.fs_type.as_str(), "hfs" | "basic_data" | "cd9660" | "udf") {
                parts_to_enrich.push(p.dev_id.clone());
                if p.fs_type == "basic_data" {
                    devs_to_probe_sb.push(p.dev_id.clone());
                }
            }
        }
    }

    let (part_info, superblock_probes, cs_volumes) = if parsed.has_corestorage {
        let cs_fut = async {
            match run_diskutil_plist(&["cs", "list", "-plist"]).await {
                Ok(d) => parse_cs_list_dict(&d),
                Err(e) => {
                    warn!("CoreStorage detected but diskutil cs list failed: {e}");
                    Vec::new()
                }
            }
        };
        tokio::join!(
            query_disk_info_batch(parts_to_enrich),
            query_superblock_batch(devs_to_probe_sb),
            cs_fut
        )
    } else if !parts_to_enrich.is_empty() || !devs_to_probe_sb.is_empty() {
        let (pi, sb) = tokio::join!(
            query_disk_info_batch(parts_to_enrich),
            query_superblock_batch(devs_to_probe_sb)
        );
        (pi, sb, Vec::new())
    } else {
        (HashMap::new(), HashMap::new(), Vec::new())
    };

    let mut disks = Vec::with_capacity(parsed.disks.len());
    for mut d in parsed.disks {
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&d.dev_id, target) {
                continue;
            }
        }
        for p in &mut d.partitions {
            if matches!(p.fs_type.as_str(), "hfs" | "cd9660" | "udf") {
                if let Some(info) = part_info.get(&p.dev_id) {
                    if let Some(ref vn) = info.volume_name {
                        if !vn.is_empty() {
                            p.name = vn.clone();
                        }
                    }
                    if let Some(ref vu) = info.volume_uuid {
                        if !vu.is_empty() {
                            p.uuid = vu.clone();
                        }
                    }
                    if let Some(ref mp) = info.mount_point {
                        p.mount_point = Some(mp.clone());
                    }
                    if let Some(sz) = info.size_bytes.filter(|&s| s > 0) {
                        p.capacity_bytes = sz;
                    }
                    if let Some(fr) = info.free_bytes {
                        p.free_bytes = fr;
                    }
                    if p.fs_type == "hfs" {
                        if let Some(enc) = info.encrypted {
                            p.encrypted = enc;
                        }
                        if let Some(lk) = info.locked {
                            p.locked = lk;
                        }
                    }
                }
            } else if p.fs_type == "basic_data" {
                let info = part_info.get(&p.dev_id);
                let sb = superblock_probes.get(&p.dev_id);
                let _ = apply_basic_data_probe(p, info, sb);
            }
        }
        d.partitions.retain(|p| p.fs_type != "basic_data");
        if is_bare_whole_disk_candidate(&d, &containers, &live_mounts) {
            let info = part_info.get(&d.dev_id);
            let sb = superblock_probes.get(&d.dev_id);
            if let Some(vol) = build_bare_whole_disk_volume(
                &d.dev_id,
                &d.media_name,
                d.size_bytes,
                info,
                sb,
                &live_mounts,
            ) {
                d.partitions.push(vol);
            }
        }
        if !cs_volumes.is_empty() && d.partitions.iter().any(|p| p.fs_type == "corestorage") {
            d.partitions.retain(|p| p.fs_type != "corestorage");
            d.partitions.extend(cs_volumes.iter().cloned());
        }
        disks.push(DiskInfo {
            dev_id: d.dev_id,
            media_name: d.media_name,
            size_bytes: d.size_bytes,
            sector_size: d.sector_size,
            protocol: d.protocol,
            removable: d.removable,
            internal: d.internal,
            ejectable: d.ejectable,
            partitions: d.partitions,
        });
    }

    Ok(ListDisksResponse { disks, containers })
}

/// Legacy `diskutil list -plist` + `diskutil apfs list -plist` fallback when `ioreg` is unavailable.
async fn list_disks_via_diskutil(target_disk_id: Option<&str>) -> Result<ListDisksResponse, DiskError> {
    let (list_res, apfs_res) = tokio::join!(
        run_diskutil_plist(&["list", "-plist"]),
        run_diskutil_plist(&["apfs", "list", "-plist"]),
    );

    let list_dict = list_res?;
    let parsed_list = parse_diskutil_list_dict(&list_dict);

    let apfs_dict = match apfs_res {
        Ok(d) => Some(d),
        Err(e) => {
            debug!("diskutil apfs list -plist returned error (possibly no APFS): {e}");
            None
        }
    };

    let containers = apfs_dict
        .as_ref()
        .map(|d| parse_apfs_list_dict(d, &parsed_list.apfs_vol_hints))
        .unwrap_or_default();

    let container_devs: HashSet<&str> = containers
        .iter()
        .map(|c| c.container_dev.as_str())
        .collect();

    let mut devs_to_query = Vec::new();
    let mut devs_to_probe_sb = Vec::new();
    for raw in &parsed_list.raw_disks {
        if raw.is_apfs_container_synth && container_devs.contains(raw.dev_id.as_str()) {
            continue;
        }
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&raw.dev_id, target) {
                continue;
            }
        }
        // Skip Recovery RAM disks (unpartitioned small disks mounted under /private/var or empty).
        let is_ram_disk = raw.partitions.is_empty()
            && raw.content.is_empty()
            && is_system_mount_point(raw.mount_point.as_deref());
        if is_ram_disk {
            continue;
        }
        devs_to_query.push(raw.dev_id.clone());
        let disk_is_system = raw
            .partitions
            .iter()
            .any(|p| is_system_mount_point(p.mount_point.as_deref()));
        if raw.partitions.is_empty()
            && raw.content.trim().is_empty()
            && !raw.is_apfs_container_synth
            && !disk_is_system
        {
            devs_to_probe_sb.push(raw.dev_id.clone());
        }
        for part in &raw.partitions {
            if let Some(kind @ ("hfs" | "basic_data" | "cd9660" | "udf")) =
                classify_partition_fs(&part.content)
            {
                if !is_system_mount_point(part.mount_point.as_deref()) {
                    devs_to_query.push(part.dev_id.clone());
                    if kind == "basic_data" && !disk_is_system {
                        devs_to_probe_sb.push(part.dev_id.clone());
                    }
                }
            }
        }
    }

    let (info_map, superblock_probes, cs_volumes) = if parsed_list.has_corestorage {
        let cs_fut = async {
            match run_diskutil_plist(&["cs", "list", "-plist"]).await {
                Ok(d) => parse_cs_list_dict(&d),
                Err(e) => {
                    warn!("CoreStorage detected but diskutil cs list failed: {e}");
                    Vec::new()
                }
            }
        };
        tokio::join!(
            query_disk_info_batch(devs_to_query),
            query_superblock_batch(devs_to_probe_sb),
            cs_fut
        )
    } else {
        let (im, sb) = tokio::join!(
            query_disk_info_batch(devs_to_query),
            query_superblock_batch(devs_to_probe_sb)
        );
        (im, sb, Vec::new())
    };

    let disks = assemble_disks_with_superblocks(
        &parsed_list,
        &container_devs,
        &cs_volumes,
        &info_map,
        &superblock_probes,
        target_disk_id,
    );

    Ok(ListDisksResponse { disks, containers })
}

#[cfg(test)]
fn assemble_disks(
    parsed_list: &ParsedDiskList,
    container_devs: &HashSet<&str>,
    cs_volumes: &[VolumeInfo],
    info_map: &HashMap<String, DiskutilInfoSummary>,
    target_disk_id: Option<&str>,
) -> Vec<DiskInfo> {
    assemble_disks_with_superblocks(
        parsed_list,
        container_devs,
        cs_volumes,
        info_map,
        &HashMap::new(),
        target_disk_id,
    )
}

fn assemble_disks_with_superblocks(
    parsed_list: &ParsedDiskList,
    container_devs: &HashSet<&str>,
    cs_volumes: &[VolumeInfo],
    info_map: &HashMap<String, DiskutilInfoSummary>,
    superblock_map: &HashMap<String, SuperblockProbe>,
    target_disk_id: Option<&str>,
) -> Vec<DiskInfo> {
    let mut disks = Vec::new();
    for raw in &parsed_list.raw_disks {
        // Skip synthesized APFS container virtual whole disks if already listed under `containers`.
        if raw.is_apfs_container_synth && container_devs.contains(raw.dev_id.as_str()) {
            continue;
        }
        if let Some(target) = target_disk_id {
            if !dev_belongs_to_disk(&raw.dev_id, target) {
                continue;
            }
        }

        let info = info_map.get(&raw.dev_id);
        let media_name = info
            .and_then(|i| i.media_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw.dev_id.clone());
        let size_bytes = info
            .and_then(|i| i.size_bytes)
            .filter(|&s| s > 0)
            .unwrap_or(raw.size_bytes);
        let sector_size = info.and_then(|i| i.sector_size).unwrap_or(512);
        let protocol = info
            .and_then(|i| i.protocol.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".to_string());
        let removable = info.and_then(|i| i.removable).unwrap_or(false);
        let internal = info.and_then(|i| i.internal).unwrap_or(false);
        let ejectable = info.and_then(|i| i.ejectable).unwrap_or(false);

        let mut partitions = Vec::new();
        for part in &raw.partitions {
            let Some(fs_type) = classify_partition_fs(&part.content) else {
                continue;
            };

            if matches!(fs_type, "hfs" | "cd9660" | "udf") {
                let pinfo = info_map.get(&part.dev_id);
                let name = pinfo
                    .and_then(|i| i.volume_name.clone())
                    .or_else(|| part.volume_name.clone())
                    .unwrap_or_else(|| part.dev_id.clone());
                let uuid = pinfo
                    .and_then(|i| i.volume_uuid.clone())
                    .or_else(|| part.volume_uuid.clone())
                    .unwrap_or_default();
                let mount_point = pinfo
                    .and_then(|i| i.mount_point.clone())
                    .or_else(|| part.mount_point.clone());
                let cap = pinfo
                    .and_then(|i| i.size_bytes)
                    .filter(|&s| s > 0)
                    .unwrap_or(part.size_bytes);
                let free = pinfo.and_then(|i| i.free_bytes).unwrap_or(0);
                let encrypted = if fs_type == "hfs" {
                    pinfo.and_then(|i| i.encrypted).unwrap_or(false)
                } else {
                    false
                };
                let locked = if fs_type == "hfs" {
                    pinfo.and_then(|i| i.locked).unwrap_or(false)
                } else {
                    false
                };

                partitions.push(VolumeInfo {
                    dev_id: part.dev_id.clone(),
                    name,
                    uuid,
                    fs_type: fs_type.to_string(),
                    role: "None".to_string(),
                    encrypted,
                    locked,
                    mount_point,
                    capacity_bytes: cap,
                    free_bytes: free,
                });
            } else if fs_type == "corestorage" {
                // Attach matching CS logical volumes if known, otherwise raw partition placeholder.
                if cs_volumes.is_empty() {
                    partitions.push(VolumeInfo {
                        dev_id: part.dev_id.clone(),
                        name: part
                            .volume_name
                            .clone()
                            .unwrap_or_else(|| part.dev_id.clone()),
                        uuid: part.volume_uuid.clone().unwrap_or_default(),
                        fs_type: "corestorage".to_string(),
                        role: "None".to_string(),
                        encrypted: false,
                        locked: false,
                        mount_point: part.mount_point.clone(),
                        capacity_bytes: part.size_bytes,
                        free_bytes: 0,
                    });
                } else {
                    for csv in cs_volumes {
                        partitions.push(csv.clone());
                    }
                }
            } else if fs_type == "basic_data" {
                let pinfo = info_map.get(&part.dev_id);
                let sb = superblock_map.get(&part.dev_id);
                let Some(norm_fs) = resolve_basic_data_fs(pinfo, sb) else {
                    continue;
                };
                let name = pinfo
                    .and_then(|i| i.volume_name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| part.volume_name.clone().filter(|s| !s.trim().is_empty()))
                    .or_else(|| sb.and_then(|s| s.volume_label.clone()))
                    .unwrap_or_else(|| part.dev_id.clone());
                if is_reserved_efi_or_boot_vol_name(&name) {
                    continue;
                }
                let uuid = pinfo
                    .and_then(|i| i.volume_uuid.clone())
                    .or_else(|| part.volume_uuid.clone())
                    .unwrap_or_default();
                let mount_point = pinfo
                    .and_then(|i| i.mount_point.clone())
                    .or_else(|| part.mount_point.clone());
                let cap = pinfo
                    .and_then(|i| i.size_bytes)
                    .filter(|&s| s > 0)
                    .unwrap_or(part.size_bytes);
                let free = pinfo.and_then(|i| i.free_bytes).unwrap_or(0);

                partitions.push(VolumeInfo {
                    dev_id: part.dev_id.clone(),
                    name,
                    uuid,
                    fs_type: norm_fs.to_string(),
                    role: "None".to_string(),
                    encrypted: false,
                    locked: false,
                    mount_point,
                    capacity_bytes: cap,
                    free_bytes: free,
                });
            } else {
                // Apple_APFS physical container store partition
                partitions.push(VolumeInfo {
                    dev_id: part.dev_id.clone(),
                    name: part
                        .volume_name
                        .clone()
                        .unwrap_or_else(|| part.dev_id.clone()),
                    uuid: part.volume_uuid.clone().unwrap_or_default(),
                    fs_type: "apfs_container_store".to_string(),
                    role: "None".to_string(),
                    encrypted: false,
                    locked: false,
                    mount_point: part.mount_point.clone(),
                    capacity_bytes: part.size_bytes,
                    free_bytes: 0,
                });
            }
        }

        // Handle unpartitioned whole-disk HFS+ / ISO9660 / UDF or bare volumes with empty Content.
        if raw.partitions.is_empty() {
            if let Some(fs_type @ ("hfs" | "cd9660" | "udf")) = classify_partition_fs(&raw.content)
            {
                partitions.push(VolumeInfo {
                    dev_id: raw.dev_id.clone(),
                    name: info
                        .and_then(|i| i.volume_name.clone())
                        .or_else(|| raw.volume_name.clone())
                        .unwrap_or_else(|| raw.dev_id.clone()),
                    uuid: info
                        .and_then(|i| i.volume_uuid.clone())
                        .or_else(|| raw.volume_uuid.clone())
                        .unwrap_or_default(),
                    fs_type: fs_type.to_string(),
                    role: "None".to_string(),
                    encrypted: if fs_type == "hfs" {
                        info.and_then(|i| i.encrypted).unwrap_or(false)
                    } else {
                        false
                    },
                    locked: if fs_type == "hfs" {
                        info.and_then(|i| i.locked).unwrap_or(false)
                    } else {
                        false
                    },
                    mount_point: info
                        .and_then(|i| i.mount_point.clone())
                        .or_else(|| raw.mount_point.clone()),
                    capacity_bytes: size_bytes,
                    free_bytes: info.and_then(|i| i.free_bytes).unwrap_or(0),
                });
            } else if raw.content.trim().is_empty()
                && !raw.is_apfs_container_synth
                && !is_system_mount_point(
                    info.and_then(|i| i.mount_point.as_deref())
                        .or(raw.mount_point.as_deref()),
                )
            {
                let sb = superblock_map.get(&raw.dev_id);
                if let Some(vol) = build_bare_whole_disk_volume(
                    &raw.dev_id,
                    &media_name,
                    size_bytes,
                    info,
                    sb,
                    &HashMap::new(),
                ) {
                    partitions.push(vol);
                }
            }
        }

        disks.push(DiskInfo {
            dev_id: raw.dev_id.clone(),
            media_name,
            size_bytes,
            sector_size,
            protocol,
            removable,
            internal,
            ejectable,
            partitions,
        });
    }

    disks
}

fn unlock_cmd_args<'a>(dev_id: &'a str, nomount: bool) -> Vec<&'a str> {
    if nomount {
        vec!["apfs", "unlockVolume", dev_id, "-nomount", "-stdinpassphrase"]
    } else {
        vec!["apfs", "unlockVolume", dev_id, "-stdinpassphrase"]
    }
}

fn should_retry_unlock_without_nomount(combined_output: &str) -> bool {
    let lower = combined_output.to_ascii_lowercase();
    lower.contains("-nomount")
        && (lower.contains("unrecognized")
            || lower.contains("unknown")
            || lower.contains("invalid")
            || lower.contains("usage:"))
}

/// Unlocks an encrypted APFS (or CoreStorage) volume by piping the passphrase directly to
/// `diskutil apfs unlockVolume <dev> -nomount -stdinpassphrase`. Never logs the passphrase
/// and zeroizes all copies immediately.
pub async fn unlock_volume(req: &UnlockVolumeRequest) -> Result<UnlockVolumeResponse, DiskError> {
    let dev_id = normalize_dev_id(&req.dev_id);
    if dev_id.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "dev_id must not be empty",
        ));
    }
    invalidate_list_cache();

    let mut pass_buf = Zeroizing::new(req.passphrase.clone());
    let args = unlock_cmd_args(&dev_id, true);
    let mut result = run_unlock_cmd(&args, &mut pass_buf).await;
    pass_buf.zeroize();

    if let Ok(ref out) = result {
        if !out.status.success() {
            let combined = format!(
                "{} {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if should_retry_unlock_without_nomount(&combined) {
                warn!(
                    "diskutil apfs unlockVolume -nomount unrecognized for {}; retrying without -nomount",
                    dev_id
                );
                let mut retry_pass = Zeroizing::new(req.passphrase.clone());
                let fallback_args = unlock_cmd_args(&dev_id, false);
                result = run_unlock_cmd(&fallback_args, &mut retry_pass).await;
                retry_pass.zeroize();
            }
        }
    }

    match result {
        Ok(out) if out.status.success() => {
            invalidate_list_cache();
            info!("unlocked APFS volume {} (nomount)", dev_id);
            Ok(UnlockVolumeResponse {
                dev_id,
                unlocked: true,
                message: Some("unlocked".to_string()),
            })
        }
        Ok(out) => {
            let combined = format!(
                "{} {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let lower = combined.to_ascii_lowercase();

            if lower.contains("already unlocked") || lower.contains("not locked") {
                info!("volume {} is already unlocked", dev_id);
                return Ok(UnlockVolumeResponse {
                    dev_id,
                    unlocked: true,
                    message: Some("already unlocked".to_string()),
                });
            }

            if lower.contains("passphrase incorrect")
                || lower.contains("incorrect passphrase")
                || lower.contains("authentication error")
                || lower.contains("wrong password")
                || lower.contains("-69595")
                || lower.contains("unable to unlock")
            {
                warn!("passphrase rejected for volume {}", dev_id);
                return Err(DiskError::new(
                    darwin_errno::EACCES,
                    format!("passphrase rejected for {dev_id}"),
                ));
            }

            if lower.contains("unable to find")
                || lower.contains("not an apfs")
                || lower.contains("invalid")
            {
                return Err(DiskError::new(
                    darwin_errno::EINVAL,
                    format!("invalid or unknown APFS volume {dev_id}: {}", combined.trim()),
                ));
            }

            Err(DiskError::new(
                darwin_errno::EIO,
                format!("diskutil unlockVolume {dev_id} failed: {}", combined.trim()),
            ))
        }
        Err(e) => Err(e),
    }
}

async fn run_unlock_cmd(
    args: &[&str],
    passphrase: &mut Zeroizing<Vec<u8>>,
) -> Result<std::process::Output, DiskError> {
    let mut child = Command::new(DISKUTIL_BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            DiskError::new(
                darwin_errno::EIO,
                format!("failed to spawn diskutil unlockVolume: {e}"),
            )
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        let write_res = stdin.write_all(passphrase.as_slice()).await;
        passphrase.zeroize();
        let flush_res = stdin.flush().await;
        drop(stdin);
        if let Err(e) = write_res.and(flush_res) {
            let _ = child.kill().await;
            return Err(DiskError::new(
                darwin_errno::EIO,
                format!("failed writing passphrase to diskutil stdin: {e}"),
            ));
        }
    } else {
        passphrase.zeroize();
    }

    child.wait_with_output().await.map_err(|e| {
        DiskError::new(
            darwin_errno::EIO,
            format!("failed waiting for diskutil unlockVolume: {e}"),
        )
    })
}

fn volume_matches_filter(vol: &VolumeInfo, filter: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let f_norm = normalize_dev_id(f);
    vol.name == f
        || vol.name.eq_ignore_ascii_case(f)
        || (!vol.uuid.is_empty() && vol.uuid.eq_ignore_ascii_case(f))
        || vol.dev_id.eq_ignore_ascii_case(&f_norm)
}

#[derive(Debug, Clone)]
struct CandidateVolume {
    disk_id: String,
    container_dev: Option<String>,
    vol: VolumeInfo,
}

/// Mounts APFS and HFS+ volumes on `req.disk_id` applying `read_only` (`rdonly`),
/// `ignore_permissions` (`noowners`), system role filtering, and optional `volume_filter`.
pub async fn mount_volumes(
    registry: &MountRegistry,
    req: &MountVolumesRequest,
) -> Result<MountVolumesResponse, DiskError> {
    let disk_id = normalize_dev_id(&req.disk_id);
    if disk_id.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "disk_id must not be empty",
        ));
    }

    let list = match take_fresh_cached_list_for_mount(&disk_id) {
        Some(cached) => {
            debug!("reusing fresh OP_LIST_DISKS snapshot for mount_volumes({})", disk_id);
            cached
        }
        None => list_disks_filtered(Some(&disk_id)).await?,
    };
    let mut candidates: Vec<CandidateVolume> = Vec::new();
    let mut saw_corestorage = false;

    // 1. Collect APFS volumes belonging to `disk_id` (either `container_dev == disk_id`
    //    or `physical_store` is a slice of `disk_id`).
    for container in &list.containers {
        let store_matches = container
            .physical_store
            .split(',')
            .any(|s| !s.is_empty() && dev_belongs_to_disk(s, &disk_id));
        let matches_container =
            normalize_dev_id(&container.container_dev) == disk_id || store_matches;
        if !matches_container {
            continue;
        }
        for vol in &container.volumes {
            candidates.push(CandidateVolume {
                disk_id: disk_id.clone(),
                container_dev: Some(container.container_dev.clone()),
                vol: vol.clone(),
            });
        }
    }

    // 2. Collect HFS+ and CoreStorage volumes from physical disk partitions.
    for disk in &list.disks {
        if !dev_belongs_to_disk(&disk.dev_id, &disk_id) {
            continue;
        }
        for part in &disk.partitions {
            match part.fs_type.as_str() {
                fs if is_mountable_partition_fs(fs) => candidates.push(CandidateVolume {
                    disk_id: disk.dev_id.clone(),
                    container_dev: None,
                    vol: part.clone(),
                }),
                "corestorage" => {
                    saw_corestorage = true;
                }
                _ => {}
            }
        }
    }

    if candidates.is_empty() && saw_corestorage {
        return Err(DiskError::new(
            darwin_errno::ENOTSUP,
            "CoreStorage volumes are not supported in this Recovery environment; convert to APFS or mount on macOS",
        ));
    }

    // Filter by `volume_filter` or default APFS system-role exclusion.
    let selected: Vec<CandidateVolume> = match req.volume_filter.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(filter) => {
            let exact: Vec<CandidateVolume> = candidates
                .into_iter()
                .filter(|c| volume_matches_filter(&c.vol, filter))
                .collect();
            if exact.is_empty() {
                return Err(DiskError::new(
                    darwin_errno::ENOENT,
                    format!("volume matching filter '{filter}' not found on {disk_id}"),
                ));
            }
            exact
        }
        None => {
            let filtered: Vec<CandidateVolume> = candidates
                .into_iter()
                .filter(|c| c.vol.fs_type != "apfs" || !is_system_apfs_role(&c.vol.role))
                .collect();
            if filtered.is_empty() {
                return Err(DiskError::new(
                    darwin_errno::ENOENT,
                    format!("no mountable APFS or HFS+ data volumes found on {disk_id}"),
                ));
            }
            filtered
        }
    };

    // Fail early if any selected encrypted volume is still locked.
    if let Some(locked) = selected.iter().find(|c| c.vol.locked) {
        return Err(DiskError::new(
            darwin_errno::EACCES,
            format!(
                "volume {} ({}) is locked; unlock with OP_UNLOCK_VOLUME first",
                locked.vol.dev_id, locked.vol.name
            ),
        ));
    }

    let total_selected = selected.len();
    let has_volume_filter = req
        .volume_filter
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let mut mounted_out = Vec::with_capacity(total_selected);
    for cand in selected {
        let spec = resolve_mount_spec(&cand.vol.fs_type, req.read_only, req.ignore_permissions)?;
        if spec.fs == "ntfs" {
            if let Err(e) = check_ntfs_mount_available(Path::new(MOUNT_NTFS_BIN)) {
                if total_selected > 1
                    && !has_volume_filter
                    && is_secondary_non_apple_fs(&cand.vol.fs_type)
                {
                    warn!(
                        "skipping secondary {} volume {} ({}): {}",
                        cand.vol.fs_type, cand.vol.dev_id, cand.vol.name, e
                    );
                    continue;
                }
                return Err(e);
            }
        }
        let effective_ro = spec.read_only;
        let effective_ignore_perms = spec.ignore_permissions;
        let vol_id = registry.allocate_vol_id();
        let mount_path = PathBuf::from(format!("{MOUNT_BASE_DIR}/vol_{vol_id}"));

        // Check live kernel mount table via `getfsstat(2)` (<0.1ms) in case `diskarbitrationd`
        // auto-mounted the volume right after reprobe/hotplug/unlock, avoiding `diskutil info` (~340ms).
        let live_mounts = tokio::task::spawn_blocking(query_live_mounts)
            .await
            .unwrap_or_default();
        let actual_path = if cand.vol.encrypted {
            if let Some(lm) = live_mounts.get(&cand.vol.dev_id) {
                let live_mp = PathBuf::from(&lm.mount_point);
                let updated = if effective_ignore_perms || (effective_ro && !lm.read_only) {
                    let ok = try_remount_update_options(
                        &cand.vol.dev_id,
                        &live_mp,
                        effective_ro,
                        effective_ignore_perms,
                    )
                    .await;
                    if !ok && effective_ro && !lm.read_only && effective_ignore_perms {
                        // macOS Sequoia rejects `mount -u -o rdonly` on already-mounted encrypted
                        // APFS volumes (EINVAL/66). Still try applying `noowners` in-place while
                        // avoiding umount (which re-locks FileVault); RO stays triple-enforced by
                        // QEMU O_RDONLY overlay, agent EROFS, and host FUSE/Finder.
                        let _ = try_remount_update_options(
                            &cand.vol.dev_id,
                            &live_mp,
                            false,
                            true,
                        )
                        .await;
                    }
                    ok
                } else {
                    true
                };
                if !updated && effective_ro && !lm.read_only {
                    info!(
                        "adopted pre-mounted encrypted APFS volume {} at {} in-place (guest mount_apfs rejected -u rdonly; RO enforced via QEMU O_RDONLY overlay, agent EROFS, and host FUSE)",
                        cand.vol.dev_id,
                        live_mp.display()
                    );
                } else {
                    info!(
                        "adopted pre-mounted encrypted APFS volume {} at {} (avoiding re-lock on unmount)",
                        cand.vol.dev_id,
                        live_mp.display()
                    );
                }
                Some(live_mp)
            } else {
                None
            }
        } else {
            let pre_mp = live_mounts
                .get(&cand.vol.dev_id)
                .map(|m| m.mount_point.clone())
                .or_else(|| cand.vol.mount_point.clone());
            let mut adopted_ro = None;
            if let Some(existing_mp) = pre_mp {
                if let Err(e) = ensure_unmounted(&cand.vol.dev_id, &existing_mp, false).await {
                    if matches!(spec.fs, "cd9660" | "udf") {
                        let after = tokio::task::spawn_blocking(query_live_mounts)
                            .await
                            .unwrap_or_default();
                        if let Some(lm) = after.get(&normalize_dev_id(&cand.vol.dev_id)) {
                            if lm.read_only {
                                info!(
                                    "adopted pre-mounted read-only {} volume {} at {} (unmount failed: {})",
                                    spec.fs, cand.vol.dev_id, lm.mount_point, e
                                );
                                adopted_ro = Some(PathBuf::from(&lm.mount_point));
                            }
                        }
                    }
                    if adopted_ro.is_none() {
                        if total_selected > 1
                            && !has_volume_filter
                            && is_secondary_non_apple_fs(&cand.vol.fs_type)
                        {
                            warn!(
                                "skipping secondary {} volume {} ({}): unmount failed: {}",
                                cand.vol.fs_type, cand.vol.dev_id, cand.vol.name, e
                            );
                            continue;
                        }
                        return Err(e);
                    }
                }
            }
            adopted_ro
        };

        let actual_path = match actual_path {
            Some(adopted) => adopted,
            None => {
                let mp_create = mount_path.clone();
                tokio::task::spawn_blocking(move || std::fs::create_dir_all(&mp_create))
                    .await
                    .map_err(|e| {
                        DiskError::new(
                            darwin_errno::EIO,
                            format!("create_dir_all task panicked: {e}"),
                        )
                    })?
                    .map_err(|e| {
                        DiskError::new(
                            darwin_errno::EIO,
                            format!("failed to create mount directory {}: {e}", mount_path.display()),
                        )
                    })?;

                match mount_single_volume(
                    &cand.vol.dev_id,
                    &cand.vol.fs_type,
                    &mount_path,
                    effective_ro,
                    effective_ignore_perms,
                    cand.vol.encrypted,
                )
                .await
                {
                    Ok(p) => p,
                    Err(e)
                        if total_selected > 1
                            && !has_volume_filter
                            && is_secondary_non_apple_fs(&cand.vol.fs_type) =>
                    {
                        warn!(
                            "skipping secondary {} volume {} ({}): mount failed: {}",
                            cand.vol.fs_type, cand.vol.dev_id, cand.vol.name, e
                        );
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
        };

        // Read block_size, capacity_bytes, and free_bytes in-process via `statfs(2)` (<0.05ms)
        // instead of spawning `diskutil info -plist` (~340ms).
        let stat_path = actual_path.clone();
        let statfs_res = tokio::task::spawn_blocking(move || query_mounted_statfs(&stat_path))
            .await
            .ok()
            .flatten();
        let (block_size, capacity_bytes, free_bytes) = match statfs_res {
            Some((bs, cap, free)) => (
                bs,
                if cap > 0 { cap } else { cand.vol.capacity_bytes },
                free,
            ),
            None => (4096, cand.vol.capacity_bytes, cand.vol.free_bytes),
        };

        let disk_ejectable = is_disk_ejectable(&list.disks, &cand.disk_id);

        registry.register(ActiveMount {
            vol_id,
            disk_id: cand.disk_id.clone(),
            container_dev: cand.container_dev.clone(),
            dev_id: cand.vol.dev_id.clone(),
            name: cand.vol.name.clone(),
            uuid: cand.vol.uuid.clone(),
            fs_type: cand.vol.fs_type.clone(),
            role: cand.vol.role.clone(),
            mount_path: actual_path.clone(),
            read_only: effective_ro,
            disk_ejectable,
        });

        mounted_out.push(MountedVolume {
            vol_id,
            name: cand.vol.name,
            uuid: cand.vol.uuid,
            fs_type: cand.vol.fs_type,
            role: cand.vol.role,
            dev_id: cand.vol.dev_id,
            guest_mount_path: actual_path.to_string_lossy().into_owned(),
            capacity_bytes,
            free_bytes,
            block_size,
            read_only: effective_ro,
        });
    }

    Ok(MountVolumesResponse {
        volumes: mounted_out,
    })
}

/// Actively unmounts a pre-existing mount (e.g. auto-mounted by `diskarbitrationd`)
/// trying fast `/sbin/umount` first (~220ms vs `diskutil unmount` ~1.5s, and avoids re-locking
/// encrypted APFS volumes), verifying unmount via in-process `getfsstat(2)` (<0.1ms).
async fn ensure_unmounted(
    dev_id: &str,
    initial_mount_point: &str,
    prefer_umount: bool,
) -> Result<(), DiskError> {
    let norm_dev = normalize_dev_id(dev_id);
    let mut current_mp = Some(initial_mount_point.to_string());
    let dev_node = format!("/dev/{norm_dev}");

    for attempt in 1..=5 {
        debug!(
            "unmounting pre-existing mount of {} (attempt {}/5, mp={:?}, prefer_umount={})",
            dev_id, attempt, current_mp, prefer_umount
        );

        let mut unmounted_ok = false;
        // Fast path: `/sbin/umount <mp>` works for both unencrypted and encrypted APFS/HFS+
        // without waiting on `diskarbitrationd` or re-locking FileVault volumes.
        if let Some(ref mp) = current_mp {
            if let Ok(uout) = run_cmd(UMOUNT_BIN, &[mp]).await {
                unmounted_ok = uout.status.success();
            }
        }
        if !unmounted_ok {
            if let Ok(uout) = run_cmd(UMOUNT_BIN, &[&dev_node]).await {
                unmounted_ok = uout.status.success();
            }
        }

        if !unmounted_ok {
            let out = run_cmd(DISKUTIL_BIN, &["unmount", dev_id]).await?;
            if !out.status.success() {
                let fout = run_cmd(DISKUTIL_BIN, &["unmount", "force", dev_id]).await?;
                if !fout.status.success() {
                    if let Some(ref mp) = current_mp {
                        let _ = run_cmd(UMOUNT_BIN, &["-f", mp]).await;
                    }
                    let _ = run_cmd(UMOUNT_BIN, &["-f", &dev_node]).await;
                }
            }
        }

        let live = tokio::task::spawn_blocking(query_live_mounts)
            .await
            .unwrap_or_default();
        if let Some(still) = live.get(&norm_dev) {
            current_mp = Some(still.mount_point.clone());
        } else if cfg!(target_os = "macos") {
            info!("unmounted pre-existing mount of {}", dev_id);
            return Ok(());
        } else if let Some(ref mp) = current_mp {
            let mp_path = PathBuf::from(mp);
            let active = tokio::task::spawn_blocking(move || is_mount_point_active(&mp_path))
                .await
                .unwrap_or(false);
            if !active {
                return Ok(());
            }
        } else {
            return Ok(());
        }

        if attempt < 5 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    Err(DiskError::new(
        darwin_errno::EBUSY,
        format!(
            "failed to unmount pre-existing mount of {dev_id} (at {:?}) after 5 attempts",
            current_mp
        ),
    ))
}

#[inline]
pub fn is_resource_busy_output(stdout: &[u8], stderr: &[u8]) -> bool {
    let s1 = String::from_utf8_lossy(stdout);
    let s2 = String::from_utf8_lossy(stderr);
    let combined = format!("{s1} {s2}").to_ascii_lowercase();
    combined.contains("resource busy") || combined.contains("ebusy")
}

#[inline]
pub fn paths_have_different_dev(mount_meta: &std::fs::Metadata, parent_meta: &std::fs::Metadata) -> bool {
    mount_meta.dev() != parent_meta.dev()
}

pub fn is_mount_point_active(mount_path: &Path) -> bool {
    let Ok(mount_meta) = std::fs::metadata(mount_path) else {
        return false;
    };
    let Some(parent) = mount_path.parent() else {
        return false;
    };
    let Ok(parent_meta) = std::fs::metadata(parent) else {
        return false;
    };
    paths_have_different_dev(&mount_meta, &parent_meta)
}

async fn verify_mounted_path(dev_id: &str, expected_mount_path: &Path) -> Option<PathBuf> {
    let expected_owned = expected_mount_path.to_path_buf();
    let expected_active =
        tokio::task::spawn_blocking(move || is_mount_point_active(&expected_owned))
            .await
            .unwrap_or(false);
    if expected_active {
        return Some(expected_mount_path.to_path_buf());
    }

    let norm_dev = normalize_dev_id(dev_id);
    let live = tokio::task::spawn_blocking(query_live_mounts)
        .await
        .unwrap_or_default();
    if let Some(lm) = live.get(&norm_dev) {
        let mp_path = PathBuf::from(&lm.mount_point);
        let mp_check = mp_path.clone();
        let active = tokio::task::spawn_blocking(move || is_mount_point_active(&mp_check))
            .await
            .unwrap_or(false);
        if active {
            return Some(mp_path);
        }
    }

    if let Some(info) = query_disk_info(dev_id).await {
        if let Some(mp) = info.mount_point {
            let mp_path = PathBuf::from(&mp);
            let mp_check = mp_path.clone();
            let active = tokio::task::spawn_blocking(move || is_mount_point_active(&mp_check))
                .await
                .unwrap_or(false);
            if active {
                return Some(mp_path);
            }
        }
    }

    None
}

/// Returns `true` if `stdout`/`stderr` indicates a permanent permission/read-only/auth mount
/// failure that should NOT be retried as a transient post-unlock race.
#[inline]
pub fn is_permanent_mount_error_output(stdout: &[u8], stderr: &[u8]) -> bool {
    let s1 = String::from_utf8_lossy(stdout);
    let s2 = String::from_utf8_lossy(stderr);
    let combined = format!("{s1} {s2}").to_ascii_lowercase();
    combined.contains("operation not permitted")
        || combined.contains("permission denied")
        || combined.contains("read-only file system")
        || combined.contains("erofs")
        || combined.contains("eperm")
        || combined.contains("eacces")
        || combined.contains("passphrase")
        || combined.contains("authentication")
        || combined.contains("volume is locked")
}

/// Decides whether a failed mount subprocess on `attempt` (1-based) should be retried:
/// - `Resource busy` / `EBUSY`: up to 3 retries (4 attempts total) across all mount binaries.
/// - Transient `mount_apfs` / `mount` failure (e.g. post-`unlockVolume` APFS race): up to
///   2 retries (3 attempts total) unless the error is a permanent permission/read-only failure.
#[inline]
pub fn should_retry_mount_failure(
    program: &str,
    attempt: u32,
    stdout: &[u8],
    stderr: &[u8],
) -> bool {
    if is_resource_busy_output(stdout, stderr) {
        return attempt < 4;
    }
    (program == MOUNT_APFS_BIN || program == MOUNT_BIN)
        && attempt < 3
        && !is_permanent_mount_error_output(stdout, stderr)
}

/// Returns `true` if an already-mounted encrypted volume can be adopted in-place without
/// unmounting (preventing macOS from re-locking the FileVault APFS volume).
#[inline]
pub fn should_adopt_encrypted_live_mount(
    is_encrypted: bool,
    req_read_only: bool,
    live_read_only: bool,
) -> bool {
    is_encrypted && (!req_read_only || live_read_only)
}

async fn try_remount_update_options(
    dev_id: &str,
    mount_path: &Path,
    read_only: bool,
    ignore_permissions: bool,
) -> bool {
    let mut opts = Vec::new();
    if read_only {
        opts.push("rdonly");
    }
    if ignore_permissions {
        opts.push("noowners");
    }
    if opts.is_empty() {
        return true;
    }
    let opt_str = opts.join(",");
    let mp_str = mount_path.to_string_lossy().into_owned();
    let dev_node = format!("/dev/{}", normalize_dev_id(dev_id));

    if let Ok(out) = run_cmd(MOUNT_BIN, &["-u", "-o", &opt_str, &mp_str]).await {
        if out.status.success() {
            info!(
                "updated mount options ({}) on {} in-place",
                opt_str, mp_str
            );
            return true;
        }
    }
    if let Ok(out) = run_cmd(
        MOUNT_BIN,
        &["-u", "-t", "apfs", "-o", &opt_str, &dev_node, &mp_str],
    )
    .await
    {
        if out.status.success() {
            info!(
                "updated mount options ({}) on {} ({}) in-place",
                opt_str, dev_node, mp_str
            );
            return true;
        }
        warn!(
            "in-place mount -u -o {} {} failed: {}",
            opt_str,
            mp_str,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    false
}

enum MountCmdOutcome {
    Output(std::process::Output),
    AlreadyMounted(PathBuf),
}

async fn run_mount_cmd_retry_busy(
    dev_id: &str,
    mount_path: &Path,
    program: &str,
    args: &[&str],
    is_encrypted: bool,
    read_only: bool,
    ignore_permissions: bool,
) -> Result<MountCmdOutcome, DiskError> {
    let norm_dev = normalize_dev_id(dev_id);
    for attempt in 1..=4 {
        let out = run_cmd(program, args).await?;
        if out.status.success() {
            return Ok(MountCmdOutcome::Output(out));
        }

        // For encrypted APFS volumes, `diskarbitrationd` may race in and auto-mount the volume
        // right after `unlockVolume -nomount`. Adopt that live mount in-place instead of calling
        // `/sbin/umount` (which immediately re-locks FileVault on macOS Sequoia).
        if is_encrypted {
            let live = tokio::task::spawn_blocking(query_live_mounts)
                .await
                .unwrap_or_default();
            if let Some(lm) = live.get(&norm_dev) {
                let live_path = PathBuf::from(&lm.mount_point);
                if live_path == mount_path {
                    return Ok(MountCmdOutcome::AlreadyMounted(live_path));
                }
                let updated = if ignore_permissions || (read_only && !lm.read_only) {
                    let ok = try_remount_update_options(
                        &norm_dev,
                        &live_path,
                        read_only,
                        ignore_permissions,
                    )
                    .await;
                    if !ok && read_only && !lm.read_only && ignore_permissions {
                        let _ = try_remount_update_options(&norm_dev, &live_path, false, true)
                            .await;
                    }
                    ok
                } else {
                    true
                };
                if !updated && read_only && !lm.read_only {
                    info!(
                        "adopted race-automounted encrypted volume {} at {} in-place (RO enforced via QEMU O_RDONLY overlay, agent EROFS, and host FUSE)",
                        norm_dev,
                        live_path.display()
                    );
                } else {
                    info!(
                        "adopted race-automounted encrypted volume {} at {} (avoiding re-lock on unmount)",
                        norm_dev,
                        live_path.display()
                    );
                }
                return Ok(MountCmdOutcome::AlreadyMounted(live_path));
            }
        }

        if !should_retry_mount_failure(program, attempt, &out.stdout, &out.stderr) {
            return Ok(MountCmdOutcome::Output(out));
        }
        let busy = is_resource_busy_output(&out.stdout, &out.stderr);
        // Check live kernel mounts: either already mounted at target or `diskarbitrationd`
        // raced in and auto-mounted elsewhere (e.g. `/Volumes/<Name>`).
        let live = tokio::task::spawn_blocking(query_live_mounts)
            .await
            .unwrap_or_default();
        if let Some(lm) = live.get(&norm_dev) {
            let live_path = PathBuf::from(&lm.mount_point);
            if live_path == mount_path {
                info!(
                    "{} {} returned non-zero but {} is already mounted at {}",
                    program,
                    args.join(" "),
                    norm_dev,
                    live_path.display()
                );
                return Ok(MountCmdOutcome::AlreadyMounted(live_path));
            }
            if is_encrypted {
                warn!(
                    "{} {} failed while encrypted {} is mounted at {} with mismatched flags; skipping umount to avoid re-lock",
                    program,
                    args.join(" "),
                    norm_dev,
                    lm.mount_point
                );
                return Ok(MountCmdOutcome::Output(out));
            }
            warn!(
                "{} {} failed (busy={}) because {} was auto-mounted at {}; unmounting and retrying (attempt {}/{})",
                program,
                args.join(" "),
                busy,
                norm_dev,
                lm.mount_point,
                attempt,
                if busy { 4 } else { 3 }
            );
            let um_args: &[&str] = if attempt >= 2 {
                &["-f", lm.mount_point.as_str()]
            } else {
                &[lm.mount_point.as_str()]
            };
            let _ = run_cmd(UMOUNT_BIN, um_args).await;
            if busy {
                continue;
            }
        } else {
            let stderr_trim = String::from_utf8_lossy(&out.stderr).trim().to_string();
            warn!(
                "{} {} failed (busy={}, attempt {}/{}): {}; retrying in 150ms",
                program,
                args.join(" "),
                busy,
                attempt,
                if busy { 4 } else { 3 },
                stderr_trim
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    unreachable!("loop returns when attempt reaches max")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MountSpec {
    fs: &'static str,
    direct_bin: &'static str,
    read_only: bool,
    ignore_permissions: bool,
}

fn resolve_mount_spec(
    fs_type: &str,
    read_only: bool,
    ignore_permissions: bool,
) -> Result<MountSpec, DiskError> {
    let (fs, direct_bin, force_ro, supports_noowners) = match fs_type {
        "apfs" => ("apfs", MOUNT_APFS_BIN, false, true),
        "hfs" => ("hfs", MOUNT_HFS_BIN, false, true),
        "exfat" => ("exfat", MOUNT_EXFAT_BIN, false, false),
        "msdos" => ("msdos", MOUNT_MSDOS_BIN, false, false),
        "ntfs" => ("ntfs", MOUNT_NTFS_BIN, true, false),
        "cd9660" => ("cd9660", MOUNT_CD9660_BIN, true, false),
        "udf" => ("udf", MOUNT_UDF_BIN, true, false),
        other => {
            return Err(DiskError::new(
                darwin_errno::ENOTSUP,
                format!("unsupported filesystem type for mount: {other}"),
            ));
        }
    };
    Ok(MountSpec {
        fs,
        direct_bin,
        read_only: read_only || force_ro,
        ignore_permissions: ignore_permissions && supports_noowners,
    })
}

fn check_ntfs_mount_available(mount_ntfs_path: &Path) -> Result<(), DiskError> {
    if !mount_ntfs_path.exists() {
        return Err(DiskError::new(darwin_errno::ENOTSUP, NTFS_UNSUPPORTED_MSG));
    }
    Ok(())
}

fn build_mount_opts(spec: &MountSpec) -> String {
    let mut opts = Vec::new();
    if spec.read_only {
        opts.push("rdonly");
    }
    if spec.ignore_permissions {
        opts.push("noowners");
    }
    opts.join(",")
}

fn build_direct_mount_args<'a>(
    opt_str: &'a str,
    dev_node: &'a str,
    mnt_str: &'a str,
) -> Vec<&'a str> {
    let mut direct_args = Vec::new();
    if !opt_str.is_empty() {
        direct_args.push("-o");
        direct_args.push(opt_str);
    }
    direct_args.push(dev_node);
    direct_args.push(mnt_str);
    direct_args
}

async fn mount_single_volume(
    dev_id: &str,
    fs_type: &str,
    mount_path: &Path,
    read_only: bool,
    ignore_permissions: bool,
    is_encrypted: bool,
) -> Result<PathBuf, DiskError> {
    let spec = resolve_mount_spec(fs_type, read_only, ignore_permissions)?;
    if spec.fs == "ntfs" {
        check_ntfs_mount_available(Path::new(MOUNT_NTFS_BIN))?;
    }
    let fs = spec.fs;
    let direct_bin = spec.direct_bin;
    let effective_ro = spec.read_only;
    let effective_ignore_perms = spec.ignore_permissions;

    let dev_node = format!("/dev/{}", normalize_dev_id(dev_id));
    let mnt_str = mount_path.to_string_lossy().into_owned();
    let opt_str = build_mount_opts(&spec);

    // Attempt 1 (FAST PATH): invoke `/sbin/mount_<fs>` directly to avoid `/sbin/mount` / `diskutil` overhead.
    if Path::new(direct_bin).exists() {
        let direct_args = build_direct_mount_args(&opt_str, &dev_node, &mnt_str);

        match run_mount_cmd_retry_busy(
            dev_id,
            mount_path,
            direct_bin,
            &direct_args,
            is_encrypted,
            effective_ro,
            effective_ignore_perms,
        )
        .await?
        {
            MountCmdOutcome::AlreadyMounted(actual) => return Ok(actual),
            MountCmdOutcome::Output(out) if out.status.success() => {
                if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
                    info!(
                        "mounted {} via {} opts=[{}] at {}",
                        dev_node,
                        direct_bin,
                        opt_str,
                        actual.display()
                    );
                    return Ok(actual);
                }
                warn!(
                    "{} {} exited 0 but {} is not mounted; trying fallback",
                    direct_bin, dev_node, mnt_str
                );
            }
            MountCmdOutcome::Output(out) => {
                warn!(
                    "{} {} failed ({}): {}",
                    direct_bin,
                    dev_node,
                    opt_str,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
    }

    // Attempt 2: `/sbin/mount -t <fs> [-o rdonly,noowners] /dev/<dev> <mount_path>`
    let mut mount_args: Vec<&str> = vec!["-t", fs];
    if !opt_str.is_empty() {
        mount_args.push("-o");
        mount_args.push(&opt_str);
    }
    mount_args.push(&dev_node);
    mount_args.push(&mnt_str);

    if Path::new(MOUNT_BIN).exists() {
        match run_mount_cmd_retry_busy(
            dev_id,
            mount_path,
            MOUNT_BIN,
            &mount_args,
            is_encrypted,
            effective_ro,
            effective_ignore_perms,
        )
        .await?
        {
            MountCmdOutcome::AlreadyMounted(actual) => return Ok(actual),
            MountCmdOutcome::Output(out) if out.status.success() => {
                if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
                    info!(
                        "mounted {} ({}) via `mount -t {}` opts=[{}] at {}",
                        dev_node,
                        fs,
                        fs,
                        opt_str,
                        actual.display()
                    );
                    return Ok(actual);
                }
                warn!(
                    "mount -t {} {} exited 0 but {} is not mounted; trying fallback",
                    fs, dev_node, mnt_str
                );
            }
            MountCmdOutcome::Output(out) => {
                warn!(
                    "mount -t {} {} failed ({}): {}",
                    fs,
                    dev_node,
                    opt_str,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
    }

    // Attempt 3: Fallback to `/usr/sbin/diskutil mount [readOnly] [-mountOptions noowners] -mountPoint <path> <dev>`
    let mut du_args: Vec<&str> = vec!["mount"];
    if effective_ro {
        du_args.push("readOnly");
    }
    if effective_ignore_perms {
        du_args.push("-mountOptions");
        du_args.push("noowners");
    }
    du_args.push("-mountPoint");
    du_args.push(&mnt_str);
    du_args.push(dev_id);

    match run_mount_cmd_retry_busy(
        dev_id,
        mount_path,
        DISKUTIL_BIN,
        &du_args,
        is_encrypted,
        effective_ro,
        effective_ignore_perms,
    )
    .await?
    {
        MountCmdOutcome::AlreadyMounted(actual) => return Ok(actual),
        MountCmdOutcome::Output(out) if out.status.success() => {
            if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
                if actual != mount_path {
                    warn!(
                        "diskutil mount -mountPoint {} mounted {} at {} instead",
                        mnt_str,
                        dev_id,
                        actual.display()
                    );
                } else {
                    info!(
                        "mounted {} via diskutil mount (read_only={}, noowners={}) at {}",
                        dev_id, read_only, ignore_permissions, mnt_str
                    );
                }
                return Ok(actual);
            }
            warn!(
                "diskutil mount -mountPoint {} {} exited 0 as a no-op (not mounted); trying minimal diskutil mount",
                mnt_str, dev_id
            );
        }
        MountCmdOutcome::Output(out) => {
            warn!(
                "diskutil mount -mountPoint {} {} failed: {}",
                mnt_str,
                dev_id,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    // Attempt 4: Minimal `diskutil mount [readOnly] <dev>` (in case -mountOptions or -mountPoint
    // is unsupported in an older Recovery environment) and inspect resulting MountPoint.
    let mut min_args: Vec<&str> = vec!["mount"];
    if effective_ro {
        min_args.push("readOnly");
    }
    min_args.push(dev_id);

    let min_out = match run_mount_cmd_retry_busy(
        dev_id,
        mount_path,
        DISKUTIL_BIN,
        &min_args,
        is_encrypted,
        effective_ro,
        effective_ignore_perms,
    )
    .await?
    {
        MountCmdOutcome::AlreadyMounted(actual) => return Ok(actual),
        MountCmdOutcome::Output(out) => out,
    };
    if min_out.status.success() {
        if let Some(actual) = verify_mounted_path(dev_id, mount_path).await {
            warn!(
                "mounted {} via fallback diskutil mount at {} (custom mountPoint/options unavailable)",
                dev_id,
                actual.display()
            );
            return Ok(actual);
        }
    }

    let err_msg = String::from_utf8_lossy(&min_out.stderr).trim().to_string();
    Err(DiskError::new(
        darwin_errno::EIO,
        format!("all mount strategies failed for {dev_id}: {err_msg}"),
    ))
}

/// Returns `true` iff the physical disk matching `disk_id` is ejectable or removable.
/// Fixed virtual buses (`virtio-blk`, `nvme`, `ahci`) return `false` so `unmount_all` skips
/// futile `diskutil eject` calls (~800ms) after mandatory `diskutil unmountDisk` succeeds.
pub fn is_disk_ejectable(disks: &[DiskInfo], disk_id: &str) -> bool {
    let target = normalize_dev_id(disk_id);
    disks
        .iter()
        .find(|d| normalize_dev_id(&d.dev_id) == target)
        .map(|d| d.ejectable || d.removable)
        .unwrap_or(false)
}

/// Collects deduplicated whole-disk identifiers that should be passed to `diskutil eject`.
pub fn select_ejectable_whole_disks(active: &[ActiveMount]) -> Vec<String> {
    let mut out = Vec::new();
    for m in active {
        if m.disk_ejectable && !out.contains(&m.disk_id) {
            out.push(m.disk_id.clone());
        }
    }
    out
}

/// Strictly unmounts all managed volumes, issues `libc::sync()`, runs `diskutil unmountDisk`
/// (mandatory exit 0), and performs best-effort `diskutil eject`.
pub async fn unmount_all(
    registry: &MountRegistry,
    req: &UnmountAllRequest,
) -> Result<UnmountAllResponse, DiskError> {
    invalidate_list_cache();
    let active = registry.snapshot();

    // Flush XNU unified buffer cache before unmounting.
    unsafe {
        libc::sync();
    }

    let mut unmounted_volumes = Vec::new();
    let mut warnings = Vec::new();
    let mut whole_disks: Vec<String> = Vec::new();
    let mut containers: Vec<String> = Vec::new();

    for m in &active {
        if !whole_disks.contains(&m.disk_id) {
            whole_disks.push(m.disk_id.clone());
        }
        if let Some(ref c) = m.container_dev {
            if !containers.contains(c) {
                containers.push(c.clone());
            }
        }

        let target = m.mount_path.to_string_lossy().into_owned();
        let mut ok = false;
        let out = run_cmd(DISKUTIL_BIN, &["unmount", &target]).await?;
        if out.status.success() {
            ok = true;
        } else {
            if let Ok(um_out) = run_cmd(UMOUNT_BIN, &[&target]).await {
                if um_out.status.success() {
                    ok = true;
                }
            }
            if !ok && req.force {
                let force_out = run_cmd(DISKUTIL_BIN, &["unmount", "force", &target]).await?;
                if force_out.status.success() {
                    ok = true;
                } else {
                    let um_out = run_cmd(UMOUNT_BIN, &["-f", &target]).await?;
                    if um_out.status.success() {
                        ok = true;
                    }
                }
            }
        }

        if ok {
            unmounted_volumes.push(m.dev_id.clone());
        } else {
            let msg = format!(
                "diskutil unmount {} returned non-zero: {}",
                m.dev_id,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            warn!("{}", msg);
            warnings.push(msg);
        }
    }

    // Mandatory `diskutil unmountDisk` on each involved container/physical disk.
    for c in &containers {
        let out = run_cmd(DISKUTIL_BIN, &["unmountDisk", c]).await?;
        if !out.status.success() && req.force {
            let fout = run_cmd(DISKUTIL_BIN, &["unmountDisk", "force", c]).await?;
            if !fout.status.success() {
                return Err(DiskError::new(
                    darwin_errno::EBUSY,
                    format!(
                        "diskutil unmountDisk force {c} failed: {}",
                        String::from_utf8_lossy(&fout.stderr).trim()
                    ),
                ));
            }
        } else if !out.status.success() {
            return Err(DiskError::new(
                darwin_errno::EBUSY,
                format!(
                    "diskutil unmountDisk {c} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
    }

    for disk in &whole_disks {
        let out = run_cmd(DISKUTIL_BIN, &["unmountDisk", disk]).await?;
        if !out.status.success() {
            if req.force {
                let fout = run_cmd(DISKUTIL_BIN, &["unmountDisk", "force", disk]).await?;
                if !fout.status.success() {
                    return Err(DiskError::new(
                        darwin_errno::EBUSY,
                        format!(
                            "diskutil unmountDisk force {disk} failed: {}",
                            String::from_utf8_lossy(&fout.stderr).trim()
                        ),
                    ));
                }
            } else {
                return Err(DiskError::new(
                    darwin_errno::EBUSY,
                    format!(
                        "diskutil unmountDisk {disk} failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                ));
            }
        }
    }

    // Best-effort `diskutil eject` after `unmountDisk` has succeeded, ONLY for ejectable/removable
    // physical disks (skipping fixed virtual buses like `virtio-blk` saves ~800ms per eject).
    let ejectable_disks = select_ejectable_whole_disks(&active);
    let mut eject_attempted = false;
    let mut eject_succeeded = false;
    if req.eject && !ejectable_disks.is_empty() {
        eject_attempted = true;
        let mut all_ejected = true;
        for disk in &ejectable_disks {
            let out = run_cmd(DISKUTIL_BIN, &["eject", disk]).await?;
            if !out.status.success() {
                all_ejected = false;
                let msg = format!(
                    "diskutil eject {disk} returned non-zero (best-effort on fixed/virtual bus): {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                warn!("{}", msg);
                warnings.push(msg);
            }
        }
        eject_succeeded = all_ejected;
    } else if req.eject && !whole_disks.is_empty() {
        debug!(
            "skipping diskutil eject for non-ejectable virtual disk(s): {:?}",
            whole_disks
        );
    }

    // Final sync & clean registry
    unsafe {
        libc::sync();
    }
    registry.clear();
    invalidate_list_cache();

    Ok(UnmountAllResponse {
        unmounted_volumes,
        eject_attempted,
        eject_succeeded,
        warnings,
    })
}

/// Unmounts, syncs, closes FDs, and optionally ejects ONLY the requested disk and volume IDs,
/// leaving all other simultaneously mounted disks in the shared VM untouched.
pub async fn unmount_disk(
    registry: &MountRegistry,
    fs: &FsState,
    req: &UnmountDiskRequest,
) -> Result<UnmountAllResponse, DiskError> {
    let norm_disk = normalize_dev_id(&req.disk_id);
    if norm_disk.is_empty() && req.vol_ids.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "disk_id or vol_ids must not be empty",
        ));
    }

    invalidate_list_cache();

    let matched: Vec<ActiveMount> = registry
        .snapshot()
        .into_iter()
        .filter(|m| {
            (!norm_disk.is_empty() && dev_belongs_to_disk(&m.disk_id, &norm_disk))
                || req.vol_ids.contains(&m.vol_id)
        })
        .collect();

    let mut target_vol_ids = req.vol_ids.clone();
    for m in &matched {
        if !target_vol_ids.contains(&m.vol_id) {
            target_vol_ids.push(m.vol_id);
        }
    }

    if let Err(e) = fs.sync_volume_ids(&target_vol_ids) {
        warn!("sync_volume_ids({target_vol_ids:?}) reported errno {e} before unmount_disk");
    }
    if let Err(e) = fs.close_volume_ids(&target_vol_ids) {
        warn!("close_volume_ids({target_vol_ids:?}) reported errno {e} before unmount_disk");
    }

    let mut unmounted_volumes = Vec::new();
    let mut warnings = Vec::new();
    let mut containers: Vec<String> = Vec::new();
    let mut whole_disks: Vec<String> = Vec::new();
    let mut ejectable_disks: Vec<String> = Vec::new();

    if !norm_disk.is_empty() {
        whole_disks.push(norm_disk.clone());
    }

    for m in &matched {
        let m_disk = normalize_dev_id(&m.disk_id);
        if norm_disk.is_empty() && !m_disk.is_empty() && !whole_disks.contains(&m_disk) {
            whole_disks.push(m_disk.clone());
        }
        if m.disk_ejectable
            && !m_disk.is_empty()
            && (norm_disk.is_empty() || dev_belongs_to_disk(&m_disk, &norm_disk))
            && !ejectable_disks.contains(&m_disk)
        {
            ejectable_disks.push(m_disk.clone());
        }
        if let Some(ref c) = m.container_dev {
            let norm_c = normalize_dev_id(c);
            if !norm_c.is_empty() && norm_c != norm_disk && !containers.contains(&norm_c) {
                containers.push(norm_c);
            }
        }

        let target = m.mount_path.to_string_lossy().into_owned();
        let mut ok = false;
        let out = run_cmd(DISKUTIL_BIN, &["unmount", &target]).await?;
        if out.status.success() {
            ok = true;
        } else {
            if let Ok(um_out) = run_cmd(UMOUNT_BIN, &[&target]).await {
                if um_out.status.success() {
                    ok = true;
                }
            }
            if !ok && req.force {
                let force_out = run_cmd(DISKUTIL_BIN, &["unmount", "force", &target]).await?;
                if force_out.status.success() {
                    ok = true;
                } else {
                    let um_out = run_cmd(UMOUNT_BIN, &["-f", &target]).await?;
                    if um_out.status.success() {
                        ok = true;
                    }
                }
            }
        }

        if ok {
            unmounted_volumes.push(m.dev_id.clone());
        } else {
            let msg = format!(
                "diskutil unmount {} returned non-zero: {}",
                m.dev_id,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            warn!("{}", msg);
            warnings.push(msg);
        }
    }

    for c in &containers {
        let c_path = dev_node_path(c);
        let out = run_cmd(DISKUTIL_BIN, &["unmountDisk", &c_path]).await?;
        if !out.status.success() && req.force {
            let fout = run_cmd(DISKUTIL_BIN, &["unmountDisk", "force", &c_path]).await?;
            if !fout.status.success() {
                return Err(DiskError::new(
                    darwin_errno::EBUSY,
                    format!(
                        "diskutil unmountDisk force {c_path} failed: {}",
                        String::from_utf8_lossy(&fout.stderr).trim()
                    ),
                ));
            }
        } else if !out.status.success() {
            return Err(DiskError::new(
                darwin_errno::EBUSY,
                format!(
                    "diskutil unmountDisk {c_path} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
    }

    for disk in &whole_disks {
        let disk_path = dev_node_path(disk);
        let out = run_cmd(DISKUTIL_BIN, &["unmountDisk", &disk_path]).await?;
        if !out.status.success() {
            if req.force {
                let fout = run_cmd(DISKUTIL_BIN, &["unmountDisk", "force", &disk_path]).await?;
                if !fout.status.success() {
                    return Err(DiskError::new(
                        darwin_errno::EBUSY,
                        format!(
                            "diskutil unmountDisk force {disk_path} failed: {}",
                            String::from_utf8_lossy(&fout.stderr).trim()
                        ),
                    ));
                }
            } else {
                return Err(DiskError::new(
                    darwin_errno::EBUSY,
                    format!(
                        "diskutil unmountDisk {disk_path} failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                ));
            }
        }
    }

    let mut eject_attempted = false;
    let mut eject_succeeded = false;
    if req.eject && !ejectable_disks.is_empty() {
        eject_attempted = true;
        let mut all_ejected = true;
        for disk in &ejectable_disks {
            let disk_path = dev_node_path(disk);
            let out = run_cmd(DISKUTIL_BIN, &["eject", &disk_path]).await?;
            if !out.status.success() {
                all_ejected = false;
                let msg = format!(
                    "diskutil eject {disk_path} returned non-zero: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                warn!("{}", msg);
                warnings.push(msg);
            }
        }
        eject_succeeded = all_ejected;
    } else if req.eject && !whole_disks.is_empty() {
        debug!(
            "skipping diskutil eject for non-ejectable disk(s): {:?}",
            whole_disks
        );
    }

    unsafe {
        libc::sync();
    }
    registry.remove_disk_mounts(&req.disk_id, &req.vol_ids);
    let _ = fs.close_volume_ids(&target_vol_ids);
    invalidate_list_cache();

    Ok(UnmountAllResponse {
        unmounted_volumes,
        eject_attempted,
        eject_succeeded,
        warnings,
    })
}

/// Strictly validates and normalizes a `target_dev` for `fsck_apfs` / `fsck_hfs`.
///
/// Only accepts `disk[0-9]+(s[0-9]+)*` (optionally prefixed with `/dev/` or `rdisk`),
/// rejecting path traversal, flags, shell metacharacters, or empty inputs.
pub fn validate_fsck_dev_id(raw: &str) -> Result<String, DiskError> {
    let dev = normalize_dev_id(raw);
    if !is_valid_bsd_disk_ident(&dev) {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            format!("invalid target_dev for fsck: {raw}"),
        ));
    }
    Ok(dev)
}

fn is_valid_bsd_disk_ident(dev: &str) -> bool {
    let Some(rest) = dev.strip_prefix("disk") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let mut parts = rest.split('s');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    true
}

/// Returns the conflicting mounted device identifier if `target_dev` (or any child volume
/// hosted on it) is currently mounted in `registry_mounts` or `live_mounts`.
pub fn find_mounted_conflict(
    target_dev: &str,
    registry_mounts: &[ActiveMount],
    live_mounts: &HashMap<String, LiveMountInfo>,
) -> Option<String> {
    let target = normalize_dev_id(target_dev);
    if target.is_empty() {
        return None;
    }
    for m in registry_mounts {
        let m_dev = normalize_dev_id(&m.dev_id);
        let m_disk = normalize_dev_id(&m.disk_id);
        let m_cont = m.container_dev.as_deref().map(normalize_dev_id);
        if m_dev == target
            || dev_belongs_to_disk(&m_dev, &target)
            || (!m_disk.is_empty() && (m_disk == target || dev_belongs_to_disk(&m_disk, &target)))
            || m_cont
                .as_deref()
                .is_some_and(|c| !c.is_empty() && (c == target || dev_belongs_to_disk(c, &target)))
        {
            return Some(if !m_dev.is_empty() { m_dev } else { target });
        }
    }
    for mounted_dev in live_mounts.keys() {
        let m_dev = normalize_dev_id(mounted_dev);
        if m_dev == target || dev_belongs_to_disk(&m_dev, &target) {
            return Some(m_dev);
        }
    }
    None
}

/// Parses `fsck_apfs` / `fsck_hfs` exit status and output into `(clean, repaired, summary)`.
pub fn analyze_fsck_output(
    fs_type: &str,
    repair: bool,
    exit_code: i32,
    output: &str,
) -> (bool, bool, String) {
    let _fs_label = match fs_type.trim().to_ascii_lowercase().as_str() {
        "hfs" | "hfs+" | "hfsx" => "HFS+",
        _ => "APFS",
    };
    let lower = output.to_ascii_lowercase();

    let has_repaired = lower.contains("was repaired successfully")
        || lower.contains("repaired successfully")
        || lower.contains("has been repaired")
        || lower.contains("volume was modified");
    let has_ok = lower.contains("appears to be ok");
    let has_incomplete_or_failed = lower.contains("could not be verified completely")
        || lower.contains("could not be repaired")
        || lower.contains("verification failed")
        || lower.contains("check failed");
    let has_error = lower.contains("error:")
        || lower.contains("corrupt")
        || lower.contains("invalid node")
        || lower.contains("invalid b-tree")
        || lower.contains("warning: overallocation")
        || lower.contains("cross-linked")
        || lower.contains("orphan");

    let repaired = repair && exit_code == 0 && has_repaired;
    let clean = exit_code == 0 && !has_incomplete_or_failed && (repaired || !has_error);

    let summary = if repaired {
        "文件系统已成功修复，卷状态恢复正常".to_string()
    } else if clean {
        if repair {
            "文件系统状态正常，无需修复".to_string()
        } else if has_ok || output.trim().is_empty() {
            "文件系统体检通过，卷状态正常".to_string()
        } else {
            "文件系统体检通过，未发现异常".to_string()
        }
    } else if repair {
        if lower.contains("could not be repaired") {
            "文件系统修复失败，卷仍存在损坏".to_string()
        } else if exit_code != 0 {
            format!("文件系统修复未完成（退出码 {exit_code}），请查看详细日志")
        } else {
            "文件系统修复未能完全验证，请查看详细日志".to_string()
        }
    } else if lower.contains("could not be verified completely") {
        "文件系统未能完成完整校验，建议以离线模式修复".to_string()
    } else if exit_code != 0 {
        format!("文件系统体检发现异常（退出码 {exit_code}），建议执行离线修复")
    } else {
        "文件系统体检发现潜在问题，建议执行离线修复".to_string()
    };

    (clean, repaired, summary)
}

/// Runs `/sbin/fsck_apfs` or `/sbin/fsck_hfs` in verify (`-n [-l]`) or offline repair (`-y` / `-fy`) mode.
pub async fn fsck_check(
    registry: &MountRegistry,
    req: &FsckCheckRequest,
) -> Result<FsckCheckResponse, DiskError> {
    let dev = validate_fsck_dev_id(&req.target_dev)?;
    let dev_path = format!("/dev/{dev}");
    let fs_lower = req.fs_type.trim().to_ascii_lowercase();
    let (bin, is_hfs) = match fs_lower.as_str() {
        "apfs" | "" => (FSCK_APFS_BIN, false),
        "hfs" | "hfs+" | "hfsx" => (FSCK_HFS_BIN, true),
        other => {
            return Err(DiskError::new(
                darwin_errno::EINVAL,
                format!("unsupported fs_type for fsck_check: {other}"),
            ));
        }
    };

    if req.repair {
        let reg_mounts = registry.snapshot();
        let live_mounts = query_live_mounts();
        if let Some(conflict) = find_mounted_conflict(&dev, &reg_mounts, &live_mounts) {
            return Err(DiskError::new(
                darwin_errno::EBUSY,
                format!(
                    "refusing repair fsck on mounted device /dev/{dev}: /dev/{conflict} is still mounted"
                ),
            ));
        }
    }

    let (mode, timeout, args): (&str, Duration, Vec<&str>) = if req.repair {
        let flag = if is_hfs { "-fy" } else { "-y" };
        ("repair", FSCK_REPAIR_TIMEOUT, vec![flag, &dev_path])
    } else {
        let mut a = vec!["-n"];
        if req.live {
            a.push("-l");
        }
        a.push(&dev_path);
        ("verify", FSCK_VERIFY_TIMEOUT, a)
    };

    let started = Instant::now();
    let out = run_cmd_with_timeout(bin, &args, timeout).await?;
    let duration_ms = started.elapsed().as_millis() as u64;
    let exit_code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, false) => format!("{}\n{}", stdout.trim_end(), stderr.trim_end()),
        (false, true) => stdout.trim_end().to_string(),
        (true, false) => stderr.trim_end().to_string(),
        (true, true) => String::new(),
    };

    let (clean, repaired, summary) =
        analyze_fsck_output(&fs_lower, req.repair, exit_code, &combined);

    Ok(FsckCheckResponse {
        exit_code,
        output: combined,
        mode: mode.to_string(),
        clean,
        repaired,
        summary,
        duration_ms,
    })
}

/// Pure plist parser for `diskutil apfs listSnapshots -plist <dev_id>`.
pub fn parse_apfs_snapshots_dict(dict: &plist::Dictionary) -> Vec<ApfsSnapshotInfo> {
    let mut out = Vec::new();
    let Some(arr) = dict_array(dict, "Snapshots") else {
        return out;
    };
    for item in arr {
        let Some(sd) = item.as_dictionary() else {
            continue;
        };
        let Some(name) = dict_str(sd, "SnapshotName")
            .or_else(|| dict_str(sd, "Name"))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let uuid = dict_str(sd, "SnapshotUUID")
            .or_else(|| dict_str(sd, "UUID"))
            .unwrap_or_default();
        let xid = dict_u64(sd, "SnapshotXID").or_else(|| dict_u64(sd, "XID"));
        let purgeable = dict_bool(sd, "Purgeable").or_else(|| dict_bool(sd, "SnapshotPurgeable"));
        out.push(ApfsSnapshotInfo {
            name,
            uuid,
            xid,
            purgeable,
        });
    }
    out
}

/// Lists APFS local snapshots on `req.dev_id` via `diskutil apfs listSnapshots -plist <dev_id>`.
pub async fn list_snapshots(
    req: &ListSnapshotsRequest,
) -> Result<ListSnapshotsResponse, DiskError> {
    let dev_id = normalize_dev_id(&req.dev_id);
    if dev_id.is_empty() {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "dev_id must not be empty",
        ));
    }

    let out = run_cmd(DISKUTIL_BIN, &["apfs", "listSnapshots", "-plist", &dev_id]).await?;
    if !out.status.success() {
        let combined = format!(
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let lower = combined.to_ascii_lowercase();
        if lower.contains("no snapshots") {
            return Ok(ListSnapshotsResponse {
                dev_id,
                snapshots: Vec::new(),
            });
        }
        if lower.contains("unable to find") || lower.contains("not an apfs") {
            return Err(DiskError::new(
                darwin_errno::ENOENT,
                format!("APFS volume {dev_id} not found: {}", combined.trim()),
            ));
        }
        return Err(DiskError::new(
            darwin_errno::EIO,
            format!(
                "diskutil apfs listSnapshots {dev_id} failed ({:?}): {}",
                out.status.code(),
                combined.trim()
            ),
        ));
    }

    let dict = parse_plist_dict(&out.stdout)?;
    let snapshots = parse_apfs_snapshots_dict(&dict);
    Ok(ListSnapshotsResponse { dev_id, snapshots })
}

#[cfg(target_os = "macos")]
extern "C" {
    fn fs_snapshot_create(
        dirfd: libc::c_int,
        name: *const libc::c_char,
        flags: u32,
    ) -> libc::c_int;
}

/// Creates a local APFS snapshot on a mounted APFS volume using Darwin `fs_snapshot_create(2)`
/// (works in macOS Recovery where `tmutil` is absent).
pub async fn create_snapshot(
    registry: &MountRegistry,
    req: &CreateSnapshotRequest,
) -> Result<CreateSnapshotResponse, DiskError> {
    let dev_id = normalize_dev_id(&req.dev_id);
    let snapshot_name = req.snapshot_name.trim().to_string();
    if dev_id.is_empty()
        || snapshot_name.is_empty()
        || snapshot_name.contains('/')
        || snapshot_name.contains('\0')
    {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "dev_id and snapshot_name must be non-empty and must not contain '/' or NUL",
        ));
    }

    // Locate mounted path from MountRegistry first, then live kernel mount table, then diskutil info.
    let mut mount_path: Option<PathBuf> = registry
        .snapshot()
        .into_iter()
        .find(|m| normalize_dev_id(&m.dev_id) == dev_id && !m.read_only)
        .or_else(|| {
            registry
                .snapshot()
                .into_iter()
                .find(|m| normalize_dev_id(&m.dev_id) == dev_id)
        })
        .map(|m| m.mount_path);

    if mount_path.is_none() {
        let live = tokio::task::spawn_blocking(query_live_mounts)
            .await
            .unwrap_or_default();
        if let Some(lm) = live.get(&dev_id) {
            mount_path = Some(PathBuf::from(&lm.mount_point));
        }
    }

    if mount_path.is_none() {
        if let Some(info) = query_disk_info(&dev_id).await {
            if let Some(mp) = info.mount_point {
                mount_path = Some(PathBuf::from(mp));
            }
        }
    }

    let Some(mp) = mount_path else {
        return Err(DiskError::new(
            darwin_errno::ENOENT,
            format!("volume {dev_id} is not mounted; mount it before creating a snapshot"),
        ));
    };

    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dev_clone = dev_id.clone();
        let snap_clone = snapshot_name.clone();
        tokio::task::spawn_blocking(move || -> Result<(), DiskError> {
            let c_dir = CString::new(mp.as_os_str().as_bytes()).map_err(|_| {
                DiskError::new(darwin_errno::EINVAL, "invalid mount path containing NUL")
            })?;
            let c_name = CString::new(snap_clone.as_str()).map_err(|_| {
                DiskError::new(darwin_errno::EINVAL, "invalid snapshot name containing NUL")
            })?;
            let dirfd = unsafe {
                libc::open(
                    c_dir.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if dirfd < 0 {
                let raw = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(darwin_errno::EIO);
                return Err(DiskError::new(
                    raw,
                    format!(
                        "failed to open mount dir {} for {}: errno {}",
                        mp.display(),
                        dev_clone,
                        raw
                    ),
                ));
            }
            let rc = unsafe { fs_snapshot_create(dirfd, c_name.as_ptr(), 0) };
            let raw_err = if rc != 0 {
                std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(darwin_errno::EIO)
            } else {
                0
            };
            unsafe {
                libc::close(dirfd);
            }
            if rc != 0 {
                return Err(DiskError::new(
                    raw_err,
                    format!(
                        "fs_snapshot_create({}, {}) failed: errno {}",
                        dev_clone, snap_clone, raw_err
                    ),
                ));
            }
            Ok(())
        })
        .await
        .map_err(|e| {
            DiskError::new(
                darwin_errno::EIO,
                format!("fs_snapshot_create task panicked: {e}"),
            )
        })??;

        info!("created APFS snapshot '{}' on {}", snapshot_name, dev_id);
        Ok(CreateSnapshotResponse {
            dev_id,
            snapshot_name,
            created: true,
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = mp;
        Err(DiskError::new(
            darwin_errno::ENOTSUP,
            "APFS snapshot creation requires macOS",
        ))
    }
}

/// Mounts an APFS local snapshot read-only at `/Volumes/anymacfs/snap_<vol_id>` via
/// `/sbin/mount_apfs -s <snapshot_name> -o rdonly[,noowners] /dev/<dev_id> <mount_path>`,
/// registers it in `MountRegistry` (`read_only: true`, `disk_ejectable: false`), and returns
/// `MountVolumesResponse`.
pub async fn mount_snapshot(
    registry: &MountRegistry,
    req: &MountSnapshotRequest,
) -> Result<MountVolumesResponse, DiskError> {
    let dev_id = normalize_dev_id(&req.dev_id);
    let snapshot_name = req.snapshot_name.trim().to_string();
    if dev_id.is_empty()
        || snapshot_name.is_empty()
        || snapshot_name.contains('/')
        || snapshot_name.contains('\0')
    {
        return Err(DiskError::new(
            darwin_errno::EINVAL,
            "dev_id and snapshot_name must be non-empty and must not contain '/' or NUL",
        ));
    }

    // Best-effort resolve volume metadata (name, uuid, container_dev, physical disk_id).
    let mut vol_name = dev_id.clone();
    let mut vol_uuid = String::new();
    let mut vol_role = "None".to_string();
    let mut container_dev: Option<String> = parent_whole_disk_id(&dev_id);
    let mut disk_id = container_dev.clone().unwrap_or_else(|| dev_id.clone());
    let mut cap_fallback = 0u64;
    let mut free_fallback = 0u64;

    if let Ok(list) = list_disks_filtered(None).await {
        'outer: for cont in &list.containers {
            for v in &cont.volumes {
                if normalize_dev_id(&v.dev_id) == dev_id {
                    vol_name = v.name.clone();
                    vol_uuid = v.uuid.clone();
                    vol_role = v.role.clone();
                    container_dev = Some(cont.container_dev.clone());
                    if let Some(first_store) = cont.physical_store.split(',').find(|s| !s.is_empty())
                    {
                        disk_id = parent_whole_disk_id(first_store)
                            .unwrap_or_else(|| normalize_dev_id(first_store));
                    }
                    cap_fallback = v.capacity_bytes;
                    free_fallback = v.free_bytes;
                    break 'outer;
                }
            }
        }
    }

    let vol_id = registry.allocate_vol_id();
    let mount_path = PathBuf::from(format!("{SNAPSHOT_MOUNT_BASE_DIR}/snap_{vol_id}"));
    let mp_create = mount_path.clone();
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&mp_create))
        .await
        .map_err(|e| {
            DiskError::new(
                darwin_errno::EIO,
                format!("create_dir_all task panicked: {e}"),
            )
        })?
        .map_err(|e| {
            DiskError::new(
                darwin_errno::EIO,
                format!(
                    "failed to create snapshot mount directory {}: {e}",
                    mount_path.display()
                ),
            )
        })?;

    let opt_str = if req.ignore_permissions {
        "rdonly,noowners"
    } else {
        "rdonly"
    };
    let dev_node = format!("/dev/{dev_id}");
    let mnt_str = mount_path.to_string_lossy().into_owned();
    let args = ["-s", snapshot_name.as_str(), "-o", opt_str, &dev_node, &mnt_str];

    let mut last_err_msg = String::new();
    let mut last_errno = darwin_errno::EIO;
    let mut mounted = false;

    for attempt in 1..=3 {
        let out = run_cmd(MOUNT_APFS_BIN, &args).await?;
        if out.status.success() {
            let check_mp = mount_path.clone();
            let active = tokio::task::spawn_blocking(move || is_mount_point_active(&check_mp))
                .await
                .unwrap_or(false);
            if active {
                mounted = true;
                break;
            }
            last_err_msg = format!(
                "{MOUNT_APFS_BIN} exited 0 but {} is not active",
                mount_path.display()
            );
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let combined = if stderr.is_empty() { stdout } else { stderr };
            let lower = combined.to_ascii_lowercase();
            last_err_msg = combined;
            if lower.contains("no such") || lower.contains("not found") || lower.contains("enoent")
            {
                last_errno = darwin_errno::ENOENT;
                break;
            }
            if is_permanent_mount_error_output(&out.stdout, &out.stderr) {
                last_errno = darwin_errno::EACCES;
                break;
            }
            if is_resource_busy_output(&out.stdout, &out.stderr) {
                last_errno = darwin_errno::EBUSY;
            }
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    if !mounted {
        let _ = std::fs::remove_dir(&mount_path);
        return Err(DiskError::new(
            last_errno,
            format!(
                "failed to mount APFS snapshot '{}' on {}: {}",
                snapshot_name, dev_id, last_err_msg
            ),
        ));
    }

    let stat_path = mount_path.clone();
    let statfs_res = tokio::task::spawn_blocking(move || query_mounted_statfs(&stat_path))
        .await
        .ok()
        .flatten();
    let (block_size, capacity_bytes, free_bytes) = match statfs_res {
        Some((bs, cap, free)) => (bs, if cap > 0 { cap } else { cap_fallback }, free),
        None => (4096, cap_fallback, free_fallback),
    };

    registry.register(ActiveMount {
        vol_id,
        disk_id,
        container_dev,
        dev_id: dev_id.clone(),
        name: vol_name.clone(),
        uuid: vol_uuid.clone(),
        fs_type: "apfs".to_string(),
        role: vol_role.clone(),
        mount_path: mount_path.clone(),
        read_only: true,
        disk_ejectable: false,
    });

    info!(
        "mounted APFS snapshot '{}' on {} read-only at {}",
        snapshot_name,
        dev_id,
        mount_path.display()
    );

    Ok(MountVolumesResponse {
        volumes: vec![MountedVolume {
            vol_id,
            name: vol_name,
            uuid: vol_uuid,
            fs_type: "apfs".to_string(),
            role: vol_role,
            dev_id,
            guest_mount_path: mount_path.to_string_lossy().into_owned(),
            capacity_bytes,
            free_bytes,
            block_size,
            read_only: true,
        }],
    })
}

/// Flushes guest filesystem buffers (`libc::sync()`) and performs best-effort `/usr/sbin/purge`
/// before QEMU takes a `FAST_BOOT` VM snapshot.
pub async fn prepare_snapshot() -> PrepareSnapshotResponse {
    let _ = tokio::task::spawn_blocking(|| unsafe {
        libc::sync();
    })
    .await;

    #[cfg(target_os = "macos")]
    let note = if Path::new(PURGE_BIN).exists() {
        match run_cmd(PURGE_BIN, &[]).await {
            Ok(out) if out.status.success() => Some("synced+purged".to_string()),
            Ok(out) => {
                debug!(
                    "best-effort /usr/sbin/purge returned {:?}: {}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                Some("synced".to_string())
            }
            Err(e) => {
                debug!("best-effort /usr/sbin/purge failed: {}", e);
                Some("synced".to_string())
            }
        }
    } else {
        Some("synced".to_string())
    };

    #[cfg(not(target_os = "macos"))]
    let note = Some("synced".to_string());

    PrepareSnapshotResponse { synced: true, note }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DISKUTIL_LIST_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>AllDisksAndPartitions</key>
    <array>
        <dict>
            <key>Content</key>
            <string>GUID_partition_scheme</string>
            <key>DeviceIdentifier</key>
            <string>disk2</string>
            <key>Partitions</key>
            <array>
                <dict>
                    <key>Content</key>
                    <string>EFI</string>
                    <key>DeviceIdentifier</key>
                    <string>disk2s1</string>
                    <key>Size</key>
                    <integer>209715200</integer>
                </dict>
                <dict>
                    <key>Content</key>
                    <string>Apple_APFS</string>
                    <key>DeviceIdentifier</key>
                    <string>disk2s2</string>
                    <key>Size</key>
                    <integer>10735304704</integer>
                </dict>
                <dict>
                    <key>Content</key>
                    <string>Apple_HFS</string>
                    <key>DeviceIdentifier</key>
                    <string>disk2s3</string>
                    <key>Size</key>
                    <integer>536870912</integer>
                    <key>VolumeName</key>
                    <string>OldHFS</string>
                    <key>VolumeUUID</key>
                    <string>AAAA-BBBB</string>
                </dict>
            </array>
            <key>Size</key>
            <integer>11481907200</integer>
        </dict>
        <dict>
            <key>APFSPhysicalStores</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key>
                    <string>disk2s2</string>
                </dict>
            </array>
            <key>APFSVolumes</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key>
                    <string>disk3s1</string>
                    <key>MountPoint</key>
                    <string>/Volumes/TestVault</string>
                    <key>Size</key>
                    <integer>10735304704</integer>
                    <key>VolumeName</key>
                    <string>TestVault</string>
                    <key>VolumeUUID</key>
                    <string>1111-2222</string>
                </dict>
            </array>
            <key>Content</key>
            <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
            <key>DeviceIdentifier</key>
            <string>disk3</string>
            <key>Size</key>
            <integer>10735304704</integer>
        </dict>
    </array>
</dict>
</plist>"#;

    const SAMPLE_APFS_LIST_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Containers</key>
    <array>
        <dict>
            <key>APFSContainerUUID</key>
            <string>CONT-UUID-1</string>
            <key>CapacityCeiling</key>
            <integer>10735304704</integer>
            <key>CapacityFree</key>
            <integer>8000000000</integer>
            <key>ContainerReference</key>
            <string>disk3</string>
            <key>DesignatedPhysicalStore</key>
            <string>disk2s2</string>
            <key>Volumes</key>
            <array>
                <dict>
                    <key>APFSVolumeUUID</key>
                    <string>1111-2222</string>
                    <key>DeviceIdentifier</key>
                    <string>disk3s1</string>
                    <key>Encryption</key>
                    <true/>
                    <key>Locked</key>
                    <false/>
                    <key>Name</key>
                    <string>TestVault</string>
                    <key>Roles</key>
                    <array>
                        <string>Data</string>
                    </array>
                </dict>
                <dict>
                    <key>APFSVolumeUUID</key>
                    <string>3333-4444</string>
                    <key>DeviceIdentifier</key>
                    <string>disk3s2</string>
                    <key>Encryption</key>
                    <false/>
                    <key>Locked</key>
                    <false/>
                    <key>Name</key>
                    <string>Preboot</string>
                    <key>Roles</key>
                    <array>
                        <string>Preboot</string>
                    </array>
                </dict>
            </array>
        </dict>
    </array>
</dict>
</plist>"#;

    #[test]
    fn parse_diskutil_and_apfs_plists() {
        let list_dict = parse_plist_dict(SAMPLE_DISKUTIL_LIST_PLIST).unwrap();
        let parsed_list = parse_diskutil_list_dict(&list_dict);
        assert_eq!(parsed_list.raw_disks.len(), 2);
        assert_eq!(parsed_list.raw_disks[0].dev_id, "disk2");
        assert_eq!(parsed_list.raw_disks[0].partitions.len(), 3);
        assert!(parsed_list.raw_disks[1].is_apfs_container_synth);
        assert_eq!(
            parsed_list.apfs_vol_hints["disk3s1"].mount_point.as_deref(),
            Some("/Volumes/TestVault")
        );

        let apfs_dict = parse_plist_dict(SAMPLE_APFS_LIST_PLIST).unwrap();
        let containers = parse_apfs_list_dict(&apfs_dict, &parsed_list.apfs_vol_hints);
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].container_dev, "disk3");
        assert_eq!(containers[0].physical_store, "disk2s2");
        assert_eq!(containers[0].volumes.len(), 2);

        let v0 = &containers[0].volumes[0];
        assert_eq!(v0.dev_id, "disk3s1");
        assert_eq!(v0.name, "TestVault");
        assert_eq!(v0.role, "Data");
        assert!(v0.encrypted);
        assert!(!v0.locked);
        assert_eq!(v0.mount_point.as_deref(), Some("/Volumes/TestVault"));
        assert!(!is_system_apfs_role(&v0.role));

        let v1 = &containers[0].volumes[1];
        assert_eq!(v1.role, "Preboot");
        assert!(is_system_apfs_role(&v1.role));
    }

    #[test]
    fn dev_matching_and_system_roles() {
        assert!(dev_belongs_to_disk("/dev/disk2s1", "disk2"));
        assert!(dev_belongs_to_disk("rdisk2s2", "/dev/disk2"));
        assert!(dev_belongs_to_disk("disk2", "disk2"));
        assert!(!dev_belongs_to_disk("disk10s1", "disk1"));
        assert!(!dev_belongs_to_disk("disk20", "disk2"));

        assert!(is_system_apfs_role("Preboot"));
        assert!(is_system_apfs_role("Recovery"));
        assert!(is_system_apfs_role("VM"));
        assert!(is_system_apfs_role("Update"));
        assert!(is_system_apfs_role("xART"));
        assert!(is_system_apfs_role("Hardware"));
        assert!(is_system_apfs_role("iSCPreboot"));
        assert!(is_system_apfs_role("System"));
        assert!(!is_system_apfs_role("None"));
        assert!(!is_system_apfs_role("Data"));
        assert!(!is_system_apfs_role("User"));
    }

    #[test]
    fn mount_point_active_and_resource_busy_checks() {
        // An ordinary subdirectory on the same filesystem shares st_dev with its parent.
        let pid = std::process::id();
        let base = std::path::PathBuf::from(format!(
            "/home/xxnuo/projects/anymacfs/.tmp/agent_mnt_test_{pid}"
        ));
        let sub = base.join("vol_1");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(!is_mount_point_active(&sub));
        assert!(!is_mount_point_active(&base.join("nonexistent")));
        let _ = std::fs::remove_dir_all(&base);

        // `paths_have_different_dev` directly compares st_dev of two metadata records.
        let root_meta = std::fs::metadata("/").unwrap();
        assert!(!paths_have_different_dev(&root_meta, &root_meta));

        assert!(is_resource_busy_output(b"", b"mount_hfs: Resource busy\n"));
        assert!(is_resource_busy_output(b"Volume failed: EBUSY", b""));
        assert!(!is_resource_busy_output(
            b"",
            b"mount_hfs: Operation not permitted"
        ));
    }

    #[test]
    fn unlock_args_and_nomount_fallback() {
        assert_eq!(
            unlock_cmd_args("disk3s1", true),
            vec!["apfs", "unlockVolume", "disk3s1", "-nomount", "-stdinpassphrase"]
        );
        assert_eq!(
            unlock_cmd_args("disk3s1", false),
            vec!["apfs", "unlockVolume", "disk3s1", "-stdinpassphrase"]
        );

        assert!(should_retry_unlock_without_nomount(
            "diskutil: unrecognized option -nomount"
        ));
        assert!(should_retry_unlock_without_nomount(
            "Usage: diskutil apfs unlockVolume ... unknown option -nomount"
        ));
        assert!(!should_retry_unlock_without_nomount(
            "Passphrase incorrect for disk3s1"
        ));
    }

    #[test]
    fn assemble_disks_preserves_order_and_filtering() {
        let list_dict = parse_plist_dict(SAMPLE_DISKUTIL_LIST_PLIST).unwrap();
        let parsed_list = parse_diskutil_list_dict(&list_dict);
        let apfs_dict = parse_plist_dict(SAMPLE_APFS_LIST_PLIST).unwrap();
        let containers = parse_apfs_list_dict(&apfs_dict, &parsed_list.apfs_vol_hints);
        let container_devs: HashSet<&str> = containers
            .iter()
            .map(|c| c.container_dev.as_str())
            .collect();

        let mut info_map = HashMap::new();
        info_map.insert(
            "disk2".to_string(),
            DiskutilInfoSummary {
                media_name: Some("QEMU HARDDISK".to_string()),
                protocol: Some("NVMe".to_string()),
                sector_size: Some(512),
                removable: Some(false),
                internal: Some(true),
                ejectable: Some(false),
                ..Default::default()
            },
        );
        info_map.insert(
            "disk2s3".to_string(),
            DiskutilInfoSummary {
                volume_name: Some("OldHFS".to_string()),
                free_bytes: Some(123_456),
                ..Default::default()
            },
        );

        let all = assemble_disks(&parsed_list, &container_devs, &[], &info_map, None);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].dev_id, "disk2");
        assert_eq!(all[0].media_name, "QEMU HARDDISK");
        assert_eq!(all[0].protocol, "NVMe");
        assert_eq!(all[0].partitions.len(), 2);
        assert_eq!(all[0].partitions[0].fs_type, "apfs_container_store");
        assert_eq!(all[0].partitions[1].fs_type, "hfs");
        assert_eq!(all[0].partitions[1].free_bytes, 123_456);

        let filtered = assemble_disks(&parsed_list, &container_devs, &[], &info_map, Some("disk9"));
        assert!(filtered.is_empty());
    }

    const SAMPLE_IOREG_IOMEDIA_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<array>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>Apple Inc. ANYMACFS-TGT Media</string>
        <key>BSD Name</key>
        <string>disk0</string>
        <key>Content</key>
        <string>GUID_partition_scheme</string>
        <key>Size</key>
        <integer>70368744177664</integer>
        <key>Preferred Block Size</key>
        <integer>512</integer>
        <key>Whole</key>
        <true/>
        <key>Removable</key>
        <false/>
        <key>Ejectable</key>
        <false/>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>IOGUIDPartitionScheme</string>
                <key>IORegistryEntryChildren</key>
                <array>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>EFI System Partition</string>
                        <key>BSD Name</key>
                        <string>disk0s1</string>
                        <key>Content</key>
                        <string>C12A7328-F81F-11D2-BA4B-00A0C93EC93B</string>
                        <key>Size</key>
                        <integer>209715200</integer>
                        <key>Whole</key>
                        <false/>
                    </dict>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>Apple_APFS</string>
                        <key>BSD Name</key>
                        <string>disk0s2</string>
                        <key>Content</key>
                        <string>7C3457EF-0000-11AA-AA11-00306543ECAC</string>
                        <key>Size</key>
                        <integer>4086259712</integer>
                        <key>Whole</key>
                        <false/>
                        <key>IORegistryEntryChildren</key>
                        <array>
                            <dict>
                                <key>IOObjectClass</key>
                                <string>AppleAPFSContainerScheme</string>
                                <key>UUID</key>
                                <string>CONT-UUID-IOREG</string>
                                <key>IORegistryEntryChildren</key>
                                <array>
                                    <dict>
                                        <key>IOObjectClass</key>
                                        <string>AppleAPFSContainer</string>
                                        <key>BSD Name</key>
                                        <string>disk21</string>
                                        <key>Content</key>
                                        <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
                                        <key>Size</key>
                                        <integer>4086259712</integer>
                                        <key>Whole</key>
                                        <true/>
                                        <key>IORegistryEntryChildren</key>
                                        <array>
                                            <dict>
                                                <key>IOObjectClass</key>
                                                <string>AppleAPFSVolume</string>
                                                <key>BSD Name</key>
                                                <string>disk21s1</string>
                                                <key>FullName</key>
                                                <string>BenchVault</string>
                                                <key>UUID</key>
                                                <string>258D9A89-7997-4FF6-9ABD-F061761579B5</string>
                                                <key>Content</key>
                                                <string>41504653-0000-11AA-AA11-00306543ECAC</string>
                                                <key>RoleValue</key>
                                                <integer>64</integer>
                                                <key>Encrypted</key>
                                                <true/>
                                                <key>Locked</key>
                                                <true/>
                                                <key>Size</key>
                                                <integer>4086259712</integer>
                                                <key>Whole</key>
                                                <false/>
                                            </dict>
                                            <dict>
                                                <key>IOObjectClass</key>
                                                <string>AppleAPFSVolume</string>
                                                <key>BSD Name</key>
                                                <string>disk21s2</string>
                                                <key>FullName</key>
                                                <string>Preboot</string>
                                                <key>UUID</key>
                                                <string>PREBOOT-UUID</string>
                                                <key>Content</key>
                                                <string>41504653-0000-11AA-AA11-00306543ECAC</string>
                                                <key>RoleValue</key>
                                                <integer>16</integer>
                                                <key>Size</key>
                                                <integer>4086259712</integer>
                                                <key>Whole</key>
                                                <false/>
                                            </dict>
                                        </array>
                                    </dict>
                                </array>
                            </dict>
                        </array>
                    </dict>
                </array>
            </dict>
        </array>
    </dict>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>Apple Inc. VirtIO Block Media</string>
        <key>BSD Name</key>
        <string>disk4</string>
        <key>Content</key>
        <string>GUID_partition_scheme</string>
        <key>Size</key>
        <integer>3221016576</integer>
        <key>Preferred Block Size</key>
        <integer>512</integer>
        <key>Whole</key>
        <true/>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>IOMedia</string>
                <key>IORegistryEntryName</key>
                <string>disk image</string>
                <key>BSD Name</key>
                <string>disk4s1</string>
                <key>Content</key>
                <string>48465300-0000-11AA-AA11-00306543ECAC</string>
                <key>Size</key>
                <integer>2877042688</integer>
                <key>Whole</key>
                <false/>
            </dict>
        </array>
    </dict>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>Apple disk image Media</string>
        <key>BSD Name</key>
        <string>disk5</string>
        <key>Size</key>
        <integer>10485760</integer>
        <key>Whole</key>
        <true/>
    </dict>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>QEMU QEMU HARDDISK Media</string>
        <key>BSD Name</key>
        <string>disk20</string>
        <key>Content</key>
        <string>GUID_partition_scheme</string>
        <key>Size</key>
        <integer>1076887552</integer>
        <key>Preferred Block Size</key>
        <integer>512</integer>
        <key>Whole</key>
        <true/>
        <key>Removable</key>
        <true/>
        <key>Ejectable</key>
        <true/>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>IOMedia</string>
                <key>IORegistryEntryName</key>
                <string>TestHFS</string>
                <key>BSD Name</key>
                <string>disk20s1</string>
                <key>Content</key>
                <string>48465300-0000-11AA-AA11-00306543ECAC</string>
                <key>Size</key>
                <integer>1073741824</integer>
                <key>Whole</key>
                <false/>
            </dict>
        </array>
    </dict>
    <dict>
        <key>IOObjectClass</key>
        <string>AppleAPFSContainer</string>
        <key>BSD Name</key>
        <string>disk21</string>
        <key>Content</key>
        <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
        <key>Size</key>
        <integer>4086259712</integer>
        <key>Whole</key>
        <true/>
    </dict>
</array>
</plist>"#;

    #[test]
    fn parse_ioreg_iomedia_nested_apfs_hfs_and_ram_disks() {
        let mut live_mounts = HashMap::new();
        live_mounts.insert(
            "disk4s1".to_string(),
            LiveMountInfo {
                mount_point: "/".to_string(),
                capacity_bytes: 2_877_042_688,
                free_bytes: 512_000_000,
                block_size: 4096,
                read_only: true,
            },
        );
        live_mounts.insert(
            "disk20s1".to_string(),
            LiveMountInfo {
                mount_point: "/Volumes/TestHFS".to_string(),
                capacity_bytes: 1_073_741_824,
                free_bytes: 900_000_000,
                block_size: 4096,
                read_only: false,
            },
        );

        let parsed = parse_ioreg_iomedia_plist(SAMPLE_IOREG_IOMEDIA_PLIST, &live_mounts).unwrap();

        // Synthesized APFS container `disk21` must NOT appear in physical disks (even when duplicated at root).
        assert_eq!(parsed.disks.len(), 4);
        assert!(parsed.disks.iter().all(|d| d.dev_id != "disk21"));

        let d0 = parsed.disks.iter().find(|d| d.dev_id == "disk0").unwrap();
        assert_eq!(d0.media_name, "Apple Inc. ANYMACFS-TGT Media");
        assert_eq!(d0.protocol, "PCI");
        assert_eq!(d0.size_bytes, 70_368_744_177_664);
        assert!(d0.has_any_partition);
        assert_eq!(d0.partitions.len(), 1);
        assert_eq!(d0.partitions[0].dev_id, "disk0s2");
        assert_eq!(d0.partitions[0].fs_type, "apfs_container_store");

        let d4 = parsed.disks.iter().find(|d| d.dev_id == "disk4").unwrap();
        assert_eq!(d4.partitions.len(), 1);
        assert_eq!(d4.partitions[0].mount_point.as_deref(), Some("/"));
        assert!(is_system_mount_point(d4.partitions[0].mount_point.as_deref()));

        let d5 = parsed.disks.iter().find(|d| d.dev_id == "disk5").unwrap();
        assert_eq!(d5.protocol, "Disk Image");
        assert!(!d5.has_any_partition);

        let d20 = parsed.disks.iter().find(|d| d.dev_id == "disk20").unwrap();
        assert_eq!(d20.protocol, "USB");
        assert_eq!(d20.partitions.len(), 1);
        assert_eq!(d20.partitions[0].fs_type, "hfs");
        assert_eq!(d20.partitions[0].mount_point.as_deref(), Some("/Volumes/TestHFS"));
        assert_eq!(d20.partitions[0].free_bytes, 900_000_000);

        // APFS container linked cleanly from disk0s2 -> disk21 -> disk21s1 + disk21s2 (no duplicates).
        assert_eq!(parsed.containers.len(), 1);
        let c = &parsed.containers[0];
        assert_eq!(c.container_dev, "disk21");
        assert_eq!(c.uuid, "CONT-UUID-IOREG");
        assert_eq!(c.physical_store, "disk0s2");
        assert_eq!(c.volumes.len(), 2);

        let v0 = &c.volumes[0];
        assert_eq!(v0.dev_id, "disk21s1");
        assert_eq!(v0.name, "BenchVault");
        assert_eq!(v0.role, "Data");
        assert!(!is_system_apfs_role(&v0.role));
        assert!(v0.encrypted);
        assert!(v0.locked);

        let v1 = &c.volumes[1];
        assert_eq!(v1.dev_id, "disk21s2");
        assert_eq!(v1.role, "Preboot");
        assert!(is_system_apfs_role(&v1.role));
        assert!(!v1.encrypted);
        assert!(!v1.locked);
    }

    #[test]
    fn apfs_role_values_and_dev_helpers() {
        assert_eq!(apfs_role_from_value(0), "None");
        assert_eq!(apfs_role_from_value(0x0001), "System");
        assert_eq!(apfs_role_from_value(0x0002), "User");
        assert_eq!(apfs_role_from_value(0x0004), "Recovery");
        assert_eq!(apfs_role_from_value(0x0008), "VM");
        assert_eq!(apfs_role_from_value(0x0010), "Preboot");
        assert_eq!(apfs_role_from_value(0x0040), "Data");
        assert_eq!(apfs_role_from_value(0x00C0), "Update");
        assert_eq!(apfs_role_from_value(0x0100), "xART");
        assert_eq!(apfs_role_from_value(0x0140), "Hardware");
        assert_eq!(apfs_role_from_value(0x02C0), "iSCPreboot");

        assert!(is_system_apfs_role(&apfs_role_from_value(0x0001)));
        assert!(is_system_apfs_role(&apfs_role_from_value(0x0004)));
        assert!(is_system_apfs_role(&apfs_role_from_value(0x0008)));
        assert!(is_system_apfs_role(&apfs_role_from_value(0x0010)));
        assert!(is_system_apfs_role(&apfs_role_from_value(0x00C0)));
        assert!(!is_system_apfs_role(&apfs_role_from_value(0)));
        assert!(!is_system_apfs_role(&apfs_role_from_value(0x0040)));

        assert!(is_whole_disk_dev_id("disk0"));
        assert!(is_whole_disk_dev_id("disk21"));
        assert!(!is_whole_disk_dev_id("disk0s1"));
        assert!(!is_whole_disk_dev_id("rdisk0"));
        assert_eq!(parent_whole_disk_id("disk21s1").as_deref(), Some("disk21"));
        assert_eq!(parent_whole_disk_id("/dev/rdisk0s2").as_deref(), Some("disk0"));
        assert_eq!(classify_partition_fs("7C3457EF-0000-11AA-AA11-00306543ECAC"), Some("apfs"));
        assert_eq!(classify_partition_fs("48465300-0000-11AA-AA11-00306543ECAC"), Some("hfs"));
    }

    #[test]
    fn list_cache_reuses_unlocked_plain_and_bypasses_locked_fv() {
        invalidate_list_cache();
        let plain = ListDisksResponse {
            disks: vec![],
            containers: vec![ApfsContainerInfo {
                container_dev: "disk21".into(),
                uuid: "u".into(),
                physical_store: "disk0s2".into(),
                capacity_bytes: 4_000_000_000,
                free_bytes: 2_000_000_000,
                volumes: vec![VolumeInfo {
                    dev_id: "disk21s1".into(),
                    name: "BenchPlain".into(),
                    uuid: "v1".into(),
                    fs_type: "apfs".into(),
                    role: "None".into(),
                    encrypted: false,
                    locked: false,
                    mount_point: None,
                    capacity_bytes: 4_000_000_000,
                    free_bytes: 2_000_000_000,
                }],
            }],
        };
        store_list_cache(&plain);
        assert!(take_fresh_cached_list_for_mount("disk9").is_none());

        store_list_cache(&plain);
        let hit = take_fresh_cached_list_for_mount("disk0").expect("should reuse fresh unlocked list");
        assert_eq!(hit.containers[0].volumes[0].name, "BenchPlain");
        // Single-use consume
        assert!(take_fresh_cached_list_for_mount("disk0").is_none());

        // Locked FileVault volume must NOT be served from cache.
        let mut fv = plain.clone();
        fv.containers[0].volumes[0].encrypted = true;
        fv.containers[0].volumes[0].locked = true;
        store_list_cache(&fv);
        assert!(take_fresh_cached_list_for_mount("disk0").is_none());
    }

    #[test]
    fn query_mounted_statfs_succeeds_on_root() {
        let (bs, cap, _free) = query_mounted_statfs(Path::new("/")).expect("statfs(/) should succeed");
        assert!(bs > 0);
        assert!(cap > 0);
    }

    #[test]
    fn transient_post_unlock_mount_retry_policy() {
        // Transient post-unlock mount_apfs / mount errors retry up to 2 times (attempts 1 and 2, stop on 3).
        assert!(should_retry_mount_failure(
            MOUNT_APFS_BIN,
            1,
            b"",
            b"mount_apfs: volume could not be mounted: Input/output error"
        ));
        assert!(should_retry_mount_failure(
            MOUNT_APFS_BIN,
            2,
            b"",
            b"mount_apfs: volume could not be mounted: Invalid argument"
        ));
        assert!(!should_retry_mount_failure(
            MOUNT_APFS_BIN,
            3,
            b"",
            b"mount_apfs: volume could not be mounted: Input/output error"
        ));
        assert!(should_retry_mount_failure(
            MOUNT_BIN,
            1,
            b"",
            b"mount: transient error"
        ));
        // Permanent permission/read-only/locked failures must NOT be retried.
        assert!(!should_retry_mount_failure(
            MOUNT_APFS_BIN,
            1,
            b"",
            b"mount_apfs: Operation not permitted"
        ));
        assert!(!should_retry_mount_failure(
            MOUNT_APFS_BIN,
            1,
            b"",
            b"mount_apfs: Read-only file system"
        ));
        assert!(!should_retry_mount_failure(
            MOUNT_APFS_BIN,
            1,
            b"",
            b"mount_apfs: volume is locked"
        ));
        // Resource busy still retries up to attempt 3 (4 total) for all mount binaries including diskutil.
        assert!(should_retry_mount_failure(
            DISKUTIL_BIN,
            3,
            b"",
            b"Volume failed to mount: Resource busy"
        ));
        assert!(!should_retry_mount_failure(
            DISKUTIL_BIN,
            4,
            b"",
            b"Volume failed to mount: Resource busy"
        ));
        // Non-busy failure on diskutil does NOT trigger transient mount_apfs retry.
        assert!(!should_retry_mount_failure(
            DISKUTIL_BIN,
            1,
            b"",
            b"Volume failed to mount: Input/output error"
        ));
        assert!(should_adopt_encrypted_live_mount(true, false, false));
        assert!(should_adopt_encrypted_live_mount(true, false, true));
        assert!(should_adopt_encrypted_live_mount(true, true, true));
        assert!(!should_adopt_encrypted_live_mount(true, true, false));
        assert!(!should_adopt_encrypted_live_mount(false, false, false));
    }

    #[test]
    fn ejectable_disk_detection_skips_fixed_virtio_and_keeps_removable_usb() {
        let disks = vec![
            DiskInfo {
                dev_id: "disk0".into(),
                media_name: "Apple Inc. ANYMACFS-TGT Media".into(),
                size_bytes: 70_368_744_177_664,
                sector_size: 512,
                protocol: "PCI".into(),
                removable: false,
                internal: true,
                ejectable: false,
                partitions: vec![],
            },
            DiskInfo {
                dev_id: "disk20".into(),
                media_name: "QEMU QEMU HARDDISK Media".into(),
                size_bytes: 4_294_967_296,
                sector_size: 512,
                protocol: "USB".into(),
                removable: true,
                internal: false,
                ejectable: true,
                partitions: vec![],
            },
        ];

        assert!(!is_disk_ejectable(&disks, "disk0"));
        assert!(!is_disk_ejectable(&disks, "/dev/disk0"));
        assert!(is_disk_ejectable(&disks, "disk20"));
        assert!(!is_disk_ejectable(&disks, "disk99"));

        let active = vec![
            ActiveMount {
                vol_id: 1,
                disk_id: "disk0".into(),
                container_dev: Some("disk21".into()),
                dev_id: "disk21s1".into(),
                name: "BenchPlain".into(),
                uuid: "u1".into(),
                fs_type: "apfs".into(),
                role: "None".into(),
                mount_path: PathBuf::from("/Volumes/anymacfs_mnt/vol_1"),
                read_only: false,
                disk_ejectable: is_disk_ejectable(&disks, "disk0"),
            },
            ActiveMount {
                vol_id: 2,
                disk_id: "disk20".into(),
                container_dev: None,
                dev_id: "disk20s1".into(),
                name: "UsbHfs".into(),
                uuid: "u2".into(),
                fs_type: "hfs".into(),
                role: "None".into(),
                mount_path: PathBuf::from("/Volumes/anymacfs_mnt/vol_2"),
                read_only: false,
                disk_ejectable: is_disk_ejectable(&disks, "disk20"),
            },
            ActiveMount {
                vol_id: 3,
                disk_id: "disk20".into(),
                container_dev: None,
                dev_id: "disk20s2".into(),
                name: "UsbHfs2".into(),
                uuid: "u3".into(),
                fs_type: "hfs".into(),
                role: "None".into(),
                mount_path: PathBuf::from("/Volumes/anymacfs_mnt/vol_3"),
                read_only: false,
                disk_ejectable: is_disk_ejectable(&disks, "disk20"),
            },
        ];

        // Fixed virtio-blk `disk0` skipped; removable USB `disk20` included once (deduplicated).
        assert_eq!(select_ejectable_whole_disks(&active), vec!["disk20"]);
        assert!(select_ejectable_whole_disks(&active[..1]).is_empty());
    }

    #[test]
    fn parse_apfs_snapshots_dict_extracts_all_fields() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Snapshots</key>
    <array>
        <dict>
            <key>SnapshotName</key>
            <string>r3_snap_1</string>
            <key>SnapshotUUID</key>
            <string>11111111-2222-3333-4444-555555555555</string>
            <key>SnapshotXID</key>
            <integer>98765</integer>
            <key>Purgeable</key>
            <true/>
        </dict>
        <dict>
            <key>SnapshotName</key>
            <string>r3_snap_2</string>
            <key>SnapshotUUID</key>
            <string>AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE</string>
            <key>SnapshotXID</key>
            <integer>98800</integer>
            <key>SnapshotPurgeable</key>
            <false/>
        </dict>
    </array>
</dict>
</plist>"#;
        let dict = parse_plist_dict(xml).unwrap();
        let snaps = parse_apfs_snapshots_dict(&dict);
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].name, "r3_snap_1");
        assert_eq!(snaps[0].uuid, "11111111-2222-3333-4444-555555555555");
        assert_eq!(snaps[0].xid, Some(98765));
        assert_eq!(snaps[0].purgeable, Some(true));
        assert_eq!(snaps[1].name, "r3_snap_2");
        assert_eq!(snaps[1].xid, Some(98800));
        assert_eq!(snaps[1].purgeable, Some(false));

        let empty_dict = parse_plist_dict(
            br#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict/></plist>"#,
        )
        .unwrap();
        assert!(parse_apfs_snapshots_dict(&empty_dict).is_empty());
    }

    #[test]
    fn parse_ioreg_whole_disk_unpartitioned_apfs_store() {
        // Case 1: bare single-partition APFS block device with Content = 7C3457EF-...
        let xml_typed = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<array>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>ANYMACFS-TGT Media</string>
        <key>BSD Name</key>
        <string>disk0</string>
        <key>Content</key>
        <string>7C3457EF-0000-11AA-AA11-00306543ECAC</string>
        <key>Size</key>
        <integer>4294967296</integer>
        <key>Whole</key>
        <true/>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>AppleAPFSContainerScheme</string>
                <key>UUID</key>
                <string>BARE-CONT-1</string>
                <key>IORegistryEntryChildren</key>
                <array>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>AppleAPFSContainer</string>
                        <key>BSD Name</key>
                        <string>disk5</string>
                        <key>Content</key>
                        <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
                        <key>Size</key>
                        <integer>4294967296</integer>
                        <key>Whole</key>
                        <true/>
                        <key>IORegistryEntryChildren</key>
                        <array>
                            <dict>
                                <key>IOObjectClass</key>
                                <string>AppleAPFSVolume</string>
                                <key>BSD Name</key>
                                <string>disk5s1</string>
                                <key>FullName</key>
                                <string>BareApfs</string>
                                <key>UUID</key>
                                <string>VOL-BARE-1</string>
                                <key>RoleValue</key>
                                <integer>0</integer>
                            </dict>
                        </array>
                    </dict>
                </array>
            </dict>
        </array>
    </dict>
</array>
</plist>"#;

        let parsed = parse_ioreg_iomedia_plist(xml_typed, &HashMap::new()).unwrap();
        assert_eq!(parsed.disks.len(), 1);
        assert_eq!(parsed.disks[0].dev_id, "disk0");
        assert!(parsed.disks[0].has_any_partition);
        assert_eq!(parsed.disks[0].partitions.len(), 1);
        assert_eq!(parsed.disks[0].partitions[0].fs_type, "apfs_container_store");
        assert_eq!(parsed.containers.len(), 1);
        assert_eq!(parsed.containers[0].container_dev, "disk5");
        assert_eq!(parsed.containers[0].physical_store, "disk0");
        assert_eq!(parsed.containers[0].volumes.len(), 1);
        assert_eq!(parsed.containers[0].volumes[0].name, "BareApfs");

        // Case 2: bare unpartitioned APFS block device where IOMedia Content is empty
        let xml_empty_content = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<array>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>ANYMACFS-TGT Media</string>
        <key>BSD Name</key>
        <string>disk0</string>
        <key>Content</key>
        <string></string>
        <key>Size</key>
        <integer>4294967296</integer>
        <key>Whole</key>
        <true/>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>AppleAPFSContainerScheme</string>
                <key>UUID</key>
                <string>BARE-CONT-2</string>
                <key>IORegistryEntryChildren</key>
                <array>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>AppleAPFSContainer</string>
                        <key>BSD Name</key>
                        <string>disk6</string>
                        <key>Content</key>
                        <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
                        <key>Size</key>
                        <integer>4294967296</integer>
                        <key>Whole</key>
                        <true/>
                        <key>IORegistryEntryChildren</key>
                        <array>
                            <dict>
                                <key>IOObjectClass</key>
                                <string>AppleAPFSVolume</string>
                                <key>BSD Name</key>
                                <string>disk6s1</string>
                                <key>FullName</key>
                                <string>BareApfsEmptyContent</string>
                                <key>UUID</key>
                                <string>VOL-BARE-2</string>
                                <key>RoleValue</key>
                                <integer>0</integer>
                            </dict>
                        </array>
                    </dict>
                </array>
            </dict>
        </array>
    </dict>
</array>
</plist>"#;

        let parsed2 = parse_ioreg_iomedia_plist(xml_empty_content, &HashMap::new()).unwrap();
        assert_eq!(parsed2.disks.len(), 1);
        assert_eq!(parsed2.disks[0].partitions[0].fs_type, "apfs_container_store");
        assert_eq!(parsed2.containers.len(), 1);
        assert_eq!(parsed2.containers[0].physical_store, "disk0");
        assert_eq!(parsed2.containers[0].volumes[0].name, "BareApfsEmptyContent");
    }

    #[test]
    fn serial_tag_matching_respects_word_boundaries() {
        assert!(contains_serial_tag("Apple Inc. ANYMACFS-S01 Media", "ANYMACFS-S01"));
        assert!(contains_serial_tag("anymacfs-s01", "ANYMACFS-S01"));
        assert!(contains_serial_tag("ANYMACFS-S01 Media", "ANYMACFS-S01"));
        assert!(contains_serial_tag("ANYMACFS-U16", "ANYMACFS-U16"));
        assert!(contains_serial_tag("Apple Inc. ANYMACFS-TGT Media", "ANYMACFS-TGT"));

        assert!(!contains_serial_tag("Apple Inc. ANYMACFS-S010 Media", "ANYMACFS-S01"));
        assert!(!contains_serial_tag("ANYMACFS-S010", "ANYMACFS-S01"));
        assert!(!contains_serial_tag("ANYMACFS-S01-2", "ANYMACFS-S01"));
        assert!(!contains_serial_tag("ANYMACFS-S01_extra", "ANYMACFS-S01"));
        assert!(!contains_serial_tag("XANYMACFS-S01", "ANYMACFS-S01"));
        assert!(!contains_serial_tag("Apple Inc. ANYMACFS-S00 Media", "ANYMACFS-TGT"));
        assert!(!contains_serial_tag("Apple Inc. ANYMACFS-S00 Media", ""));
        assert!(!contains_serial_tag("Apple Inc. ANYMACFS-S00 Media", "   "));
    }

    #[test]
    fn find_whole_disk_in_ioreg_plist_handles_virtio_usb_and_skips_apfs_container() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<array>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>Apple Inc. ANYMACFS-S010 Media</string>
        <key>BSD Name</key>
        <string>disk10</string>
        <key>Whole</key>
        <true/>
    </dict>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>Apple Inc. ANYMACFS-S01 Media</string>
        <key>BSD Name</key>
        <string>disk4</string>
        <key>Whole</key>
        <true/>
    </dict>
    <dict>
        <key>IOObjectClass</key>
        <string>IOUSBHostDevice</string>
        <key>USB Serial Number</key>
        <string>ANYMACFS-U16</string>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>AppleAPFSContainer</string>
                <key>BSD Name</key>
                <string>disk9</string>
                <key>Content</key>
                <string>EF57347C-0000-11AA-AA11-00306543ECAC</string>
                <key>Whole</key>
                <true/>
            </dict>
            <dict>
                <key>IOObjectClass</key>
                <string>IOMedia</string>
                <key>IORegistryEntryName</key>
                <string>QEMU QEMU HARDDISK Media</string>
                <key>BSD Name</key>
                <string>disk8s1</string>
                <key>Whole</key>
                <false/>
            </dict>
            <dict>
                <key>IOObjectClass</key>
                <string>IOMedia</string>
                <key>IORegistryEntryName</key>
                <string>QEMU QEMU HARDDISK Media</string>
                <key>BSD Name</key>
                <string>disk8</string>
                <key>Whole</key>
                <true/>
            </dict>
        </array>
    </dict>
</array>
</plist>"#;

        assert_eq!(
            find_whole_disk_in_ioreg_plist(xml, "ANYMACFS-S01").unwrap(),
            Some("disk4".to_string())
        );
        assert_eq!(
            find_whole_disk_in_ioreg_plist(xml, "ANYMACFS-S010").unwrap(),
            Some("disk10".to_string())
        );
        assert_eq!(
            find_whole_disk_in_ioreg_plist(xml, "ANYMACFS-U16").unwrap(),
            Some("disk8".to_string())
        );
        assert_eq!(
            find_whole_disk_in_ioreg_plist(xml, "ANYMACFS-U1").unwrap(),
            None
        );
    }

    #[test]
    fn extract_probe_disk_response_filters_to_target_disk() {
        let list = ListDisksResponse {
            disks: vec![
                DiskInfo {
                    dev_id: "disk1".into(),
                    media_name: "ANYMACFS-S01 Media".into(),
                    size_bytes: 100,
                    sector_size: 512,
                    protocol: "VirtIO".into(),
                    removable: false,
                    internal: false,
                    ejectable: false,
                    partitions: vec![VolumeInfo {
                        dev_id: "disk1s3".into(),
                        name: "HfsOne".into(),
                        uuid: "H1".into(),
                        fs_type: "hfs".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 50,
                        free_bytes: 20,
                    }],
                },
                DiskInfo {
                    dev_id: "disk10".into(),
                    media_name: "ANYMACFS-S010 Media".into(),
                    size_bytes: 200,
                    sector_size: 512,
                    protocol: "VirtIO".into(),
                    removable: false,
                    internal: false,
                    ejectable: false,
                    partitions: vec![],
                },
            ],
            containers: vec![
                ApfsContainerInfo {
                    container_dev: "disk2".into(),
                    uuid: "C1".into(),
                    physical_store: "disk1s2".into(),
                    capacity_bytes: 100,
                    free_bytes: 80,
                    volumes: vec![VolumeInfo {
                        dev_id: "disk2s1".into(),
                        name: "Vol1".into(),
                        uuid: "V1".into(),
                        fs_type: "apfs".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 100,
                        free_bytes: 80,
                    }],
                },
                ApfsContainerInfo {
                    container_dev: "disk11".into(),
                    uuid: "C10".into(),
                    physical_store: "disk10s2".into(),
                    capacity_bytes: 200,
                    free_bytes: 150,
                    volumes: vec![],
                },
            ],
        };

        let resp = extract_probe_disk_response(&list, "disk1", true);
        assert_eq!(resp.disk_id.as_deref(), Some("disk1"));
        assert!(resp.reprobed);
        assert_eq!(resp.disk.as_ref().unwrap().dev_id, "disk1");
        assert_eq!(resp.containers.len(), 1);
        assert_eq!(resp.containers[0].container_dev, "disk2");
        assert_eq!(resp.hfs_volumes.len(), 1);
        assert_eq!(resp.hfs_volumes[0].dev_id, "disk1s3");
        assert!(!resp.has_corestorage);
        assert!(probe_disk_response_is_ready(&resp));
    }

    #[test]
    fn mount_registry_remove_disk_mounts_is_scoped_and_monotonic() {
        let reg = MountRegistry::new();
        let v1 = reg.allocate_vol_id();
        let v2 = reg.allocate_vol_id();
        let v3 = reg.allocate_vol_id();
        assert_eq!((v1, v2, v3), (1, 2, 3));

        let mk = |vol_id: u32, disk_id: &str, dev_id: &str| ActiveMount {
            vol_id,
            disk_id: disk_id.into(),
            container_dev: Some(format!("{disk_id}c")),
            dev_id: dev_id.into(),
            name: dev_id.into(),
            uuid: format!("u-{vol_id}"),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: PathBuf::from(format!("/Volumes/m{vol_id}")),
            read_only: false,
            disk_ejectable: false,
        };
        reg.register(mk(v1, "disk1", "disk1s1"));
        reg.register(mk(v2, "disk10", "disk10s1"));
        reg.register(mk(v3, "disk2", "disk2s1"));

        // Removing disk1 must NOT remove disk10; passing vol_id v3 also removes v3.
        let removed = reg.remove_disk_mounts("disk1", &[v3]);
        let mut removed_ids: Vec<u32> = removed.into_iter().map(|m| m.vol_id).collect();
        removed_ids.sort();
        assert_eq!(removed_ids, vec![v1, v3]);

        assert!(reg.get_mount_path(v1).is_none());
        assert!(reg.get_mount_path(v3).is_none());
        assert_eq!(
            reg.get_mount_path(v2),
            Some(PathBuf::from("/Volumes/m2"))
        );
        let remaining = reg.snapshot();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].vol_id, v2);

        // next_vol_id remains monotonically increasing.
        assert_eq!(reg.allocate_vol_id(), 4);
    }

    #[test]
    fn probe_disk_response_waits_for_all_apfs_containers_on_multi_partition_disk() {
        let disk = DiskInfo {
            dev_id: "disk5".into(),
            media_name: "ANYMACFS-S00".into(),
            size_bytes: 512_000_000_000,
            sector_size: 512,
            protocol: "PCI-Express".into(),
            removable: false,
            internal: false,
            ejectable: false,
            partitions: vec![
                VolumeInfo {
                    dev_id: "disk5s3".into(),
                    name: "sdb3".into(),
                    uuid: "U-STORE-1".into(),
                    fs_type: "apfs_container_store".into(),
                    role: "None".into(),
                    encrypted: false,
                    locked: false,
                    mount_point: None,
                    capacity_bytes: 100_000_000_000,
                    free_bytes: 0,
                },
                VolumeInfo {
                    dev_id: "disk5s4".into(),
                    name: "sdb4".into(),
                    uuid: "U-STORE-2".into(),
                    fs_type: "apfs_container_store".into(),
                    role: "None".into(),
                    encrypted: false,
                    locked: false,
                    mount_point: None,
                    capacity_bytes: 100_000_000_000,
                    free_bytes: 0,
                },
            ],
        };
        let c1 = ApfsContainerInfo {
            container_dev: "disk6".into(),
            uuid: "C-1".into(),
            physical_store: "disk5s3".into(),
            capacity_bytes: 100_000_000_000,
            free_bytes: 50_000_000_000,
            volumes: vec![VolumeInfo {
                dev_id: "disk6s1".into(),
                name: "Plain".into(),
                uuid: "V-1".into(),
                fs_type: "apfs".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: None,
                capacity_bytes: 100_000_000_000,
                free_bytes: 50_000_000_000,
            }],
        };
        let c2_empty = ApfsContainerInfo {
            container_dev: "disk7".into(),
            uuid: "C-2".into(),
            physical_store: "disk5s4".into(),
            capacity_bytes: 100_000_000_000,
            free_bytes: 50_000_000_000,
            volumes: vec![],
        };
        let c2_ready = ApfsContainerInfo {
            volumes: vec![VolumeInfo {
                dev_id: "disk7s1".into(),
                name: "Vault".into(),
                uuid: "V-2".into(),
                fs_type: "apfs".into(),
                role: "None".into(),
                encrypted: true,
                locked: true,
                mount_point: None,
                capacity_bytes: 100_000_000_000,
                free_bytes: 50_000_000_000,
            }],
            ..c2_empty.clone()
        };

        let one_container = ProbeDiskSlotResponse {
            disk_id: Some("disk5".into()),
            reprobed: true,
            disk: Some(disk.clone()),
            containers: vec![c1.clone()],
            hfs_volumes: vec![],
            has_corestorage: false,
        };
        assert!(!probe_disk_response_is_ready(&one_container));

        let second_empty = ProbeDiskSlotResponse {
            containers: vec![c1.clone(), c2_empty],
            ..one_container.clone()
        };
        assert!(!probe_disk_response_is_ready(&second_empty));

        let both_ready = ProbeDiskSlotResponse {
            containers: vec![c1, c2_ready],
            ..one_container
        };
        assert!(probe_disk_response_is_ready(&both_ready));
    }

    #[test]
    fn classify_and_extract_secondary_non_apple_partitions() {
        assert_eq!(classify_partition_fs("EFI"), None);
        assert_eq!(
            classify_partition_fs("C12A7328-F81F-11D2-BA4B-00A0C93EC93B"),
            None
        );
        assert_eq!(
            classify_partition_fs("Microsoft Basic Data"),
            Some("basic_data")
        );
        assert_eq!(
            classify_partition_fs("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"),
            Some("basic_data")
        );
        assert_eq!(classify_partition_fs("DOS_FAT_32"), Some("basic_data"));
        assert_eq!(classify_partition_fs("Windows_NTFS"), Some("basic_data"));

        assert_eq!(normalize_basic_data_fs("ExFAT"), Some("exfat"));
        assert_eq!(normalize_basic_data_fs("msdos"), Some("msdos"));
        assert_eq!(normalize_basic_data_fs("MS-DOS FAT32"), Some("msdos"));
        assert_eq!(normalize_basic_data_fs("MS-DOS (FAT32)"), Some("msdos"));
        assert_eq!(normalize_basic_data_fs("FAT32"), Some("msdos"));
        assert_eq!(normalize_basic_data_fs("NTFS"), Some("ntfs"));
        assert_eq!(normalize_basic_data_fs("Windows NT File System (NTFS)"), Some("ntfs"));
        assert_eq!(normalize_basic_data_fs("ext4"), None);
        assert_eq!(normalize_basic_data_fs("btrfs"), None);
        assert!(is_reserved_efi_or_boot_vol_name("EFI"));
        assert!(is_reserved_efi_or_boot_vol_name("OpenCore"));
        assert!(!is_reserved_efi_or_boot_vol_name("UNIXNU_XFER"));

        let mut dict = plist::Dictionary::new();
        dict.insert(
            "FilesystemType".into(),
            plist::Value::String("exfat".into()),
        );
        dict.insert(
            "VolumeName".into(),
            plist::Value::String("UNIXNU_XFER".into()),
        );
        let summary = parse_diskutil_info_dict(&dict);
        assert_eq!(summary.filesystem_type.as_deref(), Some("exfat"));
        assert_eq!(summary.volume_name.as_deref(), Some("UNIXNU_XFER"));

        let list = ListDisksResponse {
            disks: vec![DiskInfo {
                dev_id: "disk4".into(),
                media_name: "USB SSD".into(),
                size_bytes: 500_000_000_000,
                sector_size: 512,
                protocol: "USB".into(),
                removable: true,
                internal: false,
                ejectable: true,
                partitions: vec![
                    VolumeInfo {
                        dev_id: "disk4s1".into(),
                        name: "EFI".into(),
                        uuid: "".into(),
                        fs_type: "msdos".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 200_000_000,
                        free_bytes: 0,
                    },
                    VolumeInfo {
                        dev_id: "disk4s2".into(),
                        name: "UNIXNU_XFER".into(),
                        uuid: "EXFAT-1".into(),
                        fs_type: "exfat".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 100_000_000_000,
                        free_bytes: 50_000_000_000,
                    },
                ],
            }],
            containers: vec![],
        };
        let probed = extract_probe_disk_response(&list, "disk4", true);
        assert_eq!(probed.hfs_volumes.len(), 2);
        assert_eq!(probed.hfs_volumes[1].fs_type, "exfat");
    }

    #[test]
    fn cd9660_udf_classification_and_forced_readonly_mount_args() {
        for fs in ["cd9660", "udf"] {
            assert!(is_mountable_partition_fs(fs));
            assert!(!is_secondary_non_apple_fs(fs));
        }
        for fs in ["exfat", "msdos", "ntfs"] {
            assert!(is_mountable_partition_fs(fs));
            assert!(is_secondary_non_apple_fs(fs));
        }

        for content in [
            "Apple_ISO",
            "CD_ROM_Mode_1",
            "CD_ROM_Mode_2",
            "CD_ROM_Mode_2_Form_1",
            "CD_ROM_Mode_2_Form_2",
            "cd9660",
            "iso9660",
        ] {
            assert_eq!(classify_partition_fs(content), Some("cd9660"), "{content}");
        }
        for content in ["Apple_UDF", "UDF", "udf"] {
            assert_eq!(classify_partition_fs(content), Some("udf"), "{content}");
        }
        assert_eq!(classify_partition_fs("Apple_partition_map"), None);

        assert_eq!(normalize_basic_data_fs("cd9660"), Some("cd9660"));
        assert_eq!(normalize_basic_data_fs("ISO9660"), Some("cd9660"));
        assert_eq!(normalize_basic_data_fs("ISO 9660"), Some("cd9660"));
        assert_eq!(normalize_basic_data_fs("udf"), Some("udf"));
        assert_eq!(normalize_basic_data_fs("Universal Disk Format"), Some("udf"));
        assert_eq!(normalize_bare_disk_fs("hfs"), Some("hfs"));
        assert_eq!(normalize_bare_disk_fs("HFS+"), Some("hfs"));
        assert_eq!(normalize_bare_disk_fs("HFSX"), Some("hfs"));
        assert_eq!(normalize_bare_disk_fs("ext4"), None);

        let cd_spec = resolve_mount_spec("cd9660", false, true).unwrap();
        assert_eq!(cd_spec.fs, "cd9660");
        assert_eq!(cd_spec.direct_bin, MOUNT_CD9660_BIN);
        assert!(cd_spec.read_only);
        assert!(!cd_spec.ignore_permissions);
        let cd_opts = build_mount_opts(&cd_spec);
        assert_eq!(cd_opts, "rdonly");
        assert_eq!(
            build_direct_mount_args(&cd_opts, "/dev/disk2", "/Volumes/anymacfs_mnt/vol_1"),
            vec!["-o", "rdonly", "/dev/disk2", "/Volumes/anymacfs_mnt/vol_1"]
        );

        let udf_spec = resolve_mount_spec("udf", false, true).unwrap();
        assert_eq!(udf_spec.fs, "udf");
        assert_eq!(udf_spec.direct_bin, MOUNT_UDF_BIN);
        assert!(udf_spec.read_only);
        assert!(!udf_spec.ignore_permissions);
        let udf_opts = build_mount_opts(&udf_spec);
        assert_eq!(udf_opts, "rdonly");
        assert_eq!(
            build_direct_mount_args(&udf_opts, "/dev/disk3", "/Volumes/anymacfs_mnt/vol_2"),
            vec!["-o", "rdonly", "/dev/disk3", "/Volumes/anymacfs_mnt/vol_2"]
        );

        // Bare exFAT / FAT32 whole-disk args in both RO and RW modes (no `noowners`).
        let exfat_ro = resolve_mount_spec("exfat", true, true).unwrap();
        assert_eq!(exfat_ro.direct_bin, MOUNT_EXFAT_BIN);
        assert!(exfat_ro.read_only && !exfat_ro.ignore_permissions);
        let exfat_ro_opts = build_mount_opts(&exfat_ro);
        assert_eq!(
            build_direct_mount_args(&exfat_ro_opts, "/dev/disk2", "/Volumes/anymacfs_mnt/vol_3"),
            vec!["-o", "rdonly", "/dev/disk2", "/Volumes/anymacfs_mnt/vol_3"]
        );
        let exfat_rw = resolve_mount_spec("exfat", false, true).unwrap();
        let exfat_rw_opts = build_mount_opts(&exfat_rw);
        assert_eq!(exfat_rw_opts, "");
        assert_eq!(
            build_direct_mount_args(&exfat_rw_opts, "/dev/disk2", "/Volumes/anymacfs_mnt/vol_3"),
            vec!["/dev/disk2", "/Volumes/anymacfs_mnt/vol_3"]
        );

        let msdos_ro = resolve_mount_spec("msdos", true, true).unwrap();
        assert_eq!(msdos_ro.direct_bin, MOUNT_MSDOS_BIN);
        assert_eq!(build_mount_opts(&msdos_ro), "rdonly");
        let msdos_rw = resolve_mount_spec("msdos", false, true).unwrap();
        assert_eq!(build_mount_opts(&msdos_rw), "");
        assert_eq!(
            build_direct_mount_args("", "/dev/disk4", "/Volumes/anymacfs_mnt/vol_4"),
            vec!["/dev/disk4", "/Volumes/anymacfs_mnt/vol_4"]
        );

        let hfs_spec = resolve_mount_spec("hfs", true, true).unwrap();
        assert_eq!(hfs_spec.direct_bin, MOUNT_HFS_BIN);
        assert_eq!(build_mount_opts(&hfs_spec), "rdonly,noowners");
        let apfs_spec = resolve_mount_spec("apfs", false, true).unwrap();
        assert_eq!(apfs_spec.direct_bin, MOUNT_APFS_BIN);
        assert_eq!(build_mount_opts(&apfs_spec), "noowners");
    }

    #[tokio::test]
    async fn mount_single_volume_rejects_unknown_fs_and_missing_ntfs() {
        for unknown in ["ext4", "btrfs", "xfs", ""] {
            let err = resolve_mount_spec(unknown, true, false).unwrap_err();
            assert_eq!(err.darwin_errno, darwin_errno::ENOTSUP);

            let err2 = mount_single_volume(
                "disk99",
                unknown,
                Path::new("/nonexistent"),
                true,
                false,
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(err2.darwin_errno, darwin_errno::ENOTSUP);
            assert!(err2.message.contains("unsupported filesystem"));
        }

        let ntfs_err = check_ntfs_mount_available(Path::new("/nonexistent/mount_ntfs")).unwrap_err();
        assert_eq!(ntfs_err.darwin_errno, darwin_errno::ENOTSUP);
        assert_eq!(ntfs_err.message, NTFS_UNSUPPORTED_MSG);

        if !Path::new(MOUNT_NTFS_BIN).exists() {
            let err = mount_single_volume(
                "disk99",
                "ntfs",
                Path::new("/nonexistent"),
                true,
                false,
                false,
            )
            .await
            .unwrap_err();
            assert_eq!(err.darwin_errno, darwin_errno::ENOTSUP);
            assert_eq!(err.message, NTFS_UNSUPPORTED_MSG);
        }
    }

    #[test]
    fn bare_whole_disk_discovery_for_hfs_cd9660_udf_exfat_msdos() {
        let bare_ioreg_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<array>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>ANYMACFS-TGT Media</string>
        <key>BSD Name</key>
        <string>disk2</string>
        <key>Content</key>
        <string></string>
        <key>Size</key>
        <integer>41943040</integer>
        <key>Whole</key>
        <true/>
    </dict>
</array>
</plist>"#;

        let parsed = parse_ioreg_iomedia_plist(bare_ioreg_xml, &HashMap::new()).unwrap();
        assert_eq!(parsed.disks.len(), 1);
        let d = &parsed.disks[0];
        assert!(d.content.is_empty());
        assert!(!d.has_any_partition);
        assert!(is_bare_whole_disk_candidate(d, &parsed.containers, &HashMap::new()));

        let mut sys_mounts = HashMap::new();
        sys_mounts.insert(
            "disk2".to_string(),
            LiveMountInfo {
                mount_point: "/private/var/tmp".to_string(),
                ..Default::default()
            },
        );
        assert!(!is_bare_whole_disk_candidate(d, &parsed.containers, &sys_mounts));

        let mut user_mounts = HashMap::new();
        user_mounts.insert(
            "disk2".to_string(),
            LiveMountInfo {
                mount_point: "/Volumes/PROBEISO".to_string(),
                capacity_bytes: 41_943_040,
                free_bytes: 0,
                block_size: 2048,
                read_only: true,
            },
        );
        assert!(is_bare_whole_disk_candidate(d, &parsed.containers, &user_mounts));

        for (raw_fs, expected_fs, label) in [
            ("hfs", "hfs", "BareHFS"),
            ("cd9660", "cd9660", "PROBEISO"),
            ("udf", "udf", "PROBEUDF"),
            ("exfat", "exfat", "PROBEEXFAT"),
            ("msdos", "msdos", "PROBEFAT32"),
            ("ntfs", "ntfs", "PROBENTFS"),
        ] {
            let mut info_dict = plist::Dictionary::new();
            info_dict.insert("FilesystemType".into(), plist::Value::String(raw_fs.into()));
            info_dict.insert("VolumeName".into(), plist::Value::String(label.into()));
            let info = parse_diskutil_info_dict(&info_dict);

            let vol = build_bare_whole_disk_volume(
                "disk2",
                "ANYMACFS-TGT Media",
                41_943_040,
                Some(&info),
                None,
                &user_mounts,
            )
            .expect("bare whole disk should be recognized");
            assert_eq!(vol.dev_id, "disk2");
            assert_eq!(vol.fs_type, expected_fs);
            assert_eq!(vol.name, label);
            assert_eq!(vol.mount_point.as_deref(), Some("/Volumes/PROBEISO"));

            let list_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>AllDisksAndPartitions</key>
    <array>
        <dict>
            <key>Content</key>
            <string></string>
            <key>DeviceIdentifier</key>
            <string>disk2</string>
            <key>Size</key>
            <integer>41943040</integer>
        </dict>
    </array>
</dict>
</plist>"#;
            let parsed_list = parse_diskutil_list_dict(&parse_plist_dict(list_xml).unwrap());
            let mut info_map = HashMap::new();
            info_map.insert("disk2".to_string(), info);
            let disks = assemble_disks(&parsed_list, &HashSet::new(), &[], &info_map, None);
            assert_eq!(disks.len(), 1);
            assert_eq!(disks[0].partitions.len(), 1);
            assert_eq!(disks[0].partitions[0].fs_type, expected_fs);
            assert_eq!(disks[0].partitions[0].dev_id, "disk2");
        }
    }

    #[test]
    fn parse_ioreg_apm_apple_partition_scheme_fixture() {
        assert_eq!(
            classify_partition_scheme("Apple_partition_scheme", ""),
            Some(PartitionScheme::Apm)
        );
        assert_eq!(
            classify_partition_scheme("", "IOApplePartitionScheme"),
            Some(PartitionScheme::Apm)
        );
        assert_eq!(
            classify_partition_scheme("GUID_partition_scheme", ""),
            Some(PartitionScheme::Gpt)
        );
        assert_eq!(
            classify_partition_scheme("FDisk_partition_scheme", ""),
            Some(PartitionScheme::Mbr)
        );

        let apm_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<array>
    <dict>
        <key>IOObjectClass</key>
        <string>IOMedia</string>
        <key>IORegistryEntryName</key>
        <string>ANYMACFS-TGT Media</string>
        <key>BSD Name</key>
        <string>disk26</string>
        <key>Content</key>
        <string>Apple_partition_scheme</string>
        <key>Size</key>
        <integer>104857600</integer>
        <key>Whole</key>
        <true/>
        <key>IORegistryEntryChildren</key>
        <array>
            <dict>
                <key>IOObjectClass</key>
                <string>IOApplePartitionScheme</string>
                <key>IORegistryEntryChildren</key>
                <array>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>Apple</string>
                        <key>BSD Name</key>
                        <string>disk26s1</string>
                        <key>Content</key>
                        <string>Apple_partition_map</string>
                        <key>Size</key>
                        <integer>32256</integer>
                        <key>Whole</key>
                        <false/>
                    </dict>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>LegacyMac</string>
                        <key>BSD Name</key>
                        <string>disk26s2</string>
                        <key>Content</key>
                        <string>Apple_HFS</string>
                        <key>Size</key>
                        <integer>52428800</integer>
                        <key>Whole</key>
                        <false/>
                    </dict>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>IsoTrack</string>
                        <key>BSD Name</key>
                        <string>disk26s3</string>
                        <key>Content</key>
                        <string>Apple_ISO</string>
                        <key>Size</key>
                        <integer>10485760</integer>
                        <key>Whole</key>
                        <false/>
                    </dict>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>UdfTrack</string>
                        <key>BSD Name</key>
                        <string>disk26s4</string>
                        <key>Content</key>
                        <string>Apple_UDF</string>
                        <key>Size</key>
                        <integer>10485760</integer>
                        <key>Whole</key>
                        <false/>
                    </dict>
                    <dict>
                        <key>IOObjectClass</key>
                        <string>IOMedia</string>
                        <key>IORegistryEntryName</key>
                        <string>CaseSensHFS</string>
                        <key>BSD Name</key>
                        <string>disk26s5</string>
                        <key>Content</key>
                        <string>Apple_HFSX</string>
                        <key>Size</key>
                        <integer>10485760</integer>
                        <key>Whole</key>
                        <false/>
                    </dict>
                </array>
            </dict>
        </array>
    </dict>
</array>
</plist>"#;

        let parsed = parse_ioreg_iomedia_plist(apm_xml, &HashMap::new()).unwrap();
        assert_eq!(parsed.disks.len(), 1);
        let d = &parsed.disks[0];
        assert_eq!(d.content, "Apple_partition_scheme");
        assert!(d.has_any_partition);
        assert!(!is_bare_whole_disk_candidate(d, &parsed.containers, &HashMap::new()));
        assert_eq!(d.partitions.len(), 4);
        assert_eq!(
            d.partitions
                .iter()
                .map(|p| (p.dev_id.as_str(), p.fs_type.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("disk26s2", "hfs"),
                ("disk26s3", "cd9660"),
                ("disk26s4", "udf"),
                ("disk26s5", "hfs"),
            ]
        );

        let list = ListDisksResponse {
            disks: vec![DiskInfo {
                dev_id: d.dev_id.clone(),
                media_name: d.media_name.clone(),
                size_bytes: d.size_bytes,
                sector_size: d.sector_size,
                protocol: d.protocol.clone(),
                removable: d.removable,
                internal: d.internal,
                ejectable: d.ejectable,
                partitions: d.partitions.clone(),
            }],
            containers: vec![],
        };
        let probed = extract_probe_disk_response(&list, "disk26", true);
        assert_eq!(probed.hfs_volumes.len(), 4);
        assert!(probe_disk_response_is_ready(&probed));
    }

    #[test]
    fn superblock_probe_detects_all_filesystems_and_skips_mbr() {
        assert!(is_disk_or_slice_dev_id("disk1"));
        assert!(is_disk_or_slice_dev_id("disk12"));
        assert!(is_disk_or_slice_dev_id("disk1s1"));
        assert!(is_disk_or_slice_dev_id("disk12s3"));
        assert!(!is_disk_or_slice_dev_id("disk1s1s1"));
        assert!(!is_disk_or_slice_dev_id("sda"));
        assert!(!is_disk_or_slice_dev_id("nvme0n1"));
        assert!(!is_disk_or_slice_dev_id("../disk1"));
        assert!(!is_disk_or_slice_dev_id(""));

        // Short / zeroed buffers return None.
        assert_eq!(probe_superblock_fs(&[]), None);
        assert_eq!(probe_superblock_fs(&vec![0u8; 511]), None);
        assert_eq!(probe_superblock_fs(&vec![0u8; 64 * 1024]), None);

        // exFAT
        let mut exfat = vec![0u8; 512];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        exfat[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&exfat), Some("exfat"));

        // NTFS
        let mut ntfs = vec![0u8; 512];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        ntfs[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&ntfs), Some("ntfs"));

        // FAT32 (label)
        let mut fat32 = vec![0u8; 512];
        fat32[82..90].copy_from_slice(b"FAT32   ");
        fat32[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&fat32), Some("msdos"));

        // FAT16 (label)
        let mut fat16 = vec![0u8; 512];
        fat16[54..62].copy_from_slice(b"FAT16   ");
        fat16[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&fat16), Some("msdos"));

        // FAT12 (label)
        let mut fat12 = vec![0u8; 512];
        fat12[54..62].copy_from_slice(b"FAT12   ");
        fat12[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&fat12), Some("msdos"));

        // FAT via valid BPB without label string
        let mut fat_bpb = vec![0u8; 512];
        fat_bpb[11..13].copy_from_slice(&512u16.to_le_bytes());
        fat_bpb[13] = 8; // power of 2
        fat_bpb[14..16].copy_from_slice(&32u16.to_le_bytes());
        fat_bpb[16] = 2; // num_fats
        fat_bpb[21] = 0xF8; // media descriptor
        fat_bpb[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&fat_bpb), Some("msdos"));

        // Protective GPT MBR (0xEE) must NOT be misclassified as msdos (even with BPB-like bytes).
        let mut prot_mbr = fat_bpb.clone();
        prot_mbr[446] = 0x00;
        prot_mbr[450] = 0xEE;
        prot_mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
        prot_mbr[458..462].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        assert_eq!(probe_superblock_fs(&prot_mbr), None);

        // Minimal protective MBR (only 0xEE and 0x55AA).
        let mut prot_mbr_min = vec![0u8; 512];
        prot_mbr_min[450] = 0xEE;
        prot_mbr_min[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(probe_superblock_fs(&prot_mbr_min), None);

        // Ordinary partitioned MBR must NOT be misclassified as msdos.
        let mut std_mbr = fat32.clone();
        std_mbr[446] = 0x80;
        std_mbr[450] = 0x0C; // FAT32 LBA partition entry
        std_mbr[454..458].copy_from_slice(&2048u32.to_le_bytes());
        std_mbr[458..462].copy_from_slice(&65536u32.to_le_bytes());
        assert_eq!(probe_superblock_fs(&std_mbr), None);

        // HFS+ (version 4) and HFSX (version 5)
        let mut hfs_plus = vec![0u8; 2048];
        hfs_plus[1024..1026].copy_from_slice(b"H+");
        hfs_plus[1026..1028].copy_from_slice(&4u16.to_be_bytes());
        assert_eq!(probe_superblock_fs(&hfs_plus), Some("hfs"));

        let mut hfsx = vec![0u8; 2048];
        hfsx[1024..1026].copy_from_slice(b"HX");
        hfsx[1026..1028].copy_from_slice(&5u16.to_be_bytes());
        assert_eq!(probe_superblock_fs(&hfsx), Some("hfs"));

        // Invalid HFS version rejected.
        let mut bad_hfs = vec![0u8; 2048];
        bad_hfs[1024..1026].copy_from_slice(b"H+");
        bad_hfs[1026..1028].copy_from_slice(&9u16.to_be_bytes());
        assert_eq!(probe_superblock_fs(&bad_hfs), None);

        // ISO9660 at 0x8000 with PVD volume label
        let mut iso = vec![0u8; 64 * 1024];
        iso[0x8000] = 0x01;
        iso[0x8001..0x8006].copy_from_slice(b"CD001");
        let label_bytes = b"TESTISO                         ";
        iso[0x8028..0x8048].copy_from_slice(label_bytes);
        assert_eq!(probe_superblock_fs(&iso), Some("cd9660"));
        assert_eq!(probe_iso9660_volume_label(&iso).as_deref(), Some("TESTISO"));

        // ISO9660 at 0x8800 and 0x9000
        let mut iso_8800 = vec![0u8; 64 * 1024];
        iso_8800[0x8801..0x8806].copy_from_slice(b"CD001");
        assert_eq!(probe_superblock_fs(&iso_8800), Some("cd9660"));
        let mut iso_9000 = vec![0u8; 64 * 1024];
        iso_9000[0x9001..0x9006].copy_from_slice(b"CD001");
        assert_eq!(probe_superblock_fs(&iso_9000), Some("cd9660"));

        // Pure UDF (BEA01 at 0x8000 + NSR02/NSR03)
        let mut udf = vec![0u8; 64 * 1024];
        udf[0x8001..0x8006].copy_from_slice(b"BEA01");
        udf[0x8801..0x8806].copy_from_slice(b"NSR02");
        assert_eq!(probe_superblock_fs(&udf), Some("udf"));

        let mut udf3 = vec![0u8; 64 * 1024];
        udf3[0x8001..0x8006].copy_from_slice(b"BEA01");
        udf3[0xA001..0xA006].copy_from_slice(b"NSR03");
        assert_eq!(probe_superblock_fs(&udf3), Some("udf"));

        // BEA01 alone without NSR02/NSR03 is NOT UDF.
        let mut bea_only = vec![0u8; 64 * 1024];
        bea_only[0x8001..0x8006].copy_from_slice(b"BEA01");
        assert_eq!(probe_superblock_fs(&bea_only), None);

        // Hybrid ISO9660 + UDF prioritizes UDF (both BEA01 at 0x8000 and BEA01 after CD001).
        let mut hybrid1 = iso.clone();
        hybrid1[0x9001..0x9006].copy_from_slice(b"BEA01");
        hybrid1[0x9801..0x9806].copy_from_slice(b"NSR02");
        assert_eq!(probe_superblock_fs(&hybrid1), Some("udf"));

        let mut hybrid2 = udf.clone();
        hybrid2[0x9001..0x9006].copy_from_slice(b"CD001");
        assert_eq!(probe_superblock_fs(&hybrid2), Some("udf"));
    }

    #[test]
    fn superblock_overrides_empty_and_stale_diskutil_info() {
        let empty_info = DiskutilInfoSummary::default();
        let stale_msdos_info = DiskutilInfoSummary {
            filesystem_type: Some("msdos".into()),
            volume_name: Some("TESTVOL".into()),
            volume_uuid: Some("11111111-1111-1111-1111-111111111111".into()),
            ..Default::default()
        };

        // Bare whole disk: empty diskutil info (and None info) still resolves from superblock.
        for (fs, label) in [
            ("exfat", None),
            ("ntfs", None),
            ("msdos", None),
            ("cd9660", Some("TESTISO")),
            ("udf", None),
            ("hfs", None),
        ] {
            let sb = SuperblockProbe {
                fs_type: fs,
                volume_label: label.map(str::to_string),
            };
            let vol_empty = build_bare_whole_disk_volume(
                "disk1",
                "ANYMACFS-S00",
                70_368_744_177_664,
                Some(&empty_info),
                Some(&sb),
                &HashMap::new(),
            )
            .expect("superblock hit should produce VolumeInfo despite empty diskutil info");
            assert_eq!(vol_empty.fs_type, fs);
            if let Some(lbl) = label {
                assert_eq!(vol_empty.name, lbl);
            } else {
                assert_eq!(vol_empty.name, "ANYMACFS-S00");
            }

            let vol_none = build_bare_whole_disk_volume(
                "disk1",
                "ANYMACFS-S00",
                70_368_744_177_664,
                None,
                Some(&sb),
                &HashMap::new(),
            )
            .expect("superblock hit should produce VolumeInfo even when diskutil info is None");
            assert_eq!(vol_none.fs_type, fs);

            // Superblock also overrides stale "msdos" while keeping diskutil metadata.
            let vol_override = build_bare_whole_disk_volume(
                "disk1",
                "ANYMACFS-S00",
                70_368_744_177_664,
                Some(&stale_msdos_info),
                Some(&sb),
                &HashMap::new(),
            )
            .unwrap();
            assert_eq!(vol_override.fs_type, fs);
            assert_eq!(vol_override.name, "TESTVOL");
            assert_eq!(vol_override.uuid, "11111111-1111-1111-1111-111111111111");
        }

        // basic_data partition: superblock overrides stale "msdos" -> "exfat" / "ntfs".
        for expected in ["exfat", "ntfs"] {
            let sb = SuperblockProbe {
                fs_type: expected,
                volume_label: None,
            };
            let mut part = VolumeInfo {
                dev_id: "disk1s1".into(),
                name: "disk1s1".into(),
                uuid: "11111111-1111-1111-1111-111111111111".into(),
                fs_type: "basic_data".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: None,
                capacity_bytes: 16 * 1024 * 1024,
                free_bytes: 0,
            };
            assert!(apply_basic_data_probe(&mut part, Some(&stale_msdos_info), Some(&sb)));
            assert_eq!(part.fs_type, expected);
            assert_eq!(part.name, "TESTVOL");

            // Works even when diskutil info is None.
            let mut part_no_info = VolumeInfo {
                dev_id: "disk1s1".into(),
                name: "disk1s1".into(),
                uuid: "".into(),
                fs_type: "basic_data".into(),
                role: "None".into(),
                encrypted: false,
                locked: false,
                mount_point: None,
                capacity_bytes: 16 * 1024 * 1024,
                free_bytes: 0,
            };
            assert!(apply_basic_data_probe(&mut part_no_info, None, Some(&sb)));
            assert_eq!(part_no_info.fs_type, expected);
        }

        // assemble_disks_with_superblocks end-to-end override check (bare + basic_data).
        let list_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>AllDisksAndPartitions</key>
    <array>
        <dict>
            <key>Content</key>
            <string>GUID_partition_scheme</string>
            <key>DeviceIdentifier</key>
            <string>disk1</string>
            <key>Size</key>
            <integer>18874368</integer>
            <key>Partitions</key>
            <array>
                <dict>
                    <key>Content</key>
                    <string>Microsoft Basic Data</string>
                    <key>DeviceIdentifier</key>
                    <string>disk1s1</string>
                    <key>Size</key>
                    <integer>16777216</integer>
                </dict>
            </array>
        </dict>
        <dict>
            <key>Content</key>
            <string></string>
            <key>DeviceIdentifier</key>
            <string>disk2</string>
            <key>Size</key>
            <integer>70368744177664</integer>
        </dict>
    </array>
</dict>
</plist>"#;
        let parsed_list = parse_diskutil_list_dict(&parse_plist_dict(list_xml).unwrap());
        let mut info_map = HashMap::new();
        info_map.insert("disk1s1".to_string(), stale_msdos_info);
        info_map.insert("disk2".to_string(), empty_info);

        let mut sb_map = HashMap::new();
        sb_map.insert(
            "disk1s1".to_string(),
            SuperblockProbe {
                fs_type: "ntfs",
                volume_label: None,
            },
        );
        sb_map.insert(
            "disk2".to_string(),
            SuperblockProbe {
                fs_type: "cd9660",
                volume_label: Some("BAREISO".into()),
            },
        );

        let disks = assemble_disks_with_superblocks(
            &parsed_list,
            &HashSet::new(),
            &[],
            &info_map,
            &sb_map,
            None,
        );
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].partitions.len(), 1);
        assert_eq!(disks[0].partitions[0].fs_type, "ntfs");
        assert_eq!(disks[1].partitions.len(), 1);
        assert_eq!(disks[1].partitions[0].fs_type, "cd9660");
        assert_eq!(disks[1].partitions[0].name, "BAREISO");
    }

    #[test]
    fn validate_fsck_dev_id_accepts_valid_and_rejects_injection() {
        assert_eq!(validate_fsck_dev_id("disk3s1").unwrap(), "disk3s1");
        assert_eq!(validate_fsck_dev_id("/dev/disk3s1").unwrap(), "disk3s1");
        assert_eq!(validate_fsck_dev_id("/dev/rdisk12s2s1").unwrap(), "disk12s2s1");
        assert_eq!(validate_fsck_dev_id("  disk0  ").unwrap(), "disk0");

        for bad in [
            "",
            "   ",
            "disk",
            "disk1s",
            "disk1s2s",
            "../disk1",
            "/dev/../disk1",
            "-y",
            "disk1;rm -rf /",
            "disk1s1 /etc/passwd",
            "sda1",
            "disk1a",
            "disk1s2/extra",
        ] {
            let err = validate_fsck_dev_id(bad).unwrap_err();
            assert_eq!(
                err.darwin_errno,
                darwin_errno::EINVAL,
                "expected EINVAL for {bad:?}"
            );
        }
    }

    #[test]
    fn analyze_fsck_output_covers_apfs_and_hfs_cases() {
        let (clean, repaired, summary) = analyze_fsck_output(
            "apfs",
            false,
            0,
            "** Checking the container superblock.\n** The volume /dev/rdisk3s1 appears to be OK.\n",
        );
        assert!(clean);
        assert!(!repaired);
        assert!(summary.contains("正常"));

        let (clean, repaired, summary) = analyze_fsck_output(
            "apfs",
            true,
            0,
            "** Checking the APFS volume superblock.\n** The volume /dev/rdisk3s1 was repaired successfully.\n",
        );
        assert!(clean);
        assert!(repaired);
        assert!(summary.contains("修复"));

        let (clean, repaired, summary) = analyze_fsck_output(
            "apfs",
            true,
            0,
            "** The volume /dev/rdisk3s1 appears to be OK.\n",
        );
        assert!(clean);
        assert!(!repaired);
        assert!(summary.contains("无需修复"));

        let (clean, repaired, summary) = analyze_fsck_output(
            "apfs",
            false,
            8,
            "error: object (oid 0x42): o_cksum mismatch\n** The volume /dev/rdisk3s1 could not be verified completely.\n",
        );
        assert!(!clean);
        assert!(!repaired);
        assert!(summary.contains("未能完成完整校验"));

        let (clean, repaired, summary) = analyze_fsck_output(
            "hfs+",
            true,
            0,
            "** /dev/rdisk4s2\n** Repairing volume.\n** The volume Archive was repaired successfully.\n",
        );
        assert!(clean);
        assert!(repaired);
        assert!(summary.contains("修复"));

        let (clean, repaired, summary) = analyze_fsck_output(
            "hfs+",
            true,
            8,
            "** The volume Archive could not be repaired.\n",
        );
        assert!(!clean);
        assert!(!repaired);
        assert!(summary.contains("修复失败"));
    }

    #[tokio::test]
    async fn fsck_check_rejects_invalid_dev_and_mounted_repair_ebusy() {
        let registry = MountRegistry::new();
        registry.register(ActiveMount {
            vol_id: 1,
            disk_id: "disk2".into(),
            container_dev: Some("disk3".into()),
            dev_id: "disk3s1".into(),
            name: "Data".into(),
            uuid: "UUID-1".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            mount_path: PathBuf::from("/Volumes/anymacfs_mnt/Data"),
            read_only: false,
            disk_ejectable: false,
        });

        // 1. Invalid device name -> EINVAL
        let bad_req = FsckCheckRequest {
            target_dev: "../etc/passwd".into(),
            fs_type: "apfs".into(),
            live: false,
            repair: false,
        };
        let err = fsck_check(&registry, &bad_req).await.unwrap_err();
        assert_eq!(err.darwin_errno, darwin_errno::EINVAL);

        // 2. Repair on mounted volume -> EBUSY
        for target in ["disk3s1", "/dev/disk3s1", "disk3", "disk2"] {
            let busy_req = FsckCheckRequest {
                target_dev: target.into(),
                fs_type: "apfs".into(),
                live: false,
                repair: true,
            };
            let err = fsck_check(&registry, &busy_req).await.unwrap_err();
            assert_eq!(
                err.darwin_errno,
                darwin_errno::EBUSY,
                "expected EBUSY for mounted target {target}"
            );
        }

        // 3. find_mounted_conflict also detects live_mounts conflicts
        let mut live = HashMap::new();
        live.insert(
            "disk9s1".to_string(),
            LiveMountInfo {
                mount_point: "/Volumes/Test".into(),
                capacity_bytes: 100,
                free_bytes: 50,
                block_size: 4096,
                read_only: false,
            },
        );
        assert_eq!(
            find_mounted_conflict("disk9s1", &[], &live).as_deref(),
            Some("disk9s1")
        );
        assert_eq!(
            find_mounted_conflict("disk9", &[], &live).as_deref(),
            Some("disk9s1")
        );
        assert_eq!(find_mounted_conflict("disk10s1", &[], &live), None);
    }
}
