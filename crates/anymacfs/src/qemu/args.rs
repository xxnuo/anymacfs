use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anymacfs_dmg::MacOsVersion;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::config::{DiskBus, RecoveryBus};
use crate::net::NetMode;

#[cfg(target_os = "linux")]
const BLKSSZGET: libc::Ioctl = 0x1268;
#[cfg(target_os = "linux")]
const BLKPBSZGET: libc::Ioctl = 0x127B;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
const BLKGETSIZE64: libc::Ioctl = 0x8008_1272u32 as libc::Ioctl;

// ROT13-encoded Apple SMC OSK key (decoded at runtime, never stored in plaintext).
const ROT13_OSK: &str = "bheuneqjbexolgurfrjbeqfthneqrqcyrnfrqbagfgrny(p)NccyrPbzchgreVap";

#[derive(Debug, Error)]
pub enum QemuArgsError {
    #[error("missing required firmware or boot file: {0}")]
    MissingFile(String),

    #[error("no matching OVMF_CODE + OVMF_VARS pair found in {searched:?}")]
    OvmfNotFound { searched: Vec<PathBuf> },

    #[error("unsupported CPU core count {0} for macOS SMP topology")]
    InvalidCpuCount(u32),

    #[error("I/O error probing host capabilities: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AioBackend {
    IoUring,
    Native,
    Threads,
}

impl AioBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IoUring => "io_uring",
            Self::Native => "native",
            Self::Threads => "threads",
        }
    }
}

/// User override for QEMU block AIO backend via `ANYMACFS_QEMU_AIO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AioPreference {
    Auto,
    Native,
    IoUring,
    Threads,
}

impl AioPreference {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "native" | "libaio" => Some(Self::Native),
            "io_uring" | "iouring" | "uring" => Some(Self::IoUring),
            "threads" | "thread" => Some(Self::Threads),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        match std::env::var("ANYMACFS_QEMU_AIO") {
            Ok(val) => match Self::parse(&val) {
                Some(pref) => pref,
                None => {
                    warn!(
                        value = %val,
                        "ignoring unrecognized ANYMACFS_QEMU_AIO value; using auto"
                    );
                    Self::Auto
                }
            },
            Err(_) => Self::Auto,
        }
    }
}

/// User override for QEMU target disk cache mode via `ANYMACFS_QEMU_CACHE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePreference {
    Auto,
    None,
    Writeback,
}

impl CachePreference {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "none" | "direct" => Some(Self::None),
            "writeback" => Some(Self::Writeback),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        match std::env::var("ANYMACFS_QEMU_CACHE") {
            Ok(val) => match Self::parse(&val) {
                Some(pref) => pref,
                None => {
                    warn!(
                        value = %val,
                        "ignoring unrecognized ANYMACFS_QEMU_CACHE value; using auto"
                    );
                    Self::Auto
                }
            },
            Err(_) => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuVendor {
    Intel,
    Amd,
    Other,
}

#[derive(Debug, Clone)]
pub struct HostCpuInfo {
    pub vendor: CpuVendor,
    pub flags: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorSizes {
    pub logical: u32,
    pub physical: u32,
}

#[derive(Debug, Clone)]
pub struct OvmfPair {
    pub code: PathBuf,
    pub vars: PathBuf,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct HostProbes {
    pub kvm_available: bool,
    pub ignore_msrs: Option<bool>,
    pub clocksource: Option<String>,
    pub io_uring_allowed: bool,
    pub linux_aio_allowed: bool,
    pub hugepages_available: bool,
    pub hugepages_free_mib: u64,
    pub cpu: HostCpuInfo,
}

/// Guest RAM backend for `x-ignore-shared` FAST_BOOT snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RamBackendSpec {
    /// Snapshot save: `memory-backend-file,id=pc.ram,size=<ram>M,mem-path=<path>,share=on`.
    /// Must use `memory-backend-file` (NOT `memory-backend-memfd`) so QEMU sets `RAM_NAMED_FILE`,
    /// which `ramblock_is_ignored()` requires for `x-ignore-shared` to skip RAM (~2.4 MiB `vmstate.bin`).
    /// Staged on in-RAM `tmpfs` (`/dev/shm` or private `tmpfs`) to avoid btrfs mmap writeback stalls.
    FileShare(PathBuf),
    /// Snapshot restore: read-only (`0444`) `ram.bin` mapped `rw-p` (`MAP_PRIVATE` CoW) via
    /// `memory-backend-file,id=pc.ram,size=<ram>M,mem-path=<path>,share=off,readonly=on,rom=off`.
    FileCow(PathBuf),
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct QemuLaunchSpec {
    pub macos_version: MacOsVersion,
    pub cpu_cores: u32,
    pub ram_mib: u64,
    pub mac_address: String,
    pub ovmf_code: PathBuf,
    pub ovmf_vars: PathBuf,
    pub boot_img: PathBuf,
    pub recovery_dmg: PathBuf,
    /// Optional pre-decompressed sparse raw Recovery image (`BaseSystem.raw`).
    /// When `Some`, QEMU attaches it as `format=raw` via `select_aio_and_cache` instead of
    /// slow single-threaded `format=dmg` decompression.
    pub recovery_raw: Option<PathBuf>,
    pub recovery_bus: RecoveryBus,
    pub share_9p_dir: PathBuf,
    pub qmp_sock: PathBuf,
    pub serial_log: PathBuf,
    pub net_mode: NetMode,
    pub target: Option<TargetDiskSpec>,
    /// Logical sector size (512 or 4096) for the `VirtioBlkSwap` target device (`vblk_target`).
    /// Must match between snapshot save and `-incoming` restore. Defaults to `512`.
    pub target_logical_block_size: u32,
    pub hotplug_bus: HotplugBus,
    pub fast_boot: bool,
    pub incoming_exec: Option<String>,
    /// Optional `memory-backend-{memfd,file}` backing guest RAM for `x-ignore-shared` snapshots.
    pub ram_file: Option<RamBackendSpec>,
    pub qemu_datadir: Option<PathBuf>,
    pub debug: bool,
}

#[derive(Debug, Clone)]
pub struct TargetDiskSpec {
    pub path: PathBuf,
    pub format: String,
    pub bus: DiskBus,
    pub read_only: bool,
    pub sector_sizes: Option<SectorSizes>,
}

pub fn decode_smc_osk() -> String {
    ROT13_OSK
        .chars()
        .map(|c| match c {
            'a'..='m' | 'A'..='M' => ((c as u8) + 13) as char,
            'n'..='z' | 'N'..='Z' => ((c as u8) - 13) as char,
            other => other,
        })
        .collect()
}

pub fn probe_host(ram_mib: u64) -> HostProbes {
    let kvm_available = crate::config::probe_kvm_rw();
    let ignore_msrs = probe_ignore_msrs();
    let clocksource = probe_clocksource();
    let io_uring_allowed = probe_io_uring_setup();
    let linux_aio_allowed = probe_linux_aio_setup();
    let (hugepages_free_mib, hugepages_available) = probe_hugepages(ram_mib);
    let cpu = detect_host_cpu();

    if let Some(false) = ignore_msrs {
        info!(
            "KVM /sys/module/kvm/parameters/ignore_msrs is 'N'; booting with OpenCore VMHide + DummyPowerManagement + AppleMCEReporterDisabler first (if guest panics on an unhandled MSR, enable with: echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs)"
        );
    } else if let Some(true) = ignore_msrs {
        debug!("KVM ignore_msrs=Y");
    }

    if let Some(ref cs) = clocksource {
        if cs != "tsc" {
            warn!(
                clocksource = %cs,
                "host clocksource is not 'tsc'; macOS timing may be degraded"
            );
        }
    }

    HostProbes {
        kvm_available,
        ignore_msrs,
        clocksource,
        io_uring_allowed,
        linux_aio_allowed,
        hugepages_available,
        hugepages_free_mib,
        cpu,
    }
}

pub fn probe_ignore_msrs() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/sys/module/kvm/parameters/ignore_msrs").ok()?;
        match raw.trim().to_ascii_uppercase().as_str() {
            "Y" | "1" | "TRUE" => Some(true),
            "N" | "0" | "FALSE" => Some(false),
            _ => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn probe_clocksource() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let raw =
            fs::read_to_string("/sys/devices/system/clocksource/clocksource0/current_clocksource")
                .ok()?;
        Some(raw.trim().to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Probes whether `io_uring_setup(2)` is permitted by kernel & container seccomp policy.
pub fn probe_io_uring_setup() -> bool {
    #[cfg(target_os = "linux")]
    {
        let ret = unsafe {
            libc::syscall(
                libc::SYS_io_uring_setup,
                0 as libc::c_uint,
                std::ptr::null_mut::<libc::c_void>(),
            )
        };
        if ret >= 0 {
            unsafe { libc::close(ret as libc::c_int) };
            return true;
        }
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        // EINVAL / EFAULT means the syscall reached io_uring_setup (not blocked by seccomp EPERM or ENOSYS).
        let allowed = !matches!(errno, libc::EPERM | libc::ENOSYS);
        debug!(errno, allowed, "probed io_uring_setup syscall");
        allowed
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Probes whether Linux kernel `io_setup(2)` / `io_destroy(2)` (libaio / QEMU `aio=native`)
/// is permitted by kernel & container seccomp policy.
pub fn probe_linux_aio_setup() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut ctx: libc::c_ulong = 0;
        let ret = unsafe { libc::syscall(libc::SYS_io_setup, 1usize, &mut ctx as *mut libc::c_ulong) };
        if ret == 0 {
            let _ = unsafe { libc::syscall(libc::SYS_io_destroy, ctx) };
            debug!("probed io_setup syscall: allowed");
            return true;
        }
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        debug!(errno, "probed io_setup syscall: unavailable");
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Probes whether `O_DIRECT` is supported on `path` (e.g., fails on `tmpfs`).
pub fn probe_o_direct(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECT) };
        if fd >= 0 {
            unsafe { libc::close(fd) };
            true
        } else {
            false
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

pub(crate) fn select_aio_and_cache_inner(
    o_direct: bool,
    linux_aio_allowed: bool,
    io_uring_allowed: bool,
    pref: AioPreference,
) -> (AioBackend, &'static str) {
    if !o_direct {
        return (AioBackend::Threads, "writeback");
    }
    match pref {
        AioPreference::Native => (AioBackend::Native, "none"),
        AioPreference::IoUring => (AioBackend::IoUring, "none"),
        AioPreference::Threads => (AioBackend::Threads, "none"),
        AioPreference::Auto => {
            if linux_aio_allowed {
                (AioBackend::Native, "none")
            } else if io_uring_allowed {
                (AioBackend::IoUring, "none")
            } else {
                (AioBackend::Threads, "none")
            }
        }
    }
}

pub fn select_aio_and_cache_with_probes(
    path: &Path,
    probes: &HostProbes,
) -> (AioBackend, &'static str) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, probes);
        return (AioBackend::Threads, "writeback");
    }
    #[cfg(target_os = "linux")]
    {
        let o_direct = probe_o_direct(path);
        if !o_direct {
            warn!(
                path = %path.display(),
                "O_DIRECT not supported on backing filesystem (e.g., tmpfs); falling back to cache=writeback,aio=threads"
            );
        }
        select_aio_and_cache_inner(
            o_direct,
            probes.linux_aio_allowed,
            probes.io_uring_allowed,
            AioPreference::from_env(),
        )
    }
}

#[allow(dead_code)]
pub fn select_aio_and_cache(path: &Path, io_uring_allowed: bool) -> (AioBackend, &'static str) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, io_uring_allowed);
        return (AioBackend::Threads, "writeback");
    }
    #[cfg(target_os = "linux")]
    {
        let o_direct = probe_o_direct(path);
        if !o_direct {
            warn!(
                path = %path.display(),
                "O_DIRECT not supported on backing filesystem (e.g., tmpfs); falling back to cache=writeback,aio=threads"
            );
        }
        let linux_aio_allowed = probe_linux_aio_setup();
        select_aio_and_cache_inner(
            o_direct,
            linux_aio_allowed,
            io_uring_allowed,
            AioPreference::from_env(),
        )
    }
}

/// Pure selection logic for target disk `(aio, cache_str, cache_direct)`.
///
/// - `S_IFBLK` physical block devices and read-only targets use `O_DIRECT` (`cache=none`)
///   with `aio=native` -> `io_uring` -> `threads` (falling back to `writeback,threads` if
///   `O_DIRECT` is unsupported).
/// - Writable regular image files (`S_IFREG`) default to `cache=writeback` (`cache.direct=off`,
///   `cache.no-flush=off` so guest flushes still issue real host `fdatasync`) paired with
///   `aio=io_uring` (when permitted) or `aio=threads`, avoiding host filesystem exclusive
///   `inode_lock` serialization on concurrent `O_DIRECT` writes (e.g. btrfs / exFAT).
/// - QEMU rejects `aio=native` with `cache.direct=off`, so `writeback` never pairs with `Native`.
pub(crate) fn select_target_aio_and_cache_inner(
    is_block_device: bool,
    read_only: bool,
    o_direct: bool,
    linux_aio_allowed: bool,
    io_uring_allowed: bool,
    aio_pref: AioPreference,
    cache_pref: CachePreference,
) -> (AioBackend, &'static str, bool) {
    let use_writeback = match cache_pref {
        CachePreference::None => false,
        CachePreference::Writeback => true,
        CachePreference::Auto => !is_block_device && !read_only,
    };

    if use_writeback {
        // QEMU rejects aio=native with cache.direct=off, so never pair Native with writeback.
        let aio = if io_uring_allowed && aio_pref != AioPreference::Threads {
            AioBackend::IoUring
        } else {
            AioBackend::Threads
        };
        return (aio, "writeback", false);
    }

    let (aio, cache_str) =
        select_aio_and_cache_inner(o_direct, linux_aio_allowed, io_uring_allowed, aio_pref);
    let cache_direct = cache_str == "none";
    (aio, cache_str, cache_direct)
}

/// Selects `(aio, cache_str, cache_direct)` for a target disk, separating raw block devices
/// (`S_IFBLK`) and read-only targets (`cache=none,aio=native`) from writable regular image
/// files (`S_IFREG`, `cache=writeback,aio=io_uring|threads`), with `ANYMACFS_QEMU_CACHE`
/// override (`auto` | `none` | `writeback`).
pub fn select_target_aio_and_cache_with_probes(
    path: &Path,
    read_only: bool,
    probes: &HostProbes,
) -> (AioBackend, &'static str, bool) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, read_only, probes);
        return (AioBackend::Threads, "writeback", false);
    }
    #[cfg(target_os = "linux")]
    {
        let is_blk = is_block_device(path);
        let cache_pref = CachePreference::from_env();
        let aio_pref = AioPreference::from_env();

        let needs_o_direct_probe = match cache_pref {
            CachePreference::None => true,
            CachePreference::Writeback => false,
            CachePreference::Auto => is_blk || read_only,
        };

        let o_direct = if needs_o_direct_probe {
            let ok = probe_o_direct(path);
            if !ok {
                warn!(
                    path = %path.display(),
                    "O_DIRECT not supported on backing filesystem (e.g., tmpfs); falling back to cache=writeback,aio=threads"
                );
            }
            ok
        } else {
            false
        };

        let (aio, cache_str, cache_direct) = select_target_aio_and_cache_inner(
            is_blk,
            read_only,
            o_direct,
            probes.linux_aio_allowed,
            probes.io_uring_allowed,
            aio_pref,
            cache_pref,
        );
        debug!(
            path = %path.display(),
            is_block_device = is_blk,
            read_only,
            aio = aio.as_str(),
            cache = cache_str,
            cache_direct,
            "selected QEMU target disk AIO and cache mode"
        );
        (aio, cache_str, cache_direct)
    }
}

pub fn probe_hugepages(required_ram_mib: u64) -> (u64, bool) {
    #[cfg(target_os = "linux")]
    {
        let hugepages_dir = Path::new("/dev/hugepages");
        if !hugepages_dir.is_dir() {
            return (0, false);
        }
        let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
            return (0, false);
        };
        let (free_pages, page_size_kib) = parse_hugepages_meminfo(&meminfo);
        let free_mib = (free_pages.saturating_mul(page_size_kib)) / 1024;
        let writable = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(hugepages_dir.join(format!(".anymacfs-hp-{}", std::process::id())))
            .map(|_| {
                let _ = fs::remove_file(
                    hugepages_dir.join(format!(".anymacfs-hp-{}", std::process::id())),
                );
                true
            })
            .unwrap_or(false);

        (free_mib, writable && free_mib >= required_ram_mib)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = required_ram_mib;
        (0, false)
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_hugepages_meminfo(meminfo: &str) -> (u64, u64) {
    let mut free_pages = 0u64;
    let mut page_kib = 2048u64;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("HugePages_Free:") {
            free_pages = rest.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("Hugepagesize:") {
            if let Some(num) = rest.split_whitespace().next() {
                page_kib = num.parse::<u64>().unwrap_or(2048);
            }
        }
    }
    (free_pages, page_kib)
}

#[cfg(target_os = "windows")]
fn open_windows_block_device_ro(path: &Path) -> Option<File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    Some(unsafe { File::from_raw_handle(handle as std::os::windows::io::RawHandle) })
}

pub fn probe_block_sector_sizes(path: &Path) -> Option<SectorSizes> {
    #[cfg(target_os = "linux")]
    {
        let meta = fs::metadata(path).ok()?;
        if (meta.mode() & libc::S_IFMT) != libc::S_IFBLK {
            return None;
        }

        let file = File::open(path).ok()?;
        let fd = file.as_raw_fd();
        let mut logical: libc::c_int = 0;
        let mut physical: libc::c_uint = 0;

        let rc_ssz = unsafe { libc::ioctl(fd, BLKSSZGET, &mut logical) };
        let rc_pbsz = unsafe { libc::ioctl(fd, BLKPBSZGET, &mut physical) };

        if rc_ssz == 0 && logical > 0 {
            let pbsz = if rc_pbsz == 0 && physical >= logical as u32 {
                physical
            } else {
                logical as u32
            };
            Some(SectorSizes {
                logical: logical as u32,
                physical: pbsz,
            })
        } else {
            None
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            DISK_GEOMETRY_EX, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_STORAGE_QUERY_PROPERTY,
            PropertyStandardQuery, STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
            StorageAccessAlignmentProperty,
        };

        if !is_block_device(path) {
            return None;
        }
        let file = open_windows_block_device_ro(path)?;
        let handle = file.as_raw_handle() as HANDLE;

        let mut buf = [0u8; 256];
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                std::ptr::null(),
                0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || (returned as usize) < std::mem::size_of::<DISK_GEOMETRY_EX>() {
            return None;
        }
        let geom = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<DISK_GEOMETRY_EX>()) };
        let logical = geom.Geometry.BytesPerSector;
        if logical == 0 {
            return None;
        }

        // Best-effort query physical sector size via StorageAccessAlignmentProperty.
        let mut query: STORAGE_PROPERTY_QUERY = unsafe { std::mem::zeroed() };
        query.PropertyId = StorageAccessAlignmentProperty;
        query.QueryType = PropertyStandardQuery;
        let mut align: STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let mut align_ret: u32 = 0;
        let align_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&query as *const STORAGE_PROPERTY_QUERY).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                (&mut align as *mut STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR).cast(),
                std::mem::size_of::<STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR>() as u32,
                &mut align_ret,
                std::ptr::null_mut(),
            )
        };
        let physical = if align_ok != 0
            && (align_ret as usize) >= std::mem::size_of::<STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR>()
            && align.BytesPerPhysicalSector >= logical
        {
            align.BytesPerPhysicalSector
        } else {
            logical
        };

        Some(SectorSizes { logical, physical })
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        None
    }
}

