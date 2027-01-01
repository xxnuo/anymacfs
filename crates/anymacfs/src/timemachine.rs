// SPDX-License-Identifier: Apache-2.0

//! Time Machine backup detection, snapshot name parsing, and HFS+ `Backups.backupdb` scanning.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anymacfs_proto::control::ApfsSnapshotInfo;
use serde::{Deserialize, Serialize};

const TM_APFS_PREFIX: &str = "com.apple.TimeMachine.";
const TM_APFS_BACKUP_SUFFIX: &str = ".backup";
const TM_APFS_LOCAL_SUFFIX: &str = ".local";

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct TimeMachineBackupEntry {
    pub id: String,
    pub kind: String,
    pub timestamp_iso: String,
    pub date_group: String,
    pub time_label: String,
    pub machine_name: Option<String>,
    pub snapshot_name: Option<String>,
    pub browse_path: Option<String>,
    pub dev: Option<String>,
    pub xid: Option<u64>,
    pub uuid: Option<String>,
    pub purgeable: Option<bool>,
    pub is_latest: bool,
    pub active: bool,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct TimeMachineTimelineResponse {
    pub ok: bool,
    pub mount_id: String,
    pub volume_name: Option<String>,
    pub is_time_machine_volume: bool,
    pub format: String,
    pub active_snapshot: Option<String>,
    pub machine_names: Vec<String>,
    pub total_count: usize,
    pub earliest_iso: Option<String>,
    pub latest_iso: Option<String>,
    pub entries: Vec<TimeMachineBackupEntry>,
}

fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parses a `YYYY-MM-DD-HHMMSS` Time Machine timestamp into `(date_group, time_label, timestamp_iso)`.
pub fn parse_tm_timestamp(ts: &str) -> Option<(String, String, String)> {
    let bytes = ts.as_bytes();
    if bytes.len() != 17 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'-' {
        return None;
    }
    let is_ascii_digits = |slice: &[u8]| slice.iter().all(|b| b.is_ascii_digit());
    if !is_ascii_digits(&bytes[0..4])
        || !is_ascii_digits(&bytes[5..7])
        || !is_ascii_digits(&bytes[8..10])
        || !is_ascii_digits(&bytes[11..17])
    {
        return None;
    }

    let year: u32 = ts[0..4].parse().ok()?;
    let month: u32 = ts[5..7].parse().ok()?;
    let day: u32 = ts[8..10].parse().ok()?;
    let hour: u32 = ts[11..13].parse().ok()?;
    let minute: u32 = ts[13..15].parse().ok()?;
    let second: u32 = ts[15..17].parse().ok()?;

    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let date_group = format!("{year:04}-{month:02}-{day:02}");
    let time_label = format!("{hour:02}:{minute:02}:{second:02}");
    let timestamp_iso = format!("{date_group}T{time_label}");
    Some((date_group, time_label, timestamp_iso))
}

/// Strictly parses an APFS Time Machine snapshot name:
/// - `com.apple.TimeMachine.YYYY-MM-DD-HHMMSS.backup` -> `"apfs_backup"`
/// - `com.apple.TimeMachine.YYYY-MM-DD-HHMMSS.local` -> `"apfs_local"`
pub fn parse_tm_apfs_snapshot_name(
    name: &str,
) -> Option<(String, String, String, &'static str)> {
    let rest = name.strip_prefix(TM_APFS_PREFIX)?;
    let (ts_part, kind) = if let Some(ts) = rest.strip_suffix(TM_APFS_BACKUP_SUFFIX) {
        (ts, "apfs_backup")
    } else if let Some(ts) = rest.strip_suffix(TM_APFS_LOCAL_SUFFIX) {
        (ts, "apfs_local")
    } else {
        return None;
    };
    let (date_group, time_label, timestamp_iso) = parse_tm_timestamp(ts_part)?;
    Some((date_group, time_label, timestamp_iso, kind))
}

/// Case-insensitively checks whether an APFS volume role represents a Time Machine Backup volume.
pub fn is_backup_volume_role(role: Option<&str>) -> bool {
    role.is_some_and(|r| r.trim().eq_ignore_ascii_case("backup"))
}

fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

fn safe_absolute_path_string(path: &Path) -> String {
    let abs: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(canon) = std::fs::canonicalize(path) {
        canon
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let raw = abs.to_string_lossy();
    if cfg!(target_os = "windows") {
        strip_windows_verbatim_prefix(&raw)
    } else {
        raw.into_owned()
    }
}

fn resolve_hfs_latest_target(machine_dir: &Path) -> Option<String> {
    let link_target = std::fs::read_link(machine_dir.join("Latest")).ok()?;
    link_target
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Scans `<mount_root>/Backups.backupdb/<MachineName>/<YYYY-MM-DD-HHMMSS>` and returns
/// `(machine_names, entries)` with `entries` sorted in descending chronological order.
pub fn scan_hfs_backups_backupdb(mount_root: &Path) -> (Vec<String>, Vec<TimeMachineBackupEntry>) {
    let backupdb_dir = mount_root.join("Backups.backupdb");
    let Ok(backupdb_meta) = std::fs::symlink_metadata(&backupdb_dir) else {
        return (Vec::new(), Vec::new());
    };
    if !backupdb_meta.is_dir() {
        return (Vec::new(), Vec::new());
    }

    let Ok(machines_iter) = std::fs::read_dir(&backupdb_dir) else {
        return (Vec::new(), Vec::new());
    };

    let mut machine_names_set = BTreeSet::new();
    let mut entries = Vec::new();

    for machine_entry in machines_iter.flatten() {
        let Ok(file_type) = machine_entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let machine_name = machine_entry.file_name().to_string_lossy().into_owned();
        if machine_name.is_empty()
            || machine_name.starts_with('.')
            || machine_name == ".."
            || machine_name.contains('/')
            || machine_name.contains('\\')
            || machine_name.to_ascii_lowercase().ends_with(".inprogress")
        {
            continue;
        }

        let machine_dir = machine_entry.path();
        let latest_ts = resolve_hfs_latest_target(&machine_dir);
        let Ok(backups_iter) = std::fs::read_dir(&machine_dir) else {
            continue;
        };

        let mut machine_has_entries = false;
        for ts_entry in backups_iter.flatten() {
            let Ok(ts_ft) = ts_entry.file_type() else {
                continue;
            };
            if !ts_ft.is_dir() || ts_ft.is_symlink() {
                continue;
            }
            let ts_name = ts_entry.file_name().to_string_lossy().into_owned();
            if ts_name.is_empty()
                || ts_name.starts_with('.')
                || ts_name.eq_ignore_ascii_case("latest")
                || ts_name.to_ascii_lowercase().ends_with(".inprogress")
            {
                continue;
            }
            let Some((date_group, time_label, timestamp_iso)) = parse_tm_timestamp(&ts_name) else {
                continue;
            };
            let browse_path = safe_absolute_path_string(&ts_entry.path());
            let is_latest = latest_ts.as_deref() == Some(ts_name.as_str());
            entries.push(TimeMachineBackupEntry {
                id: format!("{machine_name}/{ts_name}"),
                kind: "hfs_backupdb".to_string(),
                timestamp_iso,
                date_group,
                time_label,
                machine_name: Some(machine_name.clone()),
                snapshot_name: None,
                browse_path: Some(browse_path),
                dev: None,
                xid: None,
                uuid: None,
                purgeable: None,
                is_latest,
                active: false,
            });
            machine_has_entries = true;
        }

        if machine_has_entries {
            machine_names_set.insert(machine_name);
        }
    }

    entries.sort_by(|a, b| {
        b.timestamp_iso
            .cmp(&a.timestamp_iso)
            .then_with(|| b.id.cmp(&a.id))
    });

    let machine_names: Vec<String> = machine_names_set.into_iter().collect();
    (machine_names, entries)
}

/// Builds a `TimeMachineTimelineResponse` from APFS snapshots and volume metadata.
pub fn build_apfs_timeline(
    mount_id: String,
    volume_name: Option<String>,
    volume_role: Option<&str>,
    dev: &str,
    active_snapshot: Option<String>,
    volume_mount_point: Option<&Path>,
    snapshots: &[ApfsSnapshotInfo],
) -> TimeMachineTimelineResponse {
    let mut entries = Vec::new();
    for snap in snapshots {
        let Some((date_group, time_label, timestamp_iso, kind)) =
            parse_tm_apfs_snapshot_name(&snap.name)
        else {
            continue;
        };
        let active = active_snapshot
            .as_deref()
            .is_some_and(|cur| cur == snap.name);
        let browse_path = if active {
            volume_mount_point.map(safe_absolute_path_string)
        } else {
            None
        };
        let uuid = (!snap.uuid.trim().is_empty()).then(|| snap.uuid.clone());
        entries.push(TimeMachineBackupEntry {
            id: snap.name.clone(),
            kind: kind.to_string(),
            timestamp_iso,
            date_group,
            time_label,
            machine_name: None,
            snapshot_name: Some(snap.name.clone()),
            browse_path,
            dev: (!dev.trim().is_empty()).then(|| dev.trim().to_string()),
            xid: snap.xid,
            uuid,
            purgeable: snap.purgeable,
            is_latest: false,
            active,
        });
    }

    entries.sort_by(|a, b| {
        b.timestamp_iso
            .cmp(&a.timestamp_iso)
            .then_with(|| b.xid.cmp(&a.xid))
            .then_with(|| b.id.cmp(&a.id))
    });
    if let Some(first) = entries.first_mut() {
        first.is_latest = true;
    }

    let active_is_tm = active_snapshot
        .as_deref()
        .and_then(parse_tm_apfs_snapshot_name)
        .is_some();
    let is_time_machine_volume =
        !entries.is_empty() || is_backup_volume_role(volume_role) || active_is_tm;
    let format = if is_time_machine_volume {
        "apfs_snapshots".to_string()
    } else {
        "none".to_string()
    };
    let total_count = entries.len();
    let latest_iso = entries.first().map(|e| e.timestamp_iso.clone());
    let earliest_iso = entries.last().map(|e| e.timestamp_iso.clone());

    TimeMachineTimelineResponse {
        ok: true,
        mount_id,
        volume_name,
        is_time_machine_volume,
        format,
        active_snapshot,
        machine_names: Vec::new(),
        total_count,
        earliest_iso,
        latest_iso,
        entries,
    }
}

/// Builds a `TimeMachineTimelineResponse` from scanned HFS+ `Backups.backupdb` data.
pub fn build_hfs_timeline(
    mount_id: String,
    volume_name: Option<String>,
    active_snapshot: Option<String>,
    has_backupdb_dir: bool,
    machine_names: Vec<String>,
    entries: Vec<TimeMachineBackupEntry>,
) -> TimeMachineTimelineResponse {
    let is_time_machine_volume = has_backupdb_dir || !entries.is_empty();
    let format = if is_time_machine_volume {
        "hfs_backupdb".to_string()
    } else {
        "none".to_string()
    };
    let total_count = entries.len();
    let latest_iso = entries.first().map(|e| e.timestamp_iso.clone());
    let earliest_iso = entries.last().map(|e| e.timestamp_iso.clone());

    TimeMachineTimelineResponse {
        ok: true,
        mount_id,
        volume_name,
        is_time_machine_volume,
        format,
        active_snapshot,
        machine_names,
        total_count,
        earliest_iso,
        latest_iso,
        entries,
    }
}

/// Constructs an empty non-Time-Machine response (`ok: true, format: "none"`).
pub fn empty_non_tm_timeline(
    mount_id: String,
    volume_name: Option<String>,
    active_snapshot: Option<String>,
) -> TimeMachineTimelineResponse {
    TimeMachineTimelineResponse {
        ok: true,
        mount_id,
        volume_name,
        is_time_machine_volume: false,
        format: "none".to_string(),
        active_snapshot,
        machine_names: Vec::new(),
        total_count: 0,
        earliest_iso: None,
        latest_iso: None,
        entries: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tm_apfs_snapshot_name_covers_backup_local_and_invalid_boundaries() {
        assert_eq!(
            parse_tm_apfs_snapshot_name("com.apple.TimeMachine.2026-12-28-143015.backup"),
            Some((
                "2026-12-28".to_string(),
                "14:30:15".to_string(),
                "2026-12-28T14:30:15".to_string(),
                "apfs_backup",
            ))
        );
        assert_eq!(
            parse_tm_apfs_snapshot_name("com.apple.TimeMachine.2024-02-29-000000.local"),
            Some((
                "2024-02-29".to_string(),
                "00:00:00".to_string(),
                "2024-02-29T00:00:00".to_string(),
                "apfs_local",
            ))
        );
        assert_eq!(
            parse_tm_apfs_snapshot_name("com.apple.TimeMachine.1970-01-01-235959.backup"),
            Some((
                "1970-01-01".to_string(),
                "23:59:59".to_string(),
                "1970-01-01T23:59:59".to_string(),
                "apfs_backup",
            ))
        );
        assert_eq!(
            parse_tm_apfs_snapshot_name("com.apple.TimeMachine.2100-12-31-120000.local"),
            Some((
                "2100-12-31".to_string(),
                "12:00:00".to_string(),
                "2100-12-31T12:00:00".to_string(),
                "apfs_local",
            ))
        );

        let invalid = [
            "",
            "com.apple.os.update-12345",
            "com.apple.TimeMachine.2026-12-28-143015",
            "com.apple.TimeMachine.2026-12-28-143015.inProgress",
            "com.apple.TimeMachine.2026-12-28-143015.backup.extra",
            "com.apple.timemachine.2026-12-28-143015.backup",
            "com.apple.TimeMachine.1969-12-31-235959.backup",
            "com.apple.TimeMachine.2101-01-01-000000.backup",
            "com.apple.TimeMachine.2026-00-10-120000.backup",
            "com.apple.TimeMachine.2026-13-10-120000.backup",
            "com.apple.TimeMachine.2026-04-31-120000.backup",
            "com.apple.TimeMachine.2025-02-29-120000.backup",
            "com.apple.TimeMachine.2026-12-00-120000.backup",
            "com.apple.TimeMachine.2026-12-32-120000.backup",
            "com.apple.TimeMachine.2026-12-28-240000.backup",
            "com.apple.TimeMachine.2026-12-28-126000.backup",
            "com.apple.TimeMachine.2026-12-28-120060.backup",
            "com.apple.TimeMachine.2026-12-28-14301.backup",
            "com.apple.TimeMachine.2026/12/28-143015.backup",
            "com.apple.TimeMachine.2026-12-28-14301a.local",
        ];
        for sample in invalid {
            assert_eq!(
                parse_tm_apfs_snapshot_name(sample),
                None,
                "expected None for `{sample}`"
            );
        }
    }

    #[test]
    fn is_backup_volume_role_is_case_insensitive() {
        assert!(is_backup_volume_role(Some("Backup")));
        assert!(is_backup_volume_role(Some("backup")));
        assert!(is_backup_volume_role(Some("  BACKUP ")));
        assert!(!is_backup_volume_role(Some("Data")));
        assert!(!is_backup_volume_role(Some("")));
        assert!(!is_backup_volume_role(None));
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let base = std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(".tmp/scratch")
                .join(format!("{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).expect("create test tempdir");
            Self(base)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scan_hfs_backups_backupdb_handles_multi_mac_inprogress_hidden_latest_and_sorting() {
        let tmp = TestTempDir::new("tm-scan-test");
        let root = tmp.path();
        let db = root.join("Backups.backupdb");
        std::fs::create_dir_all(db.join(".Spotlight-V100/2026-12-29-100000")).unwrap();
        std::fs::create_dir_all(db.join("MacBook-Pro/2026-12-20-091500")).unwrap();
        std::fs::create_dir_all(db.join("MacBook-Pro/2026-12-28-143015")).unwrap();
        std::fs::create_dir_all(db.join("MacBook-Pro/2026-12-29-080000.inProgress")).unwrap();
        std::fs::create_dir_all(db.join("MacBook-Pro/.hidden-dir")).unwrap();
        std::fs::create_dir_all(db.join("MacBook-Pro/not-a-timestamp")).unwrap();
        std::fs::create_dir_all(db.join("Mac-Studio/2026-12-25-221005")).unwrap();
        std::fs::create_dir_all(db.join("EmptyMac")).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                "2026-12-28-143015",
                db.join("MacBook-Pro/Latest"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                "./2026-12-25-221005",
                db.join("Mac-Studio/Latest"),
            )
            .unwrap();
        }

        let (machines, entries) = scan_hfs_backups_backupdb(root);
        assert_eq!(machines, vec!["Mac-Studio", "MacBook-Pro"]);
        assert_eq!(entries.len(), 3);

        // Descending chronological order.
        assert_eq!(entries[0].id, "MacBook-Pro/2026-12-28-143015");
        assert_eq!(entries[0].kind, "hfs_backupdb");
        assert_eq!(entries[0].date_group, "2026-12-28");
        assert_eq!(entries[0].time_label, "14:30:15");
        assert_eq!(entries[0].timestamp_iso, "2026-12-28T14:30:15");
        assert_eq!(entries[0].machine_name.as_deref(), Some("MacBook-Pro"));
        assert!(Path::new(entries[0].browse_path.as_deref().unwrap()).is_absolute());
        assert!(entries[0]
            .browse_path
            .as_deref()
            .unwrap()
            .ends_with("2026-12-28-143015"));

        assert_eq!(entries[1].id, "Mac-Studio/2026-12-25-221005");
        assert_eq!(entries[1].machine_name.as_deref(), Some("Mac-Studio"));

        assert_eq!(entries[2].id, "MacBook-Pro/2026-12-20-091500");
        assert!(!entries[2].is_latest);

        #[cfg(unix)]
        {
            assert!(entries[0].is_latest);
            assert!(entries[1].is_latest);
        }
    }

    #[test]
    fn build_apfs_timeline_filters_non_tm_sorts_desc_and_marks_active_and_latest() {
        let snaps = vec![
            ApfsSnapshotInfo {
                name: "manual_snap_1".to_string(),
                uuid: "U0".to_string(),
                xid: Some(10),
                purgeable: Some(false),
            },
            ApfsSnapshotInfo {
                name: "com.apple.TimeMachine.2026-12-20-090000.local".to_string(),
                uuid: "U1".to_string(),
                xid: Some(101),
                purgeable: Some(true),
            },
            ApfsSnapshotInfo {
                name: "com.apple.TimeMachine.2026-12-28-143015.backup".to_string(),
                uuid: "U2".to_string(),
                xid: Some(205),
                purgeable: Some(false),
            },
        ];

        let resp = build_apfs_timeline(
            "m-1".to_string(),
            Some("Backups of Mac".to_string()),
            Some("Backup"),
            "disk4s1",
            Some("com.apple.TimeMachine.2026-12-20-090000.local".to_string()),
            Some(Path::new("/mnt/tm")),
            &snaps,
        );
        assert!(resp.ok);
        assert!(resp.is_time_machine_volume);
        assert_eq!(resp.format, "apfs_snapshots");
        assert_eq!(resp.total_count, 2);
        assert_eq!(resp.latest_iso.as_deref(), Some("2026-12-28T14:30:15"));
        assert_eq!(resp.earliest_iso.as_deref(), Some("2026-12-20T09:00:00"));

        assert_eq!(
            resp.entries[0].id,
            "com.apple.TimeMachine.2026-12-28-143015.backup"
        );
        assert_eq!(resp.entries[0].kind, "apfs_backup");
        assert!(resp.entries[0].is_latest);
        assert!(!resp.entries[0].active);
        assert!(resp.entries[0].browse_path.is_none());

        assert_eq!(
            resp.entries[1].id,
            "com.apple.TimeMachine.2026-12-20-090000.local"
        );
        assert_eq!(resp.entries[1].kind, "apfs_local");
        assert!(!resp.entries[1].is_latest);
        assert!(resp.entries[1].active);
        assert!(resp.entries[1].browse_path.is_some());
    }
}
