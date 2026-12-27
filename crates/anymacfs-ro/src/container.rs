// SPDX-License-Identifier: Apache-2.0

//! Disk/image probing, partition parsing, container mounting (APFS, HFS+/HFSX, CoreStorage),
//! FileVault unlocking, and APFS local snapshot switching.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use atlas_fs_core::fs::{ContainerVolume, FileSystem, LockedVolume, VolumeRole, VolumeState};
use atlas_fs_core::io::block::BlockSource;
use atlas_partition::{PartitionMap, Scheme, TypeHint};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use zeroize::{Zeroize, Zeroizing};

use crate::block::{
    CachedBlockSource, HostBlockSource, DEFAULT_CACHE_BLOCK_SIZE, DEFAULT_CACHE_MAX_BYTES,
};
use crate::dmg;
use crate::error::{Result, RoError};
use crate::vfs::{RoVfs, RoVfsOptions};

/// Container / filesystem kind discovered on a partition or bare image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoFsKind {
    Apfs,
    HfsPlus,
    Hfsx,
    CoreStorage,
    Unknown,
}

/// Metadata describing an APFS local snapshot on a mounted volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoSnapshotInfo {
    pub id: u64,
    pub name: String,
    pub created_unix_secs: Option<i64>,
}

/// Summary information for one discovered volume (ready or locked).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoVolumeInfo {
    pub vol_id: u32,
    pub name: String,
    pub uuid: String,
    /// `"apfs"`, `"hfs"`, or `"hfsx"`.
    pub fs_type: String,
    /// `"System"`, `"Data"`, `"Preboot"`, `"Recovery"`, `"VM"`, or `"None"`.
    pub role: String,
    pub encrypted: bool,
    pub locked: bool,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub block_size: u32,
    pub read_only: bool,
    pub container_kind: RoFsKind,
    pub snapshot: Option<String>,
    pub password_hint: Option<String>,
    pub cipher: Option<String>,
    /// Stable logical identifier (e.g. `"disk0p2s1"` or `"disk0p1"`).
    pub dev_id: String,
}

/// Options controlling how [`RoDiskSession::open`] mounts a disk or image.
#[derive(Clone, Default)]
pub struct RoOpenOptions {
    /// Optional passphrase or personal recovery key (zeroized on drop).
    pub passphrase: Option<String>,
    /// Optional path to a file containing the passphrase/recovery key.
    pub key_file: Option<PathBuf>,
    /// Optional filter selecting one volume by name, UUID, `dev_id`, or `vol_id`.
    pub volume_filter: Option<String>,
    /// Optional APFS local snapshot name to mount read-only.
    pub snapshot: Option<String>,
    /// Override LRU block cache capacity in bytes (`None` = 32 MiB default).
    pub cache_bytes: Option<usize>,
}

impl fmt::Debug for RoOpenOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoOpenOptions")
            .field("passphrase", &self.passphrase.as_ref().map(|_| "<redacted>"))
            .field("key_file", &self.key_file)
            .field("volume_filter", &self.volume_filter)
            .field("snapshot", &self.snapshot)
            .field("cache_bytes", &self.cache_bytes)
            .finish()
    }
}

impl Drop for RoOpenOptions {
    fn drop(&mut self) {
        if let Some(ref mut pw) = self.passphrase {
            pw.zeroize();
        }
    }
}

pub(crate) enum SlotState {
    Ready {
        live_fs: Arc<dyn FileSystem>,
        active_fs: Arc<dyn FileSystem>,
        active_snapshot: Option<String>,
    },
    Locked {
        locked: Arc<dyn LockedVolume>,
    },
}

struct VolumeSlot {
    info: RoVolumeInfo,
    state: SlotState,
}

struct FailedVolume {
    name: String,
    dev_id: String,
    err: RoError,
}

struct SessionInner {
    slots: Vec<VolumeSlot>,
}

/// Read-only session over a disk image, `.dmg`, or raw block device.
///
/// Thread-safe: methods take `&self` so callers (CLI and Web API) can hold `Arc<RoDiskSession>`
/// to unlock encrypted volumes, inspect snapshots, and build/switch `RoVfs` views.
pub struct RoDiskSession {
    path: PathBuf,
    is_dmg: bool,
    partition_scheme: Option<String>,
    cache: Arc<CachedBlockSource>,
    inner: RwLock<SessionInner>,
}

