use std::fs::{self, File};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DiskSafetyError {
    #[error("目标路径不存在或无法访问 ({path}): {source}")]
    TargetAccess {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "目标 {target} 已被另一个 anymacfs 实例占用 ({holder})，禁止双挂载以免损坏 APFS 文件系统 (锁文件: {lock_path})"
    )]
    LockOccupied {
        target: String,
        lock_path: PathBuf,
        holder: String,
    },

    #[error("宿主机挂载冲突: {detail}")]
    HostMountConflict {
        target: String,
        mount_point: String,
        detail: String,
    },

    #[error("宿主机关联分区正被程序占用: {detail}")]
    HostMountBusy {
        target: String,
        device: String,
        mount_point: String,
        detail: String,
        busy_processes: Vec<BusyProcessInfo>,
    },

    #[error("挂载点 {mount_point} 已被活动文件系统占用 (fstype={fstype}, source={mount_source})，拒绝覆写")]
    MountPointBusy {
        mount_point: PathBuf,
        fstype: String,
        mount_source: String,
    },

    #[error("挂载点路径存在但不是目录: {0}")]
    MountPointNotDirectory(PathBuf),

    #[error("清理残留 FUSE 挂载点 {mount_point} 失败: {reason}")]
    StaleFuseCleanup {
        mount_point: PathBuf,
        reason: String,
    },

    #[error("安全锁文件操作失败 ({path}): {source}")]
    LockIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("读取内核挂载信息失败: {0}")]
    MountInfoIo(#[from] std::io::Error),
}

/// RAII guard holding an exclusive or shared advisory/file lock on
/// `$CACHE_DIR/.locks/<id>.lock`. Releases the lock automatically on `Drop`.
#[derive(Debug)]
pub struct TargetLockGuard {
    file: File,
    lock_path: PathBuf,
    target: String,
    shared: bool,
    host_volume_locks: Vec<AutoUnmountedHostMount>,
}

impl TargetLockGuard {
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn is_shared(&self) -> bool {
        self.shared
    }

    /// Retains host volume lock handles (e.g. Windows `FSCTL_LOCK_VOLUME` + `FSCTL_DISMOUNT_VOLUME`
    /// handles) until this target lock is dropped on unmount/rollback/process exit.
    pub fn attach_host_volume_locks(&mut self, locks: Vec<AutoUnmountedHostMount>) {
        self.host_volume_locks.extend(locks);
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug)]
struct WindowsLockedVolume {
    source: String,
    file: File,
}

#[cfg(target_os = "windows")]
impl Drop for WindowsLockedVolume {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::FSCTL_UNLOCK_VOLUME;

        let handle = self.file.as_raw_handle() as HANDLE;
        let mut returned: u32 = 0;
        let _ = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_UNLOCK_VOLUME,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        tracing::debug!(source = %self.source, "已释放 Windows 冲突卷锁并恢复联机");
    }
}

/// Record describing a non-system host partition mount cleanly unmounted before attaching
/// a target disk to macOS Recovery.
#[derive(Debug, Clone)]
pub struct AutoUnmountedHostMount {
    pub source: String,
    pub mount_point: String,
    pub fstype: String,
    #[cfg(target_os = "windows")]
    volume_lock: Option<std::sync::Arc<WindowsLockedVolume>>,
}

impl PartialEq for AutoUnmountedHostMount {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.mount_point == other.mount_point
            && self.fstype == other.fstype
    }
}

impl Eq for AutoUnmountedHostMount {}

/// Public summary of a conflicting host/container mount detected on a target disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostMountConflictItem {
    pub source: String,
    pub mount_point: String,
    pub fstype: String,
    pub read_only: bool,
}

/// Read-only inspection report for host/container mount conflicts on a target disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostMountConflictReport {
    pub conflicts: Vec<HostMountConflictItem>,
    pub can_auto_unmount: bool,
    pub blocked_reason: Option<String>,
}

/// Process currently holding an open file descriptor or working directory inside a mount point.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BusyProcessInfo {
    pub pid: u32,
    pub comm: String,
    pub kind: String,
}

fn read_lock_holder_summary(lock_path: &Path) -> String {
    let Ok(mut content) = fs::read_to_string(lock_path) else {
        return "占用者信息未知".to_string();
    };
    content = content.trim().to_string();
    if content.is_empty() {
        return "占用者信息未知".to_string();
    }
    let mut pid = None;
    let mut mode = None;
    let mut target = None;
    for line in content.lines() {
        if let Some(v) = line.strip_prefix("pid=") {
            pid = Some(v.trim());
        } else if let Some(v) = line.strip_prefix("mode=") {
            mode = Some(v.trim());
        } else if let Some(v) = line.strip_prefix("target=") {
            target = Some(v.trim());
        }
    }
    match (pid, mode, target) {
        (Some(p), Some(m), Some(t)) => format!("PID={p}, 模式={m}, 目标={t}"),
        (Some(p), Some(m), None) => format!("PID={p}, 模式={m}"),
        (Some(p), None, _) => format!("PID={p}"),
        _ => content.replace('\n', ", "),
    }
}

fn format_busy_procs_label(procs: &[BusyProcessInfo]) -> String {
    procs
        .iter()
        .map(|p| format!("{} (PID {})", p.comm, p.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn parse_windows_physical_drive_number(path: &str) -> Option<u32> {
    let trimmed = path.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(tail) = lower
        .strip_prefix(r"\\.\physicaldrive")
        .or_else(|| lower.strip_prefix(r"\\?\physicaldrive"))
    {
        if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return tail.parse::<u32>().ok();
    }

    let tail = lower
        .strip_prefix(r"\\.\harddisk")
        .or_else(|| lower.strip_prefix(r"\\?\harddisk"))
        .or_else(|| lower.strip_prefix(r"\\.\globalroot\device\harddisk"))
        .or_else(|| lower.strip_prefix(r"\\?\globalroot\device\harddisk"))
        .or_else(|| lower.strip_prefix(r"\device\harddisk"))?;

    let digits_len = tail.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let disk_num = tail[..digits_len].parse::<u32>().ok()?;
    let rest = &tail[digits_len..];
    let rest = rest.strip_prefix('\\').unwrap_or(rest);
    if rest.is_empty() {
        return Some(disk_num);
    }
    if let Some(part_tail) = rest.strip_prefix("partition") {
        if !part_tail.is_empty() && part_tail.bytes().all(|b| b.is_ascii_digit()) {
            return Some(disk_num);
        }
        return None;
    }
    if let Some(dr_tail) = rest.strip_prefix("dr") {
        if !dr_tail.is_empty() && dr_tail.bytes().all(|b| b.is_ascii_digit()) {
            return Some(disk_num);
        }
        return None;
    }
    None
}

#[cfg(any(target_os = "windows", test))]
fn collect_busy_scan_paths(root: &Path, max_entries: usize) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if max_entries == 0 {
        return paths;
    }
    paths.push(root.to_path_buf());
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        if paths.len() >= max_entries {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if paths.len() >= max_entries {
                break;
            }
            let path = entry.path();
            let is_dir = entry
                .file_type()
                .map(|ft| ft.is_dir() && !ft.is_symlink())
                .unwrap_or(false);
            paths.push(path.clone());
            if is_dir {
                queue.push_back(path);
            }
        }
    }
    paths
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use std::ffi::CString;
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tracing::{debug, info, warn};

impl Drop for TargetLockGuard {
    fn drop(&mut self) {
        let rc = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            debug!(
                lock_path = %self.lock_path.display(),
                error = %err,
                "释放 flock 锁返回错误"
            );
        } else {
            debug!(
                lock_path = %self.lock_path.display(),
                target = %self.target,
                shared = self.shared,
                "已释放目标设备安全锁"
            );
        }
    }
}

    pub(super) fn resolve_block_lock_id_with_sysfs(
        major: u32,
        minor: u32,
        dev_name_hint: Option<&str>,
        sys_dev_block_root: &Path,
        sys_block_root: &Path,
    ) -> String {
        let mut whole_maj = major;
        let mut whole_min = minor;
        let mut whole_name: Option<String> = None;

        let dev_entry = sys_dev_block_root.join(format!("{major}:{minor}"));
        let resolved_sys_dir = fs::canonicalize(&dev_entry).unwrap_or(dev_entry);

        let whole_sys_dir = if resolved_sys_dir.join("partition").is_file() {
            if let Some(parent) = resolved_sys_dir.parent() {
                if let Some((pmaj, pmin)) = read_sysfs_maj_min(&parent.join("dev")) {
                    whole_maj = pmaj;
                    whole_min = pmin;
                }
                whole_name = parent
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_string());
                parent.to_path_buf()
            } else {
                resolved_sys_dir.clone()
            }
        } else {
            if resolved_sys_dir.exists() {
                whole_name = resolved_sys_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_string());
            }
            resolved_sys_dir.clone()
        };

        // For loop devices (whole `/dev/loopN` or partition `/dev/loopNpM`), align to the
        // backing image file's `file_{dev}_{ino}` lock so image & loop device cannot race.
        let mut backing_candidates = Vec::with_capacity(3);
        backing_candidates.push(whole_sys_dir.join("loop/backing_file"));
        if let Some(ref name) = whole_name {
            backing_candidates.push(sys_block_root.join(name).join("loop/backing_file"));
        }
        if let Some(hint) = dev_name_hint {
            if whole_name.as_deref() != Some(hint) {
                backing_candidates.push(sys_block_root.join(hint).join("loop/backing_file"));
            }
        }

        for bf_path in backing_candidates {
            let Ok(raw_bf) = fs::read_to_string(&bf_path) else {
                continue;
            };
            let bf_trimmed = raw_bf
                .trim_end_matches(['\n', '\r'])
                .trim_end_matches(" (deleted)")
                .trim();
            if bf_trimmed.is_empty() {
                continue;
            }
            let bf_resolved =
                fs::canonicalize(bf_trimmed).unwrap_or_else(|_| PathBuf::from(bf_trimmed));
            if let Ok(bf_meta) = fs::metadata(&bf_resolved) {
                if !bf_meta.file_type().is_block_device() {
                    return format!("file_{}_{}", bf_meta.dev(), bf_meta.ino());
                }
            }
        }

        format!("blk_{whole_maj}_{whole_min}")
    }

/// Acquires an advisory `flock(2)` on `$CACHE_DIR/.locks/<id>.lock` derived from
/// `st_rdev` (for block devices, merged to parent whole disk or loop backing file)
/// or `(st_dev, st_ino)` (for disk images).
///
/// Uses `LOCK_EX | LOCK_NB` by default; downgrades to `LOCK_SH | LOCK_NB` only
/// when `read_only && allow_shared_ro`.
pub fn acquire_target_lock(
    cache_dir: &Path,
    target: &str,
    read_only: bool,
    allow_shared_ro: bool,
) -> Result<TargetLockGuard, DiskSafetyError> {
    let resolved = fs::canonicalize(target).unwrap_or_else(|_| PathBuf::from(target));
    let meta = fs::metadata(&resolved).map_err(|source| DiskSafetyError::TargetAccess {
        path: target.to_string(),
        source,
    })?;

    let lock_id = if meta.file_type().is_block_device() {
        let rdev = meta.rdev();
        let major = libc::major(rdev) as u32;
        let minor = libc::minor(rdev) as u32;
        let dev_name_hint = resolved.file_name().and_then(|s| s.to_str());
        resolve_block_lock_id_with_sysfs(
            major,
            minor,
            dev_name_hint,
            Path::new("/sys/dev/block"),
            Path::new("/sys/block"),
        )
    } else {
        format!("file_{}_{}", meta.dev(), meta.ino())
    };

    let locks_dir = cache_dir.join(".locks");
    fs::create_dir_all(&locks_dir).map_err(|source| DiskSafetyError::LockIo {
        path: locks_dir.clone(),
        source,
    })?;

    let lock_path = locks_dir.join(format!("{lock_id}.lock"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| DiskSafetyError::LockIo {
            path: lock_path.clone(),
            source,
        })?;

    let shared = read_only && allow_shared_ro;
    let op = if shared {
        libc::LOCK_SH | libc::LOCK_NB
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };

    let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            let holder = read_lock_holder_summary(&lock_path);
            return Err(DiskSafetyError::LockOccupied {
                target: target.to_string(),
                lock_path,
                holder,
            });
        }
        return Err(DiskSafetyError::LockIo {
            path: lock_path,
            source: err,
        });
    }

    let pid = std::process::id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mode_label = if shared { "shared_ro" } else { "exclusive" };
    let record = format!(
        "pid={pid}\ntarget={}\nmode={mode_label}\nacquired_at={ts}\n",
        resolved.display()
    );

    if !shared {
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.write_all(record.as_bytes());
        let _ = file.flush();
    } else {
        // Under shared lock, only populate metadata if the lockfile is currently empty
        // so concurrent shared readers do not corrupt each other's metadata reads.
        let cur_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if cur_len == 0 {
            let _ = file.seek(SeekFrom::Start(0));
            let _ = file.write_all(record.as_bytes());
            let _ = file.flush();
        }
    }

    info!(
        lock_path = %lock_path.display(),
        target = %target,
        mode = mode_label,
        "已获取目标设备安全锁"
    );

    Ok(TargetLockGuard {
        file,
        lock_path,
        target: target.to_string(),
        shared,
        host_volume_locks: Vec::new(),
    })
}

#[derive(Debug, Clone)]
pub(super) struct TargetWatchSet {
    pub(super) canonical_target: PathBuf,
    pub(super) is_block_device: bool,
    pub(super) dev_names: HashSet<String>,
    pub(super) dev_paths: HashSet<String>,
    pub(super) dev_maj_min: HashSet<(u32, u32)>,
    pub(super) file_dev_ino: Option<(u64, u64)>,
}