/// Probes total byte size of a block device (`\\.\PhysicalDrive*` on Windows, `S_IFBLK` on Linux).
#[allow(dead_code)]
pub fn probe_block_size(path: &Path) -> Option<u64> {
    if !is_block_device(path) {
        return None;
    }
    probe_target_size_bytes(path)
}

/// Probes total byte size of a target image file or block device.
#[allow(dead_code)]
pub fn probe_target_size_bytes(path: &Path) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meta = fs::metadata(path).ok()?;
        if (meta.mode() & libc::S_IFMT) == libc::S_IFBLK {
            let file = File::open(path).ok()?;
            let mut size: u64 = 0;
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut size) };
            if rc == 0 && size > 0 {
                Some(size)
            } else {
                None
            }
        } else if meta.is_file() {
            Some(meta.len())
        } else {
            None
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            DISK_GEOMETRY_EX, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            IOCTL_DISK_GET_LENGTH_INFO,
        };

        if is_block_device(path) {
            let file = open_windows_block_device_ro(path)?;
            let handle = file.as_raw_handle() as HANDLE;

            let mut info = GET_LENGTH_INFORMATION { Length: 0 };
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_DISK_GET_LENGTH_INFO,
                    std::ptr::null(),
                    0,
                    (&mut info as *mut GET_LENGTH_INFORMATION).cast(),
                    std::mem::size_of::<GET_LENGTH_INFORMATION>() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 && info.Length > 0 {
                return Some(info.Length as u64);
            }

            let mut buf = [0u8; 256];
            let mut geom_ret: u32 = 0;
            let geom_ok = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                    std::ptr::null(),
                    0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut geom_ret,
                    std::ptr::null_mut(),
                )
            };
            if geom_ok != 0 && (geom_ret as usize) >= std::mem::size_of::<DISK_GEOMETRY_EX>() {
                let geom = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<DISK_GEOMETRY_EX>()) };
                if geom.DiskSize > 0 {
                    return Some(geom.DiskSize as u64);
                }
            }
            return None;
        }
        let meta = fs::metadata(path).ok()?;
        if meta.is_file() {
            Some(meta.len())
        } else {
            None
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let meta = fs::metadata(path).ok()?;
        if meta.is_file() {
            Some(meta.len())
        } else {
            None
        }
    }
}

/// Probes guest-visible virtual byte size for a target disk.
/// Prefers container header metadata from magic probing (`qcow2`, `dmg`, sparse `vmdk`, `vpc`);
/// returns `None` for sparse/descriptor containers without a header size hint (caller should
/// query QMP `query-named-block-nodes` after `blockdev-add`).
#[allow(dead_code)]
pub fn probe_disk_virtual_size_bytes(path: &Path, format: &str) -> Option<u64> {
    if let Ok(detected) = crate::disk::format::probe_image_format(path) {
        if let Some(hint) = detected.virtual_size_hint {
            return Some(hint);
        }
        if matches!(
            detected.format,
            crate::disk::format::ImageFormat::Vmdk
                | crate::disk::format::ImageFormat::Vhdx
                | crate::disk::format::ImageFormat::Vpc
                | crate::disk::format::ImageFormat::Dmg
        ) {
            return None;
        }
    }
    if format.trim().eq_ignore_ascii_case("qcow2") && !is_block_device(path) {
        if let Ok(mut file) = File::open(path) {
            let mut hdr = [0u8; 32];
            if file.read_exact(&mut hdr).is_ok() {
                let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                if magic == QCOW2_MAGIC {
                    let vsize = u64::from_be_bytes([
                        hdr[24], hdr[25], hdr[26], hdr[27], hdr[28], hdr[29], hdr[30], hdr[31],
                    ]);
                    if vsize > 0 {
                        return Some(vsize);
                    }
                }
            }
        }
    }
    probe_target_size_bytes(path)
}

/// Detects host CPU vendor and feature flags (`/proc/cpuinfo` on Linux,
/// `PROCESSOR_IDENTIFIER` environment profile on Windows).
pub fn detect_host_cpu() -> HostCpuInfo {
    #[cfg(target_os = "linux")]
    {
        probe_proc_cpuinfo()
    }
    #[cfg(target_os = "windows")]
    {
        let proc_id = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default();
        let lower = proc_id.to_ascii_lowercase();
        let vendor = if lower.contains("intel") {
            CpuVendor::Intel
        } else if lower.contains("amd") {
            CpuVendor::Amd
        } else {
            CpuVendor::Intel
        };
        let flags: HashSet<String> = [
            "ssse3",
            "sse4_2",
            "popcnt",
            "avx",
            "avx2",
            "aes",
            "xsave",
            "xsaveopt",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        HostCpuInfo { vendor, flags }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        HostCpuInfo {
            vendor: CpuVendor::Other,
            flags: HashSet::new(),
        }
    }
}

pub fn probe_proc_cpuinfo() -> HostCpuInfo {
    #[cfg(target_os = "linux")]
    {
        let Ok(raw) = fs::read_to_string("/proc/cpuinfo") else {
            return HostCpuInfo {
                vendor: CpuVendor::Other,
                flags: HashSet::new(),
            };
        };
        parse_proc_cpuinfo(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        detect_host_cpu()
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_cpuinfo(raw: &str) -> HostCpuInfo {
    let mut vendor = CpuVendor::Other;
    let mut flags = HashSet::new();

    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key == "vendor_id" && vendor == CpuVendor::Other {
                vendor = match val {
                    "GenuineIntel" => CpuVendor::Intel,
                    "AuthenticAMD" => CpuVendor::Amd,
                    _ => CpuVendor::Other,
                };
            } else if key == "flags" {
                for flag in val.split_whitespace() {
                    flags.insert(flag.to_string());
                }
                break;
            }
        }
    }

    HostCpuInfo { vendor, flags }
}

#[cfg(not(target_os = "windows"))]
fn host_has_qemu_flag(host: &HostCpuInfo, qemu_flag: &str) -> bool {
    let cpuinfo_name = match qemu_flag {
        "invtsc" => "nonstop_tsc",
        "sse4.2" => "sse4_2",
        "tsc-deadline" => "tsc_deadline_timer",
        "spec-ctrl" => {
            return host.flags.contains("spec_ctrl") || host.flags.contains("ibrs");
        }
        other => other,
    };
    host.flags.contains(cpuinfo_name)
}

/// Golden `-cpu` flag string verified on Windows 11 WHPX + QEMU 11.1.0 with macOS Sequoia 15
/// (omits `+invtsc` and `,check` so WHPX never rejects guest startup, while enabling AVX2/AES/FMA/BMI
/// instructions for faster APFS crypto and guest execution).
#[cfg(any(target_os = "windows", test))]
pub const WINDOWS_WHPX_CPU_ARG: &str = "Skylake-Client-v4,vendor=GenuineIntel,vmx=off,vmware-cpuid-freq=on,+ssse3,+sse4.2,+popcnt,+avx,+avx2,+aes,+xsave,+xsaveopt,+fma,+bmi1,+bmi2,+pclmulqdq,+movbe,+rdrand,-hle,-rtm";

/// Builds the `-cpu ...` argument string based on host CPU info, accelerator availability, and macOS version.
pub fn build_cpu_arg(
    cpu: &HostCpuInfo,
    macos_version: MacOsVersion,
    kvm_available: bool,
) -> String {
    build_cpu_arg_with_migratable(cpu, macos_version, kvm_available, false)
}

fn build_cpu_arg_with_migratable(
    cpu: &HostCpuInfo,
    macos_version: MacOsVersion,
    kvm_available: bool,
    migratable: bool,
) -> String {
    #[cfg(target_os = "windows")]
    {
        let _ = (cpu, macos_version, kvm_available, migratable);
        return WINDOWS_WHPX_CPU_ARG.to_string();
    }

    #[cfg(not(target_os = "windows"))]
    {
        if !cpu.flags.contains("avx2") {
            warn!("host CPU lacks AVX2; macOS 14+ may require Haswell/Skylake-compatible CPUID");
        }

        let mut parts = Vec::new();
        match (cpu.vendor, kvm_available) {
            (CpuVendor::Intel, true) => {
                let model = if cpu.flags.contains("avx2") {
                    "Skylake-Client-v4"
                } else {
                    "Haswell-noTSX"
                };
                parts.push(model.to_string());
                parts.push("vendor=GenuineIntel".to_string());
                parts.push("vmx=off".to_string());
                parts.push("vmware-cpuid-freq=on".to_string());
                parts.push("-pdpe1gb".to_string());
                parts.push("-hle".to_string());
                parts.push("-rtm".to_string());

                for f in [
                    "invtsc",
                    "aes",
                    "pclmulqdq",
                    "avx",
                    "avx2",
                    "fma",
                    "bmi1",
                    "bmi2",
                    "ssse3",
                    "sse4.2",
                    "popcnt",
                    "xsave",
                    "xsaveopt",
                    "xgetbv1",
                    "movbe",
                    "rdrand",
                ] {
                    if f == "invtsc" && migratable {
                        continue;
                    }
                    if cpu.flags.is_empty() || host_has_qemu_flag(cpu, f) {
                        parts.push(format!("+{f}"));
                    } else {
                        debug!(flag = f, "host CPU missing flag; omitting +{f}");
                    }
                }
                parts.push("check".to_string());
            }
            _ => {
                // AMD host or non-KVM fallback (mirrors dockur-macos/src/cpu.sh).
                let model = match macos_version {
                    MacOsVersion::Ventura => "Haswell-noTSX",
                    MacOsVersion::Sequoia | MacOsVersion::Sonoma => {
                        if cpu.flags.contains("avx2") || cpu.flags.is_empty() {
                            "Skylake-Client-v4"
                        } else {
                            "Haswell-noTSX"
                        }
                    }
                };
                parts.push(model.to_string());
                parts.push("vendor=GenuineIntel".to_string());
                parts.push("vmx=off".to_string());
                parts.push("vmware-cpuid-freq=on".to_string());
                parts.push("-pdpe1gb".to_string());
                parts.push("-hle".to_string());
                parts.push("-rtm".to_string());

                if model == "Skylake-Client-v4" {
                    if kvm_available && host_has_qemu_flag(cpu, "spec-ctrl") {
                        parts.push("+spec-ctrl".to_string());
                    } else {
                        parts.push("-spec-ctrl".to_string());
                    }
                }

                for f in ["pcid", "invpcid", "tsc-deadline", "xsavec", "xsaves"] {
                    if kvm_available && host_has_qemu_flag(cpu, f) {
                        parts.push(format!("+{f}"));
                    } else {
                        parts.push(format!("-{f}"));
                    }
                }

                for f in [
                    "ssse3", "sse4.2", "popcnt", "avx", "avx2", "aes", "fma", "bmi1", "bmi2",
                    "smep", "xsave", "xsaveopt", "xgetbv1", "movbe", "rdrand",
                ] {
                    if f == "invtsc" && migratable {
                        continue;
                    }
                    if cpu.flags.is_empty() || host_has_qemu_flag(cpu, f) {
                        parts.push(format!("+{f}"));
                    }
                }
                parts.push("check".to_string());
            }
        }

        parts.join(",")
    }
}

/// Normalizes CPU core counts to macOS-friendly topologies (from `dockur-macos/src/cpu.sh`).
/// Any odd count in `2..=64` is rounded down to an even count so SMP factoring always matches `sockets * cores == total`.
pub fn normalize_cpu_cores(requested: u32) -> u32 {
    match requested {
        0 => 2,
        1 => 1,
        n if n <= 64 => {
            if n % 2 == 1 {
                n - 1
            } else {
                n
            }
        }
        other => other,
    }
}

pub fn build_smp_arg(requested: u32) -> Result<String, QemuArgsError> {
    let cores = normalize_cpu_cores(requested);
    if cores == 0 || cores > 64 {
        return Err(QemuArgsError::InvalidCpuCount(cores));
    }
    #[cfg(target_os = "windows")]
    {
        // WHPX corrupts multi-core CPUID 0x0B topology, causing XNU `cpu_thread_alloc` div-by-zero
        // unless every vCPU is exposed as its own single-core socket.
        Ok(format!("{cores},sockets={cores},cores=1,threads=1"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let (sockets, per_socket_cores) = match cores {
            1 | 2 | 4 | 8 | 16 | 24 | 32 | 64 => (1, cores),
            n => {
                let per_socket = 1u32 << n.trailing_zeros();
                let sockets = n / per_socket;
                (sockets, per_socket)
            }
        };
        debug_assert_eq!(sockets * per_socket_cores, cores);
        Ok(format!(
            "{cores},sockets={sockets},dies=1,cores={per_socket_cores},threads=1"
        ))
    }
}

pub fn find_ovmf_pair(assets_dir: &Path) -> Result<OvmfPair, QemuArgsError> {
    let mut candidates = vec![(
        assets_dir.join("ovmf/OVMF_CODE.fd"),
        assets_dir.join("ovmf/OVMF_VARS.fd"),
    )];

    #[cfg(target_os = "windows")]
    {
        candidates.push((
            assets_dir.join("ovmf/edk2-x86_64-code.fd"),
            assets_dir.join("ovmf/edk2-i386-vars.fd"),
        ));
        if let Ok(pf) = std::env::var("ProgramFiles") {
            let share = PathBuf::from(pf).join("qemu").join("share");
            candidates.push((
                share.join("edk2-x86_64-code.fd"),
                share.join("edk2-i386-vars.fd"),
            ));
        }
        candidates.push((
            PathBuf::from(r"C:\Program Files\qemu\share\edk2-x86_64-code.fd"),
            PathBuf::from(r"C:\Program Files\qemu\share\edk2-i386-vars.fd"),
        ));
    }

    #[cfg(not(target_os = "windows"))]
    {
        candidates.extend([
            (
                PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"),
                PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd"),
            ),
            (
                PathBuf::from("/usr/share/OVMF/OVMF_CODE.4m.fd"),
                PathBuf::from("/usr/share/OVMF/OVMF_VARS.4m.fd"),
            ),
            (
                PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.4m.fd"),
                PathBuf::from("/usr/share/edk2/x64/OVMF_VARS.4m.fd"),
            ),
            (
                PathBuf::from("/usr/share/edk2-ovmf/x64/OVMF_CODE.fd"),
                PathBuf::from("/usr/share/edk2-ovmf/x64/OVMF_VARS.fd"),
            ),
        ]);
    }

    let mut searched = Vec::new();
    for (code, vars) in candidates {
        searched.push(code.clone());
        if code.is_file() && vars.is_file() {
            return Ok(OvmfPair { code, vars });
        }
    }

    Err(QemuArgsError::OvmfNotFound { searched })
}

/// Bus the FAST_BOOT target disk is attached/hot-plugged onto after snapshot restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotplugBus {
    /// Pre-attached 64 TiB `null-co` `virtio-blk-pci` (`iothread=io0,num-queues=4,queue-size=256,serial=ANYMACFS-TGT`)
    /// in snapshot, swapped at `-incoming` restore to the real target `-drive id=target` and re-probed
    /// inside macOS via `open("/dev/rdiskX", O_RDWR); close(fd);` (5.7-6.3 GB/s seq, 200+ MB/s 4K QD1).
    VirtioBlkSwap,
    /// `usb-storage` (bulk-only transport) on `nec-usb-xhci` (`msi=off`) — safe fallback.
    UsbStorage,
    /// `usb-storage` (bulk-only transport) on `qemu-xhci` (MSI-X enabled).
    QemuXhci,
    /// `usb-uas` + `scsi-hd` on xhci (UAS, multiple outstanding commands).
    UsbUas,
    /// `nvme` on a pre-created hot-pluggable `pcie-root-port`.
    Nvme,
    /// `virtio-blk-pci` on a pre-created hot-pluggable `pcie-root-port`.
    VirtioBlk,
}

impl HotplugBus {
    /// Default FAST_BOOT target bus: pre-attached 64 TiB `null-co` `virtio-blk-pci` swapped on
    /// `-incoming` restore (empirically proven on Sequoia 15.6.1 Recovery: ~14x faster 4K QD1
    /// than `usb-storage` BOT, 9-88ms partition probe, works for `.img`/`.qcow2`/`/dev/sdX`/`--read-only`).
    /// Set `ANYMACFS_HOTPLUG_BUS=usb` to revert to `nec-usb-xhci` + `usb-storage`.
    pub const DEFAULT: Self = Self::VirtioBlkSwap;

    pub const fn tag(self) -> &'static str {
        match self {
            Self::VirtioBlkSwap => "virtio-blk-swap",
            Self::UsbStorage => "usb-storage",
            Self::QemuXhci => "qemu-xhci",
            Self::UsbUas => "usb-uas",
            Self::Nvme => "nvme-rp",
            Self::VirtioBlk => "virtio-blk-rp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "virtio-blk-swap" | "swap" | "virtio-blk" | "virtio" => Some(Self::VirtioBlkSwap),
            "usb" | "usb-storage" | "bot" | "nec-xhci" => Some(Self::UsbStorage),
            "qemu-xhci" | "xhci-msix" => Some(Self::QemuXhci),
            "uas" | "usb-uas" => Some(Self::UsbUas),
            "nvme" | "nvme-rp" => Some(Self::Nvme),
            "virtio-blk-rp" => Some(Self::VirtioBlk),
            _ => None,
        }
    }

    /// Effective bus: `ANYMACFS_HOTPLUG_BUS` override, else `DEFAULT`.
    pub fn selected() -> Self {
        std::env::var("ANYMACFS_HOTPLUG_BUS")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(Self::DEFAULT)
    }

    pub const fn uses_xhci(self) -> bool {
        matches!(self, Self::UsbStorage | Self::QemuXhci | Self::UsbUas)
    }

    /// Returns `true` when the target `virtio-blk-pci` device is baked into the snapshot using a
    /// 64 TiB `null-co` placeholder and swapped to the real `-drive id=target` at `-incoming` restore.
    pub const fn is_preattached_swap(self) -> bool {
        matches!(self, Self::VirtioBlkSwap)
    }

    /// Maps this hotplug bus to the corresponding effective [`DiskBus`].
    pub const fn to_disk_bus(self) -> DiskBus {
        match self {
            Self::VirtioBlkSwap | Self::VirtioBlk => DiskBus::VirtioBlk,
            Self::UsbStorage | Self::QemuXhci | Self::UsbUas => DiskBus::Usb,
            Self::Nvme => DiskBus::Nvme,
        }
    }
}

pub const FAST_BOOT_TARGET_IOTHREAD: &str = "io0";
#[allow(dead_code)]
pub const FAST_BOOT_TARGET_DEVICE_ID: &str = "vblk_target";
#[allow(dead_code)]
pub const FAST_BOOT_TARGET_DRIVE_ID: &str = "target";
#[allow(dead_code)]
pub const FAST_BOOT_TARGET_SERIAL: &str = "ANYMACFS-TGT";
/// 64 TiB (`null-co`, 0 bytes on host disk) so one snapshot covers any target disk up to 64 TiB.
pub const FAST_BOOT_PLACEHOLDER_BYTES: u64 = 64 * 1024 * 1024 * 1024 * 1024;

/// Number of pre-attached 512B logical-sector `virtio-blk-pci` fast slots.
/// Windows limits `WaitForMultipleObjects` in QEMU's `aio-win32.c` to `MAXIMUM_WAIT_OBJECTS = 64`
/// per `iothread`; keep total `(slots * FAST_SLOT_NUM_QUEUES)` well under 64 (8 * 2 = 16).
#[cfg(not(target_os = "windows"))]
pub const FAST_SLOT_512_COUNT: usize = 12;
#[cfg(target_os = "windows")]
pub const FAST_SLOT_512_COUNT: usize = 6;
/// Number of pre-attached 4Kn (`4096/4096`) `virtio-blk-pci` fast slots.
#[cfg(not(target_os = "windows"))]
pub const FAST_SLOT_4KN_COUNT: usize = 4;
#[cfg(target_os = "windows")]
pub const FAST_SLOT_4KN_COUNT: usize = 2;
/// Total pre-attached `virtio-blk-pci` fast slots in the shared VM snapshot.
pub const FAST_SLOT_TOTAL_COUNT: usize = FAST_SLOT_512_COUNT + FAST_SLOT_4KN_COUNT;
/// VirtIO queue count per pre-attached fast slot (`io0` shares all fast slots).
#[cfg(not(target_os = "windows"))]
pub const FAST_SLOT_NUM_QUEUES: u32 = 4;
#[cfg(target_os = "windows")]
pub const FAST_SLOT_NUM_QUEUES: u32 = 2;

const QCOW2_MAGIC: u32 = 0x5146_49fb;
const QCOW2_VERSION: u32 = 3;
const QCOW2_CLUSTER_BITS: u32 = 16;
const QCOW2_CLUSTER_SIZE: u64 = 1u64 << QCOW2_CLUSTER_BITS;
const QCOW2_REFCOUNT_TABLE_OFFSET: u64 = QCOW2_CLUSTER_SIZE; // 0x10000
const QCOW2_REFCOUNT_BLOCK_OFFSET: u64 = QCOW2_CLUSTER_SIZE * 2; // 0x20000
const QCOW2_L1_TABLE_OFFSET: u64 = QCOW2_CLUSTER_SIZE * 3; // 0x30000
const QCOW2_REFCOUNT_ORDER: u32 = 4; // 16-bit refcounts
const QCOW2_REFCOUNT_BLOCK_ENTRIES: u64 = QCOW2_CLUSTER_SIZE / 2; // 32768 clusters
const QCOW2_L2_ENTRIES_PER_CLUSTER: u64 = QCOW2_CLUSTER_SIZE / 8; // 8192 entries
const QCOW2_BYTES_PER_L1_ENTRY: u64 = QCOW2_L2_ENTRIES_PER_CLUSTER * QCOW2_CLUSTER_SIZE; // 512 MiB
const QCOW2_V3_HEADER_LEN: u32 = 104;

pub fn fast_slot_null_node(idx: usize) -> String {
    format!("null_s{idx}")
}

pub fn fast_slot_raw_node(idx: usize) -> String {
    format!("slot_s{idx}")
}

pub fn fast_slot_device_id(idx: usize) -> String {
    format!("vblk_s{idx}")
}

pub fn fast_slot_serial(idx: usize) -> String {
    format!("ANYMACFS-S{idx:02}")
}

/// Writes a sparse empty QCOW2 v3 overlay image (`cluster_bits=16`, `refcount_order=4`,
/// `header_length=104`) with `backing_file_offset=0` so QMP `blockdev-add` can attach an
/// already-open `read-only: true` target node as its `backing` node.
///
/// Virtual size is rounded up to a 4096-byte multiple; all metadata clusters `0..(3 + l1_clusters)`
/// are marked with refcount `1` so the image is clean under `qemu-img check`.
pub fn create_ephemeral_ro_qcow2_overlay(
    ovl_path: &Path,
    virtual_size_bytes: u64,
) -> std::io::Result<()> {
    if virtual_size_bytes == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "QCOW2 overlay virtual_size_bytes must be non-zero",
        ));
    }
    let virtual_size = virtual_size_bytes
        .checked_next_multiple_of(4096)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "QCOW2 overlay virtual_size_bytes overflow rounding up to 4096",
            )
        })?;
    let l1_entries_u64 = virtual_size.div_ceil(QCOW2_BYTES_PER_L1_ENTRY).max(1);
    let l1_entries = u32::try_from(l1_entries_u64).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "QCOW2 overlay l1_size exceeds u32",
        )
    })?;
    let l1_bytes = l1_entries_u64.saturating_mul(8);
    let l1_clusters = l1_bytes.div_ceil(QCOW2_CLUSTER_SIZE);
    let total_meta_clusters = 3u64.saturating_add(l1_clusters);
    if total_meta_clusters > QCOW2_REFCOUNT_BLOCK_ENTRIES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "QCOW2 overlay metadata clusters ({total_meta_clusters}) exceed single refcount block ({QCOW2_REFCOUNT_BLOCK_ENTRIES})"
            ),
        ));
    }

    if let Some(parent) = ovl_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(ovl_path);
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(target_os = "linux")]
    open_opts.mode(0o600);
    let mut file = open_opts.open(ovl_path)?;

    let mut hdr = [0u8; QCOW2_V3_HEADER_LEN as usize];
    hdr[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
    hdr[4..8].copy_from_slice(&QCOW2_VERSION.to_be_bytes());
    // backing_file_offset (8..16) = 0, backing_file_size (16..20) = 0
    hdr[20..24].copy_from_slice(&QCOW2_CLUSTER_BITS.to_be_bytes());
    hdr[24..32].copy_from_slice(&virtual_size.to_be_bytes());
    // crypt_method (32..36) = 0
    hdr[36..40].copy_from_slice(&l1_entries.to_be_bytes());
    hdr[40..48].copy_from_slice(&QCOW2_L1_TABLE_OFFSET.to_be_bytes());
    hdr[48..56].copy_from_slice(&QCOW2_REFCOUNT_TABLE_OFFSET.to_be_bytes());
    hdr[56..60].copy_from_slice(&1u32.to_be_bytes()); // refcount_table_clusters = 1
    // nb_snapshots (60..64) = 0, snapshots_offset (64..72) = 0
    // incompatible/compatible/autoclear features (72..96) = 0
    hdr[96..100].copy_from_slice(&QCOW2_REFCOUNT_ORDER.to_be_bytes());
    hdr[100..104].copy_from_slice(&QCOW2_V3_HEADER_LEN.to_be_bytes());

    file.write_all(&hdr)?;

    // Refcount table entry 0 points to the refcount block at cluster 2 (0x20000).
    file.seek(SeekFrom::Start(QCOW2_REFCOUNT_TABLE_OFFSET))?;
    file.write_all(&QCOW2_REFCOUNT_BLOCK_OFFSET.to_be_bytes())?;

    // Refcount block marks clusters 0..(3 + l1_clusters) as allocated (refcount = 1).
    let mut rc_block = Vec::with_capacity((total_meta_clusters as usize) * 2);
    for _ in 0..total_meta_clusters {
        rc_block.extend_from_slice(&1u16.to_be_bytes());
    }
    file.seek(SeekFrom::Start(QCOW2_REFCOUNT_BLOCK_OFFSET))?;
    file.write_all(&rc_block)?;

    // Sparse L1 table covers the full virtual size with all-zero (unallocated) entries.
    let file_len = total_meta_clusters.saturating_mul(QCOW2_CLUSTER_SIZE);
    file.set_len(file_len)?;
    file.flush()?;
    Ok(())
}