impl RoDiskSession {
    /// Open `path` strictly read-only, parse partitions (or bare volume), and mount
    /// supported Apple containers/filesystems.
    pub fn open(path: &Path, opts: &RoOpenOptions) -> Result<Self> {
        let host = Arc::new(HostBlockSource::open(path)?);
        let raw_source: Arc<dyn BlockSource> = host;

        detect_unsupported_image_prefix(raw_source.as_ref())?;

        let (base_source, is_dmg) = if dmg::is_dmg_file(raw_source.as_ref()) {
            (dmg::open_dmg(raw_source)?, true)
        } else {
            detect_unsupported_image_trailer(raw_source.as_ref())?;
            (raw_source, false)
        };

        let cache_bytes = opts.cache_bytes.unwrap_or(DEFAULT_CACHE_MAX_BYTES);
        let cache = Arc::new(CachedBlockSource::new(
            base_source,
            DEFAULT_CACHE_BLOCK_SIZE,
            cache_bytes,
        ));
        let disk_source: Arc<dyn BlockSource> = Arc::clone(&cache) as Arc<dyn BlockSource>;

        let secret = load_secret(opts)?;

        let (scheme, candidates) = discover_partitions(disk_source)?;

        let mut slots: Vec<VolumeSlot> = Vec::new();
        let mut failures: Vec<FailedVolume> = Vec::new();
        let mut next_vol_id = 1u32;
        let mut saw_wrong_password = false;

        for cand in candidates {
            let Some(kind) = detect_partition_kind(&cand) else {
                continue;
            };
            match kind {
                RoFsKind::Apfs => {
                    let mounted = match atlas_apfs::mount(Arc::clone(&cand.source)) {
                        Ok(vols) => vols,
                        Err(e) => {
                            let ro_err = map_container_error(e, "APFS");
                            failures.push(FailedVolume {
                                name: cand.label.clone().unwrap_or_default(),
                                dev_id: cand.dev_prefix.clone(),
                                err: ro_err,
                            });
                            continue;
                        }
                    };
                    ingest_container_volumes(
                        mounted,
                        RoFsKind::Apfs,
                        &cand.dev_prefix,
                        opts.volume_filter.as_deref(),
                        secret.as_deref().map(String::as_str),
                        &mut next_vol_id,
                        &mut slots,
                        &mut failures,
                        &mut saw_wrong_password,
                    );
                }
                RoFsKind::CoreStorage => {
                    let mounted =
                        match atlas_corestorage::mount(Arc::clone(&cand.source), mount_hfs_dyn) {
                            Ok(vols) => vols,
                            Err(e) => {
                                let ro_err = map_container_error(e, "CoreStorage");
                                failures.push(FailedVolume {
                                    name: cand.label.clone().unwrap_or_default(),
                                    dev_id: cand.dev_prefix.clone(),
                                    err: ro_err,
                                });
                                continue;
                            }
                        };
                    ingest_container_volumes(
                        mounted,
                        RoFsKind::CoreStorage,
                        &cand.dev_prefix,
                        opts.volume_filter.as_deref(),
                        secret.as_deref().map(String::as_str),
                        &mut next_vol_id,
                        &mut slots,
                        &mut failures,
                        &mut saw_wrong_password,
                    );
                }
                RoFsKind::HfsPlus | RoFsKind::Hfsx => {
                    match atlas_hfsplus::mount(Arc::clone(&cand.source)) {
                        Ok(hfs) => {
                            let fs: Arc<dyn FileSystem> = Arc::new(hfs);
                            let info = build_ready_volume_info(
                                next_vol_id,
                                &fs,
                                None,
                                None,
                                false,
                                None,
                                RoFsKind::HfsPlus,
                                cand.dev_prefix.clone(),
                            );
                            next_vol_id += 1;
                            slots.push(VolumeSlot {
                                info,
                                state: SlotState::Ready {
                                    live_fs: Arc::clone(&fs),
                                    active_fs: fs,
                                    active_snapshot: None,
                                },
                            });
                        }
                        Err(e) => {
                            failures.push(FailedVolume {
                                name: cand.label.clone().unwrap_or_default(),
                                dev_id: cand.dev_prefix.clone(),
                                err: map_container_error(e, "HFS+"),
                            });
                        }
                    }
                }
                RoFsKind::Unknown => {}
            }
        }

        // If user filtered for a volume that failed (e.g. T2/SEP hardware encryption),
        // report its exact error rather than a generic NotFound.
        if let Some(filter) = opts.volume_filter.as_deref() {
            let matched_slot = slots.iter().any(|s| matches_volume(&s.info, filter));
            if !matched_slot {
                if let Some(pos) = failures
                    .iter()
                    .position(|f| names_match(&f.name, filter) || f.dev_id.eq_ignore_ascii_case(filter))
                {
                    return Err(failures.remove(pos).err);
                }
            }
        }

        if slots.is_empty() {
            if saw_wrong_password {
                return Err(RoError::WrongPassword);
            }
            if let Some(failed) = failures.into_iter().next() {
                return Err(failed.err);
            }
            return Err(RoError::Unsupported(
                "no supported Apple partition or filesystem (APFS, HFS+, HFSX, CoreStorage) found"
                    .to_string(),
            ));
        }

        if saw_wrong_password && secret.is_some() {
            let target_has_ready = match opts.volume_filter.as_deref() {
                Some(filter) => slots
                    .iter()
                    .any(|s| matches_volume(&s.info, filter) && !s.info.locked),
                None => slots.iter().any(|s| !s.info.locked),
            };
            if !target_has_ready {
                return Err(RoError::WrongPassword);
            }
        }

        let session = Self {
            path: path.to_path_buf(),
            is_dmg,
            partition_scheme: scheme.map(|s| s.to_string()),
            cache,
            inner: RwLock::new(SessionInner { slots }),
        };

        if let Some(snap_name) = opts.snapshot.as_deref() {
            let target = opts.volume_filter.as_deref().unwrap_or("");
            session.select_snapshot_matching(target, snap_name)?;
        }

        Ok(session)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_dmg(&self) -> bool {
        self.is_dmg
    }

    pub fn partition_scheme(&self) -> Option<&str> {
        self.partition_scheme.as_deref()
    }

    /// Return a snapshot of all discovered volumes (both ready and locked).
    pub fn volumes(&self) -> Vec<RoVolumeInfo> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.slots.iter().map(|s| s.info.clone()).collect()
    }