pub(super) enum UnmountAttempt {
    Ok,
    Busy,
    Failed(String),
}

fn is_protected_system_mountpoint(mp: &str) -> bool {
    let norm = normalize_str_path(mp);
    matches!(
        norm.as_str(),
        "/" | "/boot"
            | "/boot/efi"
            | "/efi"
            | "/home"
            | "/usr"
            | "/var"
            | "/nix"
            | "/opt"
            | "/tmp"
            | "/etc"
            | "/srv"
            | "/root"
            | "/swap"
            | "/proc"
            | "/sys"
            | "/dev"
            | "/run"
    )
}

fn format_host_conflict_error(
    raw_target: &str,
    entry: &MountEntry,
    read_only: bool,
    allow_shared_ro: bool,
) -> DiskSafetyError {
    let mode_str = if entry.is_ro { "只读 (ro)" } else { "读写 (rw)" };
    let detail = if read_only && allow_shared_ro && !entry.is_ro {
        format!(
            "设备 {} ({}) 当前已在 {} 以 {} 模式挂载，即使启用 ALLOW_SHARED_RO 也不允许与宿主机读写挂载并发访问",
            entry.source, raw_target, entry.mount_point, mode_str
        )
    } else {
        format!(
            "目标 {} 的关联设备 ({}) 已在宿主机/容器 {} 处挂载 ({}, fstype={})；请先卸载后再使用 anymacfs",
            raw_target, entry.source, entry.mount_point, mode_str, entry.fstype
        )
    };
    DiskSafetyError::HostMountConflict {
        target: raw_target.to_string(),
        mount_point: entry.mount_point.clone(),
        detail,
    }
}

fn try_clean_unmount_host_mount(source: &str, mount_point: &str) -> UnmountAttempt {
    let mut last_err = String::new();
    let is_desktop_media =
        mount_point.starts_with("/run/media/") || mount_point.starts_with("/media/");
    if is_desktop_media && source.starts_with("/dev/") {
        match Command::new("udisksctl")
            .args(["unmount", "--no-user-interaction", "-b", source])
            .output()
        {
            Ok(out) if out.status.success() => return UnmountAttempt::Ok,
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let combined = format!("{stderr} {stdout}");
                if combined.to_ascii_lowercase().contains("busy") {
                    return UnmountAttempt::Busy;
                }
                if !combined.trim().is_empty() {
                    last_err = combined.trim().to_string();
                }
            }
            Err(e) => {
                debug!(source, error = %e, "udisksctl 不可用，回退系统 umount2");
            }
        }
    }

    if let Some(c_mp) = path_to_cstring(Path::new(mount_point)) {
        let rc = unsafe { libc::umount2(c_mp.as_ptr(), 0) };
        if rc == 0 {
            return UnmountAttempt::Ok;
        }
        let err = std::io::Error::last_os_error();
        let errno = err.raw_os_error().unwrap_or(0);
        if errno == libc::EBUSY {
            return UnmountAttempt::Busy;
        }
        if errno == libc::EINVAL || errno == libc::ENOENT {
            return UnmountAttempt::Ok;
        }
        last_err = err.to_string();
    }

    match Command::new("umount").arg(mount_point).output() {
        Ok(out) if out.status.success() => UnmountAttempt::Ok,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if stderr.to_ascii_lowercase().contains("busy") {
                return UnmountAttempt::Busy;
            }
            if !stderr.is_empty() {
                last_err = stderr;
            }
            UnmountAttempt::Failed(if last_err.is_empty() {
                format!("umount 退出码: {:?}", out.status.code())
            } else {
                last_err
            })
        }
        Err(e) => UnmountAttempt::Failed(if last_err.is_empty() {
            e.to_string()
        } else {
            last_err
        }),
    }
}