/// Resolves an optional sparse `BaseSystem.raw` path for the Recovery drive.
///
/// Respects `ANYMACFS_RECOVERY_FORMAT=dmg` (forces DMG fallback for debugging/A-B tests).
/// Otherwise prefers `explicit_raw` (wired from `RecoveryArtifacts::raw_path`) if it is a
/// non-empty regular file, and falls back to `recovery_dmg.with_extension("raw")` when present.
pub fn resolve_recovery_raw_path(
    recovery_dmg: &Path,
    explicit_raw: Option<&Path>,
) -> Option<PathBuf> {
    if std::env::var("ANYMACFS_RECOVERY_FORMAT")
        .ok()
        .map(|v| v.trim().eq_ignore_ascii_case("dmg"))
        .unwrap_or(false)
    {
        return None;
    }

    let is_valid = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    };

    if let Some(p) = explicit_raw {
        return is_valid(p).then(|| p.to_path_buf());
    }

    let sibling = recovery_dmg.with_extension("raw");
    is_valid(&sibling).then_some(sibling)
}

pub const HOTPLUG_ROOT_PORT: &str = "hp_rp0";
pub const HOTPLUG_IOTHREAD: &str = "io_hp0";
pub const HOTPLUG_BLOCKDEV_NODE: &str = "target_blk";
pub const HOTPLUG_USB_DEVICE_ID: &str = "target_usb";
pub const HOTPLUG_USB_BUS: &str = "xhci.0";

pub fn is_block_device(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        fs::metadata(path)
            .map(|m| (m.mode() & libc::S_IFMT) == libc::S_IFBLK)
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        crate::disk::format::is_windows_raw_device_path(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        false
    }
}