    /// Return `(cache_hits, cache_misses)` from the underlying bounded LRU block cache.
    pub fn cache_stats(&self) -> (u64, u64) {
        self.cache.cache_stats()
    }

    /// Unlock a locked encrypted volume identified by `target` (`dev_id`, UUID, volume name,
    /// `vol_id`, or `""` when only one locked volume exists).
    pub fn unlock(&self, target: &str, passphrase: &str) -> Result<RoVolumeInfo> {
        let (slot_idx, locked) = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let idx = find_slot_index(&guard.slots, target, true)?;
            let slot = &guard.slots[idx];
            match &slot.state {
                SlotState::Ready { .. } => return Ok(slot.info.clone()),
                SlotState::Locked { locked } => (idx, Arc::clone(locked)),
            }
        };

        // Run slow PBKDF2 key derivation outside the RwLock.
        let fs = locked.unlock(passphrase).map_err(RoError::from)?;

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let slot = &mut guard.slots[slot_idx];
        let old = &slot.info;
        let updated = build_ready_volume_info(
            old.vol_id,
            &fs,
            Some(old.name.as_str()),
            Some(old.role.as_str()),
            true,
            old.cipher.clone(),
            old.container_kind,
            old.dev_id.clone(),
        );
        slot.info = updated.clone();
        slot.state = SlotState::Ready {
            live_fs: Arc::clone(&fs),
            active_fs: fs,
            active_snapshot: None,
        };
        Ok(updated)
    }

    /// List APFS local snapshots on the volume identified by `target`.
    pub fn list_snapshots(&self, target: &str) -> Result<Vec<RoSnapshotInfo>> {
        let live_fs = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let idx = find_slot_index(&guard.slots, target, false)?;
            let slot = &guard.slots[idx];
            match &slot.state {
                SlotState::Ready { live_fs, .. } => Arc::clone(live_fs),
                SlotState::Locked { .. } => {
                    return Err(RoError::Locked {
                        volume: slot.info.name.clone(),
                    });
                }
            }
        };

        let snaps = live_fs.snapshots().map_err(RoError::from)?;
        Ok(snaps
            .into_iter()
            .map(|s| RoSnapshotInfo {
                id: s.id,
                name: s.name,
                created_unix_secs: s.created.map(|t| t.unix_seconds()),
            })
            .collect())
    }

    /// Switch the active filesystem of `target` to `snapshot_name` (or back to live when `None`).
    pub fn switch_snapshot(
        &self,
        target: &str,
        snapshot_name: Option<&str>,
    ) -> Result<RoVolumeInfo> {
        let (idx, live_fs, vol_name) = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let idx = find_slot_index(&guard.slots, target, false)?;
            let slot = &guard.slots[idx];
            match &slot.state {
                SlotState::Ready { live_fs, .. } => {
                    (idx, Arc::clone(live_fs), slot.info.name.clone())
                }
                SlotState::Locked { .. } => {
                    return Err(RoError::Locked {
                        volume: slot.info.name.clone(),
                    });
                }
            }
        };

        let (new_active, new_snap_label) = match snapshot_name {
            None => (Arc::clone(&live_fs), None),
            Some(name) => {
                let snap_fs = open_named_snapshot(&live_fs, &vol_name, name)?;
                (snap_fs, Some(name.to_string()))
            }
        };

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let slot = &mut guard.slots[idx];
        slot.info.snapshot = new_snap_label.clone();
        if let SlotState::Ready {
            active_fs,
            active_snapshot,
            ..
        } = &mut slot.state
        {
            *active_fs = new_active;
            *active_snapshot = new_snap_label;
        }
        Ok(slot.info.clone())
    }

    /// Open a standalone [`RoVfs`] over a named APFS local snapshot without mutating
    /// the session's active live volume view.
    pub fn open_snapshot_vfs(
        &self,
        target: &str,
        snapshot_name: &str,
        opts: RoVfsOptions,
    ) -> Result<RoVfs> {
        let (mut info, live_fs) = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let idx = find_slot_index(&guard.slots, target, false)?;
            let slot = &guard.slots[idx];
            match &slot.state {
                SlotState::Ready { live_fs, .. } => (slot.info.clone(), Arc::clone(live_fs)),
                SlotState::Locked { .. } => {
                    return Err(RoError::Locked {
                        volume: slot.info.name.clone(),
                    });
                }
            }
        };

        let snap_fs = open_named_snapshot(&live_fs, &info.name, snapshot_name)?;
        info.snapshot = Some(snapshot_name.to_string());
        RoVfs::new(vec![(info, snap_fs)], opts)
    }

    /// Build an [`RoVfs`] routing all ready volumes (or the single volume matching `volume_filter`).
    pub fn build_vfs(&self, volume_filter: Option<&str>, opts: RoVfsOptions) -> Result<RoVfs> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut ready = Vec::new();
        let mut locked_match: Option<String> = None;

        for slot in &guard.slots {
            if let Some(filter) = volume_filter {
                if !matches_volume(&slot.info, filter) {
                    continue;
                }
            }
            match &slot.state {
                SlotState::Ready { active_fs, .. } => {
                    ready.push((slot.info.clone(), Arc::clone(active_fs)));
                }
                SlotState::Locked { .. } => {
                    if locked_match.is_none() {
                        locked_match = Some(slot.info.name.clone());
                    }
                }
            }
        }

        if ready.is_empty() {
            if let Some(volume) = locked_match {
                return Err(RoError::Locked { volume });
            }
            return match volume_filter {
                Some(f) => Err(RoError::NotFound(format!("volume '{f}'"))),
                None => Err(RoError::NotFound("no mountable volumes".to_string())),
            };
        }

        RoVfs::new(ready, opts)
    }

    fn select_snapshot_matching(&self, target: &str, snap_name: &str) -> Result<()> {
        if !target.is_empty() {
            self.switch_snapshot(target, Some(snap_name))?;
            return Ok(());
        }
        // When no volume filter was given, locate the ready volume carrying the snapshot.
        let candidates: Vec<(usize, String, Arc<dyn FileSystem>)> = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            guard
                .slots
                .iter()
                .enumerate()
                .filter_map(|(idx, slot)| match &slot.state {
                    SlotState::Ready { live_fs, .. } => {
                        Some((idx, slot.info.name.clone(), Arc::clone(live_fs)))
                    }
                    SlotState::Locked { .. } => None,
                })
                .collect()
        };
        if candidates.is_empty() {
            return Err(RoError::Locked {
                volume: String::new(),
            });
        }
        for (idx, _vol_name, live_fs) in &candidates {
            if let Ok(snaps) = live_fs.snapshots() {
                if let Some(found) = snaps.into_iter().find(|s| names_match(&s.name, snap_name)) {
                    let snap_fs = live_fs.open_snapshot(found.id).map_err(RoError::from)?;
                    let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
                    let slot = &mut guard.slots[*idx];
                    slot.info.snapshot = Some(found.name.clone());
                    if let SlotState::Ready {
                        active_fs,
                        active_snapshot,
                        ..
                    } = &mut slot.state
                    {
                        *active_fs = snap_fs;
                        *active_snapshot = Some(found.name);
                    }
                    return Ok(());
                }
            }
        }
        Err(RoError::NotFound(format!("snapshot '{snap_name}'")))
    }
}