fn try_remount_host_partition(source: &str) -> Result<(), String> {
    if !source.starts_with("/dev/") {
        return Err("非块设备路径，跳过 udisksctl mount 回滚".to_string());
    }
    match Command::new("udisksctl")
        .args(["mount", "--no-user-interaction", "-b", source])
        .output()
    {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let combined = format!("{stderr} {stdout}").trim().to_string();
            Err(if combined.is_empty() {
                format!("udisksctl mount 退出码: {:?}", out.status.code())
            } else {
                combined
            })
        }
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn resolve_host_mount_conflicts_with<B, U>(
    raw_target: &str,
    conflicts: Vec<MountEntry>,
    is_system_disk: bool,
    euid: u32,
    read_only: bool,
    allow_shared_ro: bool,
    detect_busy: B,
    unmount_entry: U,
) -> Result<Vec<AutoUnmountedHostMount>, DiskSafetyError>
where
    B: FnMut(&Path) -> Vec<BusyProcessInfo>,
    U: FnMut(&str, &str) -> UnmountAttempt,
{
    resolve_host_mount_conflicts_with_rollback(
        raw_target,
        conflicts,
        is_system_disk,
        euid,
        read_only,
        allow_shared_ro,
        detect_busy,
        unmount_entry,
        try_remount_host_partition,
    )
}

pub(super) fn resolve_host_mount_conflicts_with_rollback<B, U, R>(
    raw_target: &str,
    conflicts: Vec<MountEntry>,
    is_system_disk: bool,
    euid: u32,
    read_only: bool,
    allow_shared_ro: bool,
    mut detect_busy: B,
    mut unmount_entry: U,
    mut rollback_entry: R,
) -> Result<Vec<AutoUnmountedHostMount>, DiskSafetyError>
where
    B: FnMut(&Path) -> Vec<BusyProcessInfo>,
    U: FnMut(&str, &str) -> UnmountAttempt,
    R: FnMut(&str) -> Result<(), String>,
{
    if conflicts.is_empty() {
        return Ok(Vec::new());
    }

    if is_system_disk {
        let first = &conflicts[0];
        return Err(DiskSafetyError::HostMountConflict {
            target: raw_target.to_string(),
            mount_point: first.mount_point.clone(),
            detail: format!(
                "目标 {} 为系统内置磁盘，拒绝自动卸载 {} (fstype={})",
                raw_target, first.mount_point, first.fstype
            ),
        });
    }

    if let Some(sys_entry) = conflicts
        .iter()
        .find(|e| is_protected_system_mountpoint(&e.mount_point))
    {
        return Err(DiskSafetyError::HostMountConflict {
            target: raw_target.to_string(),
            mount_point: sys_entry.mount_point.clone(),
            detail: format!(
                "目标 {} 的关联设备 ({}) 挂载于受保护系统目录 {} (fstype={})，拒绝自动卸载",
                raw_target, sys_entry.source, sys_entry.mount_point, sys_entry.fstype
            ),
        });
    }

    if euid != 0 {
        return Err(format_host_conflict_error(
            raw_target,
            &conflicts[0],
            read_only,
            allow_shared_ro,
        ));
    }

    let mut rollback_unmounted = |already_unmounted: &[AutoUnmountedHostMount]| {
        if already_unmounted.is_empty() {
            return;
        }
        warn!(
            target = %raw_target,
            count = already_unmounted.len(),
            "后续冲突分区卸载失败，尝试通过 udisksctl mount 回滚恢复先前已卸载的分区"
        );
        for prev in already_unmounted.iter().rev() {
            match rollback_entry(&prev.source) {
                Ok(()) => {
                    info!(
                        target = %raw_target,
                        source = %prev.source,
                        mount_point = %prev.mount_point,
                        "已尽力回滚重新挂载先前卸载的宿主机分区"
                    );
                }
                Err(err) => {
                    warn!(
                        target = %raw_target,
                        source = %prev.source,
                        mount_point = %prev.mount_point,
                        error = %err,
                        "回滚重新挂载先前卸载的宿主机分区失败，宿主机可能存在部分已卸载状态"
                    );
                }
            }
        }
    };

    let mut unmounted = Vec::with_capacity(conflicts.len());
    for entry in conflicts {
        let mp_path = Path::new(&entry.mount_point);
        let busy_procs = detect_busy(mp_path);
        if !busy_procs.is_empty() {
            rollback_unmounted(&unmounted);
            let detail = format!(
                "目标 {} 的关联设备 ({}) 挂载在 {}，正被以下程序占用，已暂停自动卸载: {}",
                raw_target,
                entry.source,
                entry.mount_point,
                format_busy_procs_label(&busy_procs)
            );
            return Err(DiskSafetyError::HostMountBusy {
                target: raw_target.to_string(),
                device: entry.source,
                mount_point: entry.mount_point,
                detail,
                busy_processes: busy_procs,
            });
        }

        match unmount_entry(&entry.source, &entry.mount_point) {
            UnmountAttempt::Ok => {
                info!(
                    target = %raw_target,
                    source = %entry.source,
                    mount_point = %entry.mount_point,
                    fstype = %entry.fstype,
                    "已自动安全卸载宿主机冲突分区"
                );
                unmounted.push(AutoUnmountedHostMount {
                    source: entry.source,
                    mount_point: entry.mount_point,
                    fstype: entry.fstype,
                });
            }
            UnmountAttempt::Busy => {
                rollback_unmounted(&unmounted);
                let busy_after = detect_busy(mp_path);
                let detail = if busy_after.is_empty() {
                    format!(
                        "目标 {} 的关联设备 ({}) 挂载在 {}，内核报告设备忙 (EBUSY)，请先关闭占用该分区的程序或文件管理器窗口",
                        raw_target, entry.source, entry.mount_point
                    )
                } else {
                    format!(
                        "目标 {} 的关联设备 ({}) 挂载在 {}，正被以下程序占用，已暂停自动卸载: {}",
                        raw_target,
                        entry.source,
                        entry.mount_point,
                        format_busy_procs_label(&busy_after)
                    )
                };
                return Err(DiskSafetyError::HostMountBusy {
                    target: raw_target.to_string(),
                    device: entry.source,
                    mount_point: entry.mount_point,
                    detail,
                    busy_processes: busy_after,
                });
            }
            UnmountAttempt::Failed(reason) => {
                rollback_unmounted(&unmounted);
                return Err(DiskSafetyError::HostMountConflict {
                    target: raw_target.to_string(),
                    mount_point: entry.mount_point.clone(),
                    detail: format!(
                        "自动卸载宿主机冲突分区 {} ({}) 失败: {}",
                        entry.source, entry.mount_point, reason
                    ),
                });
            }
        }
    }

    Ok(unmounted)
}

pub(super) fn inspect_host_mount_conflicts_with(
    raw_target: &str,
    conflicts: &[MountEntry],
    is_system_disk: bool,
    euid: u32,
) -> HostMountConflictReport {
    let items: Vec<HostMountConflictItem> = conflicts
        .iter()
        .map(|e| HostMountConflictItem {
            source: e.source.clone(),
            mount_point: e.mount_point.clone(),
            fstype: e.fstype.clone(),
            read_only: e.is_ro,
        })
        .collect();

    if conflicts.is_empty() {
        return HostMountConflictReport {
            conflicts: items,
            can_auto_unmount: true,
            blocked_reason: None,
        };
    }

    if is_system_disk {
        let first = &conflicts[0];
        return HostMountConflictReport {
            conflicts: items,
            can_auto_unmount: false,
            blocked_reason: Some(format!(
                "目标 {} 为系统内置磁盘，拒绝自动卸载 {} (fstype={})",
                raw_target, first.mount_point, first.fstype
            )),
        };
    }

    if let Some(sys_entry) = conflicts
        .iter()
        .find(|e| is_protected_system_mountpoint(&e.mount_point))
    {
        return HostMountConflictReport {
            conflicts: items,
            can_auto_unmount: false,
            blocked_reason: Some(format!(
                "目标 {} 的关联设备 ({}) 挂载于受保护系统目录 {} (fstype={})，拒绝自动卸载",
                raw_target, sys_entry.source, sys_entry.mount_point, sys_entry.fstype
            )),
        };
    }

    if euid != 0 {
        return HostMountConflictReport {
            conflicts: items,
            can_auto_unmount: false,
            blocked_reason: Some(
                "当前未以管理员权限运行，请点击“提权重启”或先在系统中手动卸载上述分区后再挂载"
                    .to_string(),
            ),
        };
    }

    HostMountConflictReport {
        conflicts: items,
        can_auto_unmount: true,
        blocked_reason: None,
    }
}

/// Inspects conflicting host/container mounts on `target` WITHOUT unmounting anything.
pub fn inspect_host_mount_conflicts(
    target: &str,
    read_only: bool,
    allow_shared_ro: bool,
) -> Result<HostMountConflictReport, DiskSafetyError> {
    let (watch, mountinfo, mounts) = load_host_mount_check_inputs(target)?;
    let conflicts = collect_host_mount_conflicts_with_inputs(
        target,
        &watch,
        &mountinfo,
        &mounts,
        read_only,
        allow_shared_ro,
    );
    if conflicts.is_empty() {
        return Ok(HostMountConflictReport {
            conflicts: Vec::new(),
            can_auto_unmount: true,
            blocked_reason: None,
        });
    }
    let is_sys = is_host_system_disk(target);
    let euid = unsafe { libc::geteuid() };
    Ok(inspect_host_mount_conflicts_with(
        target, &conflicts, is_sys, euid,
    ))
}

/// Checks for conflicting host/container mounts on `target` and, when running as root on a
/// non-system disk with no busy processes, cleanly unmounts them before handing the disk to QEMU.
/// Never performs lazy/force detaches and never touches protected system mountpoints.
pub fn resolve_host_mount_conflicts(
    target: &str,
    read_only: bool,
    allow_shared_ro: bool,
) -> Result<Vec<AutoUnmountedHostMount>, DiskSafetyError> {
    let (watch, mountinfo, mounts) = load_host_mount_check_inputs(target)?;
    let conflicts = collect_host_mount_conflicts_with_inputs(
        target,
        &watch,
        &mountinfo,
        &mounts,
        read_only,
        allow_shared_ro,
    );
    if conflicts.is_empty() {
        return Ok(Vec::new());
    }

    let is_sys = is_host_system_disk(target);
    let euid = unsafe { libc::geteuid() };
    let unmounted = resolve_host_mount_conflicts_with(
        target,
        conflicts,
        is_sys,
        euid,
        read_only,
        allow_shared_ro,
        detect_mount_busy_processes,
        try_clean_unmount_host_mount,
    )?;

    // Re-verify `/proc/self/mountinfo` cleared cleanly (allow brief settle for udisks2).
    for attempt in 0..4 {
        match check_host_mount_conflicts(target, read_only, allow_shared_ro) {
            Ok(()) => return Ok(unmounted),
            Err(err) if attempt == 3 => return Err(err),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Ok(unmounted)
}

fn load_host_mount_check_inputs(
    target: &str,
) -> Result<(TargetWatchSet, String, String), DiskSafetyError> {
    let resolved = fs::canonicalize(target).unwrap_or_else(|_| PathBuf::from(target));
    let meta = fs::metadata(&resolved).map_err(|source| DiskSafetyError::TargetAccess {
        path: target.to_string(),
        source,
    })?;

    let is_block = meta.file_type().is_block_device();
    let rdev = if is_block { Some(meta.rdev()) } else { None };
    let file_dev_ino = if !is_block {
        Some((meta.dev(), meta.ino()))
    } else {
        None
    };

    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    if mountinfo.is_empty() && mounts.is_empty() {
        return Err(DiskSafetyError::MountInfoIo(std::io::Error::other(
            "无法读取 /proc/self/mountinfo 与 /proc/mounts",
        )));
    }

    let watch = build_target_watch_set(
        target,
        &resolved,
        is_block,
        rdev,
        file_dev_ino,
        Path::new("/sys/block"),
    );
    Ok((watch, mountinfo, mounts))
}

/// Checks `/proc/self/mountinfo`, `/proc/mounts`, and `/sys/block/loop*/loop/backing_file`
/// to reject mounting if `target`, any child partition, or any loop device backed by
/// `target` is already mounted on the host or container.
///
/// Only permits an existing read-only mount when `read_only && allow_shared_ro`
/// AND the existing mount itself is `ro`.
pub fn check_host_mount_conflicts(
    target: &str,
    read_only: bool,
    allow_shared_ro: bool,
) -> Result<(), DiskSafetyError> {
    let (watch, mountinfo, mounts) = load_host_mount_check_inputs(target)?;
    check_host_mount_conflicts_with_inputs(
        target,
        &watch,
        &mountinfo,
        &mounts,
        read_only,
        allow_shared_ro,
    )
}

pub(super) fn build_target_watch_set(
    raw_target: &str,
    canonical_target: &Path,
    is_block_device: bool,
    rdev: Option<u64>,
    file_dev_ino: Option<(u64, u64)>,
    sys_block_root: &Path,
) -> TargetWatchSet {
    let mut dev_names = HashSet::new();
    let mut dev_paths = HashSet::new();
    let mut dev_maj_min = HashSet::new();

    dev_paths.insert(raw_target.to_string());
    dev_paths.insert(canonical_target.to_string_lossy().to_string());

    if is_block_device {
        if let Some(r) = rdev {
            dev_maj_min.insert((libc::major(r) as u32, libc::minor(r) as u32));
        }
        if let Some(base_name) = canonical_target.file_name().and_then(|s| s.to_str()) {
            collect_block_and_partitions(base_name, sys_block_root, &mut dev_names, &mut dev_paths, &mut dev_maj_min);
        }
    } else {
        // Image file: inspect `/sys/block/loop*/loop/backing_file`
        if let Ok(entries) = fs::read_dir(sys_block_root) {
            for entry in entries.filter_map(|e| e.ok()) {
                let Some(name) = entry.file_name().into_string().ok() else {
                    continue;
                };
                if !name.starts_with("loop") {
                    continue;
                }
                let backing_path = entry.path().join("loop/backing_file");
                let Ok(raw_bf) = fs::read_to_string(&backing_path) else {
                    continue;
                };
                let bf_trimmed = raw_bf
                    .trim_end_matches(['\n', '\r'])
                    .trim_end_matches(" (deleted)")
                    .trim();
                if bf_trimmed.is_empty() {
                    continue;
                }

                if backing_file_matches_target(
                    bf_trimmed,
                    raw_target,
                    canonical_target,
                    file_dev_ino,
                ) {
                    collect_block_and_partitions(
                        &name,
                        sys_block_root,
                        &mut dev_names,
                        &mut dev_paths,
                        &mut dev_maj_min,
                    );
                }
            }
        }
    }

    TargetWatchSet {
        canonical_target: canonical_target.to_path_buf(),
        is_block_device,
        dev_names,
        dev_paths,
        dev_maj_min,
        file_dev_ino,
    }
}

fn backing_file_matches_target(
    backing_file: &str,
    raw_target: &str,
    canonical_target: &Path,
    file_dev_ino: Option<(u64, u64)>,
) -> bool {
    if backing_file == raw_target || Path::new(backing_file) == canonical_target {
        return true;
    }
    if let Ok(bf_canon) = fs::canonicalize(backing_file) {
        if bf_canon == canonical_target {
            return true;
        }
        if let (Some(target_id), Ok(bf_meta)) = (file_dev_ino, fs::metadata(&bf_canon)) {
            if (bf_meta.dev(), bf_meta.ino()) == target_id {
                return true;
            }
        }
    }
    false
}

fn collect_block_and_partitions(
    base_name: &str,
    sys_block_root: &Path,
    dev_names: &mut HashSet<String>,
    dev_paths: &mut HashSet<String>,
    dev_maj_min: &mut HashSet<(u32, u32)>,
) {
    dev_names.insert(base_name.to_string());
    dev_paths.insert(format!("/dev/{base_name}"));

    let base_sys = sys_block_root.join(base_name);
    if let Some(mm) = read_sysfs_maj_min(&base_sys.join("dev")) {
        dev_maj_min.insert(mm);
    }

    if let Ok(entries) = fs::read_dir(&base_sys) {
        for entry in entries.filter_map(|e| e.ok()) {
            let Some(part_name) = entry.file_name().into_string().ok() else {
                continue;
            };
            if part_name == base_name || !part_name.starts_with(base_name) {
                continue;
            }
            let part_dir = entry.path();
            if part_dir.join("partition").is_file() {
                dev_names.insert(part_name.clone());
                dev_paths.insert(format!("/dev/{part_name}"));
                if let Some(mm) = read_sysfs_maj_min(&part_dir.join("dev")) {
                    dev_maj_min.insert(mm);
                }
            }
        }
    }
}

fn read_sysfs_maj_min(path: &Path) -> Option<(u32, u32)> {
    let raw = fs::read_to_string(path).ok()?;
    parse_maj_min(raw.trim())
}

fn parse_maj_min(raw: &str) -> Option<(u32, u32)> {
    let (maj_s, min_s) = raw.split_once(':')?;
    let maj = maj_s.trim().parse::<u32>().ok()?;
    let min = min_s.trim().parse::<u32>().ok()?;
    Some((maj, min))
}

fn source_matches_watch(source: &str, watch: &TargetWatchSet) -> bool {
    source_matches_watch_with(
        source,
        watch,
        |s| fs::canonicalize(s).ok(),
        |p| {
            fs::metadata(p).ok().and_then(|meta| {
                if meta.file_type().is_block_device() {
                    let rdev = meta.rdev();
                    Some((libc::major(rdev) as u32, libc::minor(rdev) as u32))
                } else {
                    None
                }
            })
        },
    )
}

pub(super) fn source_matches_watch_with<C, R>(
    source: &str,
    watch: &TargetWatchSet,
    canonicalize_dev: C,
    probe_block_rdev: R,
) -> bool
where
    C: FnOnce(&str) -> Option<PathBuf>,
    R: FnOnce(&Path) -> Option<(u32, u32)>,
{
    if watch.dev_paths.contains(source) {
        return true;
    }

    let trimmed_dev = source.strip_prefix("/dev/").unwrap_or(source);
    if watch.dev_names.contains(trimmed_dev) {
        return true;
    }

    // Check child partition naming pattern (e.g. sdb -> sdb1, nvme0n1 -> nvme0n1p1, loop0 -> loop0p1)
    if let Some(src_dev_name) = source.strip_prefix("/dev/") {
        for base in &watch.dev_names {
            if is_child_partition_name(src_dev_name, base) {
                return true;
            }
        }

        // Resolve `/dev/...` symlinks (e.g. `/dev/disk/by-uuid/...`, `/dev/disk/by-label/...`)
        // and inspect block `st_rdev` so btrfs/fuseblk mounts with anonymous `0:XX` maj:min
        // cannot bypass host mount conflict detection.
        let resolved_path = canonicalize_dev(source);
        if let Some(ref canon) = resolved_path {
            let canon_str = canon.to_string_lossy();
            if watch.dev_paths.contains(canon_str.as_ref()) {
                return true;
            }
            if let Some(canon_dev_name) = canon_str.strip_prefix("/dev/") {
                if watch.dev_names.contains(canon_dev_name) {
                    return true;
                }
                for base in &watch.dev_names {
                    if is_child_partition_name(canon_dev_name, base) {
                        return true;
                    }
                }
            }
        }
        let rdev_target = resolved_path.as_deref().unwrap_or_else(|| Path::new(source));
        if let Some(mm) = probe_block_rdev(rdev_target) {
            if watch.dev_maj_min.contains(&mm) {
                return true;
            }
        }
    }

    if !watch.is_block_device {
        if let Some(target_id) = watch.file_dev_ino {
            if let Ok(meta) = fs::metadata(source) {
                if (meta.dev(), meta.ino()) == target_id {
                    return true;
                }
            }
        }
        if Path::new(source) == watch.canonical_target {
            return true;
        }
    }

    false
}

/// Checks if `candidate` (e.g. `sdb1` or `nvme0n1p1`) is a partition of `base` (`sdb`, `nvme0n1`).
pub(super) fn is_child_partition_name(candidate: &str, base: &str) -> bool {
    let Some(suffix) = candidate.strip_prefix(base) else {
        return false;
    };
    if suffix.is_empty() {
        return false;
    }
    let ends_with_digit = base.as_bytes().last().is_some_and(|b| b.is_ascii_digit());
    if ends_with_digit {
        suffix
            .strip_prefix('p')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    } else {
        suffix.bytes().all(|b| b.is_ascii_digit())
    }
}

#[derive(Debug, Clone)]
pub(super) struct MountEntry {
    pub(super) maj_min: Option<(u32, u32)>,
    pub(super) root: String,
    pub(super) mount_point: String,
    pub(super) fstype: String,
    pub(super) source: String,
    pub(super) is_ro: bool,
    pub(super) subvol: Option<String>,
}

fn parse_mountinfo_entries(content: &str) -> Vec<MountEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut left_cols = left.split_whitespace();
        let _id = left_cols.next();
        let _parent = left_cols.next();
        let maj_min = left_cols.next().and_then(parse_maj_min);
        let root_esc = left_cols.next().unwrap_or("/");
        let Some(mp_esc) = left_cols.next() else {
            continue;
        };
        let mount_opts = left_cols.next().unwrap_or("");

        let mut right_cols = right.split_whitespace();
        let fstype = right_cols.next().unwrap_or("").to_string();
        let source_esc = right_cols.next().unwrap_or("");
        let super_opts = right_cols.next().unwrap_or("");

        let is_ro = mount_opts.split(',').any(|o| o == "ro")
            || super_opts.split(',').any(|o| o == "ro");
        let subvol = super_opts
            .split(',')
            .find_map(|o| o.strip_prefix("subvol="))
            .map(|sv| normalize_str_path(&unescape_proc_field(sv)));

        entries.push(MountEntry {
            maj_min,
            root: normalize_str_path(&unescape_proc_field(root_esc)),
            mount_point: unescape_proc_field(mp_esc),
            fstype,
            source: unescape_proc_field(source_esc),
            is_ro,
            subvol,
        });
    }
    entries
}

fn parse_proc_mounts_entries(content: &str) -> Vec<MountEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let Some(source_esc) = cols.next() else {
            continue;
        };
        let Some(mp_esc) = cols.next() else {
            continue;
        };
        let fstype = cols.next().unwrap_or("").to_string();
        let opts = cols.next().unwrap_or("");
        let is_ro = opts.split(',').any(|o| o == "ro");
        let subvol = opts
            .split(',')
            .find_map(|o| o.strip_prefix("subvol="))
            .map(|sv| normalize_str_path(&unescape_proc_field(sv)));

        entries.push(MountEntry {
            maj_min: None,
            root: "/".to_string(),
            mount_point: unescape_proc_field(mp_esc),
            fstype,
            source: unescape_proc_field(source_esc),
            is_ro,
            subvol,
        });
    }
    entries
}

fn collect_host_mount_conflicts_with_inputs(
    raw_target: &str,
    watch: &TargetWatchSet,
    mountinfo_content: &str,
    mounts_content: &str,
    read_only: bool,
    allow_shared_ro: bool,
) -> Vec<MountEntry> {
    let mut all_entries = parse_mountinfo_entries(mountinfo_content);
    all_entries.extend(parse_proc_mounts_entries(mounts_content));

    let mut conflicts = Vec::new();
    let mut seen_mps = HashSet::new();
    for entry in all_entries {
        let maj_min_match = entry
            .maj_min
            .is_some_and(|mm| watch.dev_maj_min.contains(&mm));
        let source_match = source_matches_watch(&entry.source, watch);

        if !maj_min_match && !source_match {
            continue;
        }

        if read_only && allow_shared_ro && entry.is_ro {
            debug!(
                target = %raw_target,
                source = %entry.source,
                mount_point = %entry.mount_point,
                "目标在宿主机以只读模式挂载且允许共享只读 (ALLOW_SHARED_RO=true)，放行"
            );
            continue;
        }

        let norm_mp = normalize_str_path(&entry.mount_point);
        if seen_mps.insert(norm_mp) {
            conflicts.push(entry);
        }
    }

    conflicts.sort_by(|a, b| b.mount_point.len().cmp(&a.mount_point.len()));
    conflicts
}

