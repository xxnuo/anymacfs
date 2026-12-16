#[allow(dead_code)]
pub mod lock;
#[allow(dead_code)]
pub mod scan;

#[allow(unused_imports)]
pub use lock::{
    acquire_target_lock, check_host_mount_conflicts, cleanup_stale_fuse_mount, DiskSafetyError,
    TargetLockGuard,
};
#[allow(unused_imports)]
pub use scan::{
    format_disk_table, inspect_disk_path, list_disks, ApfsContainerProbe, AppleFsKind,
    DiscoveredDisk, DiscoveredPartition, DiskKind, HfsProbe, PartitionTableKind,
    APFS_CONTAINER_TYPE_GUID, CORESTORAGE_TYPE_GUID, EFI_SYSTEM_TYPE_GUID, HFS_PLUS_TYPE_GUID,
};