fn open_named_snapshot(
    live_fs: &Arc<dyn FileSystem>,
    vol_name: &str,
    snapshot_name: &str,
) -> Result<Arc<dyn FileSystem>> {
    let snaps = live_fs.snapshots().map_err(RoError::from)?;
    let snap = snaps
        .into_iter()
        .find(|s| names_match(&s.name, snapshot_name))
        .ok_or_else(|| {
            RoError::NotFound(format!(
                "snapshot '{snapshot_name}' on volume '{vol_name}'"
            ))
        })?;
    live_fs.open_snapshot(snap.id).map_err(RoError::from)
}

fn mount_hfs_dyn(src: Arc<dyn BlockSource>) -> atlas_fs_core::error::Result<Arc<dyn FileSystem>> {
    Ok(Arc::new(atlas_hfsplus::mount(src)?))
}

fn load_secret(opts: &RoOpenOptions) -> Result<Option<Zeroizing<String>>> {
    if let Some(ref pw) = opts.passphrase {
        return Ok(Some(Zeroizing::new(pw.clone())));
    }
    if let Some(ref key_path) = opts.key_file {
        let raw = fs::read_to_string(key_path)?;
        let trimmed = raw.trim_end_matches(&['\r', '\n'][..]).to_string();
        return Ok(Some(Zeroizing::new(trimmed)));
    }
    Ok(None)
}