pub(super) fn check_host_mount_conflicts_with_inputs(
    raw_target: &str,
    watch: &TargetWatchSet,
    mountinfo_content: &str,
    mounts_content: &str,
    read_only: bool,
    allow_shared_ro: bool,
) -> Result<(), DiskSafetyError> {
    let conflicts = collect_host_mount_conflicts_with_inputs(
        raw_target,
        watch,
        mountinfo_content,
        mounts_content,
        read_only,
        allow_shared_ro,
    );
    if let Some(entry) = conflicts.first() {
        return Err(format_host_conflict_error(
            raw_target,
            entry,
            read_only,
            allow_shared_ro,
        ));
    }
    Ok(())
}

/// Checks `mount_point` for stale/dead FUSE endpoints (`ENOTCONN` or orphaned `fuse`
/// entries) and cleans them up with `umount2(..., MNT_DETACH)` -> `fusermount3 -uz` ->
/// `fusermount -uz` -> `umount -l`.
///
/// Refuses to overwrite if `mount_point` is currently occupied by an active, healthy
/// filesystem mount.
pub fn cleanup_stale_fuse_mount(mount_point: &Path) -> Result<(), DiskSafetyError> {
    let c_path = path_to_cstring(mount_point).ok_or_else(|| DiskSafetyError::StaleFuseCleanup {
        mount_point: mount_point.to_path_buf(),
        reason: "挂载路径包含 NUL 字节".to_string(),
    })?;

    let lstat_res = probe_lstat(&c_path);
    let statfs_res = probe_statfs(&c_path);
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();

    let action = classify_mount_point_state(mount_point, &mountinfo, lstat_res, statfs_res)?;
    match action {
        MountPointAction::Clean => {}
        MountPointAction::Busy { fstype, mount_source } => {
            return Err(DiskSafetyError::MountPointBusy {
                mount_point: mount_point.to_path_buf(),
                fstype,
                mount_source,
            });
        }
        MountPointAction::NeedsStaleCleanup => {
            warn!(
                mount_point = %mount_point.display(),
                "检测到残留死 FUSE 挂载点 (ENOTCONN)，开始执行自愈清理"
            );
            perform_stale_fuse_cleanup(mount_point, &c_path)?;
        }
    }

    fs::create_dir_all(mount_point).map_err(|reason| DiskSafetyError::StaleFuseCleanup {
        mount_point: mount_point.to_path_buf(),
        reason: format!("创建/确认挂载目录失败: {reason}"),
    })?;

    // Final health verification after cleanup/creation
    if let Err(errno) = probe_lstat(&c_path) {
        let err = std::io::Error::from_raw_os_error(errno);
        return Err(DiskSafetyError::StaleFuseCleanup {
            mount_point: mount_point.to_path_buf(),
            reason: format!("清理后 lstat 校验仍失败: {err}"),
        });
    }

    let meta = fs::symlink_metadata(mount_point).map_err(|e| DiskSafetyError::StaleFuseCleanup {
        mount_point: mount_point.to_path_buf(),
        reason: format!("读取挂载点属性失败: {e}"),
    })?;
    if !meta.is_dir() {
        return Err(DiskSafetyError::MountPointNotDirectory(
            mount_point.to_path_buf(),
        ));
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MountPointAction {
    Clean,
    NeedsStaleCleanup,
    Busy { fstype: String, mount_source: String },
}

fn is_fuse_fstype(fstype: &str) -> bool {
    fstype == "fuse"
        || fstype.starts_with("fuse.")
        || fstype == "fuse3"
        || fstype == "fuseblk"
}

pub(super) fn classify_mount_point_state(
    mount_point: &Path,
    mountinfo_content: &str,
    lstat_res: Result<libc::mode_t, i32>,
    statfs_res: Result<(), i32>,
) -> Result<MountPointAction, DiskSafetyError> {
    let norm_target = normalize_mount_path(mount_point);
    let matching_entries: Vec<MountEntry> = parse_mountinfo_entries(mountinfo_content)
        .into_iter()
        .filter(|e| normalize_str_path(&e.mount_point) == norm_target)
        .collect();

    let is_enotconn = matches!(lstat_res, Err(libc::ENOTCONN))
        || matches!(statfs_res, Err(libc::ENOTCONN));

    if is_enotconn {
        return Ok(MountPointAction::NeedsStaleCleanup);
    }

    if let Some(last_entry) = matching_entries.last() {
        if is_fuse_fstype(&last_entry.fstype) {
            if lstat_res.is_err() || statfs_res.is_err() {
                return Ok(MountPointAction::NeedsStaleCleanup);
            }
            return Ok(MountPointAction::Busy {
                fstype: last_entry.fstype.clone(),
                mount_source: last_entry.source.clone(),
            });
        }

        // Guard against stacked mounts where a FUSE layer sits beneath a non-FUSE entry.
        if let Some(fuse_entry) = matching_entries.iter().rev().find(|e| is_fuse_fstype(&e.fstype)) {
            if lstat_res.is_err() || statfs_res.is_err() {
                return Ok(MountPointAction::NeedsStaleCleanup);
            }
            return Ok(MountPointAction::Busy {
                fstype: fuse_entry.fstype.clone(),
                mount_source: fuse_entry.source.clone(),
            });
        }

        let is_whole_or_subvol_root = last_entry.root == "/"
            || last_entry.subvol.as_deref() == Some(last_entry.root.as_str());
        if is_whole_or_subvol_root {
            return Ok(MountPointAction::Busy {
                fstype: last_entry.fstype.clone(),
                mount_source: last_entry.source.clone(),
            });
        }

        // Subdirectory bind mount (e.g. Docker `-v <host_dir>:/mnt/apfs:rshared`):
        // safe to mount onto as long as the target path is a healthy directory.
        return match lstat_res {
            Ok(mode) => {
                if (mode & libc::S_IFMT) != libc::S_IFDIR {
                    return Err(DiskSafetyError::MountPointNotDirectory(
                        mount_point.to_path_buf(),
                    ));
                }
                Ok(MountPointAction::Clean)
            }
            Err(libc::ENOENT) => Ok(MountPointAction::Clean),
            Err(errno) => Err(DiskSafetyError::StaleFuseCleanup {
                mount_point: mount_point.to_path_buf(),
                reason: format!(
                    "探测挂载点失败: {}",
                    std::io::Error::from_raw_os_error(errno)
                ),
            }),
        };
    }

    match lstat_res {
        Ok(mode) => {
            if (mode & libc::S_IFMT) != libc::S_IFDIR {
                return Err(DiskSafetyError::MountPointNotDirectory(
                    mount_point.to_path_buf(),
                ));
            }
            Ok(MountPointAction::Clean)
        }
        Err(libc::ENOENT) => Ok(MountPointAction::Clean),
        Err(errno) => Err(DiskSafetyError::StaleFuseCleanup {
            mount_point: mount_point.to_path_buf(),
            reason: format!(
                "探测挂载点失败: {}",
                std::io::Error::from_raw_os_error(errno)
            ),
        }),
    }
}

pub(super) fn perform_stale_cleanup_sequence_with<U, F, S>(
    mount_point: &Path,
    mut umount2_detach: U,
    mut run_cmd: F,
    mut is_still_stale: S,
) -> Result<(), DiskSafetyError>
where
    U: FnMut() -> std::io::Result<()>,
    F: FnMut(&str, &str, &Path) -> std::io::Result<std::process::Output>,
    S: FnMut() -> bool,
{
    // 1. Direct kernel lazy detach via umount2(MNT_DETACH)
    match umount2_detach() {
        Ok(()) => {
            debug!(mount_point = %mount_point.display(), "umount2(MNT_DETACH) 成功清理残留挂载点");
        }
        Err(err) => {
            debug!(
                mount_point = %mount_point.display(),
                error = %err,
                "umount2(MNT_DETACH) 未直接成功，回退 fusermount3 -uz -> fusermount -uz -> umount -l"
            );
        }
    }

    // 2. Unified fallback sequence if still mounted/ENOTCONN (or unprivileged environment)
    if is_still_stale() {
        let candidates = [
            ("fusermount3", "-uz"),
            ("fusermount", "-uz"),
            ("umount", "-l"),
        ];
        for (bin, arg) in candidates {
            match run_cmd(bin, arg, mount_point) {
                Ok(out) if out.status.success() => {
                    debug!(mount_point = %mount_point.display(), cmd = bin, arg, "残留挂载点清理命令成功");
                    if !is_still_stale() {
                        break;
                    }
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    debug!(
                        mount_point = %mount_point.display(),
                        cmd = bin,
                        arg,
                        stderr = %stderr.trim(),
                        "清理命令返回非零状态，继续下一兜底方式"
                    );
                    if !is_still_stale() {
                        break;
                    }
                }
                Err(e) => {
                    debug!(
                        mount_point = %mount_point.display(),
                        cmd = bin,
                        arg,
                        error = %e,
                        "无法执行清理命令，继续下一兜底方式"
                    );
                }
            }
        }
    }

    if is_still_stale() {
        return Err(DiskSafetyError::StaleFuseCleanup {
            mount_point: mount_point.to_path_buf(),
            reason: "已尝试 umount2(MNT_DETACH)、fusermount3 -uz、fusermount -uz 与 umount -l，挂载点仍处于异常或占用状态"
                .to_string(),
        });
    }

    info!(mount_point = %mount_point.display(), "残留 FUSE 挂载点已清理恢复");
    Ok(())
}

fn perform_stale_fuse_cleanup(mount_point: &Path, c_path: &CString) -> Result<(), DiskSafetyError> {
    perform_stale_cleanup_sequence_with(
        mount_point,
        || {
            let rc = unsafe { libc::umount2(c_path.as_ptr(), libc::MNT_DETACH) };
            if rc == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        },
        |bin, arg, mp| Command::new(bin).arg(arg).arg(mp).output(),
        || still_stale_or_mounted_fuse(mount_point, c_path),
    )
}

fn still_stale_or_mounted_fuse(mount_point: &Path, c_path: &CString) -> bool {
    if matches!(probe_lstat(c_path), Err(libc::ENOTCONN))
        || matches!(probe_statfs(c_path), Err(libc::ENOTCONN))
    {
        return true;
    }
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let norm = normalize_mount_path(mount_point);
    parse_mountinfo_entries(&mountinfo)
        .into_iter()
        .any(|e| normalize_str_path(&e.mount_point) == norm && is_fuse_fstype(&e.fstype))
}

fn probe_lstat(c_path: &CString) -> Result<libc::mode_t, i32> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::lstat(c_path.as_ptr(), &mut st) };
    if rc == 0 {
        Ok(st.st_mode)
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    }
}

fn probe_statfs(c_path: &CString) -> Result<(), i32> {
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut sfs) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    }
}