/// Escapes commas for QEMU `QemuOpts` option values (`file=`, `path=`, `mem-path=`).
/// Commas are doubled (`,,`); ordinary Windows paths like `C:\...` pass through unchanged.
pub fn escape_qemu_opt_value(path: &Path) -> String {
    let raw = path.display().to_string();
    if raw.contains(',') {
        raw.replace(',', ",,")
    } else {
        raw
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetDiscardOpts {
    pub discard_unmap: bool,
    pub detect_zeroes_unmap: bool,
}

/// Resolves QEMU `discard=unmap` and `detect-zeroes=unmap` options for a target disk.
///
/// Controlled by `ANYMACFS_QEMU_DISCARD` (`auto` | `unmap` | `ignore` | `off` | `0`) and
/// `ANYMACFS_QEMU_DETECT_ZEROES` (`unmap`).
///
/// By default (`None` / `auto`):
/// - Read-only targets and host block devices disable both.
/// - `qcow2` regular files enable both so sparse images stay compact.
/// - `raw` regular files disable both to avoid QEMU zero-scan CPU overhead and
///   host filesystem hole-punch latency spikes.
pub fn resolve_target_discard_opts(
    format: &str,
    read_only: bool,
    is_block_device: bool,
    discard_env: Option<&str>,
    detect_zeroes_env: Option<&str>,
) -> TargetDiscardOpts {
    let is_qcow2 = format.trim().eq_ignore_ascii_case("qcow2");
    let detect_zeroes_unmap_env = detect_zeroes_env
        .map(|v| v.trim().eq_ignore_ascii_case("unmap"))
        .unwrap_or(false);

    match discard_env
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("ignore") | Some("off") | Some("0") => TargetDiscardOpts {
            discard_unmap: false,
            detect_zeroes_unmap: false,
        },
        Some("unmap") => TargetDiscardOpts {
            discard_unmap: !read_only,
            detect_zeroes_unmap: !read_only && (is_qcow2 || detect_zeroes_unmap_env),
        },
        other => {
            if let Some(val) = other {
                if !val.is_empty() && val != "auto" {
                    warn!(
                        value = %val,
                        "ignoring unrecognized ANYMACFS_QEMU_DISCARD value; using auto"
                    );
                }
            }
            if read_only || is_block_device {
                TargetDiscardOpts {
                    discard_unmap: false,
                    detect_zeroes_unmap: false,
                }
            } else if is_qcow2 {
                TargetDiscardOpts {
                    discard_unmap: true,
                    detect_zeroes_unmap: true,
                }
            } else {
                TargetDiscardOpts {
                    discard_unmap: false,
                    detect_zeroes_unmap: false,
                }
            }
        }
    }
}

pub fn resolve_target_discard_opts_from_env(
    format: &str,
    read_only: bool,
    is_block_device: bool,
) -> TargetDiscardOpts {
    let discard_env = std::env::var("ANYMACFS_QEMU_DISCARD").ok();
    let detect_zeroes_env = std::env::var("ANYMACFS_QEMU_DETECT_ZEROES").ok();
    resolve_target_discard_opts(
        format,
        read_only,
        is_block_device,
        discard_env.as_deref(),
        detect_zeroes_env.as_deref(),
    )
}

fn append_target_discard_drive_opts(drive_arg: &mut String, opts: TargetDiscardOpts) {
    if opts.discard_unmap {
        drive_arg.push_str(",discard=unmap");
    }
    if opts.detect_zeroes_unmap {
        drive_arg.push_str(",detect-zeroes=unmap");
    }
}

pub fn build_blockdev_add_for_node(
    node_name: &str,
    path: &Path,
    format: &str,
    read_only: bool,
    aio: AioBackend,
    cache_direct: bool,
    is_blk: bool,
) -> serde_json::Value {
    let effective_ro = read_only
        || format.trim().eq_ignore_ascii_case("dmg")
        || crate::disk::format::probe_image_format(path).is_ok_and(|f| f.force_read_only);
    let file_driver = if is_blk { "host_device" } else { "file" };
    let mut obj = serde_json::json!({
        "node-name": node_name,
        "driver": format,
        "read-only": effective_ro,
        "cache": {
            "direct": cache_direct,
            "no-flush": false
        },
        "file": {
            "driver": file_driver,
            "filename": path.to_string_lossy(),
            "aio": aio.as_str(),
            "cache": {
                "direct": cache_direct,
                "no-flush": false
            }
        }
    });
    let discard_opts = resolve_target_discard_opts_from_env(format, effective_ro, is_blk);
    if let Some(map) = obj.as_object_mut() {
        if discard_opts.discard_unmap {
            map.insert("discard".to_string(), serde_json::json!("unmap"));
        }
        if discard_opts.detect_zeroes_unmap {
            map.insert("detect-zeroes".to_string(), serde_json::json!("unmap"));
        }
    }
    obj
}

pub fn build_hotplug_blockdev_add(
    path: &Path,
    format: &str,
    read_only: bool,
    aio: AioBackend,
    cache_direct: bool,
    is_blk: bool,
) -> serde_json::Value {
    build_blockdev_add_for_node(
        HOTPLUG_BLOCKDEV_NODE,
        path,
        format,
        read_only,
        aio,
        cache_direct,
        is_blk,
    )
}

pub fn build_ro_overlay_blockdev_add(
    ovl_node: &str,
    ovl_path: &Path,
    backing_node: &str,
) -> serde_json::Value {
    serde_json::json!({
        "node-name": ovl_node,
        "driver": "qcow2",
        "read-only": false,
        "file": {
            "driver": "file",
            "filename": ovl_path.to_string_lossy(),
            "aio": "threads"
        },
        "backing": backing_node
    })
}

pub fn build_slot_reopen_option(raw_node: &str, file_node: &str) -> serde_json::Value {
    serde_json::json!({
        "node-name": raw_node,
        "driver": "raw",
        "file": file_node
    })
}

pub fn build_hotplug_device_add(sector_sizes: Option<&SectorSizes>) -> serde_json::Value {
    build_hotplug_device_adds(HotplugBus::UsbStorage, sector_sizes)
        .into_iter()
        .next()
        .expect("usb-storage has one device")
}

/// QMP `device_add` argument objects (to be issued in order) that attach `HOTPLUG_BLOCKDEV_NODE`
/// to the guest through `bus`.
pub fn build_hotplug_device_adds(
    bus: HotplugBus,
    sector_sizes: Option<&SectorSizes>,
) -> Vec<serde_json::Value> {
    let mut sizes = serde_json::Map::new();
    if let Some(s) = sector_sizes {
        sizes.insert("logical_block_size".into(), serde_json::json!(s.logical));
        sizes.insert("physical_block_size".into(), serde_json::json!(s.physical));
    }
    let with_sizes = |mut base: serde_json::Value| {
        if let Some(map) = base.as_object_mut() {
            for (k, v) in &sizes {
                map.insert(k.clone(), v.clone());
            }
        }
        base
    };
    match bus {
        HotplugBus::UsbStorage | HotplugBus::QemuXhci => vec![with_sizes(serde_json::json!({
            "driver": "usb-storage",
            "id": HOTPLUG_USB_DEVICE_ID,
            "bus": HOTPLUG_USB_BUS,
            "drive": HOTPLUG_BLOCKDEV_NODE,
            "removable": true
        }))],
        HotplugBus::UsbUas => vec![
            serde_json::json!({
                "driver": "usb-uas",
                "id": HOTPLUG_USB_DEVICE_ID,
                "bus": HOTPLUG_USB_BUS
            }),
            with_sizes(serde_json::json!({
                "driver": "scsi-hd",
                "id": "target_scsi",
                "bus": format!("{HOTPLUG_USB_DEVICE_ID}.0"),
                "drive": HOTPLUG_BLOCKDEV_NODE,
                "rotation_rate": 1
            })),
        ],
        HotplugBus::Nvme => vec![with_sizes(serde_json::json!({
            "driver": "nvme",
            "id": "target_nvme",
            "bus": HOTPLUG_ROOT_PORT,
            "drive": HOTPLUG_BLOCKDEV_NODE,
            "serial": "ANYMACFS01"
        }))],
        HotplugBus::VirtioBlkSwap => vec![],
        HotplugBus::VirtioBlk => vec![with_sizes(serde_json::json!({
            "driver": "virtio-blk-pci",
            "id": "target_vblk",
            "bus": HOTPLUG_ROOT_PORT,
            "drive": HOTPLUG_BLOCKDEV_NODE,
            "iothread": HOTPLUG_IOTHREAD,
            "num-queues": 4,
            "queue-size": 256
        }))],
    }
}

fn virtio_blk_swap_sector_props(target_logical_block_size: u32) -> String {
    if target_logical_block_size > 512 {
        format!(
            ",logical_block_size={target_logical_block_size},physical_block_size={target_logical_block_size}"
        )
    } else {
        String::new()
    }
}

/// `-device`/`-object`/`-global` arguments that must exist at boot (and therefore in the saved
/// vmstate) so the target disk can be hot-plugged after a snapshot restore.
#[allow(dead_code)]
pub fn hotplug_boot_args(bus: HotplugBus) -> Vec<String> {
    hotplug_boot_args_with_sector_size(bus, 512)
}

/// Like [`hotplug_boot_args`], with an explicit logical sector size (`512` or `4096`).
/// For `HotplugBus::VirtioBlkSwap`, emits the unified multi-slot topology (`io0` + 12 x 512B +
/// 4 x 4Kn `virtio-blk-pci` slots backed by `null_s*` -> `slot_s*`, plus `nec-usb-xhci` with
/// `p2=15,p3=15` for unlimited USB hub overflow) identically regardless of target sector size.
pub fn hotplug_boot_args_with_sector_size(
    bus: HotplugBus,
    _target_logical_block_size: u32,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    match bus {
        HotplugBus::VirtioBlkSwap => {
            args.push("-object".into());
            args.push(format!("iothread,id={FAST_BOOT_TARGET_IOTHREAD}"));
            for i in 0..FAST_SLOT_TOTAL_COUNT {
                let null_node = fast_slot_null_node(i);
                let raw_node = fast_slot_raw_node(i);
                let dev_id = fast_slot_device_id(i);
                let serial = fast_slot_serial(i);
                let block_props = if i >= FAST_SLOT_512_COUNT {
                    virtio_blk_swap_sector_props(4096)
                } else {
                    String::new()
                };
                args.push("-blockdev".into());
                args.push(format!(
                    "driver=null-co,node-name={null_node},size={FAST_BOOT_PLACEHOLDER_BYTES},read-zeroes=on"
                ));
                args.push("-blockdev".into());
                args.push(format!(
                    "driver=raw,node-name={raw_node},file={null_node}"
                ));
                args.push("-device".into());
                args.push(format!(
                    "virtio-blk-pci,id={dev_id},drive={raw_node},iothread={FAST_BOOT_TARGET_IOTHREAD},num-queues={FAST_SLOT_NUM_QUEUES},queue-size=256,serial={serial}{block_props}"
                ));
            }
            args.push("-device".into());
            args.push("nec-usb-xhci,id=xhci,p2=15,p3=15".into());
            args.push("-global".into());
            args.push("nec-usb-xhci.msi=off".into());
        }
        HotplugBus::UsbStorage | HotplugBus::UsbUas => {
            args.push("-device".into());
            args.push("nec-usb-xhci,id=xhci".into());
            args.push("-global".into());
            args.push("nec-usb-xhci.msi=off".into());
        }
        HotplugBus::QemuXhci => {
            args.push("-device".into());
            args.push("qemu-xhci,id=xhci".into());
        }
        HotplugBus::Nvme | HotplugBus::VirtioBlk => {
            args.push("-object".into());
            args.push(format!("iothread,id={HOTPLUG_IOTHREAD}"));
            args.push("-device".into());
            args.push(format!(
                "pcie-root-port,id={HOTPLUG_ROOT_PORT},bus=pcie.0,chassis=1,slot=1"
            ));
        }
    }
    args
}

#[allow(dead_code)]
pub fn detect_disk_format(path: &Path) -> &'static str {
    crate::disk::format::probe_image_format(path)
        .ok()
        .and_then(|f| f.driver)
        .unwrap_or("raw")
}

pub fn build_qemu_args(
    spec: &QemuLaunchSpec,
    probes: &HostProbes,
) -> Result<Vec<String>, QemuArgsError> {
    build_qemu_args_with_whpx_migration(spec, probes, false)
}