fn detect_unsupported_image_prefix(source: &dyn BlockSource) -> Result<()> {
    let len = source.len();
    if len == 0 {
        return Err(RoError::Unsupported("empty image or device".to_string()));
    }
    let read_len = len.min(128) as usize;
    let mut head = vec![0u8; read_len];
    source.read_at(0, &mut head).map_err(RoError::from)?;

    if head.len() >= 4 && &head[0..4] == b"QFI\xfb" {
        return Err(RoError::Unsupported(
            "QCOW2 disk images are not supported by the native read-only engine".to_string(),
        ));
    }
    if head.len() >= 4 && &head[0..4] == b"KDMV" {
        return Err(RoError::Unsupported(
            "VMDK disk images are not supported by the native read-only engine".to_string(),
        ));
    }
    if head.starts_with(b"# Disk DescriptorFile") {
        return Err(RoError::Unsupported(
            "VMDK descriptor images are not supported by the native read-only engine".to_string(),
        ));
    }
    if head.len() >= 8 && &head[0..8] == b"vhdxfile" {
        return Err(RoError::Unsupported(
            "VHDX disk images are not supported by the native read-only engine".to_string(),
        ));
    }
    if head.len() >= 68 && head[64..68] == [0x7F, 0x10, 0xDA, 0xBE] {
        return Err(RoError::Unsupported(
            "VDI disk images are not supported by the native read-only engine".to_string(),
        ));
    }
    Ok(())
}

fn detect_unsupported_image_trailer(source: &dyn BlockSource) -> Result<()> {
    let len = source.len();
    if len >= 512 {
        let mut tail = [0u8; 8];
        source.read_at(len - 512, &mut tail).map_err(RoError::from)?;
        if &tail == b"conectix" {
            return Err(RoError::Unsupported(
                "VHD disk images are not supported by the native read-only engine".to_string(),
            ));
        }
    }
    Ok(())
}

struct PartitionCandidate {
    dev_prefix: String,
    hint: TypeHint,
    label: Option<String>,
    source: Arc<dyn BlockSource>,
}

fn discover_partitions(
    disk: Arc<dyn BlockSource>,
) -> Result<(Option<&'static str>, Vec<PartitionCandidate>)> {
    let map: Option<PartitionMap> = atlas_partition::read(disk.as_ref()).map_err(RoError::from)?;
    let Some(map) = map else {
        return Ok((
            Some("raw"),
            vec![PartitionCandidate {
                dev_prefix: "disk0".to_string(),
                hint: TypeHint::Other,
                label: None,
                source: disk,
            }],
        ));
    };

    let scheme = match map.scheme {
        Scheme::Gpt => "gpt",
        Scheme::Mbr => "mbr",
        Scheme::Apm => "apm",
    };

    let mut out = Vec::new();
    for p in map.partitions {
        if matches!(
            p.hint,
            TypeHint::EfiSystem | TypeHint::Linux | TypeHint::Microsoft | TypeHint::NotData
        ) {
            continue;
        }
        let Ok(slice) = p.slice(Arc::clone(&disk)) else {
            continue;
        };
        out.push(PartitionCandidate {
            dev_prefix: format!("disk0p{}", p.number),
            hint: p.hint,
            label: p.name,
            source: Arc::new(slice),
        });
    }
    Ok((Some(scheme), out))
}