fn path_to_cstring(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

fn normalize_mount_path(p: &Path) -> String {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    normalize_str_path(&abs.to_string_lossy())
}

fn normalize_str_path(s: &str) -> String {
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unescape_proc_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4]) {
                if let Ok(val) = u8::from_str_radix(oct, 8) {
                    out.push(val);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn is_system_mountpoint(mp: &str) -> bool {
    let norm = normalize_str_path(mp);
    matches!(
        norm.as_str(),
        "/" | "/boot"
            | "/boot/efi"
            | "/efi"
            | "/home"
            | "/usr"
            | "/var"
            | "/nix"
            | "/opt"
            | "/etc"
            | "/srv"
            | "/root"
            | "/swap"
            | "/tmp"
    )
}

pub(super) fn source_belongs_to_disk(source: &str, disk_path: &str) -> bool {
    let src = source.trim();
    let disk = disk_path.trim();
    if src == disk {
        return true;
    }
    if let Some(rest) = src.strip_prefix(disk) {
        if rest.is_empty() {
            return false;
        }
        let disk_ends_with_digit = disk.as_bytes().last().is_some_and(|b| b.is_ascii_digit());
        if disk_ends_with_digit {
            if let Some(part_num) = rest.strip_prefix('p') {
                return !part_num.is_empty() && part_num.bytes().all(|b| b.is_ascii_digit());
            }
            return false;
        }
        return rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn enqueue_holders_dir(
    holders_dir: &Path,
    visited: &mut HashSet<String>,
    queue: &mut VecDeque<String>,
) {
    let Ok(entries) = fs::read_dir(holders_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Ok(holder) = entry.file_name().into_string() {
            if !holder.is_empty() && visited.insert(holder.clone()) {
                queue.push_back(holder);
            }
        }
    }
}

/// Recursively collects `/dev/<dev>`, child partitions, and upper-layer holders
/// (`dm-*`, `/dev/mapper/<name>`, `md*`) under `sys_block_root` so LVM/LUKS/dm-crypt/mdadm
/// system disks are accurately detected.
pub(super) fn collect_disk_and_holder_paths(
    base_dev_name: &str,
    sys_block_root: &Path,
) -> HashSet<String> {
    let mut paths = HashSet::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();

    if visited.insert(base_dev_name.to_string()) {
        queue.push_back(base_dev_name.to_string());
    }

    while let Some(dev) = queue.pop_front() {
        paths.insert(format!("/dev/{dev}"));

        let mut dev_sys = sys_block_root.join(&dev);
        if !dev_sys.exists() && dev == base_dev_name {
            if let Ok(entries) = fs::read_dir(sys_block_root) {
                for entry in entries.flatten() {
                    let cand = entry.path().join(&dev);
                    if cand.exists() {
                        dev_sys = cand;
                        break;
                    }
                }
            }
        }

        if let Ok(dm_name_raw) = fs::read_to_string(dev_sys.join("dm/name")) {
            let dm_name = dm_name_raw.trim();
            if !dm_name.is_empty() {
                paths.insert(format!("/dev/mapper/{dm_name}"));
            }
        }

        enqueue_holders_dir(&dev_sys.join("holders"), &mut visited, &mut queue);

        if let Ok(entries) = fs::read_dir(&dev_sys) {
            for entry in entries.flatten() {
                let Ok(part_name) = entry.file_name().into_string() else {
                    continue;
                };
                if part_name == dev || !part_name.starts_with(&dev) {
                    continue;
                }
                let part_dir = entry.path();
                if part_dir.join("partition").is_file() {
                    paths.insert(format!("/dev/{part_name}"));
                    enqueue_holders_dir(&part_dir.join("holders"), &mut visited, &mut queue);
                }
            }
        }
    }

    paths
}

pub(super) fn is_host_system_disk_with_inputs(
    disk_path: &str,
    canon_disk: &str,
    mountinfo: &str,
    swaps: &str,
    sys_block_root: &Path,
) -> bool {
    let mut disk_candidates = HashSet::new();
    disk_candidates.insert(disk_path.to_string());
    disk_candidates.insert(canon_disk.to_string());
    if let Some(base_name) = Path::new(canon_disk).file_name().and_then(|s| s.to_str()) {
        disk_candidates.extend(collect_disk_and_holder_paths(base_name, sys_block_root));
    }

    let matches_any = |src: &str| {
        disk_candidates
            .iter()
            .any(|cand| source_belongs_to_disk(src, cand))
    };

    for entry in parse_mountinfo_entries(mountinfo) {
        if !is_system_mountpoint(&entry.mount_point) {
            continue;
        }
        if matches_any(&entry.source) {
            return true;
        }
        if entry.source.starts_with("/dev/") {
            if let Ok(canon_src) = fs::canonicalize(&entry.source) {
                let s = canon_src.to_string_lossy();
                if matches_any(&s) {
                    return true;
                }
            }
        }
    }

    for line in swaps.lines().skip(1) {
        if let Some(src) = line.split_whitespace().next() {
            if matches_any(src) {
                return true;
            }
            if src.starts_with("/dev/") {
                if let Ok(canon_src) = fs::canonicalize(src) {
                    let s = canon_src.to_string_lossy();
                    if matches_any(&s) {
                        return true;
                    }
                }
            }
        }
    }

    false
}

/// Checks whether a block device (e.g. `/dev/nvme0n1` or `/dev/sda`) backs the Linux host OS
/// root/boot/home/var/swap partitions (including LVM/LUKS/dm-crypt/mdadm holders) so the
/// consumer UI can protect it by default.
pub fn is_host_system_disk(disk_path: &str) -> bool {
    if !disk_path.starts_with("/dev/") {
        return false;
    }
    let canon_disk = fs::canonicalize(disk_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| disk_path.to_string());
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let swaps = fs::read_to_string("/proc/swaps").unwrap_or_default();

    is_host_system_disk_with_inputs(
        disk_path,
        &canon_disk,
        &mountinfo,
        &swaps,
        Path::new("/sys/block"),
    )
}

/// Scans `/proc/<pid>/cwd` and `/proc/<pid>/fd/*` in pure Rust (zero external `lsof`/`fuser`
/// dependency) to identify processes currently occupying `mount_point`.
pub fn detect_mount_busy_processes(mount_point: &Path) -> Vec<BusyProcessInfo> {
    let canon_mp = fs::canonicalize(mount_point).unwrap_or_else(|_| mount_point.to_path_buf());
    let self_pid = std::process::id();
    let mut found = Vec::new();
    let mut seen_pids = HashSet::new();

    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return found;
    };

    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid || seen_pids.contains(&pid) {
            continue;
        }

        let proc_dir = entry.path();
        let mut hit_kind: Option<&'static str> = None;

        if let Ok(cwd) = fs::read_link(proc_dir.join("cwd")) {
            if cwd == canon_mp || cwd.starts_with(&canon_mp) {
                hit_kind = Some("cwd");
            }
        }

        if hit_kind.is_none() {
            if let Ok(fds) = fs::read_dir(proc_dir.join("fd")) {
                for fd_entry in fds.flatten() {
                    if let Ok(target) = fs::read_link(fd_entry.path()) {
                        if target == canon_mp || target.starts_with(&canon_mp) {
                            hit_kind = Some("fd");
                            break;
                        }
                    }
                }
            }
        }

        if let Some(kind) = hit_kind {
            let comm = fs::read_to_string(proc_dir.join("comm"))
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("pid-{pid}"));
            seen_pids.insert(pid);
            found.push(BusyProcessInfo {
                pid,
                comm,
                kind: kind.to_string(),
            });
            if found.len() >= 16 {
                break;
            }
        }
    }

    found.sort_by_key(|p| p.pid);
    found
}

// Keep `Read` imported cleanly if used in future extensions.
#[allow(dead_code)]
fn _read_trait_check<R: Read>(_: R) {}
} // mod linux_impl

