use std::path::Path;

#[allow(dead_code)]
pub mod format;
pub mod health;
#[allow(dead_code)]
pub mod lock;
#[allow(dead_code)]
pub mod scan;

#[allow(unused_imports)]
pub use format::{
    probe_image_format, probe_image_format_from_file, DetectedImageFormat, ImageFormat,
};
#[allow(unused_imports)]
pub use health::{
    evaluate_health_status, parse_nvme_health_log_page_512, parse_smartctl_json,
    query_disk_health, DiskHealthInfo, NvmeHealthParsed,
};

#[allow(unused_imports)]
pub use lock::{
    acquire_target_lock, check_host_mount_conflicts, cleanup_stale_fuse_mount,
    detect_mount_busy_processes, inspect_host_mount_conflicts, is_host_system_disk,
    resolve_host_mount_conflicts, AutoUnmountedHostMount, BusyProcessInfo, DiskSafetyError,
    HostMountConflictItem, HostMountConflictReport, TargetLockGuard,
};
#[allow(unused_imports)]
pub use scan::{
    format_disk_table, inspect_disk_path, list_disks, ApfsContainerProbe, AppleFsKind,
    DiscoveredDisk, DiscoveredPartition, DiskKind, HfsProbe, PartitionTableKind,
    APFS_CONTAINER_TYPE_GUID, CORESTORAGE_TYPE_GUID, EFI_SYSTEM_TYPE_GUID, HFS_PLUS_TYPE_GUID,
};

/// Best-effort sets `FS_NOCOW_FL` (`0x0080_0000`, `chattr +C`) on `path` via
/// `FS_IOC_GETFLAGS`/`FS_IOC_SETFLAGS`. Silently ignored on non-btrfs filesystems.
pub fn try_set_nocow(path: &Path) {
    anymacfs_dmg::try_set_nocow(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn try_set_nocow_is_safe_best_effort_on_dirs_files_and_missing_paths() {
        let dir = PathBuf::from(".tmp").join(format!("anymacfs-test-nocow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        try_set_nocow(&dir);

        let file = dir.join("probe.bin");
        fs::write(&file, b"").unwrap();
        try_set_nocow(&file);

        // Missing path must be a silent no-op.
        try_set_nocow(&dir.join("does-not-exist"));

        let _ = fs::remove_dir_all(&dir);
    }
}