pub fn build_qemu_args_with_whpx_migration(
    spec: &QemuLaunchSpec,
    probes: &HostProbes,
    whpx_migration: bool,
) -> Result<Vec<String>, QemuArgsError> {
    for (label, p) in [
        ("OVMF_CODE", &spec.ovmf_code),
        ("OVMF_VARS", &spec.ovmf_vars),
        ("boot.img", &spec.boot_img),
    ] {
        if !p.is_file() {
            return Err(QemuArgsError::MissingFile(format!(
                "{label}: {}",
                p.display()
            )));
        }
    }
    if let Some(ref raw_path) = spec.recovery_raw {
        if !raw_path.is_file() {
            return Err(QemuArgsError::MissingFile(format!(
                "BaseSystem.raw: {}",
                raw_path.display()
            )));
        }
    } else if !spec.recovery_dmg.is_file() {
        return Err(QemuArgsError::MissingFile(format!(
            "BaseSystem.dmg: {}",
            spec.recovery_dmg.display()
        )));
    }

    if let Some(RamBackendSpec::FileCow(ref path)) = spec.ram_file {
        if !path.is_file() {
            return Err(QemuArgsError::MissingFile(format!(
                "ram.bin: {}",
                path.display()
            )));
        }
    }

    let mut args = Vec::with_capacity(64);

    if let Some(ref dir) = spec.qemu_datadir {
        if dir.is_dir() {
            args.push("-L".into());
            args.push(dir.to_string_lossy().into_owned());
        }
    }

    // Base machine & headless settings
    let (mut machine_arg, use_separate_whpx_accel) = {
        #[cfg(target_os = "windows")]
        {
            if probes.kvm_available {
                if whpx_migration {
                    ("q35".to_string(), true)
                } else {
                    ("q35,accel=whpx,kernel-irqchip=on".to_string(), false)
                }
            } else {
                ("q35,accel=tcg".to_string(), false)
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = whpx_migration;
            let accel = if probes.kvm_available { "kvm" } else { "tcg" };
            let m = if probes.kvm_available {
                "q35,accel=kvm,kernel-irqchip=on".to_string()
            } else {
                format!("q35,accel={accel}")
            };
            (m, false)
        }
    };
    if spec.ram_file.is_some() {
        machine_arg.push_str(",memory-backend=pc.ram");
    }
    args.push("-machine".into());
    args.push(machine_arg);
    if use_separate_whpx_accel {
        args.push("-accel".into());
        args.push("whpx,kernel-irqchip=on,migration=on".into());
    }

    args.extend([
        "-global".into(),
        "ICH9-LPC.disable_s3=1".into(),
        "-global".into(),
        "ICH9-LPC.disable_s4=1".into(),
        "-global".into(),
        "ICH9-LPC.acpi-pci-hotplug-with-bridge-support=off".into(),
        "-rtc".into(),
        "base=utc".into(),
        "-smbios".into(),
        "type=2".into(),
        "-display".into(),
        "none".into(),
        "-vga".into(),
        "none".into(),
        "-audio".into(),
        "none".into(),
        "-no-reboot".into(),
    ]);

    args.push("-device".into());
    args.push(format!("isa-applesmc,osk={}", decode_smc_osk()));

    args.push("-cpu".into());
    args.push(build_cpu_arg_with_migratable(
        &probes.cpu,
        spec.macos_version,
        probes.kvm_available,
        spec.fast_boot || spec.incoming_exec.is_some(),
    ));

    args.push("-smp".into());
    args.push(build_smp_arg(spec.cpu_cores)?);

    args.push("-m".into());
    args.push(spec.ram_mib.to_string());
    if let Some(ref ram_backend) = spec.ram_file {
        args.push("-object".into());
        match ram_backend {
            RamBackendSpec::FileShare(path) => {
                // `memory-backend-file,share=on` sets `RAM_NAMED_FILE` so `x-ignore-shared` skips
                // 100% of guest RAM (~2.4 MiB `vmstate.bin`); staging `path` on in-RAM `tmpfs`
                // avoids btrfs 4K mmap writeback stalls during cold boot.
                args.push(format!(
                    "memory-backend-file,id=pc.ram,size={}M,mem-path={},share=on",
                    spec.ram_mib,
                    escape_qemu_opt_value(path)
                ));
            }
            RamBackendSpec::FileCow(path) => {
                // `share=off,readonly=on,rom=off` maps `0444` `ram.bin` as `rw-p` (MAP_PRIVATE CoW)
                // on QEMU 10.2.4 & 11.1.4 so guest writes never mutate the cached RAM template.
                args.push(format!(
                    "memory-backend-file,id=pc.ram,size={}M,mem-path={},share=off,readonly=on,rom=off",
                    spec.ram_mib,
                    escape_qemu_opt_value(path)
                ));
            }
        }
    } else if probes.hugepages_available {
        info!(
            free_mib = probes.hugepages_free_mib,
            ram_mib = spec.ram_mib,
            "enabling /dev/hugepages -mem-prealloc for guest RAM"
        );
        args.extend([
            "-mem-path".into(),
            "/dev/hugepages".into(),
            "-mem-prealloc".into(),
        ]);
    }

    // OVMF pflash pair
    args.push("-drive".into());
    args.push(format!(
        "if=pflash,format=raw,readonly=on,file={}",
        escape_qemu_opt_value(&spec.ovmf_code)
    ));
    args.push("-drive".into());
    args.push(format!(
        "if=pflash,format=raw,file={}",
        escape_qemu_opt_value(&spec.ovmf_vars)
    ));

    // Boot image (OpenCore ESP) + BaseSystem.{raw,dmg} (Recovery)
    let (boot_aio, boot_cache) = select_aio_and_cache_with_probes(&spec.boot_img, probes);
    let recovery_drive_arg = if let Some(ref raw_path) = spec.recovery_raw {
        let (rec_aio, rec_cache) = select_aio_and_cache_with_probes(raw_path, probes);
        format!(
            "id=recovery,if=none,file={},format=raw,cache={rec_cache},aio={},readonly=on",
            escape_qemu_opt_value(raw_path),
            rec_aio.as_str()
        )
    } else {
        format!(
            "id=recovery,if=none,file={},format=dmg,readonly=on",
            escape_qemu_opt_value(&spec.recovery_dmg)
        )
    };
    match spec.recovery_bus {
        RecoveryBus::VirtioBlk => {
            args.push("-drive".into());
            args.push(format!(
                "id=opencore,if=none,file={},format=raw,cache={boot_cache},aio={},readonly=on",
                escape_qemu_opt_value(&spec.boot_img),
                boot_aio.as_str()
            ));
            args.push("-device".into());
            args.push("virtio-blk-pci,drive=opencore,bootindex=1".into());

            args.push("-drive".into());
            args.push(recovery_drive_arg);
            args.push("-device".into());
            args.push("virtio-blk-pci,drive=recovery,bootindex=2".into());
        }
        RecoveryBus::Sata => {
            args.push("-device".into());
            args.push("ich9-ahci,id=ahci_sys".into());

            args.push("-drive".into());
            args.push(format!(
                "id=opencore,if=none,file={},format=raw,cache={boot_cache},aio={},readonly=on",
                escape_qemu_opt_value(&spec.boot_img),
                boot_aio.as_str()
            ));
            args.push("-device".into());
            args.push("ide-hd,bus=ahci_sys.0,drive=opencore,bootindex=1".into());

            args.push("-drive".into());
            args.push(recovery_drive_arg);
            args.push("-device".into());
            args.push("ide-hd,bus=ahci_sys.1,drive=recovery,bootindex=2".into());
        }
    }

    // Target disk (cold boot, FAST_BOOT VirtioBlkSwap multi-slot save/restore, or QMP-hotplug)
    let mut xhci_attached = false;
    let is_fast_boot = spec.fast_boot || spec.incoming_exec.is_some();
    if is_fast_boot && spec.hotplug_bus.is_preattached_swap() {
        args.extend(hotplug_boot_args_with_sector_size(
            HotplugBus::VirtioBlkSwap,
            spec.target_logical_block_size,
        ));
    } else {
        if spec.incoming_exec.is_none() {
            if let Some(ref target) = spec.target {
                let effective_ro = target.read_only
                    || target.format.trim().eq_ignore_ascii_case("dmg")
                    || crate::disk::format::probe_image_format(&target.path)
                        .is_ok_and(|f| f.force_read_only);
                let (t_aio, t_cache, _t_cache_direct) =
                    select_target_aio_and_cache_with_probes(&target.path, effective_ro, probes);
                let mut drive_arg = format!(
                    "id=target,if=none,file={},format={},cache={t_cache},aio={}",
                    escape_qemu_opt_value(&target.path),
                    target.format,
                    t_aio.as_str()
                );
                if effective_ro {
                    drive_arg.push_str(",readonly=on");
                } else {
                    let discard_opts = resolve_target_discard_opts_from_env(
                        &target.format,
                        effective_ro,
                        is_block_device(&target.path),
                    );
                    append_target_discard_drive_opts(&mut drive_arg, discard_opts);
                }
                args.push("-drive".into());
                args.push(drive_arg);

                let block_props = target
                    .sector_sizes
                    .as_ref()
                    .map(|s| {
                        format!(
                            ",logical_block_size={},physical_block_size={}",
                            s.logical, s.physical
                        )
                    })
                    .unwrap_or_default();

                // Cold-boot `Auto` defaults to VirtioBlk (9 GB/s seq, 52.5k 4K IOPS on Sequoia vs NVMe 25.6k).
                // Both Linux KVM and Windows WHPX offload target disk I/O onto a dedicated IOThread
                // so block traffic never contends with the QEMU main event loop / SLIRP network stack.
                match target.bus {
                    DiskBus::Auto | DiskBus::VirtioBlk => {
                        args.push("-object".into());
                        args.push("iothread,id=io0".into());
                        args.push("-device".into());
                        args.push(format!(
                            "virtio-blk-pci,drive=target,iothread=io0,num-queues=4,queue-size=256{block_props}"
                        ));
                    }
                    DiskBus::Nvme => {
                        args.push("-device".into());
                        #[cfg(target_os = "windows")]
                        args.push(format!(
                            "nvme,drive=target,serial=ANYMACFS01{block_props}"
                        ));
                        #[cfg(not(target_os = "windows"))]
                        args.push(format!(
                            "nvme,drive=target,serial=ANYMACFS01,ioeventfd=on{block_props}"
                        ));
                    }
                    DiskBus::Sata => {
                        args.push("-device".into());
                        args.push("ich9-ahci,id=ahci_target".into());
                        args.push("-device".into());
                        args.push(format!(
                            "ide-hd,bus=ahci_target.0,drive=target{block_props}"
                        ));
                    }
                    DiskBus::Usb => {
                        args.push("-device".into());
                        args.push("nec-usb-xhci,id=xhci".into());
                        args.push("-global".into());
                        args.push("nec-usb-xhci.msi=off".into());
                        args.push("-device".into());
                        args.push(format!(
                            "usb-storage,bus=xhci.0,drive=target,removable=on{block_props}"
                        ));
                        xhci_attached = true;
                    }
                }
            }
        } else if spec.target.is_some() {
            debug!("incoming snapshot restore mode: omitting CLI target disk (hotplugged via QMP)");
        }

        if is_fast_boot {
            let bus = spec.hotplug_bus;
            if !(bus.uses_xhci() && xhci_attached) {
                args.extend(hotplug_boot_args_with_sector_size(
                    bus,
                    spec.target_logical_block_size,
                ));
            }
        }
    }

    // Guest agent injection:
    // - Linux: virtio-9p share (`launch.sh` + `env.sh` + `anymacfs-agent`).
    // - Windows: read-only raw USTAR tar disk image (`agent.img`, since Windows QEMU lacks fsdev/9p).
    #[cfg(target_os = "windows")]
    {
        let agent_img = spec.share_9p_dir.join("agent.img");
        args.push("-drive".into());
        args.push(format!(
            "id=agentimg,if=none,file={},format=raw,readonly=on",
            escape_qemu_opt_value(&agent_img)
        ));
        args.push("-device".into());
        args.push("virtio-blk-pci,drive=agentimg".into());
    }
    #[cfg(not(target_os = "windows"))]
    {
        args.push("-fsdev".into());
        args.push(format!(
            "local,id=fsdev0,path={},security_model=none,readonly=on",
            escape_qemu_opt_value(&spec.share_9p_dir)
        ));
        args.push("-device".into());
        args.push("virtio-9p-pci,fsdev=fsdev0,mount_tag=anymacfs".into());
    }

    // Transport: zero-TCP virtio-vsock (primary), TAP+vhost-net, or SLIRP fallback
    match &spec.net_mode {
        NetMode::Vsock { cid, .. } => {
            // Suppress QEMU's default e1000e NIC (efi-e1000e.rom is absent from the minimal
            // standalone runtime, and vsock-only mode wants zero TCP/IP NICs in the guest).
            args.push("-nic".into());
            args.push("none".into());
            args.push("-device".into());
            args.push(format!("vhost-vsock-pci,id=vsock0,guest-cid={cid}"));
        }
        NetMode::Tap {
            ifname,
            multi_queue,
            vhost,
            ..
        } => {
            let mut netdev = format!("tap,id=net0,ifname={ifname},script=no,downscript=no");
            if *vhost {
                netdev.push_str(",vhost=on");
            }
            if *multi_queue {
                netdev.push_str(",queues=4");
            }
            args.push("-netdev".into());
            args.push(netdev);

            // QEMU rejects tx_queue_size > 256 unless the backend is vhost-user (verified on 10.2.4).
            let (rx_q, tx_q) = if *vhost { (1024, 256) } else { (256, 256) };
            let mut dev = format!(
                "virtio-net-pci,netdev=net0,mac={},csum=on,gso=on,guest_tso4=on,host_tso4=on,mrg_rxbuf=on,rx_queue_size={rx_q},tx_queue_size={tx_q}",
                spec.mac_address
            );
            if *multi_queue {
                dev.push_str(",mq=on,vectors=10");
            }
            args.push("-device".into());
            args.push(dev);
        }
        #[cfg(not(target_os = "linux"))]
        NetMode::Stream {
            stream_port, mtu, ..
        } => {
            args.push("-netdev".into());
            args.push(format!(
                "stream,id=net0,server=off,addr.type=inet,addr.host=127.0.0.1,addr.port={stream_port}"
            ));
            args.push("-device".into());
            // Disable virtio-net checksum/GSO offloads because `-netdev stream` carries raw
            // Ethernet frames without virtio-net headers; advertise `host_mtu={mtu}` (9000) so
            // macOS AppleVirtIONet sends jumbo frames directly to our in-process smoltcp stack.
            args.push(format!(
                "virtio-net-pci,netdev=net0,mac={},host_mtu={mtu},csum=off,gso=off,guest_tso4=off,host_tso4=off,mrg_rxbuf=on,rx_queue_size=1024,tx_queue_size=256",
                spec.mac_address
            ));
        }
        NetMode::Slirp {
            host_ip,
            host_port,
            guest_ip,
            guest_port,
            ..
        } => {
            args.push("-netdev".into());
            args.push(format!(
                "user,id=net0,net=10.99.0.0/24,host=10.99.0.1,hostfwd=tcp:{host_ip}:{host_port}-{guest_ip}:{guest_port}"
            ));
            args.push("-device".into());
            // QEMU 10.2.4 `-netdev user` has no `mtu` knob (fixed 1500); enable virtio-net offload
            // flags and a deeper RX ring (1024). tx_queue_size > 256 is rejected by QEMU for every
            // backend except vhost-user.
            args.push(format!(
                "virtio-net-pci,netdev=net0,mac={},csum=on,gso=on,guest_tso4=on,host_tso4=on,mrg_rxbuf=on,rx_queue_size=1024,tx_queue_size=256",
                spec.mac_address
            ));
        }
    }

    // QMP & Serial
    args.push("-qmp".into());
    if let Some(qmp_str) = spec.qmp_sock.to_str().filter(|s| s.starts_with("tcp:")) {
        args.push(format!("{qmp_str},server=on,wait=off"));
    } else {
        args.push(format!(
            "unix:{},server=on,wait=off",
            escape_qemu_opt_value(&spec.qmp_sock)
        ));
    }
    args.push("-chardev".into());
    args.push(format!(
        "file,id=serial0,path={}",
        escape_qemu_opt_value(&spec.serial_log)
    ));
    args.push("-serial".into());
    args.push("chardev:serial0".into());

    if let Some(ref incoming) = spec.incoming_exec {
        args.push("-incoming".into());
        args.push(incoming.clone());
    }

    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_osk_produces_expected_length() {
        let osk = decode_smc_osk();
        assert_eq!(osk.len(), 64);
        assert!(osk.ends_with("AppleComputerInc"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cpuinfo_intel_and_amd_profiles() {
        let intel = parse_proc_cpuinfo(
            "vendor_id\t: GenuineIntel\nflags\t: fpu nonstop_tsc pclmulqdq ssse3 fma sse4_2 movbe popcnt aes xsave avx rdrand bmi1 avx2 bmi2 xsaveopt xgetbv1\n",
        );
        assert_eq!(intel.vendor, CpuVendor::Intel);
        let arg = build_cpu_arg(&intel, MacOsVersion::Sequoia, true);
        assert!(arg.starts_with("Skylake-Client-v4,vendor=GenuineIntel,vmx=off"));
        assert!(arg.contains("-hle,-rtm"));
        assert!(arg.contains("+invtsc"));
        assert!(arg.contains("+avx2"));
        assert!(arg.ends_with(",check"));

        let amd = parse_proc_cpuinfo(
            "vendor_id\t: AuthenticAMD\nflags\t: fpu pcid invpcid sse4_2 popcnt avx avx2 aes fma bmi1 bmi2 smep xsave xsaveopt xgetbv1 movbe rdrand\n",
        );
        assert_eq!(amd.vendor, CpuVendor::Amd);
        let amd_arg = build_cpu_arg(&amd, MacOsVersion::Sonoma, true);
        assert!(amd_arg.starts_with("Skylake-Client-v4,vendor=GenuineIntel"));
        assert!(amd_arg.contains("+pcid,+invpcid,-tsc-deadline"));
        assert!(amd_arg.contains("-spec-ctrl"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn smp_topology_matches_macos_constraints() {
        assert_eq!(
            build_smp_arg(4).unwrap(),
            "4,sockets=1,dies=1,cores=4,threads=1"
        );
        assert_eq!(
            build_smp_arg(3).unwrap(),
            "2,sockets=1,dies=1,cores=2,threads=1"
        );
        assert_eq!(
            build_smp_arg(6).unwrap(),
            "6,sockets=3,dies=1,cores=2,threads=1"
        );
        assert_eq!(
            build_smp_arg(7).unwrap(),
            "6,sockets=3,dies=1,cores=2,threads=1"
        );
        assert_eq!(
            build_smp_arg(11).unwrap(),
            "10,sockets=5,dies=1,cores=2,threads=1"
        );
        assert_eq!(
            build_smp_arg(13).unwrap(),
            "12,sockets=3,dies=1,cores=4,threads=1"
        );
        assert_eq!(
            build_smp_arg(15).unwrap(),
            "14,sockets=7,dies=1,cores=2,threads=1"
        );
        assert_eq!(
            build_smp_arg(17).unwrap(),
            "16,sockets=1,dies=1,cores=16,threads=1"
        );
        assert_eq!(
            build_smp_arg(20).unwrap(),
            "20,sockets=5,dies=1,cores=4,threads=1"
        );
        assert_eq!(
            build_smp_arg(63).unwrap(),
            "62,sockets=31,dies=1,cores=2,threads=1"
        );
        assert_eq!(
            build_smp_arg(64).unwrap(),
            "64,sockets=1,dies=1,cores=64,threads=1"
        );

        for req in 0..=64 {
            let norm = normalize_cpu_cores(req);
            let spec = build_smp_arg(req).expect("all 0..=64 core counts must yield valid SMP");
            let parts: Vec<&str> = spec.split(',').collect();
            assert_eq!(parts.len(), 5, "unexpected SMP format for {req}: {spec}");
            let total: u32 = parts[0].parse().unwrap();
            let sockets: u32 = parts[1].strip_prefix("sockets=").unwrap().parse().unwrap();
            let dies: u32 = parts[2].strip_prefix("dies=").unwrap().parse().unwrap();
            let cores: u32 = parts[3].strip_prefix("cores=").unwrap().parse().unwrap();
            let threads: u32 = parts[4].strip_prefix("threads=").unwrap().parse().unwrap();
            assert_eq!(total, norm);
            assert_eq!(dies, 1);
            assert_eq!(threads, 1);
            assert_eq!(sockets * dies * cores * threads, total);
        }

        assert!(matches!(
            build_smp_arg(65),
            Err(QemuArgsError::InvalidCpuCount(65))
        ));
    }

    #[test]
    fn hugepages_meminfo_parser() {
        let sample = "MemTotal:       16384000 kB\nHugePages_Total:     2048\nHugePages_Free:      2048\nHugepagesize:       2048 kB\n";
        let (free, size_kib) = parse_hugepages_meminfo(sample);
        assert_eq!(free, 2048);
        assert_eq!(size_kib, 2048);
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_whpx_cpu_and_smp_topology_profiles() {
        let intel = parse_proc_cpuinfo(
            "vendor_id\t: GenuineIntel\nflags\t: fpu nonstop_tsc ssse3 sse4_2 popcnt aes xsave avx avx2 xsaveopt\n",
        );
        let arg = build_cpu_arg(&intel, MacOsVersion::Sequoia, true);
        assert!(arg.starts_with("Skylake-Client-v4,vendor=GenuineIntel,"));
        assert!(arg.contains("vmware-cpuid-freq=on"));
        assert!(!arg.contains("+invtsc"));
        assert_eq!(build_smp_arg(4).unwrap(), "4,sockets=4,cores=1,threads=1");
        assert_eq!(build_smp_arg(1).unwrap(), "1,sockets=1,cores=1,threads=1");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn build_qemu_args_includes_all_required_devices() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let dmg = dir.join("BaseSystem.dmg");
        let target_img = dir.join("target.img");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &dmg, &target_img] {
            fs::write(f, b"dummy").unwrap();
        }

        let spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dmg,
            recovery_raw: None,
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Tap {
                ifname: "tap0".into(),
                host_ip: "10.99.0.1".into(),
                guest_ip: "10.99.0.2".into(),
                netmask: "255.255.255.252".into(),
                prefix_len: 30,
                mtu: 9000,
                multi_queue: true,
                vhost: true,
            },
            target: Some(TargetDiskSpec {
                path: target_img,
                format: "raw".into(),
                bus: DiskBus::Nvme,
                read_only: true,
                sector_sizes: Some(SectorSizes {
                    logical: 512,
                    physical: 4096,
                }),
            }),
            hotplug_bus: HotplugBus::UsbStorage,
            target_logical_block_size: 512,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: Some(dir.clone()),
            debug: false,
        };

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(false),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        let args = build_qemu_args(&spec, &probes).unwrap();
        let joined = args.join(" ");
        assert!(args.windows(2).any(|w| w[0] == "-L" && w[1] == dir.to_string_lossy()));
        assert!(joined.contains("q35,accel=kvm,kernel-irqchip=on"));
        assert!(joined.contains("isa-applesmc,osk="));
        assert!(joined.contains("format=dmg,readonly=on"));
        assert!(args.iter().any(|a| a.starts_with("id=opencore,") && a.ends_with(",readonly=on")));
        assert!(joined.contains("readonly=on"));
        assert!(joined.contains("nvme,drive=target,serial=ANYMACFS01,ioeventfd=on,logical_block_size=512,physical_block_size=4096"));
        assert!(joined.contains("mount_tag=anymacfs"));
        assert!(joined.contains("vhost=on,queues=4"));
        assert!(joined.contains("rx_queue_size=1024,tx_queue_size=256"));

        let mut no_vhost_spec = spec.clone();
        no_vhost_spec.net_mode = NetMode::Tap {
            ifname: "tap0".into(),
            host_ip: "10.99.0.1".into(),
            guest_ip: "10.99.0.2".into(),
            netmask: "255.255.255.252".into(),
            prefix_len: 30,
            mtu: 9000,
            multi_queue: true,
            vhost: false,
        };
        let no_vhost_args = build_qemu_args(&no_vhost_spec, &probes).unwrap().join(" ");
        assert!(no_vhost_args.contains("rx_queue_size=256,tx_queue_size=256"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn build_qemu_args_fast_boot_save_and_incoming_restore_match_topology() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-incoming")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let dmg = dir.join("BaseSystem.dmg");
        let target_img = dir.join("target.img");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &dmg, &target_img] {
            fs::write(f, b"dummy").unwrap();
        }

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        let save_spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code: ovmf_code.clone(),
            ovmf_vars: ovmf_vars.clone(),
            boot_img: boot_img.clone(),
            recovery_dmg: dmg.clone(),
            recovery_raw: None,
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Slirp {
                host_ip: "127.0.0.1".into(),
                host_port: 19999,
                guest_ip: "10.99.0.2".into(),
                guest_port: 19999,
                netmask: "255.255.255.0".into(),
                mtu: 1500,
            },
            target: None,
            hotplug_bus: HotplugBus::UsbStorage,
            target_logical_block_size: 512,
            fast_boot: true,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };

        let mut restore_spec = save_spec.clone();
        restore_spec.incoming_exec =
            Some("exec:'/usr/local/bin/anymacfs' __internal-zstd --decompress '/cache/snapshots/vmstate.zst'".into());
        // Even if target were accidentally populated on restore_spec, CLI must omit it for QMP hotplug.
        restore_spec.target = Some(TargetDiskSpec {
            path: target_img,
            format: "raw".into(),
            bus: DiskBus::Usb,
            read_only: false,
            sector_sizes: None,
        });

        let save_args = build_qemu_args(&save_spec, &probes).unwrap();
        let restore_args = build_qemu_args(&restore_spec, &probes).unwrap();

        assert_eq!(&restore_args[..save_args.len()], &save_args[..]);
        assert_eq!(restore_args.len(), save_args.len() + 2);
        assert_eq!(restore_args[save_args.len()], "-incoming");
        assert_eq!(
            restore_args[save_args.len() + 1],
            "exec:'/usr/local/bin/anymacfs' __internal-zstd --decompress '/cache/snapshots/vmstate.zst'"
        );

        let restore_joined = restore_args.join(" ");
        assert!(restore_joined.contains("nec-usb-xhci,id=xhci"));
        assert!(restore_joined.contains("nec-usb-xhci.msi=off"));
        assert!(restore_joined.contains("virtio-9p-pci,fsdev=fsdev0,mount_tag=anymacfs"));
        assert!(!restore_joined.contains("id=target,"));
        assert!(!restore_joined.contains("+invtsc"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotplug_qmp_payloads_match_qemu_schema() {
        let rw_file = build_hotplug_blockdev_add(
            Path::new("/disks/apfs.img"),
            "raw",
            false,
            AioBackend::IoUring,
            true,
            false,
        );
        assert_eq!(rw_file["node-name"], "target_blk");
        assert_eq!(rw_file["driver"], "raw");
        assert_eq!(rw_file["read-only"], false);
        assert!(rw_file.get("discard").is_none());
        assert!(rw_file.get("detect-zeroes").is_none());
        assert_eq!(rw_file["file"]["driver"], "file");
        assert_eq!(rw_file["file"]["filename"], "/disks/apfs.img");
        assert_eq!(rw_file["file"]["aio"], "io_uring");
        assert_eq!(rw_file["file"]["cache"]["direct"], true);
        assert_eq!(rw_file["file"]["cache"]["no-flush"], false);

        let rw_blk = build_hotplug_blockdev_add(
            Path::new("/dev/sdb"),
            "raw",
            false,
            AioBackend::Native,
            true,
            true,
        );
        assert_eq!(rw_blk["read-only"], false);
        assert!(rw_blk.get("discard").is_none());
        assert!(rw_blk.get("detect-zeroes").is_none());
        assert_eq!(rw_blk["file"]["driver"], "host_device");

        let ro_blk = build_hotplug_blockdev_add(
            Path::new("/dev/sdb"),
            "raw",
            true,
            AioBackend::Native,
            true,
            true,
        );
        assert_eq!(ro_blk["read-only"], true);
        assert!(ro_blk.get("discard").is_none());
        assert!(ro_blk.get("detect-zeroes").is_none());
        assert_eq!(ro_blk["file"]["driver"], "host_device");
        assert_eq!(ro_blk["file"]["aio"], "native");

        let qcow2_tmpfs = build_hotplug_blockdev_add(
            Path::new("/tmp/disk.qcow2"),
            "qcow2",
            false,
            AioBackend::Threads,
            false,
            false,
        );
        assert_eq!(qcow2_tmpfs["driver"], "qcow2");
        assert_eq!(qcow2_tmpfs["file"]["aio"], "threads");
        assert_eq!(qcow2_tmpfs["file"]["cache"]["direct"], false);
        assert_eq!(qcow2_tmpfs["cache"]["direct"], false);
        assert_eq!(qcow2_tmpfs["discard"], "unmap");
        assert_eq!(qcow2_tmpfs["detect-zeroes"], "unmap");

        let dev_with_sizes = build_hotplug_device_add(Some(&SectorSizes {
            logical: 512,
            physical: 4096,
        }));
        assert_eq!(dev_with_sizes["driver"], "usb-storage");
        assert_eq!(dev_with_sizes["id"], "target_usb");
        assert_eq!(dev_with_sizes["bus"], "xhci.0");
        assert_eq!(dev_with_sizes["drive"], "target_blk");
        assert_eq!(dev_with_sizes["removable"], true);
        assert_eq!(dev_with_sizes["logical_block_size"], 512);
        assert_eq!(dev_with_sizes["physical_block_size"], 4096);

        let dev_no_sizes = build_hotplug_device_add(None);
        assert!(dev_no_sizes.get("logical_block_size").is_none());
        assert!(dev_no_sizes.get("physical_block_size").is_none());
    }

    #[test]
    fn hotplug_bus_parse_and_tags_are_stable() {
        assert_eq!(HotplugBus::DEFAULT, HotplugBus::VirtioBlkSwap);
        assert_eq!(HotplugBus::parse("UAS"), Some(HotplugBus::UsbUas));
        assert_eq!(HotplugBus::parse("qemu-xhci"), Some(HotplugBus::QemuXhci));
        assert_eq!(HotplugBus::parse("nvme"), Some(HotplugBus::Nvme));
        assert_eq!(HotplugBus::parse("virtio-blk"), Some(HotplugBus::VirtioBlkSwap));
        assert_eq!(HotplugBus::parse("virtio-blk-swap"), Some(HotplugBus::VirtioBlkSwap));
        assert_eq!(HotplugBus::parse("virtio-blk-rp"), Some(HotplugBus::VirtioBlk));
        assert_eq!(HotplugBus::parse("usb"), Some(HotplugBus::UsbStorage));
        assert_eq!(HotplugBus::parse("floppy"), None);
        let tags: std::collections::HashSet<_> = [
            HotplugBus::VirtioBlkSwap,
            HotplugBus::UsbStorage,
            HotplugBus::QemuXhci,
            HotplugBus::UsbUas,
            HotplugBus::Nvme,
            HotplugBus::VirtioBlk,
        ]
        .into_iter()
        .map(HotplugBus::tag)
        .collect();
        assert_eq!(tags.len(), 6);
    }

    #[test]
    fn hotplug_device_adds_per_bus() {
        let sizes = SectorSizes {
            logical: 512,
            physical: 4096,
        };
        let uas = build_hotplug_device_adds(HotplugBus::UsbUas, Some(&sizes));
        assert_eq!(uas.len(), 2);
        assert_eq!(uas[0]["driver"], "usb-uas");
        assert_eq!(uas[0]["bus"], "xhci.0");
        assert_eq!(uas[1]["driver"], "scsi-hd");
        assert_eq!(uas[1]["bus"], "target_usb.0");
        assert_eq!(uas[1]["logical_block_size"], 512);

        let nvme = build_hotplug_device_adds(HotplugBus::Nvme, None);
        assert_eq!(nvme.len(), 1);
        assert_eq!(nvme[0]["driver"], "nvme");
        assert_eq!(nvme[0]["bus"], HOTPLUG_ROOT_PORT);
        assert!(nvme[0].get("logical_block_size").is_none());

        let vblk = build_hotplug_device_adds(HotplugBus::VirtioBlk, None);
        assert_eq!(vblk[0]["driver"], "virtio-blk-pci");
        assert_eq!(vblk[0]["iothread"], HOTPLUG_IOTHREAD);
    }

    #[test]
    fn hotplug_boot_args_create_required_topology() {
        let usb = hotplug_boot_args(HotplugBus::UsbStorage).join(" ");
        assert!(usb.contains("nec-usb-xhci,id=xhci"));
        let qxhci = hotplug_boot_args(HotplugBus::QemuXhci).join(" ");
        assert!(qxhci.contains("qemu-xhci,id=xhci"));
        assert!(!qxhci.contains("msi=off"));
        let nvme = hotplug_boot_args(HotplugBus::Nvme).join(" ");
        assert!(nvme.contains("pcie-root-port,id=hp_rp0"));
        assert!(nvme.contains("iothread,id=io_hp0"));
        assert!(!nvme.contains("xhci"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn build_qemu_args_vsock_omits_netdev_and_auto_disk_uses_virtio_blk() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-vsock")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let dmg = dir.join("BaseSystem.dmg");
        let target_img = dir.join("target.img");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &dmg, &target_img] {
            fs::write(f, b"dummy").unwrap();
        }
        let spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dmg,
            recovery_raw: None,
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            target: Some(TargetDiskSpec {
                path: target_img,
                format: "raw".into(),
                bus: DiskBus::Auto,
                read_only: false,
                sector_sizes: None,
            }),
            hotplug_bus: HotplugBus::QemuXhci,
            target_logical_block_size: 512,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };
        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };
        let args = build_qemu_args(&spec, &probes).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("-nic none"));
        assert!(joined.contains("vhost-vsock-pci,id=vsock0,guest-cid=100"));
        assert!(!joined.contains("-netdev"));
        assert!(!joined.contains("virtio-net-pci"));
        assert!(joined.contains("iothread,id=io0"));
        assert!(joined.contains("virtio-blk-pci,drive=target,iothread=io0,num-queues=4,queue-size=256"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_qemu_args_raw_recovery_drive_uses_format_raw_and_aio() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-raw-rec")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let dmg = dir.join("BaseSystem.dmg");
        let raw = dir.join("BaseSystem.raw");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &dmg, &raw] {
            fs::write(f, b"dummy").unwrap();
        }

        // Sibling fallback resolves BaseSystem.raw from BaseSystem.dmg
        assert_eq!(resolve_recovery_raw_path(&dmg, None), Some(raw.clone()));
        assert_eq!(
            resolve_recovery_raw_path(&dmg, Some(&raw)),
            Some(raw.clone())
        );

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        for bus in [RecoveryBus::VirtioBlk, RecoveryBus::Sata] {
            let spec = QemuLaunchSpec {
                macos_version: MacOsVersion::Sequoia,
                cpu_cores: 4,
                ram_mib: 4096,
                mac_address: "00:16:CB:11:22:33".into(),
                ovmf_code: ovmf_code.clone(),
                ovmf_vars: ovmf_vars.clone(),
                boot_img: boot_img.clone(),
                recovery_dmg: dmg.clone(),
                recovery_raw: Some(raw.clone()),
                recovery_bus: bus,
                share_9p_dir: dir.join("9p"),
                qmp_sock: dir.join("qmp.sock"),
                serial_log: dir.join("serial.log"),
                net_mode: NetMode::Vsock {
                    cid: 100,
                    port: 19999,
                },
                target: None,
                hotplug_bus: HotplugBus::VirtioBlkSwap,
                target_logical_block_size: 512,
                fast_boot: false,
                incoming_exec: None,
                ram_file: None,
                qemu_datadir: None,
                debug: false,
            };

            let args = build_qemu_args(&spec, &probes).unwrap();
            let rec_drive = args
                .iter()
                .find(|a| a.starts_with("id=recovery,"))
                .expect("recovery drive arg");
            assert!(
                rec_drive.contains(&format!("file={},format=raw,", raw.display())),
                "expected raw recovery drive, got: {rec_drive}"
            );
            assert!(rec_drive.ends_with(",readonly=on"));
            assert!(!rec_drive.contains("format=dmg"));
        }

        // Empty BaseSystem.raw is ignored by resolver
        fs::write(&raw, b"").unwrap();
        assert_eq!(resolve_recovery_raw_path(&dmg, None), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn build_qemu_args_fast_boot_virtio_blk_swap_and_shared_ram_topology() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-vblk-swap")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let dmg = dir.join("BaseSystem.dmg");
        let target_img = dir.join("target.img");
        let ram_bin = dir.join("ram.bin");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &dmg, &target_img, &ram_bin] {
            fs::write(f, b"dummy").unwrap();
        }

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            // Even when hugepages are available, memory-backend-file must suppress -mem-path /dev/hugepages.
            hugepages_available: true,
            hugepages_free_mib: 8192,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        let save_spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code: ovmf_code.clone(),
            ovmf_vars: ovmf_vars.clone(),
            boot_img: boot_img.clone(),
            recovery_dmg: dmg.clone(),
            recovery_raw: None,
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            target: None,
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            target_logical_block_size: 512,
            fast_boot: true,
            incoming_exec: None,
            ram_file: Some(RamBackendSpec::FileShare(dir.join("ram-stage.bin"))),
            qemu_datadir: None,
            debug: false,
        };

        let save_args = build_qemu_args(&save_spec, &probes).unwrap();
        let save_joined = save_args.join(" ");
        assert!(save_joined.contains("q35,accel=kvm,kernel-irqchip=on,memory-backend=pc.ram"));
        assert!(save_joined.contains(&format!(
            "memory-backend-file,id=pc.ram,size=4096M,mem-path={},share=on",
            dir.join("ram-stage.bin").display()
        )));
        assert!(!save_joined.contains("memory-backend-memfd"));
        assert!(!save_joined.contains("/dev/hugepages"));
        assert!(save_joined.contains("iothread,id=io0"));
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(FAST_SLOT_512_COUNT, 12);
            assert_eq!(FAST_SLOT_4KN_COUNT, 4);
            assert_eq!(FAST_SLOT_TOTAL_COUNT, 16);
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(FAST_SLOT_512_COUNT, 6);
            assert_eq!(FAST_SLOT_4KN_COUNT, 2);
            assert_eq!(FAST_SLOT_TOTAL_COUNT, 8);
            assert!(FAST_SLOT_TOTAL_COUNT * (FAST_SLOT_NUM_QUEUES as usize) <= 32);
        }
        assert_eq!(fast_slot_serial(0), "ANYMACFS-S00");
        assert_eq!(fast_slot_serial(9), "ANYMACFS-S09");
        assert_eq!(fast_slot_serial(12), "ANYMACFS-S12");
        assert_eq!(fast_slot_serial(15), "ANYMACFS-S15");
        for i in 0..FAST_SLOT_TOTAL_COUNT {
            assert!(save_joined.contains(&format!(
                "driver=null-co,node-name={},size={FAST_BOOT_PLACEHOLDER_BYTES},read-zeroes=on",
                fast_slot_null_node(i)
            )));
            assert!(save_joined.contains(&format!(
                "driver=raw,node-name={},file={}",
                fast_slot_raw_node(i),
                fast_slot_null_node(i)
            )));
            let extra = if i >= FAST_SLOT_512_COUNT {
                ",logical_block_size=4096,physical_block_size=4096"
            } else {
                ""
            };
            assert!(save_joined.contains(&format!(
                "virtio-blk-pci,id={},drive={},iothread=io0,num-queues={FAST_SLOT_NUM_QUEUES},queue-size=256,serial={}{extra}",
                fast_slot_device_id(i),
                fast_slot_raw_node(i),
                fast_slot_serial(i)
            )));
        }
        assert!(save_joined.contains("nec-usb-xhci,id=xhci,p2=15,p3=15"));
        assert!(save_joined.contains("nec-usb-xhci.msi=off"));
        assert!(!save_joined.contains("+invtsc"));

        // Restore keeps the exact same 16 null-co slots + xhci topology (real disks attach via QMP)
        // and maps ram.bin as MAP_PRIVATE CoW.
        let mut restore_spec = save_spec.clone();
        restore_spec.incoming_exec = Some("defer".into());
        restore_spec.ram_file = Some(RamBackendSpec::FileCow(ram_bin.clone()));
        restore_spec.target = Some(TargetDiskSpec {
            path: target_img.clone(),
            format: "raw".into(),
            bus: DiskBus::Auto,
            read_only: false,
            sector_sizes: None,
        });

        let restore_args = build_qemu_args(&restore_spec, &probes).unwrap();
        let restore_joined = restore_args.join(" ");
        assert!(restore_joined.contains("q35,accel=kvm,kernel-irqchip=on,memory-backend=pc.ram"));
        assert!(restore_joined.contains(&format!(
            "memory-backend-file,id=pc.ram,size=4096M,mem-path={},share=off,readonly=on,rom=off",
            ram_bin.display()
        )));
        assert!(!restore_joined.contains("id=target,"));
        for i in 0..FAST_SLOT_TOTAL_COUNT {
            assert!(restore_joined.contains(&format!(
                "driver=null-co,node-name={},size={FAST_BOOT_PLACEHOLDER_BYTES},read-zeroes=on",
                fast_slot_null_node(i)
            )));
            assert!(restore_joined.contains(&format!(
                "driver=raw,node-name={},file={}",
                fast_slot_raw_node(i),
                fast_slot_null_node(i)
            )));
        }
        assert!(restore_joined.contains("nec-usb-xhci,id=xhci,p2=15,p3=15"));
        assert!(restore_args.windows(2).any(|w| w[0] == "-incoming" && w[1] == "defer"));

        // Verify hotplug_boot_args_with_sector_size matches save/restore slots byte-for-byte.
        let hp_512 = hotplug_boot_args_with_sector_size(HotplugBus::VirtioBlkSwap, 512);
        let hp_4kn = hotplug_boot_args_with_sector_size(HotplugBus::VirtioBlkSwap, 4096);
        assert_eq!(hp_512, hp_4kn);

        // Missing ram.bin on restore must fail cleanly.
        restore_spec.ram_file = Some(RamBackendSpec::FileCow(dir.join("missing-ram.bin")));
        assert!(matches!(
            build_qemu_args(&restore_spec, &probes),
            Err(QemuArgsError::MissingFile(_))
        ));

        assert_eq!(HotplugBus::VirtioBlkSwap.to_disk_bus(), DiskBus::VirtioBlk);
        assert_eq!(HotplugBus::UsbStorage.to_disk_bus(), DiskBus::Usb);
        assert_eq!(HotplugBus::Nvme.to_disk_bus(), DiskBus::Nvme);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cold_boot_4kn_target_passes_4096_sector_sizes_on_virtio_blk_pci() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-4kn")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let raw_rec = dir.join("BaseSystem.raw");
        let target_img = dir.join("target4kn.img");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &raw_rec, &target_img] {
            fs::write(f, b"dummy").unwrap();
        }

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        let spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dir.join("BaseSystem.dmg"), // intentionally absent: BaseSystem.raw suffices
            recovery_raw: Some(raw_rec),
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            target: Some(TargetDiskSpec {
                path: target_img,
                format: "raw".into(),
                bus: DiskBus::Auto,
                read_only: false,
                sector_sizes: Some(SectorSizes {
                    logical: 4096,
                    physical: 4096,
                }),
            }),
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            target_logical_block_size: 4096,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };

        let args = build_qemu_args(&spec, &probes).unwrap();
        let joined = args.join(" ");
        assert!(
            joined.contains(
                "virtio-blk-pci,drive=target,iothread=io0,num-queues=4,queue-size=256,logical_block_size=4096,physical_block_size=4096"
            ),
            "unexpected 4Kn virtio-blk args: {joined}"
        );
        assert!(!joined.contains("driver=null-co"));
        assert!(!joined.contains("id=vblk_target"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn aio_preference_and_selection_prefers_native_on_o_direct() {
        assert_eq!(AioPreference::parse("auto"), Some(AioPreference::Auto));
        assert_eq!(AioPreference::parse(""), Some(AioPreference::Auto));
        assert_eq!(AioPreference::parse("native"), Some(AioPreference::Native));
        assert_eq!(AioPreference::parse("LIBAIO"), Some(AioPreference::Native));
        assert_eq!(AioPreference::parse("io_uring"), Some(AioPreference::IoUring));
        assert_eq!(AioPreference::parse("threads"), Some(AioPreference::Threads));
        assert_eq!(AioPreference::parse("invalid"), None);

        // Non-O_DIRECT backing (e.g. tmpfs) always falls back to threads + writeback.
        assert_eq!(
            select_aio_and_cache_inner(false, true, true, AioPreference::Auto),
            (AioBackend::Threads, "writeback")
        );
        assert_eq!(
            select_aio_and_cache_inner(false, true, true, AioPreference::Native),
            (AioBackend::Threads, "writeback")
        );

        // Auto mode on O_DIRECT prefers native -> io_uring -> threads.
        assert_eq!(
            select_aio_and_cache_inner(true, true, true, AioPreference::Auto),
            (AioBackend::Native, "none")
        );
        assert_eq!(
            select_aio_and_cache_inner(true, false, true, AioPreference::Auto),
            (AioBackend::IoUring, "none")
        );
        assert_eq!(
            select_aio_and_cache_inner(true, false, false, AioPreference::Auto),
            (AioBackend::Threads, "none")
        );

        // Explicit overrides on O_DIRECT.
        assert_eq!(
            select_aio_and_cache_inner(true, true, true, AioPreference::IoUring),
            (AioBackend::IoUring, "none")
        );
        assert_eq!(
            select_aio_and_cache_inner(true, true, true, AioPreference::Threads),
            (AioBackend::Threads, "none")
        );
        assert_eq!(
            select_aio_and_cache_inner(true, false, true, AioPreference::Native),
            (AioBackend::Native, "none")
        );

        // Smoke test that probe_linux_aio_setup executes cleanly without panicking.
        let _ = probe_linux_aio_setup();
    }

    #[test]
    fn fast_boot_4kn_virtio_blk_swap_matches_save_and_restore_sector_props() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-4kn-swap")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let raw_rec = dir.join("BaseSystem.raw");
        let target_img = dir.join("target4kn.img");
        let ram_bin = dir.join("ram.bin");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &raw_rec, &target_img, &ram_bin] {
            fs::write(f, b"dummy").unwrap();
        }

        // Multi-slot VirtioBlkSwap emits all 512B + 4Kn slots identically for 512 and 4096.
        let boot_512 = hotplug_boot_args_with_sector_size(HotplugBus::VirtioBlkSwap, 512).join(" ");
        let boot_4kn = hotplug_boot_args_with_sector_size(HotplugBus::VirtioBlkSwap, 4096).join(" ");
        assert_eq!(boot_512, boot_4kn);
        let last_512_serial = fast_slot_serial(FAST_SLOT_512_COUNT - 1);
        let first_4kn_idx = FAST_SLOT_512_COUNT;
        let first_4kn_serial = fast_slot_serial(first_4kn_idx);
        let last_4kn_serial = fast_slot_serial(FAST_SLOT_TOTAL_COUNT - 1);
        assert!(boot_512.contains("serial=ANYMACFS-S00"));
        assert!(boot_512.contains(&format!("serial={last_512_serial}")));
        assert!(!boot_512.contains(&format!("serial={last_512_serial},logical_block_size=4096")));
        assert!(boot_512.contains(&format!(
            "serial={first_4kn_serial},logical_block_size=4096,physical_block_size=4096"
        )));
        assert!(boot_512.contains(&format!(
            "serial={last_4kn_serial},logical_block_size=4096,physical_block_size=4096"
        )));
        assert!(boot_512.contains("nec-usb-xhci,id=xhci,p2=15,p3=15"));

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        let save_spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dir.join("BaseSystem.dmg"),
            recovery_raw: Some(raw_rec),
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            target: None,
            target_logical_block_size: 4096,
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            fast_boot: true,
            incoming_exec: None,
            ram_file: Some(RamBackendSpec::FileShare(dir.join("ram-stage.bin"))),
            qemu_datadir: None,
            debug: false,
        };

        let save_joined = build_qemu_args(&save_spec, &probes).unwrap().join(" ");
        let first_4kn_null = fast_slot_null_node(first_4kn_idx);
        let first_4kn_dev = fast_slot_device_id(first_4kn_idx);
        let first_4kn_raw = fast_slot_raw_node(first_4kn_idx);
        let expected_4kn_dev = format!(
            "virtio-blk-pci,id={first_4kn_dev},drive={first_4kn_raw},iothread=io0,num-queues={FAST_SLOT_NUM_QUEUES},queue-size=256,serial={first_4kn_serial},logical_block_size=4096,physical_block_size=4096"
        );
        assert!(save_joined.contains(&format!("driver=null-co,node-name={first_4kn_null}")));
        assert!(save_joined.contains(&expected_4kn_dev));

        let mut restore_spec = save_spec.clone();
        restore_spec.incoming_exec = Some("defer".into());
        restore_spec.ram_file = Some(RamBackendSpec::FileCow(ram_bin));
        restore_spec.target = Some(TargetDiskSpec {
            path: target_img,
            format: "raw".into(),
            bus: DiskBus::Auto,
            read_only: false,
            sector_sizes: Some(SectorSizes {
                logical: 4096,
                physical: 4096,
            }),
        });

        let restore_joined = build_qemu_args(&restore_spec, &probes).unwrap().join(" ");
        assert!(!restore_joined.contains("id=target,"));
        assert!(restore_joined.contains(&format!("driver=null-co,node-name={first_4kn_null}")));
        assert!(restore_joined.contains(&expected_4kn_dev));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_target_discard_opts_matrix() {
        let disabled = TargetDiscardOpts {
            discard_unmap: false,
            detect_zeroes_unmap: false,
        };
        let discard_only = TargetDiscardOpts {
            discard_unmap: true,
            detect_zeroes_unmap: false,
        };
        let both = TargetDiscardOpts {
            discard_unmap: true,
            detect_zeroes_unmap: true,
        };

        // Default (None / auto): raw regular file disables both; qcow2 regular file enables both.
        assert_eq!(resolve_target_discard_opts("raw", false, false, None, None), disabled);
        assert_eq!(
            resolve_target_discard_opts("raw", false, false, Some("auto"), None),
            disabled
        );
        assert_eq!(
            resolve_target_discard_opts("qcow2", false, false, None, None),
            both
        );
        assert_eq!(
            resolve_target_discard_opts("qcow2", false, false, Some("auto"), None),
            both
        );

        // Block devices and read-only targets disable both by default.
        assert_eq!(resolve_target_discard_opts("raw", false, true, None, None), disabled);
        assert_eq!(resolve_target_discard_opts("qcow2", false, true, None, None), disabled);
        assert_eq!(resolve_target_discard_opts("raw", true, false, None, None), disabled);
        assert_eq!(resolve_target_discard_opts("qcow2", true, false, None, None), disabled);
        assert_eq!(resolve_target_discard_opts("raw", true, true, None, None), disabled);

        // Explicit ignore / off / 0 disables both even for writable qcow2.
        for val in ["ignore", "off", "0", " IGNORE ", "OFF"] {
            assert_eq!(
                resolve_target_discard_opts("qcow2", false, false, Some(val), Some("unmap")),
                disabled
            );
            assert_eq!(
                resolve_target_discard_opts("raw", false, false, Some(val), Some("unmap")),
                disabled
            );
        }

        // Explicit unmap: enables discard for writable targets; detect-zeroes only for qcow2 or explicit detect_zeroes=unmap.
        assert_eq!(
            resolve_target_discard_opts("raw", false, false, Some("unmap"), None),
            discard_only
        );
        assert_eq!(
            resolve_target_discard_opts("raw", false, true, Some("unmap"), None),
            discard_only
        );
        assert_eq!(
            resolve_target_discard_opts("raw", false, false, Some("unmap"), Some("unmap")),
            both
        );
        assert_eq!(
            resolve_target_discard_opts("qcow2", false, false, Some("unmap"), None),
            both
        );
        // Read-only never enables discard or detect-zeroes even when forced via env.
        assert_eq!(
            resolve_target_discard_opts("raw", true, false, Some("unmap"), Some("unmap")),
            disabled
        );
        assert_eq!(
            resolve_target_discard_opts("qcow2", true, false, Some("unmap"), Some("unmap")),
            disabled
        );

        // Drive arg formatting helper.
        let mut s_disabled = String::from("id=target,if=none");
        append_target_discard_drive_opts(&mut s_disabled, disabled);
        assert_eq!(s_disabled, "id=target,if=none");

        let mut s_discard_only = String::from("id=target,if=none");
        append_target_discard_drive_opts(&mut s_discard_only, discard_only);
        assert_eq!(s_discard_only, "id=target,if=none,discard=unmap");

        let mut s_both = String::from("id=target,if=none");
        append_target_discard_drive_opts(&mut s_both, both);
        assert_eq!(
            s_both,
            "id=target,if=none,discard=unmap,detect-zeroes=unmap"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cold_boot_target_drive_omits_discard_on_raw_and_keeps_on_qcow2() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-discard")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let raw_rec = dir.join("BaseSystem.raw");
        let raw_target = dir.join("target.img");
        let qcow2_target = dir.join("target.qcow2");
        for f in [
            &ovmf_code,
            &ovmf_vars,
            &boot_img,
            &raw_rec,
            &raw_target,
            &qcow2_target,
        ] {
            fs::write(f, b"dummy").unwrap();
        }

        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };

        let mut spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dir.join("BaseSystem.dmg"),
            recovery_raw: Some(raw_rec),
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            target: Some(TargetDiskSpec {
                path: raw_target,
                format: "raw".into(),
                bus: DiskBus::VirtioBlk,
                read_only: false,
                sector_sizes: None,
            }),
            target_logical_block_size: 512,
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };

        // Raw regular file: no discard=unmap, no detect-zeroes=unmap, writeback + io_uring.
        let raw_joined = build_qemu_args(&spec, &probes).unwrap().join(" ");
        assert!(raw_joined.contains("id=target,if=none,"));
        assert!(raw_joined.contains("format=raw,cache=writeback,aio=io_uring"));
        assert!(!raw_joined.contains("discard=unmap"));
        assert!(!raw_joined.contains("detect-zeroes=unmap"));

        // Writable qcow2 regular file: both enabled, writeback + io_uring.
        spec.target.as_mut().unwrap().path = qcow2_target;
        spec.target.as_mut().unwrap().format = "qcow2".into();
        let qcow2_joined = build_qemu_args(&spec, &probes).unwrap().join(" ");
        assert!(qcow2_joined.contains("format=qcow2,cache=writeback,aio=io_uring,discard=unmap,detect-zeroes=unmap"));

        // Read-only qcow2 regular file: readonly=on, neither discard nor detect-zeroes.
        spec.target.as_mut().unwrap().read_only = true;
        let qcow2_ro_joined = build_qemu_args(&spec, &probes).unwrap().join(" ");
        assert!(qcow2_ro_joined.contains(",readonly=on"));
        assert!(!qcow2_ro_joined.contains("discard=unmap"));
        assert!(!qcow2_ro_joined.contains("detect-zeroes=unmap"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn target_aio_and_cache_selection_matrix() {
        // CachePreference parser.
        assert_eq!(CachePreference::parse("auto"), Some(CachePreference::Auto));
        assert_eq!(CachePreference::parse(""), Some(CachePreference::Auto));
        assert_eq!(CachePreference::parse("none"), Some(CachePreference::None));
        assert_eq!(CachePreference::parse("DIRECT"), Some(CachePreference::None));
        assert_eq!(
            CachePreference::parse("writeback"),
            Some(CachePreference::Writeback)
        );
        assert_eq!(
            CachePreference::parse(" WriteBack "),
            Some(CachePreference::Writeback)
        );
        assert_eq!(CachePreference::parse("invalid"), None);

        // S_IFBLK writable (auto): O_DIRECT + native -> io_uring -> threads.
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::Native, "none", true)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                false,
                true,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::IoUring, "none", true)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                false,
                false,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::Threads, "none", true)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                false,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::Threads, "writeback", false)
        );

        // S_IFREG writable (auto): writeback + io_uring (when allowed) or threads (when blocked or forced).
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                true,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::IoUring, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                true,
                true,
                false,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::Threads, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                true,
                true,
                true,
                AioPreference::Threads,
                CachePreference::Auto,
            ),
            (AioBackend::Threads, "writeback", false)
        );
        // Never pair aio=native with cache=writeback even if ANYMACFS_QEMU_AIO=native.
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                true,
                true,
                true,
                AioPreference::Native,
                CachePreference::Auto,
            ),
            (AioBackend::IoUring, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                true,
                true,
                false,
                AioPreference::Native,
                CachePreference::Auto,
            ),
            (AioBackend::Threads, "writeback", false)
        );

        // S_IFREG read-only (auto): O_DIRECT + native (same as system drives).
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                true,
                true,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::Native, "none", true)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                true,
                false,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Auto,
            ),
            (AioBackend::Threads, "writeback", false)
        );

        // ANYMACFS_QEMU_CACHE=none forces O_DIRECT path on writable S_IFREG.
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                true,
                true,
                true,
                AioPreference::Auto,
                CachePreference::None,
            ),
            (AioBackend::Native, "none", true)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                false,
                false,
                true,
                true,
                AioPreference::Auto,
                CachePreference::None,
            ),
            (AioBackend::Threads, "writeback", false)
        );

        // ANYMACFS_QEMU_CACHE=writeback forces writeback + io_uring|threads even on S_IFBLK / read-only.
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Writeback,
            ),
            (AioBackend::IoUring, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                true,
                true,
                AioPreference::Native,
                CachePreference::Writeback,
            ),
            (AioBackend::IoUring, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                true,
                true,
                AioPreference::Threads,
                CachePreference::Writeback,
            ),
            (AioBackend::Threads, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                true,
                false,
                true,
                true,
                false,
                AioPreference::Auto,
                CachePreference::Writeback,
            ),
            (AioBackend::Threads, "writeback", false)
        );
        assert_eq!(
            select_target_aio_and_cache_inner(
                false,
                true,
                true,
                true,
                true,
                AioPreference::Auto,
                CachePreference::Writeback,
            ),
            (AioBackend::IoUring, "writeback", false)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn build_qemu_args_separates_writable_reg_target_from_readonly_and_system_drives() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-target-cache")
            .join(format!("{}", std::process::id()));
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let raw_rec = dir.join("BaseSystem.raw");
        let target_img = dir.join("target.img");
        let ram_bin = dir.join("ram.bin");
        for f in [
            &ovmf_code,
            &ovmf_vars,
            &boot_img,
            &raw_rec,
            &target_img,
            &ram_bin,
        ] {
            fs::write(f, b"dummy").unwrap();
        }

        let probes_uring = HostProbes {
            kvm_available: true,
            ignore_msrs: Some(true),
            clocksource: Some("tsc".into()),
            io_uring_allowed: true,
            linux_aio_allowed: true,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: parse_proc_cpuinfo("vendor_id : GenuineIntel\nflags : avx2 nonstop_tsc\n"),
        };
        let mut probes_no_uring = probes_uring.clone();
        probes_no_uring.io_uring_allowed = false;

        let mut cold_spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img: boot_img.clone(),
            recovery_dmg: dir.join("BaseSystem.dmg"),
            recovery_raw: Some(raw_rec.clone()),
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock {
                cid: 100,
                port: 19999,
            },
            target: Some(TargetDiskSpec {
                path: target_img.clone(),
                format: "raw".into(),
                bus: DiskBus::VirtioBlk,
                read_only: false,
                sector_sizes: None,
            }),
            target_logical_block_size: 512,
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };

        // Cold boot writable S_IFREG: writeback + io_uring (when allowed) or threads (when blocked).
        let cold_uring = build_qemu_args(&cold_spec, &probes_uring).unwrap();
        let target_drive_uring = cold_uring
            .iter()
            .find(|a| a.starts_with("id=target,if=none,"))
            .expect("target drive present");
        assert!(target_drive_uring.contains("cache=writeback,aio=io_uring"));

        // System drives (opencore, recovery) remain on select_aio_and_cache_with_probes.
        let (expected_boot_aio, expected_boot_cache) =
            select_aio_and_cache_with_probes(&boot_img, &probes_uring);
        let opencore_drive = cold_uring
            .iter()
            .find(|a| a.starts_with("id=opencore,if=none,"))
            .expect("opencore drive present");
        assert!(opencore_drive.contains(&format!(
            "cache={expected_boot_cache},aio={}",
            expected_boot_aio.as_str()
        )));

        let cold_no_uring = build_qemu_args(&cold_spec, &probes_no_uring).unwrap();
        let target_drive_no_uring = cold_no_uring
            .iter()
            .find(|a| a.starts_with("id=target,if=none,"))
            .expect("target drive present");
        assert!(target_drive_no_uring.contains("cache=writeback,aio=threads"));

        // Multi-slot VirtioBlkSwap restore keeps null_s* on CLI; blockdev-add payload honors cache/aio.
        let mut restore_spec = cold_spec.clone();
        restore_spec.fast_boot = true;
        restore_spec.incoming_exec = Some("defer".into());
        restore_spec.ram_file = Some(RamBackendSpec::FileCow(ram_bin));

        let restore_no_uring = build_qemu_args(&restore_spec, &probes_no_uring).unwrap();
        assert!(restore_no_uring
            .iter()
            .any(|a| a == "driver=null-co,node-name=null_s0,size=70368744177664,read-zeroes=on"));
        assert!(!restore_no_uring.iter().any(|a| a.starts_with("id=target,")));

        let add_payload = build_blockdev_add_for_node(
            "d_fmt_1",
            &target_img,
            "raw",
            false,
            AioBackend::Threads,
            false,
            false,
        );
        assert_eq!(add_payload["node-name"], "d_fmt_1");
        assert_eq!(add_payload["file"]["aio"], "threads");
        assert_eq!(add_payload["cache"]["direct"], false);

        // Read-only S_IFREG target follows select_aio_and_cache_with_probes (O_DIRECT when supported).
        cold_spec.target.as_mut().unwrap().read_only = true;
        let (expected_ro_aio, expected_ro_cache) =
            select_aio_and_cache_with_probes(&target_img, &probes_uring);
        let cold_ro = build_qemu_args(&cold_spec, &probes_uring).unwrap();
        let ro_target_drive = cold_ro
            .iter()
            .find(|a| a.starts_with("id=target,if=none,"))
            .expect("ro target drive present");
        assert!(ro_target_drive.contains(&format!(
            "cache={expected_ro_cache},aio={},readonly=on",
            expected_ro_aio.as_str()
        )));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ephemeral_ro_qcow2_overlay_header_and_metadata_cover_small_and_64tib() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-ro-qcow2-ovl")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Zero size rejected.
        assert!(create_ephemeral_ro_qcow2_overlay(&dir.join("zero.qcow2"), 0).is_err());

        // Unaligned 512B rounds up to 4096 and occupies 4 clusters (256 KiB).
        let small = dir.join("small.qcow2");
        create_ephemeral_ro_qcow2_overlay(&small, 512).unwrap();
        let small_meta = fs::metadata(&small).unwrap();
        assert_eq!(small_meta.len(), 256 * 1024);
        assert_eq!(probe_disk_virtual_size_bytes(&small, "qcow2"), Some(4096));

        let small_bytes = fs::read(&small).unwrap();
        assert_eq!(u32::from_be_bytes(small_bytes[0..4].try_into().unwrap()), 0x5146_49fb);
        assert_eq!(u32::from_be_bytes(small_bytes[4..8].try_into().unwrap()), 3);
        assert_eq!(u64::from_be_bytes(small_bytes[8..16].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(small_bytes[20..24].try_into().unwrap()), 16);
        assert_eq!(u64::from_be_bytes(small_bytes[24..32].try_into().unwrap()), 4096);
        assert_eq!(u32::from_be_bytes(small_bytes[32..36].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(small_bytes[36..40].try_into().unwrap()), 1);
        assert_eq!(u64::from_be_bytes(small_bytes[40..48].try_into().unwrap()), 0x30000);
        assert_eq!(u64::from_be_bytes(small_bytes[48..56].try_into().unwrap()), 0x10000);
        assert_eq!(u32::from_be_bytes(small_bytes[56..60].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(small_bytes[96..100].try_into().unwrap()), 4);
        assert_eq!(u32::from_be_bytes(small_bytes[100..104].try_into().unwrap()), 104);
        assert_eq!(
            u64::from_be_bytes(small_bytes[0x10000..0x10008].try_into().unwrap()),
            0x20000
        );
        for c in 0..4usize {
            let off = 0x20000 + c * 2;
            assert_eq!(u16::from_be_bytes(small_bytes[off..off + 2].try_into().unwrap()), 1);
        }
        assert_eq!(
            u16::from_be_bytes(small_bytes[0x20008..0x2000a].try_into().unwrap()),
            0
        );

        // 64 TiB has 131072 L1 entries (1 MiB = 16 clusters) -> 19 total metadata clusters.
        let huge = dir.join("huge.qcow2");
        create_ephemeral_ro_qcow2_overlay(&huge, FAST_BOOT_PLACEHOLDER_BYTES).unwrap();
        assert_eq!(fs::metadata(&huge).unwrap().len(), 19 * 65536);
        assert_eq!(
            probe_disk_virtual_size_bytes(&huge, "qcow2"),
            Some(FAST_BOOT_PLACEHOLDER_BYTES)
        );
        let huge_bytes = fs::read(&huge).unwrap();
        assert_eq!(u32::from_be_bytes(huge_bytes[36..40].try_into().unwrap()), 131_072);
        for c in 0..19usize {
            let off = 0x20000 + c * 2;
            assert_eq!(u16::from_be_bytes(huge_bytes[off..off + 2].try_into().unwrap()), 1);
        }
        assert_eq!(
            u16::from_be_bytes(huge_bytes[0x20026..0x20028].try_into().unwrap()),
            0
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn find_embedded_qemu_runtime() -> Option<(PathBuf, PathBuf)> {
        let home = std::env::var_os("HOME")?;
        let runtime_root = PathBuf::from(home).join(".cache/anymacfs/runtime");
        let entries = fs::read_dir(runtime_root).ok()?;
        for entry in entries.flatten() {
            let root = entry.path();
            let bin = root.join("bin/qemu-system-x86_64");
            let share = root.join("share/qemu");
            if bin.is_file() && share.is_dir() {
                return Some((bin, share));
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn find_hfs_plain_img() -> Option<PathBuf> {
        let local = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.tmp/test-disks/hfs_plain.img");
        if local.is_file() {
            return Some(local);
        }
        let out = std::process::Command::new("git")
            .args(["rev-parse", "--git-common-dir"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let common_dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let main_root = if common_dir.is_absolute() {
            common_dir.parent()?.to_path_buf()
        } else {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(common_dir)
                .parent()?
                .to_path_buf()
        };
        let candidate = main_root.join(".tmp/test-disks/hfs_plain.img");
        candidate.is_file().then_some(candidate)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_qemu_multi_slot_rw_ro_overlay_reopen_detach_and_usb_hub_overflow() {
        let Some((qemu_bin, qemu_share)) = find_embedded_qemu_runtime() else {
            eprintln!("skipping real QEMU test: embedded runtime qemu-system-x86_64 not found");
            return;
        };
        let Some(hfs_src) = find_hfs_plain_img() else {
            eprintln!("skipping real QEMU test: .tmp/test-disks/hfs_plain.img not found");
            return;
        };

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-live-slots")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let hfs_copy = dir.join("hfs_copy.img");
        let cp_ok = std::process::Command::new("cp")
            .arg("--reflink=auto")
            .arg(&hfs_src)
            .arg(&hfs_copy)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !cp_ok {
            fs::copy(&hfs_src, &hfs_copy).unwrap();
        }
        let copy_size = probe_target_size_bytes(&hfs_copy).unwrap();

        let mut args = vec![
            "-L".to_string(),
            qemu_share.to_string_lossy().into_owned(),
            "-machine".to_string(),
            "q35".to_string(),
            "-display".to_string(),
            "none".to_string(),
            "-vga".to_string(),
            "none".to_string(),
            "-nic".to_string(),
            "none".to_string(),
            "-S".to_string(),
        ];
        args.extend(hotplug_boot_args_with_sector_size(HotplugBus::VirtioBlkSwap, 512));
        args.push("-qmp".into());
        args.push("unix:qmp.sock,server=on,wait=off".into());

        let mut child = tokio::process::Command::new(&qemu_bin)
            .current_dir(&dir)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let dir_fd = File::open(&dir).unwrap();
        let sock = PathBuf::from(format!("/proc/self/fd/{}/qmp.sock", dir_fd.as_raw_fd()));
        let mut qmp = crate::qemu::qmp::QmpClient::connect(&sock, std::time::Duration::from_secs(5))
            .await
            .expect("QMP connect to embedded QEMU 10.2.4");

        // 1. RW fast-slot attach -> reopen -> detach on slot_s0.
        qmp.blockdev_add(build_blockdev_add_for_node(
            "d_fmt_1",
            &hfs_copy,
            "raw",
            false,
            AioBackend::Threads,
            false,
            false,
        ))
        .await
        .expect("blockdev-add RW");
        qmp.blockdev_reopen(vec![build_slot_reopen_option(&fast_slot_raw_node(0), "d_fmt_1")])
            .await
            .expect("blockdev-reopen RW slot_s0");
        qmp.blockdev_reopen(vec![build_slot_reopen_option(
            &fast_slot_raw_node(0),
            &fast_slot_null_node(0),
        )])
        .await
        .expect("blockdev-reopen slot_s0 back to null_s0");
        qmp.blockdev_del("d_fmt_1").await.expect("blockdev-del RW");

        // 2. RO fast-slot attach via strictly read-only backing node + ephemeral 256 KiB QCOW2 v3 overlay.
        let ro_ovl = dir.join("ro-ovl-2.qcow2");
        create_ephemeral_ro_qcow2_overlay(&ro_ovl, copy_size).unwrap();
        assert_eq!(fs::metadata(&ro_ovl).unwrap().len(), 256 * 1024);

        let before_mtime = fs::metadata(&hfs_copy).unwrap().mtime();
        let before_len = fs::metadata(&hfs_copy).unwrap().len();
        qmp.blockdev_add(build_blockdev_add_for_node(
            "d_fmt_2",
            &hfs_copy,
            "raw",
            true,
            AioBackend::Threads,
            false,
            false,
        ))
        .await
        .expect("blockdev-add RO");
        qmp.blockdev_add(build_ro_overlay_blockdev_add("d_ovl_2", &ro_ovl, "d_fmt_2"))
            .await
            .expect("blockdev-add RO overlay");
        qmp.blockdev_reopen(vec![build_slot_reopen_option(&fast_slot_raw_node(12), "d_ovl_2")])
            .await
            .expect("blockdev-reopen RO overlay onto 4Kn slot_s12");
        qmp.blockdev_reopen(vec![build_slot_reopen_option(
            &fast_slot_raw_node(12),
            &fast_slot_null_node(12),
        )])
        .await
        .expect("blockdev-reopen slot_s12 back to null_s12");
        qmp.blockdev_del("d_ovl_2").await.expect("blockdev-del RO overlay");
        qmp.blockdev_del("d_fmt_2").await.expect("blockdev-del RO backing");
        assert_eq!(fs::metadata(&hfs_copy).unwrap().mtime(), before_mtime);
        assert_eq!(fs::metadata(&hfs_copy).unwrap().len(), before_len);

        // 3. Direct USB overflow + chained usb-hub dotted port paths on xhci.0.
        qmp.blockdev_add(build_blockdev_add_for_node(
            "d_fmt_3",
            &hfs_copy,
            "raw",
            true,
            AioBackend::Threads,
            false,
            false,
        ))
        .await
        .expect("blockdev-add USB RO");
        qmp.device_add(serde_json::json!({
            "driver": "usb-storage",
            "id": "usb_d3",
            "bus": "xhci.0",
            "port": "14",
            "drive": "d_fmt_3",
            "serial": "ANYMACFS-U3",
            "removable": true
        }))
        .await
        .expect("device_add usb-storage port 14");
        qmp.device_add(serde_json::json!({
            "driver": "usb-hub",
            "id": "uhub_1",
            "bus": "xhci.0",
            "port": "15"
        }))
        .await
        .expect("device_add usb-hub port 15");
        qmp.blockdev_add(serde_json::json!({
            "node-name": "d_fmt_4",
            "driver": "null-co",
            "size": 1048576
        }))
        .await
        .unwrap();
        qmp.device_add(serde_json::json!({
            "driver": "usb-storage",
            "id": "usb_d4",
            "bus": "xhci.0",
            "port": "15.1",
            "drive": "d_fmt_4",
            "serial": "ANYMACFS-U4",
            "removable": true
        }))
        .await
        .expect("device_add usb-storage port 15.1");
        qmp.device_del("usb_d3").await.unwrap();
        let mut del_ok = false;
        for _ in 0..40 {
            if qmp.blockdev_del("d_fmt_3").await.is_ok() {
                del_ok = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(del_ok, "blockdev-del d_fmt_3 timed out after device_del");

        let _ = qmp.quit().await;
        let status = child.wait().await.unwrap();
        assert!(status.success(), "QEMU exited with {status}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn magic_detection_virtual_size_and_forced_ro_blockdev_add() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-fmt-args")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Renamed QCOW2 with `.img` suffix -> detect_disk_format returns "qcow2".
        let qcow = dir.join("renamed.img");
        create_ephemeral_ro_qcow2_overlay(&qcow, 8 * 1024 * 1024).unwrap();
        assert_eq!(detect_disk_format(&qcow), "qcow2");
        assert_eq!(probe_disk_virtual_size_bytes(&qcow, "qcow2"), Some(8 * 1024 * 1024));

        // streamOptimized VMDK forces read-only: true even when caller passes read_only=false.
        let vmdk = dir.join("stream.bin");
        let mut vmdk_hdr = vec![0u8; 64];
        vmdk_hdr[0..4].copy_from_slice(b"KDMV");
        vmdk_hdr[4..8].copy_from_slice(&3u32.to_le_bytes());
        vmdk_hdr[12..20].copy_from_slice(&32768u64.to_le_bytes());
        fs::write(&vmdk, &vmdk_hdr).unwrap();
        assert_eq!(detect_disk_format(&vmdk), "vmdk");
        assert_eq!(probe_disk_virtual_size_bytes(&vmdk, "vmdk"), Some(16 * 1024 * 1024));
        let bdev = build_blockdev_add_for_node(
            "d_fmt_1",
            &vmdk,
            "vmdk",
            false,
            AioBackend::Threads,
            false,
            false,
        );
        assert_eq!(bdev["read-only"], true);

        // VHDX returns None for virtual size probe (must come from QMP) rather than file len.
        let vhdx = dir.join("disk.img");
        let mut vhdx_hdr = vec![0u8; 64];
        vhdx_hdr[0..8].copy_from_slice(b"vhdxfile");
        fs::write(&vhdx, &vhdx_hdr).unwrap();
        assert_eq!(detect_disk_format(&vhdx), "vhdx");
        assert_eq!(probe_disk_virtual_size_bytes(&vhdx, "vhdx"), None);

        // Driver "dmg" always forces read-only: true even on synthetic path.
        let dmg_bdev = build_blockdev_add_for_node(
            "d_fmt_2",
            Path::new("/nonexistent/test.dmg"),
            "dmg",
            false,
            AioBackend::Threads,
            false,
            false,
        );
        assert_eq!(dmg_bdev["read-only"], true);

        // build_qemu_args enforces readonly=on when target format is dmg or streamOptimized vmdk.
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let rec_raw = dir.join("BaseSystem.raw");
        let share = dir.join("share");
        fs::create_dir_all(&share).unwrap();
        fs::write(&ovmf_code, b"code").unwrap();
        fs::write(&ovmf_vars, b"vars").unwrap();
        fs::write(&boot_img, b"boot").unwrap();
        fs::write(&rec_raw, b"rec").unwrap();
        let spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 2,
            ram_mib: 2048,
            mac_address: "52:54:00:12:34:56".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dir.join("BaseSystem.dmg"),
            recovery_raw: Some(rec_raw),
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: share,
            qmp_sock: dir.join("qmp.sock"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Vsock { cid: 100, port: 4444 },
            target: Some(TargetDiskSpec {
                path: vmdk.clone(),
                format: "vmdk".into(),
                bus: DiskBus::VirtioBlk,
                read_only: false,
                sector_sizes: None,
            }),
            target_logical_block_size: 512,
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };
        let probes = HostProbes {
            kvm_available: false,
            ignore_msrs: None,
            clocksource: None,
            io_uring_allowed: false,
            linux_aio_allowed: false,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: HostCpuInfo {
                vendor: CpuVendor::Intel,
                flags: HashSet::new(),
            },
        };
        let args = build_qemu_args(&spec, &probes).unwrap();
        let target_drive = args
            .iter()
            .find(|a| a.starts_with("id=target,"))
            .expect("missing target -drive");
        assert!(
            target_drive.contains("readonly=on"),
            "expected readonly=on in {target_drive}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn qmp_tcp_endpoint_and_comma_path_escaping() {
        assert_eq!(
            escape_qemu_opt_value(Path::new(r"C:\Users\alice\disk.img")),
            r"C:\Users\alice\disk.img"
        );
        assert_eq!(
            escape_qemu_opt_value(Path::new("/data/my,disk,1.img")),
            "/data/my,,disk,,1.img"
        );

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-args-tcp-qmp")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("9p")).unwrap();
        let ovmf_code = dir.join("OVMF_CODE.fd");
        let ovmf_vars = dir.join("OVMF_VARS.fd");
        let boot_img = dir.join("boot.img");
        let raw_rec = dir.join("BaseSystem.raw");
        for f in [&ovmf_code, &ovmf_vars, &boot_img, &raw_rec] {
            fs::write(f, b"dummy").unwrap();
        }

        let spec = QemuLaunchSpec {
            macos_version: MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "00:16:CB:11:22:33".into(),
            ovmf_code,
            ovmf_vars,
            boot_img,
            recovery_dmg: dir.join("BaseSystem.dmg"),
            recovery_raw: Some(raw_rec),
            recovery_bus: RecoveryBus::VirtioBlk,
            share_9p_dir: dir.join("9p"),
            qmp_sock: PathBuf::from("tcp:127.0.0.1:41234"),
            serial_log: dir.join("serial.log"),
            net_mode: NetMode::Slirp {
                host_ip: "127.0.0.1".into(),
                host_port: 19999,
                guest_ip: "10.99.0.2".into(),
                guest_port: 19999,
                netmask: "255.255.255.0".into(),
                mtu: 1500,
            },
            target: None,
            target_logical_block_size: 512,
            hotplug_bus: HotplugBus::VirtioBlkSwap,
            fast_boot: false,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };
        let probes = HostProbes {
            kvm_available: true,
            ignore_msrs: None,
            clocksource: None,
            io_uring_allowed: false,
            linux_aio_allowed: false,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: HostCpuInfo {
                vendor: CpuVendor::Intel,
                flags: HashSet::new(),
            },
        };
        let args = build_qemu_args(&spec, &probes).unwrap();
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-qmp" && w[1] == "tcp:127.0.0.1:41234,server=on,wait=off"));
        assert!(!args.iter().any(|a| a.starts_with("unix:tcp:")));

        let _ = fs::remove_dir_all(&dir);
    }
}