#[cfg(target_os = "linux")]
pub use linux_impl::{
    acquire_target_lock, check_host_mount_conflicts, cleanup_stale_fuse_mount,
    detect_mount_busy_processes, inspect_host_mount_conflicts, is_host_system_disk,
    resolve_host_mount_conflicts,
};

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tracing::{debug, info, warn};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_MORE_DATA,
        ERROR_SHARING_VIOLATION, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, GetLogicalDrives, GetVolumeInformationW,
        LockFileEx, UnlockFileEx, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_NORMAL,
        FILE_SHARE_READ, FILE_SHARE_WRITE, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
    use windows_sys::Win32::System::Ioctl::{
        DISK_EXTENT, FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME,
        IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER, VOLUME_DISK_EXTENTS,
    };
    use windows_sys::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY,
        RM_PROCESS_INFO,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // Lock a single byte at a high offset so byte range [0..4096) remains readable by
    // other processes calling `read_lock_holder_summary` despite Windows mandatory locks.
    const WIN_LOCK_OFFSET_LOW: u32 = 0;
    const WIN_LOCK_OFFSET_HIGH: u32 = 0x7FFF_0000;
    const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;

    fn make_lock_overlapped() -> OVERLAPPED {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.Anonymous.Anonymous.Offset = WIN_LOCK_OFFSET_LOW;
        ov.Anonymous.Anonymous.OffsetHigh = WIN_LOCK_OFFSET_HIGH;
        ov
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn path_to_wide_null(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn utf16_z_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn open_win_device(path: &str, access: u32) -> std::io::Result<File> {
        let wide = to_wide_null(path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
    }

    pub(super) fn parse_windows_drive_letter(path: &str) -> Option<char> {
        let trimmed = path.trim();
        let rest = trimmed
            .strip_prefix(r"\\.\")
            .or_else(|| trimmed.strip_prefix(r"\\?\"))
            .unwrap_or(trimmed);
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            if bytes.len() == 2
                || (bytes.len() == 3 && (bytes[2] == b'\\' || bytes[2] == b'/'))
            {
                return Some((bytes[0] as char).to_ascii_uppercase());
            }
        }
        None
    }

    fn fnv1a_64(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    fn derive_windows_lock_id(target: &str) -> Result<(String, PathBuf), DiskSafetyError> {
        if let Some(disk_num) = parse_windows_physical_drive_number(target) {
            return Ok((format!("win_phys_{disk_num}"), PathBuf::from(target)));
        }

        let resolved = fs::canonicalize(target).unwrap_or_else(|_| PathBuf::from(target));
        let target_file = OpenOptions::new().read(true).open(&resolved).map_err(|source| {
            DiskSafetyError::TargetAccess {
                path: target.to_string(),
                source,
            }
        })?;

        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandle(target_file.as_raw_handle() as HANDLE, &mut info)
        };
        if ok != 0 {
            let file_idx =
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            return Ok((
                format!("win_file_{:08x}_{:016x}", info.dwVolumeSerialNumber, file_idx),
                resolved,
            ));
        }

        let norm = resolved.to_string_lossy().to_ascii_lowercase();
        let digest = fnv1a_64(norm.as_bytes());
        Ok((format!("win_path_{digest:016x}"), resolved))
    }

    impl Drop for TargetLockGuard {
        fn drop(&mut self) {
            let mut ov = make_lock_overlapped();
            let ok = unsafe {
                UnlockFileEx(self.file.as_raw_handle() as HANDLE, 0, 1, 0, &mut ov)
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                debug!(
                    lock_path = %self.lock_path.display(),
                    error = %err,
                    "释放 LockFileEx 锁返回错误"
                );
            } else {
                debug!(
                    lock_path = %self.lock_path.display(),
                    target = %self.target,
                    shared = self.shared,
                    "已释放目标设备安全锁"
                );
            }
        }
    }

    /// Acquires a Windows `LockFileEx` exclusive or shared lock on `$CACHE_DIR/.locks/<id>.lock`.
    pub fn acquire_target_lock(
        cache_dir: &Path,
        target: &str,
        read_only: bool,
        allow_shared_ro: bool,
    ) -> Result<TargetLockGuard, DiskSafetyError> {
        let (lock_id, resolved) = derive_windows_lock_id(target)?;

        let locks_dir = cache_dir.join(".locks");
        fs::create_dir_all(&locks_dir).map_err(|source| DiskSafetyError::LockIo {
            path: locks_dir.clone(),
            source,
        })?;

        let lock_path = locks_dir.join(format!("{lock_id}.lock"));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| DiskSafetyError::LockIo {
                path: lock_path.clone(),
                source,
            })?;

        let shared = read_only && allow_shared_ro;
        let flags = if shared {
            LOCKFILE_FAIL_IMMEDIATELY
        } else {
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
        };

        let mut ov = make_lock_overlapped();
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                flags,
                0,
                1,
                0,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            let code = err.raw_os_error().unwrap_or(0) as u32;
            if code == ERROR_LOCK_VIOLATION || code == ERROR_SHARING_VIOLATION {
                let holder = read_lock_holder_summary(&lock_path);
                return Err(DiskSafetyError::LockOccupied {
                    target: target.to_string(),
                    lock_path,
                    holder,
                });
            }
            return Err(DiskSafetyError::LockIo {
                path: lock_path,
                source: err,
            });
        }

        let pid = std::process::id();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mode_label = if shared { "shared_ro" } else { "exclusive" };
        let record = format!(
            "pid={pid}\ntarget={}\nmode={mode_label}\nacquired_at={ts}\n",
            resolved.display()
        );

        if !shared {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = file.write_all(record.as_bytes());
            let _ = file.flush();
        } else {
            let cur_len = file.metadata().map(|m| m.len()).unwrap_or(0);
            if cur_len == 0 {
                let _ = file.seek(SeekFrom::Start(0));
                let _ = file.write_all(record.as_bytes());
                let _ = file.flush();
            }
        }

        info!(
            lock_path = %lock_path.display(),
            target = %target,
            mode = mode_label,
            "已获取目标设备安全锁"
        );

        Ok(TargetLockGuard {
            file,
            lock_path,
            target: target.to_string(),
            shared,
            host_volume_locks: Vec::new(),
        })
    }

    fn query_volume_disk_numbers(volume_device: &str) -> Vec<u32> {
        let Ok(file) = open_win_device(volume_device, 0) else {
            return Vec::new();
        };
        let handle = file.as_raw_handle() as HANDLE;
        let mut out = Vec::new();

        // 1. Fast path: IOCTL_STORAGE_GET_DEVICE_NUMBER
        let mut dev_num: STORAGE_DEVICE_NUMBER = unsafe { std::mem::zeroed() };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                std::ptr::null(),
                0,
                (&mut dev_num as *mut STORAGE_DEVICE_NUMBER).cast(),
                std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            out.push(dev_num.DeviceNumber);
        }

        // 2. Multi-disk / dynamic volume path: IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS
        let mut buf = vec![0u8; 4096];
        let mut ext_returned: u32 = 0;
        let ext_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
                std::ptr::null(),
                0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut ext_returned,
                std::ptr::null_mut(),
            )
        };
        if ext_ok != 0
            && (ext_returned as usize) >= std::mem::size_of::<VOLUME_DISK_EXTENTS>()
        {
            let header = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<VOLUME_DISK_EXTENTS>()) };
            let count = header.NumberOfDiskExtents as usize;
            let extents_offset = std::mem::offset_of!(VOLUME_DISK_EXTENTS, Extents);
            let extents_ptr = unsafe { buf.as_ptr().add(extents_offset).cast::<DISK_EXTENT>() };
            let max_fit = (ext_returned as usize)
                .saturating_sub(extents_offset)
                / std::mem::size_of::<DISK_EXTENT>();
            for i in 0..count.min(max_fit) {
                let extent = unsafe { std::ptr::read_unaligned(extents_ptr.add(i)) };
                if !out.contains(&extent.DiskNumber) {
                    out.push(extent.DiskNumber);
                }
            }
        }

        out
    }

    fn get_system_drive_letter() -> Option<char> {
        let mut buf = [0u16; 260];
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len < 2 || len >= buf.len() {
            return None;
        }
        let dir = String::from_utf16_lossy(&buf[..len]);
        let bytes = dir.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            Some((bytes[0] as char).to_ascii_uppercase())
        } else {
            None
        }
    }

    fn get_system_disk_numbers() -> Vec<u32> {
        let Some(letter) = get_system_drive_letter() else {
            return Vec::new();
        };
        let vol = format!(r"\\.\{letter}:");
        query_volume_disk_numbers(&vol)
    }

    /// Checks whether `disk_path` refers to the Windows system physical drive or volume
    /// (determined dynamically via `GetSystemDirectoryW` + `IOCTL_STORAGE_GET_DEVICE_NUMBER`).
    pub fn is_host_system_disk(disk_path: &str) -> bool {
        let sys_letter = get_system_drive_letter();
        let sys_disks = get_system_disk_numbers();

        if let Some(n) = parse_windows_physical_drive_number(disk_path) {
            return sys_disks.contains(&n);
        }

        if let Some(ch) = parse_windows_drive_letter(disk_path) {
            if sys_letter == Some(ch) {
                return true;
            }
            let vol = format!(r"\\.\{ch}:");
            return query_volume_disk_numbers(&vol)
                .iter()
                .any(|n| sys_disks.contains(n));
        }

        false
    }

    fn is_windows_elevated() -> bool {
        let mut token: HANDLE = std::ptr::null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 || token.is_null() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len: u32 = 0;
        let info_ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        info_ok != 0 && elevation.TokenIsElevated != 0
    }

    fn query_volume_fs_info(letter: char) -> (String, bool) {
        let root = to_wide_null(&format!(r"{letter}:\"));
        let mut fs_name = [0u16; 64];
        let mut fs_flags: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut fs_flags,
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        };
        if ok == 0 {
            return ("UNKNOWN".to_string(), false);
        }
        let name = utf16_z_to_string(&fs_name);
        let fstype = if name.is_empty() {
            "UNKNOWN".to_string()
        } else {
            name
        };
        let is_ro = (fs_flags & FILE_READ_ONLY_VOLUME) != 0;
        (fstype, is_ro)
    }

    #[derive(Debug, Clone)]
    struct WinMountConflict {
        letter: char,
        source: String,
        mount_point: String,
        fstype: String,
        read_only: bool,
    }

    fn collect_windows_conflicts(
        target: &str,
        read_only: bool,
        allow_shared_ro: bool,
    ) -> Result<Vec<WinMountConflict>, DiskSafetyError> {
        let target_disks = if let Some(n) = parse_windows_physical_drive_number(target) {
            vec![n]
        } else if let Some(ch) = parse_windows_drive_letter(target) {
            query_volume_disk_numbers(&format!(r"\\.\{ch}:"))
        } else {
            // Regular image file: verify it exists / is accessible.
            fs::metadata(target).map_err(|source| DiskSafetyError::TargetAccess {
                path: target.to_string(),
                source,
            })?;
            return Ok(Vec::new());
        };

        if target_disks.is_empty() {
            return Ok(Vec::new());
        }

        let mask = unsafe { GetLogicalDrives() };
        let mut conflicts = Vec::new();
        for bit in 0..26u32 {
            if (mask & (1u32 << bit)) == 0 {
                continue;
            }
            let letter = (b'A' + bit as u8) as char;
            let vol_dev = format!(r"\\.\{letter}:");
            let vol_disks = query_volume_disk_numbers(&vol_dev);
            if !vol_disks.iter().any(|d| target_disks.contains(d)) {
                continue;
            }
            let (fstype, vol_ro) = query_volume_fs_info(letter);
            if read_only {
                // In read-only mode (native Rust RO or QEMU readonly=on + ephemeral overlay),
                // anymacfs never writes to the physical disk. Co-resident Windows partitions
                // (e.g. exFAT/NTFS E: alongside APFS partitions on the same USB SSD) can stay
                // mounted without forcing the user to dismount them.
                if parse_windows_physical_drive_number(target).is_some()
                    || (allow_shared_ro && vol_ro)
                {
                    debug!(
                        target,
                        volume = %vol_dev,
                        fstype = %fstype,
                        "只读模式放行宿主机同盘卷"
                    );
                    continue;
                }
            }
            conflicts.push(WinMountConflict {
                letter,
                source: vol_dev,
                mount_point: format!(r"{letter}:\"),
                fstype,
                read_only: vol_ro,
            });
        }
        Ok(conflicts)
    }

    pub fn inspect_host_mount_conflicts(
        target: &str,
        read_only: bool,
        allow_shared_ro: bool,
    ) -> Result<HostMountConflictReport, DiskSafetyError> {
        let conflicts = collect_windows_conflicts(target, read_only, allow_shared_ro)?;
        let items: Vec<HostMountConflictItem> = conflicts
            .iter()
            .map(|c| HostMountConflictItem {
                source: c.source.clone(),
                mount_point: c.mount_point.clone(),
                fstype: c.fstype.clone(),
                read_only: c.read_only,
            })
            .collect();

        if conflicts.is_empty() {
            return Ok(HostMountConflictReport {
                conflicts: items,
                can_auto_unmount: true,
                blocked_reason: None,
            });
        }

        let sys_letter = get_system_drive_letter();
        if is_host_system_disk(target)
            || conflicts.iter().any(|c| sys_letter == Some(c.letter))
        {
            let first = &conflicts[0];
            return Ok(HostMountConflictReport {
                conflicts: items,
                can_auto_unmount: false,
                blocked_reason: Some(format!(
                    "目标 {} 为 Windows 系统磁盘，拒绝自动卸载 {} (fstype={})",
                    target, first.mount_point, first.fstype
                )),
            });
        }

        if !is_windows_elevated() {
            return Ok(HostMountConflictReport {
                conflicts: items,
                can_auto_unmount: false,
                blocked_reason: Some(
                    "当前未以管理员权限运行，请以管理员身份启动或在磁盘管理中先脱机/弹出冲突卷后再挂载"
                        .to_string(),
                ),
            });
        }

        Ok(HostMountConflictReport {
            conflicts: items,
            can_auto_unmount: true,
            blocked_reason: None,
        })
    }

    pub fn check_host_mount_conflicts(
        target: &str,
        read_only: bool,
        allow_shared_ro: bool,
    ) -> Result<(), DiskSafetyError> {
        let conflicts = collect_windows_conflicts(target, read_only, allow_shared_ro)?;
        if let Some(first) = conflicts.first() {
            let mode_str = if first.read_only {
                "只读 (ro)"
            } else {
                "读写 (rw)"
            };
            let detail = format!(
                "目标 {} 的关联卷 ({}) 当前在 Windows 挂载为 {} ({}, fstype={})；请先弹出/脱机后再使用 anymacfs",
                target, first.source, first.mount_point, mode_str, first.fstype
            );
            return Err(DiskSafetyError::HostMountConflict {
                target: target.to_string(),
                mount_point: first.mount_point.clone(),
                detail,
            });
        }
        Ok(())
    }

    pub fn resolve_host_mount_conflicts(
        target: &str,
        read_only: bool,
        allow_shared_ro: bool,
    ) -> Result<Vec<AutoUnmountedHostMount>, DiskSafetyError> {
        let conflicts = collect_windows_conflicts(target, read_only, allow_shared_ro)?;
        if conflicts.is_empty() {
            return Ok(Vec::new());
        }

        let sys_letter = get_system_drive_letter();
        if is_host_system_disk(target)
            || conflicts.iter().any(|c| sys_letter == Some(c.letter))
        {
            let first = &conflicts[0];
            return Err(DiskSafetyError::HostMountConflict {
                target: target.to_string(),
                mount_point: first.mount_point.clone(),
                detail: format!(
                    "目标 {} 为 Windows 系统磁盘，拒绝自动卸载 {} (fstype={})",
                    target, first.mount_point, first.fstype
                ),
            });
        }

        if !is_windows_elevated() {
            return Err(DiskSafetyError::HostMountConflict {
                target: target.to_string(),
                mount_point: conflicts[0].mount_point.clone(),
                detail: format!(
                    "目标 {} 的关联卷 ({}) 挂载在 {}，当前未以管理员权限运行，无法自动脱机卸载",
                    target, conflicts[0].source, conflicts[0].mount_point
                ),
            });
        }

        let mut unmounted = Vec::with_capacity(conflicts.len());
        for c in conflicts {
            let mp_path = Path::new(&c.mount_point);
            let busy = detect_mount_busy_processes(mp_path);
            if !busy.is_empty() {
                let detail = format!(
                    "目标 {} 的关联卷 ({}) 挂载在 {}，正被以下程序占用，已暂停自动卸载: {}",
                    target,
                    c.source,
                    c.mount_point,
                    format_busy_procs_label(&busy)
                );
                return Err(DiskSafetyError::HostMountBusy {
                    target: target.to_string(),
                    device: c.source,
                    mount_point: c.mount_point,
                    detail,
                    busy_processes: busy,
                });
            }

            let vol_file = open_win_device(&c.source, GENERIC_READ | GENERIC_WRITE).map_err(
                |err| DiskSafetyError::HostMountConflict {
                    target: target.to_string(),
                    mount_point: c.mount_point.clone(),
                    detail: format!("打开冲突卷 {} 失败: {err}", c.source),
                },
            )?;
            let handle = vol_file.as_raw_handle() as HANDLE;
            let mut returned: u32 = 0;

            let lock_ok = unsafe {
                DeviceIoControl(
                    handle,
                    FSCTL_LOCK_VOLUME,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if lock_ok == 0 {
                let err = std::io::Error::last_os_error();
                let code = err.raw_os_error().unwrap_or(0) as u32;
                if matches!(
                    code,
                    ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION
                ) {
                    let busy_after = detect_mount_busy_processes(mp_path);
                    let detail = if busy_after.is_empty() {
                        format!(
                            "目标 {} 的关联卷 ({}) 正被占用，FSCTL_LOCK_VOLUME 失败 ({err})，请先关闭占用该卷的程序窗口",
                            target, c.mount_point
                        )
                    } else {
                        format!(
                            "目标 {} 的关联卷 ({}) 正被以下程序占用: {}",
                            target,
                            c.mount_point,
                            format_busy_procs_label(&busy_after)
                        )
                    };
                    return Err(DiskSafetyError::HostMountBusy {
                        target: target.to_string(),
                        device: c.source,
                        mount_point: c.mount_point,
                        detail,
                        busy_processes: busy_after,
                    });
                }
                return Err(DiskSafetyError::HostMountConflict {
                    target: target.to_string(),
                    mount_point: c.mount_point.clone(),
                    detail: format!("锁定冲突卷 {} 失败: {err}", c.source),
                });
            }

            let dismount_ok = unsafe {
                DeviceIoControl(
                    handle,
                    FSCTL_DISMOUNT_VOLUME,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };

            if dismount_ok == 0 {
                let err = std::io::Error::last_os_error();
                let _ = unsafe {
                    DeviceIoControl(
                        handle,
                        FSCTL_UNLOCK_VOLUME,
                        std::ptr::null(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        &mut returned,
                        std::ptr::null_mut(),
                    )
                };
                return Err(DiskSafetyError::HostMountConflict {
                    target: target.to_string(),
                    mount_point: c.mount_point.clone(),
                    detail: format!("脱机卸载冲突卷 {} 失败 (FSCTL_DISMOUNT_VOLUME): {err}", c.source),
                });
            }

            info!(
                target = %target,
                source = %c.source,
                mount_point = %c.mount_point,
                fstype = %c.fstype,
                "已通过 FSCTL_LOCK_VOLUME + FSCTL_DISMOUNT_VOLUME 安全脱机并持有卷锁（卸载后自动恢复）"
            );
            // Keep `vol_file` open and locked until the session unmounts; unlocking early allows
            // Explorer or disk polling (`GetVolumeInformationW`) to remount the volume while macOS
            // has the physical disk open read-write.
            let volume_lock = Some(std::sync::Arc::new(WindowsLockedVolume {
                source: c.source.clone(),
                file: vol_file,
            }));
            unmounted.push(AutoUnmountedHostMount {
                source: c.source,
                mount_point: c.mount_point,
                fstype: c.fstype,
                volume_lock,
            });
        }

        Ok(unmounted)
    }

    pub fn cleanup_stale_fuse_mount(mount_point: &Path) -> Result<(), DiskSafetyError> {
        let mp_str = mount_point.to_string_lossy();
        if let Some(letter) = parse_windows_drive_letter(&mp_str) {
            let mask = unsafe { GetLogicalDrives() };
            let bit = (letter as u8 - b'A') as u32;
            if (mask & (1u32 << bit)) != 0 {
                let root = format!(r"{letter}:\");
                if fs::read_dir(&root).is_ok() {
                    let (fstype, _) = query_volume_fs_info(letter);
                    return Err(DiskSafetyError::MountPointBusy {
                        mount_point: mount_point.to_path_buf(),
                        fstype,
                        mount_source: format!(r"\\.\{letter}:"),
                    });
                }
                warn!(
                    mount_point = %mount_point.display(),
                    "检测到疑似残留盘符，继续交由 WinFsp 校验"
                );
            }
            return Ok(());
        }

        match fs::symlink_metadata(mount_point) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(DiskSafetyError::MountPointNotDirectory(
                        mount_point.to_path_buf(),
                    ));
                }
                if fs::read_dir(mount_point).is_err() {
                    // Broken WinFsp directory reparse point: remove stale empty directory entry.
                    warn!(
                        mount_point = %mount_point.display(),
                        "检测到残留不可访问挂载目录，尝试清理"
                    );
                    let _ = fs::remove_dir(mount_point);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(DiskSafetyError::StaleFuseCleanup {
                    mount_point: mount_point.to_path_buf(),
                    reason: format!("探测挂载目录状态失败: {err}"),
                });
            }
        }

        fs::create_dir_all(mount_point).map_err(|reason| DiskSafetyError::StaleFuseCleanup {
            mount_point: mount_point.to_path_buf(),
            reason: format!("创建/确认挂载目录失败: {reason}"),
        })?;

        Ok(())
    }

    struct RmSessionGuard(u32);
    impl Drop for RmSessionGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RmEndSession(self.0);
            }
        }
    }

    /// Queries process executable basename via Win32 `QueryFullProcessImageNameW`.
    fn query_windows_process_name(pid: u32) -> Option<String> {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(
                dwDesiredAccess: u32,
                bInheritHandle: i32,
                dwProcessId: u32,
            ) -> HANDLE;
            fn QueryFullProcessImageNameW(
                hProcess: HANDLE,
                dwFlags: u32,
                lpExeName: *mut u16,
                lpdwSize: *mut u32,
            ) -> i32;
        }

        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        unsafe {
            let _ = CloseHandle(handle);
        }
        if ok == 0 || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let name = full.rsplit(['\\', '/']).next().unwrap_or(&full).trim();
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        }
    }

    /// Queries active WinFsp handles and Windows Restart Manager for processes holding files or
    /// directories under `mount_point`. Degrades gracefully to an empty list on any error.
    pub fn detect_mount_busy_processes(mount_point: &Path) -> Vec<BusyProcessInfo> {
        let self_pid = std::process::id();
        let mut seen = HashSet::new();
        let mut out = Vec::new();

        // 1. Primary source for WinFsp virtual mounts: active external PIDs tracked directly in
        //    our WinFsp dispatcher (`FspFileSystemOperationProcessIdF`). Restart Manager often
        //    does not track handles on user-mode WinFsp volumes or directory cwd locks.
        for pid in crate::winfsp::core::list_active_mount_pids(mount_point) {
            if pid == 0 || pid == self_pid || !seen.insert(pid) {
                continue;
            }
            let comm = query_windows_process_name(pid).unwrap_or_else(|| format!("pid-{pid}"));
            out.push(BusyProcessInfo {
                pid,
                comm,
                kind: "handle".to_string(),
            });
            if out.len() >= 16 {
                out.sort_by_key(|p| p.pid);
                return out;
            }
        }

        // 2. Supplement with Windows Restart Manager (covers standard NTFS/exFAT mounts).
        let mut session: u32 = 0;
        let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
        let rc = unsafe { RmStartSession(&mut session, 0, session_key.as_mut_ptr()) };
        if rc != ERROR_SUCCESS {
            out.sort_by_key(|p| p.pid);
            return out;
        }
        let _guard = RmSessionGuard(session);

        const WIN_RM_MAX_SCAN_ENTRIES: usize = 256;
        let wide_paths: Vec<Vec<u16>> =
            collect_busy_scan_paths(mount_point, WIN_RM_MAX_SCAN_ENTRIES)
                .into_iter()
                .map(|p| path_to_wide_null(&p))
                .collect();
        let ptrs: Vec<*const u16> = wide_paths.iter().map(|w| w.as_ptr()).collect();
        let reg_rc = unsafe {
            RmRegisterResources(
                session,
                ptrs.len() as u32,
                ptrs.as_ptr(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
            )
        };
        if reg_rc != ERROR_SUCCESS {
            out.sort_by_key(|p| p.pid);
            return out;
        }

        let mut needed: u32 = 0;
        let mut count: u32 = 0;
        let mut reboot_reasons: u32 = 0;
        let list_rc = unsafe {
            RmGetList(
                session,
                &mut needed,
                &mut count,
                std::ptr::null_mut(),
                &mut reboot_reasons,
            )
        };
        if list_rc != ERROR_MORE_DATA || needed == 0 {
            out.sort_by_key(|p| p.pid);
            return out;
        }

        let mut procs: Vec<RM_PROCESS_INFO> =
            vec![unsafe { std::mem::zeroed() }; needed as usize];
        count = needed;
        let list_rc2 = unsafe {
            RmGetList(
                session,
                &mut needed,
                &mut count,
                procs.as_mut_ptr(),
                &mut reboot_reasons,
            )
        };
        if list_rc2 != ERROR_SUCCESS {
            out.sort_by_key(|p| p.pid);
            return out;
        }

        for info in procs.iter().take(count as usize) {
            let pid = info.Process.dwProcessId;
            if pid == 0 || pid == self_pid || !seen.insert(pid) {
                continue;
            }
            let app = utf16_z_to_string(&info.strAppName).trim().to_string();
            let comm = if app.is_empty() {
                format!("pid-{pid}")
            } else {
                app
            };
            out.push(BusyProcessInfo {
                pid,
                comm,
                kind: "handle".to_string(),
            });
            if out.len() >= 16 {
                break;
            }
        }
        out.sort_by_key(|p| p.pid);
        out
    }
} // mod windows_impl