fn detect_partition_kind(cand: &PartitionCandidate) -> Option<RoFsKind> {
    match cand.hint {
        TypeHint::Apfs => return Some(RoFsKind::Apfs),
        TypeHint::Hfs => return Some(RoFsKind::HfsPlus),
        TypeHint::CoreStorage => return Some(RoFsKind::CoreStorage),
        _ => {}
    }

    let src = cand.source.as_ref();
    // Check APFS container superblock magic `NXSB` at byte offset 32.
    if src.len() >= 64 {
        let mut magic = [0u8; 4];
        if src.read_at(32, &mut magic).is_ok() && &magic == b"NXSB" {
            return Some(RoFsKind::Apfs);
        }
    }
    // Check HFS+ (`H+`), HFSX (`HX`), or classic HFS wrapper (`BD`) at offset 1024.
    if src.len() >= 1028 {
        let mut sig = [0u8; 2];
        if src.read_at(1024, &mut sig).is_ok() && (&sig == b"H+" || &sig == b"HX" || &sig == b"BD")
        {
            return Some(RoFsKind::HfsPlus);
        }
    }
    // Check Core Storage physical volume header (512-byte head buffer).
    if src.len() >= 512 {
        let mut head = [0u8; 512];
        if src.read_at(0, &mut head).is_ok() && atlas_corestorage::is_core_storage(&head) {
            return Some(RoFsKind::CoreStorage);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn ingest_container_volumes(
    mounted: Vec<ContainerVolume>,
    container_kind: RoFsKind,
    dev_prefix: &str,
    volume_filter: Option<&str>,
    secret: Option<&str>,
    next_vol_id: &mut u32,
    slots: &mut Vec<VolumeSlot>,
    failures: &mut Vec<FailedVolume>,
    saw_wrong_password: &mut bool,
) {
    for (idx, vol) in mounted.into_iter().enumerate() {
        let dev_id = format!("{dev_prefix}s{}", idx + 1);
        let vol_id = *next_vol_id;
        let role_str = vol.role.map(role_to_str);

        match vol.state {
            VolumeState::Ready(fs) => {
                let info = build_ready_volume_info(
                    vol_id,
                    &fs,
                    non_empty(&vol.name),
                    role_str,
                    false,
                    None,
                    container_kind,
                    dev_id,
                );
                *next_vol_id += 1;
                slots.push(VolumeSlot {
                    info,
                    state: SlotState::Ready {
                        live_fs: Arc::clone(&fs),
                        active_fs: fs,
                        active_snapshot: None,
                    },
                });
            }
            VolumeState::Locked(locked) => {
                let display_name = if vol.name.is_empty() {
                    format!("Volume_{vol_id}")
                } else {
                    vol.name.clone()
                };
                let hint = locked.hint();
                let cipher = locked.cipher();
                let uuid = format!("locked-{dev_id}");
                let base_info = RoVolumeInfo {
                    vol_id,
                    name: display_name,
                    uuid,
                    fs_type: if container_kind == RoFsKind::CoreStorage {
                        "corestorage".to_string()
                    } else {
                        "apfs".to_string()
                    },
                    role: role_str.unwrap_or("None").to_string(),
                    encrypted: true,
                    locked: true,
                    capacity_bytes: 0,
                    free_bytes: 0,
                    block_size: 4096,
                    read_only: true,
                    container_kind,
                    snapshot: None,
                    password_hint: hint,
                    cipher: cipher.clone(),
                    dev_id: dev_id.clone(),
                };
                *next_vol_id += 1;

                let should_try_unlock = match (secret, volume_filter) {
                    (Some(_), None) => true,
                    (Some(_), Some(filter)) => matches_volume(&base_info, filter),
                    (None, _) => false,
                };

                if should_try_unlock {
                    if let Some(pw) = secret {
                        match locked.unlock(pw) {
                            Ok(fs) => {
                                let info = build_ready_volume_info(
                                    vol_id,
                                    &fs,
                                    Some(&base_info.name),
                                    Some(&base_info.role),
                                    true,
                                    cipher,
                                    container_kind,
                                    dev_id,
                                );
                                slots.push(VolumeSlot {
                                    info,
                                    state: SlotState::Ready {
                                        live_fs: Arc::clone(&fs),
                                        active_fs: fs,
                                        active_snapshot: None,
                                    },
                                });
                                continue;
                            }
                            Err(atlas_fs_core::error::Error::WrongPassword) => {
                                *saw_wrong_password = true;
                            }
                            Err(e) => {
                                failures.push(FailedVolume {
                                    name: base_info.name,
                                    dev_id,
                                    err: map_container_error(e, "Encrypted volume"),
                                });
                                continue;
                            }
                        }
                    }
                }

                slots.push(VolumeSlot {
                    info: base_info,
                    state: SlotState::Locked { locked },
                });
            }
            VolumeState::Failed(e) => {
                failures.push(FailedVolume {
                    name: vol.name,
                    dev_id,
                    err: map_container_error(e, "Volume"),
                });
            }
            _ => {
                failures.push(FailedVolume {
                    name: vol.name,
                    dev_id,
                    err: RoError::Unsupported("unrecognized volume state".to_string()),
                });
            }
        }
    }
}

fn map_container_error(err: atlas_fs_core::error::Error, label: &str) -> RoError {
    match err {
        atlas_fs_core::error::Error::Unsupported(msg) => {
            RoError::Unsupported(format!("{label}: {msg}"))
        }
        other => RoError::from(other),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_ready_volume_info(
    vol_id: u32,
    fs: &Arc<dyn FileSystem>,
    fallback_name: Option<&str>,
    role: Option<&str>,
    encrypted: bool,
    cipher: Option<String>,
    container_kind: RoFsKind,
    dev_id: String,
) -> RoVolumeInfo {
    let vinfo = fs.info();
    let name = if !vinfo.name.is_empty() {
        vinfo.name
    } else if let Some(n) = fallback_name {
        n.to_string()
    } else {
        format!("Volume_{vol_id}")
    };
    let fs_type = match vinfo.format {
        Some("APFS") => "apfs",
        Some("HFSX") => "hfsx",
        Some("HFS+") => "hfs",
        _ => match container_kind {
            RoFsKind::Apfs => "apfs",
            RoFsKind::Hfsx => "hfsx",
            _ => "hfs",
        },
    }
    .to_string();

    let uuid = fs
        .identity()
        .map(|id| format_uuid(id.id))
        .unwrap_or_else(|| dev_id.clone());

    RoVolumeInfo {
        vol_id,
        name,
        uuid,
        fs_type,
        role: role.unwrap_or("None").to_string(),
        encrypted,
        locked: false,
        capacity_bytes: vinfo.total_bytes.unwrap_or(0),
        free_bytes: vinfo.free_bytes.unwrap_or(0),
        block_size: 4096,
        read_only: true,
        container_kind,
        snapshot: None,
        password_hint: None,
        cipher,
        dev_id,
    }
}

fn role_to_str(role: VolumeRole) -> &'static str {
    role.name()
}

fn non_empty(s: &str) -> Option<&str> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn format_uuid(bytes: [u8; 16]) -> String {
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn names_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    a.nfc().eq(b.nfc())
}

fn matches_volume(info: &RoVolumeInfo, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    if info.dev_id.eq_ignore_ascii_case(filter) || info.uuid.eq_ignore_ascii_case(filter) {
        return true;
    }
    if info.vol_id.to_string() == filter {
        return true;
    }
    names_match(&info.name, filter)
        || info
            .name
            .nfc()
            .collect::<String>()
            .eq_ignore_ascii_case(&filter.nfc().collect::<String>())
}

fn find_slot_index(slots: &[VolumeSlot], target: &str, prefer_locked: bool) -> Result<usize> {
    if target.is_empty() {
        if prefer_locked {
            let locked: Vec<usize> = slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.info.locked)
                .map(|(i, _)| i)
                .collect();
            if locked.len() == 1 {
                return Ok(locked[0]);
            }
        }
        if slots.len() == 1 {
            return Ok(0);
        }
        if !prefer_locked {
            let ready: Vec<usize> = slots
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.info.locked)
                .map(|(i, _)| i)
                .collect();
            if ready.len() == 1 {
                return Ok(ready[0]);
            }
        }
        return Err(RoError::InvalidArgument(
            "multiple volumes present; please specify target volume".to_string(),
        ));
    }

    slots
        .iter()
        .position(|s| matches_volume(&s.info, target))
        .ok_or_else(|| RoError::NotFound(format!("volume '{target}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_disk_image_formats_rejected_with_named_errors() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-unsupported-containers")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let opts = RoOpenOptions::default();

        // 1. Empty image
        let empty = dir.join("empty.img");
        fs::write(&empty, b"").unwrap();
        let err = RoDiskSession::open(&empty, &opts).err().expect("empty must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("empty")));

        // 2. QCOW2
        let qcow2 = dir.join("disk.qcow2");
        let mut qcow2_bytes = vec![0u8; 512];
        qcow2_bytes[0..4].copy_from_slice(b"QFI\xfb");
        fs::write(&qcow2, &qcow2_bytes).unwrap();
        let err = RoDiskSession::open(&qcow2, &opts).err().expect("qcow2 must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("QCOW2")));

        // 3. VMDK binary sparse header ("KDMV")
        let vmdk_bin = dir.join("sparse.vmdk");
        let mut vmdk_bin_bytes = vec![0u8; 512];
        vmdk_bin_bytes[0..4].copy_from_slice(b"KDMV");
        fs::write(&vmdk_bin, &vmdk_bin_bytes).unwrap();
        let err = RoDiskSession::open(&vmdk_bin, &opts).err().expect("vmdk bin must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("VMDK")));

        // 4. VMDK text descriptor ("# Disk DescriptorFile")
        let vmdk_txt = dir.join("desc.vmdk");
        fs::write(
            &vmdk_txt,
            b"# Disk DescriptorFile\nversion=1\nCID=fffffffe\ncreateType=\"monolithicFlat\"\n",
        )
        .unwrap();
        let err = RoDiskSession::open(&vmdk_txt, &opts).err().expect("vmdk desc must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("VMDK")));

        // 5. VHDX ("vhdxfile")
        let vhdx = dir.join("disk.vhdx");
        let mut vhdx_bytes = vec![0u8; 512];
        vhdx_bytes[0..8].copy_from_slice(b"vhdxfile");
        fs::write(&vhdx, &vhdx_bytes).unwrap();
        let err = RoDiskSession::open(&vhdx, &opts).err().expect("vhdx must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("VHDX")));

        // 6. VDI (signature 0xBEDA107F LE at offset 64..68)
        let vdi = dir.join("disk.vdi");
        let mut vdi_bytes = vec![0u8; 512];
        vdi_bytes[0..38].copy_from_slice(b"<<< Oracle VM VirtualBox Disk Image >>>"[..38].as_ref());
        vdi_bytes[64..68].copy_from_slice(&[0x7F, 0x10, 0xDA, 0xBE]);
        fs::write(&vdi, &vdi_bytes).unwrap();
        let err = RoDiskSession::open(&vdi, &opts).err().expect("vdi must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("VDI")));

        // 7. VHD ("conectix" footer in last 512 bytes)
        let vhd = dir.join("disk.vhd");
        let mut vhd_bytes = vec![0u8; 1024];
        vhd_bytes[512..520].copy_from_slice(b"conectix");
        fs::write(&vhd, &vhd_bytes).unwrap();
        let err = RoDiskSession::open(&vhd, &opts).err().expect("vhd must fail");
        assert!(matches!(err, RoError::Unsupported(ref m) if m.contains("VHD")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ro_open_options_debug_redacts_passphrase() {
        let with_pw = RoOpenOptions {
            passphrase: Some("my-top-secret-filevault-key".to_string()),
            key_file: Some(PathBuf::from("/path/to/key.txt")),
            volume_filter: Some("Macintosh HD".to_string()),
            snapshot: Some("snap-1".to_string()),
            cache_bytes: Some(8 * 1024 * 1024),
        };
        let dbg_with_pw = format!("{with_pw:?}");
        assert!(dbg_with_pw.contains("<redacted>"));
        assert!(!dbg_with_pw.contains("my-top-secret-filevault-key"));
        assert!(dbg_with_pw.contains("Macintosh HD"));
        assert!(dbg_with_pw.contains("snap-1"));

        let without_pw = RoOpenOptions::default();
        let dbg_without_pw = format!("{without_pw:?}");
        assert!(dbg_without_pw.contains("passphrase: None"));
        assert!(!dbg_without_pw.contains("<redacted>"));
    }
}