#[cfg(target_os = "windows")]
pub use windows_impl::{
    acquire_target_lock, check_host_mount_conflicts, cleanup_stale_fuse_mount,
    detect_mount_busy_processes, inspect_host_mount_conflicts, is_host_system_disk,
    resolve_host_mount_conflicts,
};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use super::linux_impl::*;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(".tmp").join(format!("anymacfs-test-lock-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn source_belongs_to_disk_matches_partitions_cleanly() {
        assert!(source_belongs_to_disk("/dev/nvme0n1p2", "/dev/nvme0n1"));
        assert!(source_belongs_to_disk("/dev/sda1", "/dev/sda"));
        assert!(source_belongs_to_disk("/dev/sdb", "/dev/sdb"));
        assert!(!source_belongs_to_disk("/dev/sda10", "/dev/sdb"));
        assert!(!source_belongs_to_disk("/dev/sdab", "/dev/sda"));
        assert!(!source_belongs_to_disk("/dev/nvme0n10p1", "/dev/nvme0n1"));
    }

    #[test]
    fn detect_mount_busy_processes_finds_child_holding_cwd() {
        let dir = make_temp_dir("busy_proc");
        let mut child = Command::new("sleep")
            .arg("15")
            .current_dir(&dir)
            .spawn()
            .expect("spawn sleep child");
        let child_pid = child.id();

        let busy = detect_mount_busy_processes(&dir);
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            busy.iter().any(|p| p.pid == child_pid && p.kind == "cwd"),
            "expected busy processes to include child pid {child_pid}, got {busy:?}"
        );
    }

    #[test]
    fn flock_exclusive_blocks_second_exclusive_and_shared() {
        let dir = make_temp_dir("flock_ex");
        let cache_dir = dir.join("cache");
        let img = dir.join("disk.img");
        fs::write(&img, vec![0u8; 4096]).unwrap();
        let target = img.to_string_lossy().to_string();

        let guard1 = acquire_target_lock(&cache_dir, &target, false, false).unwrap();
        assert!(!guard1.is_shared());
        assert!(guard1.lock_path().is_file());

        // Second exclusive lock MUST fail with LockOccupied
        let err = acquire_target_lock(&cache_dir, &target, false, false).unwrap_err();
        match err {
            DiskSafetyError::LockOccupied { holder, .. } => {
                assert!(holder.contains("PID="));
            }
            other => panic!("expected LockOccupied, got {other:?}"),
        }

        // Shared RO lock MUST also fail while exclusive lock is held
        let err_sh = acquire_target_lock(&cache_dir, &target, true, true).unwrap_err();
        assert!(matches!(err_sh, DiskSafetyError::LockOccupied { .. }));

        // Dropping guard releases lock, allowing subsequent lock
        drop(guard1);
        let guard2 = acquire_target_lock(&cache_dir, &target, false, false).unwrap();
        drop(guard2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flock_shared_ro_allows_multiple_readers_but_blocks_exclusive() {
        let dir = make_temp_dir("flock_sh");
        let cache_dir = dir.join("cache");
        let img = dir.join("disk.img");
        fs::write(&img, vec![0u8; 4096]).unwrap();
        let target = img.to_string_lossy().to_string();

        // read_only=true, allow_shared_ro=false MUST still take exclusive lock
        let ex_only = acquire_target_lock(&cache_dir, &target, true, false).unwrap();
        assert!(!ex_only.is_shared());
        assert!(matches!(
            acquire_target_lock(&cache_dir, &target, true, true),
            Err(DiskSafetyError::LockOccupied { .. })
        ));
        drop(ex_only);

        // read_only=true, allow_shared_ro=true takes LOCK_SH
        let sh1 = acquire_target_lock(&cache_dir, &target, true, true).unwrap();
        assert!(sh1.is_shared());
        let sh2 = acquire_target_lock(&cache_dir, &target, true, true).unwrap();
        assert!(sh2.is_shared());

        // Exclusive writer MUST fail while shared readers exist
        let err_ex = acquire_target_lock(&cache_dir, &target, false, false).unwrap_err();
        assert!(matches!(err_ex, DiskSafetyError::LockOccupied { .. }));

        drop(sh1);
        drop(sh2);
        let _guard = acquire_target_lock(&cache_dir, &target, false, false).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mountinfo_and_mounts_detect_block_partition_and_respect_shared_ro() {
        let dir = make_temp_dir("mountinfo_blk");
        let sys_block = dir.join("sys_block");
        fs::create_dir_all(sys_block.join("sdb/sdb1")).unwrap();
        fs::write(sys_block.join("sdb/dev"), "8:16\n").unwrap();
        fs::write(sys_block.join("sdb/sdb1/partition"), "1\n").unwrap();
        fs::write(sys_block.join("sdb/sdb1/dev"), "8:17\n").unwrap();

        let watch = build_target_watch_set(
            "/dev/sdb",
            Path::new("/dev/sdb"),
            true,
            None,
            None,
            &sys_block,
        );

        let mountinfo_rw = "120 29 8:17 / /mnt/usb rw,relatime shared:50 - apfs /dev/sdb1 rw\n";
        let mounts_rw = "/dev/sdb1 /mnt/usb apfs rw,relatime 0 0\n";

        // Default RW mount -> conflict
        assert!(matches!(
            check_host_mount_conflicts_with_inputs(
                "/dev/sdb",
                &watch,
                mountinfo_rw,
                mounts_rw,
                false,
                false,
            ),
            Err(DiskSafetyError::HostMountConflict { .. })
        ));

        // Even with allow_shared_ro=true, host is RW -> MUST reject
        assert!(matches!(
            check_host_mount_conflicts_with_inputs(
                "/dev/sdb",
                &watch,
                mountinfo_rw,
                mounts_rw,
                true,
                true,
            ),
            Err(DiskSafetyError::HostMountConflict { .. })
        ));

        // Host mounted RO: default RO without allow_shared_ro -> reject; with allow_shared_ro -> allow
        let mountinfo_ro = "120 29 8:17 / /mnt/usb ro,relatime shared:50 - hfsplus /dev/sdb1 ro\n";
        let mounts_ro = "/dev/sdb1 /mnt/usb hfsplus ro,relatime 0 0\n";
        assert!(matches!(
            check_host_mount_conflicts_with_inputs(
                "/dev/sdb",
                &watch,
                mountinfo_ro,
                mounts_ro,
                true,
                false,
            ),
            Err(DiskSafetyError::HostMountConflict { .. })
        ));
        assert!(check_host_mount_conflicts_with_inputs(
            "/dev/sdb",
            &watch,
            mountinfo_ro,
            mounts_ro,
            true,
            true,
        )
        .is_ok());

        // Partition naming check: sdb10 is child of sdb, but sdb1 is NOT child of sda, nvme0n1p1 is child of nvme0n1
        assert!(is_child_partition_name("sdb10", "sdb"));
        assert!(!is_child_partition_name("sdb1", "sda"));
        assert!(is_child_partition_name("nvme0n1p2", "nvme0n1"));
        assert!(!is_child_partition_name("nvme0n10", "nvme0n1"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loop_backing_file_conflict_detection_catches_mounted_image() {
        let dir = make_temp_dir("loop_backing");
        let sys_block = dir.join("sys_block");
        let img = dir.join("apfs_plain.img");
        fs::write(&img, vec![0u8; 4096]).unwrap();
        let img_canon = fs::canonicalize(&img).unwrap();
        let meta = fs::metadata(&img_canon).unwrap();

        fs::create_dir_all(sys_block.join("loop3/loop")).unwrap();
        fs::create_dir_all(sys_block.join("loop3/loop3p1")).unwrap();
        fs::write(sys_block.join("loop3/dev"), "7:3\n").unwrap();
        fs::write(
            sys_block.join("loop3/loop/backing_file"),
            format!("{}\n", img_canon.display()),
        )
        .unwrap();
        fs::write(sys_block.join("loop3/loop3p1/partition"), "1\n").unwrap();
        fs::write(sys_block.join("loop3/loop3p1/dev"), "259:4\n").unwrap();

        let watch = build_target_watch_set(
            &img.to_string_lossy(),
            &img_canon,
            false,
            None,
            Some((meta.dev(), meta.ino())),
            &sys_block,
        );
        assert!(watch.dev_names.contains("loop3"));
        assert!(watch.dev_names.contains("loop3p1"));
        assert!(watch.dev_maj_min.contains(&(259, 4)));

        let mountinfo = "155 29 259:4 / /mnt/loop\\040test rw,relatime - hfsplus /dev/loop3p1 rw\n";
        let err = check_host_mount_conflicts_with_inputs(
            &img.to_string_lossy(),
            &watch,
            mountinfo,
            "",
            false,
            false,
        )
        .unwrap_err();
        match err {
            DiskSafetyError::HostMountConflict { mount_point, .. } => {
                assert_eq!(mount_point, "/mnt/loop test");
            }
            other => panic!("expected HostMountConflict, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_fuse_mount_classification_distinguishes_enotconn_and_live_mounts() {
        let mp = Path::new("/mnt/apfs");

        // 1. ENOTCONN on lstat -> NeedsStaleCleanup
        let act_enotconn = classify_mount_point_state(
            mp,
            "142 29 0:55 / /mnt/apfs rw - fuse.anymacfs anymacfs rw\n",
            Err(libc::ENOTCONN),
            Err(libc::ENOTCONN),
        )
        .unwrap();
        assert_eq!(act_enotconn, MountPointAction::NeedsStaleCleanup);

        // 2. Live FUSE mount (lstat & statfs succeed) -> Busy (refuse overwrite)
        let act_live_fuse = classify_mount_point_state(
            mp,
            "142 29 0:55 / /mnt/apfs rw - fuse.anymacfs anymacfs rw\n",
            Ok(libc::S_IFDIR | 0o755),
            Ok(()),
        )
        .unwrap();
        assert!(matches!(act_live_fuse, MountPointAction::Busy { .. }));

        // 3. Live non-FUSE mount (ext4) -> Busy (refuse overwrite)
        let act_ext4 = classify_mount_point_state(
            mp,
            "143 29 8:17 / /mnt/apfs rw - ext4 /dev/sdb1 rw\n",
            Ok(libc::S_IFDIR | 0o755),
            Ok(()),
        )
        .unwrap();
        assert!(matches!(act_ext4, MountPointAction::Busy { .. }));

        // 4. Clean empty directory -> Clean
        let act_clean = classify_mount_point_state(
            mp,
            "29 24 0:26 / /proc rw - proc proc rw\n",
            Ok(libc::S_IFDIR | 0o755),
            Ok(()),
        )
        .unwrap();
        assert_eq!(act_clean, MountPointAction::Clean);

        // 5. Docker rshared bind mounts (btrfs subvol subdir & ext4 subdir) -> Clean
        let docker_btrfs_bind = "919 906 0:35 /@home/xxnuo/projects/anymacfs/.tmp/e2e-mnt /mnt/apfs rw,noatime shared:111 - btrfs /dev/nvme0n1p2 rw,compress=zstd:3,ssd,discard=async,nospace_cache,subvolid=395,subvol=/@home\n";
        assert_eq!(
            classify_mount_point_state(
                mp,
                docker_btrfs_bind,
                Ok(libc::S_IFDIR | 0o755),
                Ok(()),
            )
            .unwrap(),
            MountPointAction::Clean
        );

        let docker_ext4_bind = "921 906 8:2 /home/user/e2e-mnt /mnt/apfs rw,relatime shared:12 - ext4 /dev/sda2 rw\n";
        assert_eq!(
            classify_mount_point_state(
                mp,
                docker_ext4_bind,
                Ok(libc::S_IFDIR | 0o755),
                Ok(()),
            )
            .unwrap(),
            MountPointAction::Clean
        );

        // 6. Direct btrfs subvolume root mount (subvol == root) -> Busy
        let btrfs_subvol_root = "920 906 0:35 /@data /mnt/apfs rw,noatime - btrfs /dev/nvme0n1p2 rw,subvol=/@data\n";
        assert!(matches!(
            classify_mount_point_state(
                mp,
                btrfs_subvol_root,
                Ok(libc::S_IFDIR | 0o755),
                Ok(()),
            )
            .unwrap(),
            MountPointAction::Busy { .. }
        ));

        // 7. Docker bind mount with live FUSE stacked on top -> Busy
        let bind_plus_live_fuse = format!(
            "{docker_btrfs_bind}950 919 0:55 / /mnt/apfs rw,nosuid,nodev - fuse.anymacfs anymacfs rw\n"
        );
        assert!(matches!(
            classify_mount_point_state(
                mp,
                &bind_plus_live_fuse,
                Ok(libc::S_IFDIR | 0o755),
                Ok(()),
            )
            .unwrap(),
            MountPointAction::Busy { .. }
        ));

        // 8. Docker bind mount with dead FUSE (ENOTCONN) stacked on top -> NeedsStaleCleanup
        assert_eq!(
            classify_mount_point_state(
                mp,
                &bind_plus_live_fuse,
                Err(libc::ENOTCONN),
                Err(libc::ENOTCONN),
            )
            .unwrap(),
            MountPointAction::NeedsStaleCleanup
        );

        // 9. Real directory cleanup_stale_fuse_mount creates directory cleanly
        let dir = make_temp_dir("stale_real");
        let new_mp = dir.join("mnt_apfs");
        cleanup_stale_fuse_mount(&new_mp).unwrap();
        assert!(new_mp.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flock_and_conflict_checks_handle_spaces_special_chars_and_symlinks() {
        let dir = make_temp_dir("symlink_special");
        let cache_dir = dir.join("cache dir & [special]");
        let sub = dir.join("nested (space) & $dir");
        fs::create_dir_all(&sub).unwrap();

        let real_img = sub.join("my apfs 'image' [v1] #1.img");
        fs::write(&real_img, vec![0u8; 4096]).unwrap();

        let real_canon = fs::canonicalize(&real_img).unwrap();
        let symlink_img = dir.join("link to disk @1.img");
        std::os::unix::fs::symlink(&real_canon, &symlink_img).unwrap();

        // Locking via symlink must block locking via real path (and vice versa)
        let g1 = acquire_target_lock(
            &cache_dir,
            symlink_img.to_string_lossy().as_ref(),
            false,
            false,
        )
        .unwrap();
        let err = acquire_target_lock(
            &cache_dir,
            real_img.to_string_lossy().as_ref(),
            false,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, DiskSafetyError::LockOccupied { .. }));
        drop(g1);

        let g2 = acquire_target_lock(
            &cache_dir,
            real_img.to_string_lossy().as_ref(),
            false,
            false,
        )
        .unwrap();
        let err2 = acquire_target_lock(
            &cache_dir,
            symlink_img.to_string_lossy().as_ref(),
            false,
            false,
        )
        .unwrap_err();
        assert!(matches!(err2, DiskSafetyError::LockOccupied { .. }));
        drop(g2);

        // Host loop backing_file conflict check via symlink & spaces
        let sys_block = dir.join("sys_block");
        fs::create_dir_all(sys_block.join("loop9/loop")).unwrap();
        fs::write(sys_block.join("loop9/dev"), "7:9\n").unwrap();
        fs::write(
            sys_block.join("loop9/loop/backing_file"),
            format!("{}\n", symlink_img.display()),
        )
        .unwrap();

        let meta = fs::metadata(&real_canon).unwrap();
        let watch = build_target_watch_set(
            &real_img.to_string_lossy(),
            &real_canon,
            false,
            None,
            Some((meta.dev(), meta.ino())),
            &sys_block,
        );
        assert!(watch.dev_names.contains("loop9"));

        let mountinfo = "190 29 7:9 / /mnt/special\\040mp rw,relatime - apfs /dev/loop9 rw\n";
        let conflict = check_host_mount_conflicts_with_inputs(
            &real_img.to_string_lossy(),
            &watch,
            mountinfo,
            "",
            false,
            false,
        )
        .unwrap_err();
        assert!(matches!(conflict, DiskSafetyError::HostMountConflict { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_cleanup_sequence_runs_umount2_fusermount3_fusermount_umount() {
        use std::cell::RefCell;
        use std::os::unix::process::ExitStatusExt;

        let mp = Path::new(".tmp/test-stale-seq");
        let steps = RefCell::new(Vec::<String>::new());
        let mut stale_checks = 0usize;

        let res = perform_stale_cleanup_sequence_with(
            mp,
            || {
                steps.borrow_mut().push("umount2(MNT_DETACH)".to_string());
                Err(std::io::Error::from_raw_os_error(libc::EPERM))
            },
            |bin, arg, _| {
                steps.borrow_mut().push(format!("{bin} {arg}"));
                if bin == "umount" {
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                } else if bin == "fusermount3" {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "missing",
                    ))
                } else {
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(1 << 8),
                        stdout: Vec::new(),
                        stderr: b"not permitted".to_vec(),
                    })
                }
            },
            || {
                stale_checks += 1;
                // Clear only after umount -l runs (steps has 4 entries).
                steps.borrow().len() < 4
            },
        );

        assert!(res.is_ok());
        assert_eq!(
            *steps.borrow(),
            vec![
                "umount2(MNT_DETACH)",
                "fusermount3 -uz",
                "fusermount -uz",
                "umount -l",
            ]
        );
        assert!(stale_checks >= 2);
    }

    fn mk_conflict_entry(source: &str, mp: &str, fstype: &str, is_ro: bool) -> MountEntry {
        MountEntry {
            maj_min: None,
            root: "/".to_string(),
            mount_point: mp.to_string(),
            fstype: fstype.to_string(),
            source: source.to_string(),
            is_ro,
            subvol: None,
        }
    }

    #[test]
    fn resolve_host_mount_conflicts_unmounts_exfat_media_as_root() {
        let mut calls = Vec::new();
        let conflicts = vec![mk_conflict_entry(
            "/dev/sdb2",
            "/run/media/xxnuo/UNIXNU_XFER",
            "exfat",
            false,
        )];
        let res = resolve_host_mount_conflicts_with(
            "/dev/sdb",
            conflicts,
            false,
            0,
            false,
            false,
            |_| Vec::new(),
            |src, mp| {
                calls.push((src.to_string(), mp.to_string()));
                UnmountAttempt::Ok
            },
        )
        .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].source, "/dev/sdb2");
        assert_eq!(res[0].mount_point, "/run/media/xxnuo/UNIXNU_XFER");
        assert_eq!(
            calls,
            vec![(
                "/dev/sdb2".to_string(),
                "/run/media/xxnuo/UNIXNU_XFER".to_string()
            )]
        );
    }

    #[test]
    fn resolve_host_mount_conflicts_refuses_system_mountpoints_even_as_root() {
        let mut called = false;
        let err = resolve_host_mount_conflicts_with(
            "/dev/sda",
            vec![mk_conflict_entry("/dev/sda1", "/home", "btrfs", false)],
            false,
            0,
            false,
            false,
            |_| Vec::new(),
            |_, _| {
                called = true;
                UnmountAttempt::Ok
            },
        )
        .unwrap_err();
        assert!(!called);
        assert!(matches!(err, DiskSafetyError::HostMountConflict { .. }));

        let mut called2 = false;
        let err2 = resolve_host_mount_conflicts_with(
            "/dev/nvme0n1",
            vec![mk_conflict_entry(
                "/dev/nvme0n1p1",
                "/run/media/xxnuo/test",
                "vfat",
                false,
            )],
            true,
            0,
            false,
            false,
            |_| Vec::new(),
            |_, _| {
                called2 = true;
                UnmountAttempt::Ok
            },
        )
        .unwrap_err();
        assert!(!called2);
        assert!(matches!(err2, DiskSafetyError::HostMountConflict { .. }));
    }

    #[test]
    fn resolve_host_mount_conflicts_returns_busy_without_unmounting_when_occupied() {
        let mut called = false;
        let err = resolve_host_mount_conflicts_with(
            "/dev/sdb",
            vec![mk_conflict_entry(
                "/dev/sdb2",
                "/run/media/xxnuo/UNIXNU_XFER",
                "exfat",
                false,
            )],
            false,
            0,
            false,
            false,
            |_| {
                vec![BusyProcessInfo {
                    pid: 4242,
                    comm: "thunar".to_string(),
                    kind: "cwd".to_string(),
                }]
            },
            |_, _| {
                called = true;
                UnmountAttempt::Ok
            },
        )
        .unwrap_err();
        assert!(!called);
        match err {
            DiskSafetyError::HostMountBusy { busy_processes, .. } => {
                assert_eq!(busy_processes.len(), 1);
                assert_eq!(busy_processes[0].pid, 4242);
            }
            other => panic!("expected HostMountBusy, got {other:?}"),
        }
    }

    #[test]
    fn resolve_host_mount_conflicts_refuses_when_non_root() {
        let mut called = false;
        let err = resolve_host_mount_conflicts_with(
            "/dev/sdb",
            vec![mk_conflict_entry(
                "/dev/sdb2",
                "/run/media/xxnuo/UNIXNU_XFER",
                "exfat",
                false,
            )],
            false,
            1000,
            false,
            false,
            |_| Vec::new(),
            |_, _| {
                called = true;
                UnmountAttempt::Ok
            },
        )
        .unwrap_err();
        assert!(!called);
        assert!(matches!(err, DiskSafetyError::HostMountConflict { .. }));
    }

    #[test]
    fn inspect_host_mount_conflicts_reports_eligibility_without_unmounting() {
        let empty = inspect_host_mount_conflicts_with("/dev/sdb", &[], false, 1000);
        assert!(empty.conflicts.is_empty());
        assert!(empty.can_auto_unmount);
        assert!(empty.blocked_reason.is_none());

        let media = vec![mk_conflict_entry(
            "/dev/sdb2",
            "/run/media/xxnuo/UNIXNU_XFER",
            "exfat",
            false,
        )];
        let root_ok = inspect_host_mount_conflicts_with("/dev/sdb", &media, false, 0);
        assert_eq!(root_ok.conflicts.len(), 1);
        assert_eq!(root_ok.conflicts[0].source, "/dev/sdb2");
        assert!(!root_ok.conflicts[0].read_only);
        assert!(root_ok.can_auto_unmount);
        assert!(root_ok.blocked_reason.is_none());

        let non_root = inspect_host_mount_conflicts_with("/dev/sdb", &media, false, 1000);
        assert!(!non_root.can_auto_unmount);
        assert!(non_root.blocked_reason.is_some());

        let sys_disk = inspect_host_mount_conflicts_with("/dev/nvme0n1", &media, true, 0);
        assert!(!sys_disk.can_auto_unmount);
        assert!(sys_disk.blocked_reason.is_some());

        let home = vec![mk_conflict_entry("/dev/sda1", "/home", "btrfs", false)];
        let protected = inspect_host_mount_conflicts_with("/dev/sda", &home, false, 0);
        assert!(!protected.can_auto_unmount);
        assert!(protected.blocked_reason.is_some());
    }
}
