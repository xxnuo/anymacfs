use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::fs::{DirEntryPlus, StatAttr};
use tokio::sync::Notify;

use crate::fuse::{FuseError, MountedVolumeRoute};

/// Kernel root inode ID mandated by the Linux FUSE ABI.
pub const FUSE_ROOT_ID: u64 = 1;

/// First dynamically allocated inode ID for paths inside mounted volumes.
pub const FIRST_DYNAMIC_INO: u64 = 1024;

/// Exclusive-mount metadata TTLs (safe because host holds shared `flock` on the disk/image).
pub const ENTRY_TTL: Duration = Duration::from_secs(30);
pub const ATTR_TTL: Duration = Duration::from_secs(30);
pub const NEGATIVE_TTL: Duration = Duration::from_secs(15);

/// Upper bounds for in-memory cache tables to prevent unbounded memory growth.
pub const COMPLETE_DIR_TTL: Duration = Duration::from_secs(30);

const MAX_COMPLETE_DIRS: usize = 4_096;
const MAX_COMPLETE_DIR_NAMES: usize = 262_144;
const MAX_COMPLETE_NAMES_TOTAL: usize = 1_048_576;
const MAX_DIR_SNAPSHOT_DIRS: usize = 1_024;
const MAX_DIR_SNAPSHOT_ENTRIES: usize = 131_072;
const CACHE_PRUNE_THRESHOLD: usize = 16_384;
const CACHE_HARD_CAP: usize = 65_536;

/// A batch of guest directory entries starting at guest cookie `start`.
#[derive(Debug)]
pub struct DirPrefetch {
    pub start: u64,
    pub entries: Vec<DirEntryPlus>,
    pub eof: bool,
    pub fetched_at: Instant,
    /// `MetadataCache::attr_version()` sampled before fetching this directory batch; used to
    /// prevent `READDIRPLUS` prefetch commits from overwriting newer inode attributes.
    pub attr_version: u64,
}

impl DirPrefetch {
    /// Index of the first entry that begins at guest cookie `offset` (`entries[i].off` is the
    /// cookie *after* entry `i`).
    pub fn index_for(&self, offset: u64) -> Option<usize> {
        if offset == self.start {
            return Some(0);
        }
        self.entries
            .binary_search_by_key(&offset, |e| e.off)
            .ok()
            .map(|i| i + 1)
    }
}

#[derive(Debug, Clone)]
struct DirSnapshotEntry {
    prefetch: Arc<DirPrefetch>,
    listing_token: u64,
    expires_at: Instant,
}

/// Bounded in-memory cache of complete (`start == 0 && eof == true`) directory snapshots
/// serving hot `FUSE_OPENDIR` + `FUSE_READDIR(PLUS)` with zero cross-VM RPCs.
#[derive(Debug, Default)]
pub struct DirSnapshotCache {
    dirs: HashMap<u64, DirSnapshotEntry>,
    total_entries: usize,
}

impl DirSnapshotCache {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, dir_ino: u64, listing_token: u64, now: Instant) -> Option<Arc<DirPrefetch>> {
        let entry = self.dirs.get(&dir_ino)?;
        if entry.listing_token == listing_token && now < entry.expires_at {
            Some(Arc::clone(&entry.prefetch))
        } else {
            None
        }
    }

    pub fn insert(
        &mut self,
        dir_ino: u64,
        prefetch: Arc<DirPrefetch>,
        listing_token: u64,
        now: Instant,
    ) -> bool {
        if prefetch.start != 0 || !prefetch.eof {
            return false;
        }
        let entry_count = prefetch.entries.len();
        if entry_count > MAX_DIR_SNAPSHOT_ENTRIES {
            return false;
        }
        if let Some(old) = self.dirs.remove(&dir_ino) {
            self.total_entries = self.total_entries.saturating_sub(old.prefetch.entries.len());
        }
        if self.dirs.len() >= MAX_DIR_SNAPSHOT_DIRS
            || self.total_entries + entry_count > MAX_DIR_SNAPSHOT_ENTRIES
        {
            self.prune_expired(now);
            if self.dirs.len() >= MAX_DIR_SNAPSHOT_DIRS
                || self.total_entries + entry_count > MAX_DIR_SNAPSHOT_ENTRIES
            {
                self.dirs.clear();
                self.total_entries = 0;
            }
        }
        self.total_entries += entry_count;
        self.dirs.insert(
            dir_ino,
            DirSnapshotEntry {
                prefetch,
                listing_token,
                expires_at: now + ENTRY_TTL,
            },
        );
        true
    }

    pub fn invalidate(&mut self, dir_ino: u64) {
        if let Some(old) = self.dirs.remove(&dir_ino) {
            self.total_entries = self.total_entries.saturating_sub(old.prefetch.entries.len());
        }
    }

    pub fn clear(&mut self) {
        self.dirs.clear();
        self.total_entries = 0;
    }

    pub fn prune_expired(&mut self, now: Instant) {
        let mut total = 0usize;
        self.dirs.retain(|_, entry| {
            let keep = now < entry.expires_at;
            if keep {
                total += entry.prefetch.entries.len();
            }
            keep
        });
        self.total_entries = total;
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.dirs.len()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn total_entries(&self) -> usize {
        self.total_entries
    }
}

/// Identity mapped to a FUSE inode number (`fuse_ino`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeIdentity {
    /// Synthetic read-only `/` directory used when >= 2 volumes are mounted simultaneously.
    VirtualRoot,
    /// Path inside a mounted macOS volume (`rel_path == ""` denotes the volume's root directory).
    VolumePath { vol_id: u32, rel_path: String },
}

/// Synthetic subdirectory under `/` in multi-volume mode (`/<dir_name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticVolumeEntry {
    pub ino: u64,
    pub vol_id: u32,
    pub dir_name: String,
    pub original_name: String,
    pub uuid: String,
    pub dev_id: String,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub block_size: u32,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
struct InodeEntry {
    identity: NodeIdentity,
    aliases: Vec<String>,
    guest_ino: Option<u64>,
    nlookup: u64,
    generation: u64,
    pinned: bool,
}

/// Bijective mapping between FUSE 64-bit inode numbers (`fuse_ino`) and `(vol_id, rel_path)`
/// (plus hardlink coalescing via `(vol_id, guest_ino)` and synthetic multi-volume root routing)
/// with kernel `FUSE_FORGET` `nlookup` refcounting.
#[allow(dead_code)]
#[derive(Debug)]
pub struct InodeTable {
    multi_volume: bool,
    synthetic_volumes: Vec<SyntheticVolumeEntry>,
    synthetic_by_name: HashMap<String, usize>,
    synthetic_by_ino: HashMap<u64, usize>,
    ino_to_entry: HashMap<u64, InodeEntry>,
    path_to_ino: HashMap<(u32, String), u64>,
    guest_to_ino: HashMap<(u32, u64), u64>,
    next_ino: u64,
    next_generation: u64,
}

#[allow(dead_code)]
impl InodeTable {
    /// Builds an `InodeTable` from the mounted macOS volume list returned by `OP_MOUNT_VOLUMES`.
    ///
    /// - Single volume (`volumes.len() == 1`): `ino = 1` maps directly to `(vol_id, "")`.
    /// - Multi-volume (`volumes.len() >= 2`): `ino = 1` is `VirtualRoot`, and each volume gets
    ///   a deduplicated synthetic subdirectory (`2..=N+1`) mapping to `(vol_id, "")`.
    pub fn new(volumes: &[MountedVolume]) -> Result<Self, FuseError> {
        if volumes.is_empty() {
            return Err(FuseError::InvalidConfig(
                "cannot initialize FUSE InodeTable with zero mounted volumes".to_string(),
            ));
        }

        let mut ino_to_entry = HashMap::new();
        let mut path_to_ino = HashMap::new();
        let guest_to_ino = HashMap::new();
        let mut synthetic_volumes = Vec::with_capacity(volumes.len());
        let mut synthetic_by_name = HashMap::new();
        let mut synthetic_by_ino = HashMap::new();

        if volumes.len() == 1 {
            let v = &volumes[0];
            ino_to_entry.insert(
                FUSE_ROOT_ID,
                InodeEntry {
                    identity: NodeIdentity::VolumePath {
                        vol_id: v.vol_id,
                        rel_path: String::new(),
                    },
                    aliases: vec![String::new()],
                    guest_ino: None,
                    nlookup: 1,
                    generation: 1,
                    pinned: true,
                },
            );
            path_to_ino.insert((v.vol_id, String::new()), FUSE_ROOT_ID);

            synthetic_volumes.push(SyntheticVolumeEntry {
                ino: FUSE_ROOT_ID,
                vol_id: v.vol_id,
                dir_name: "/".to_string(),
                original_name: v.name.clone(),
                uuid: v.uuid.clone(),
                dev_id: v.dev_id.clone(),
                capacity_bytes: v.capacity_bytes,
                free_bytes: v.free_bytes,
                block_size: v.block_size.max(4096),
                read_only: v.read_only,
            });
            synthetic_by_ino.insert(FUSE_ROOT_ID, 0);

            return Ok(Self {
                multi_volume: false,
                synthetic_volumes,
                synthetic_by_name,
                synthetic_by_ino,
                ino_to_entry,
                path_to_ino,
                guest_to_ino,
                next_ino: FIRST_DYNAMIC_INO,
                next_generation: 2,
            });
        }

        // Multi-volume mode: FUSE_ROOT_ID (1) is virtual root directory.
        ino_to_entry.insert(
            FUSE_ROOT_ID,
            InodeEntry {
                identity: NodeIdentity::VirtualRoot,
                aliases: Vec::new(),
                guest_ino: None,
                nlookup: 1,
                generation: 1,
                pinned: true,
            },
        );

        let raw_names: Vec<String> = volumes
            .iter()
            .map(|v| sanitize_volume_dir_name(&v.name, v.vol_id))
            .collect();
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for name in &raw_names {
            *name_counts.entry(name.clone()).or_insert(0) += 1;
        }

        let mut used_names = HashSet::new();
        for (idx, (v, base_name)) in volumes.iter().zip(raw_names.into_iter()).enumerate() {
            let synth_ino = FUSE_ROOT_ID + 1 + idx as u64;
            let needs_dedup = name_counts.get(base_name.as_str()).copied().unwrap_or(0) > 1
                || used_names.contains(&base_name);

            let dir_name = if !needs_dedup {
                base_name
            } else {
                let short_uuid = uuid_prefix_8(&v.uuid, v.vol_id);
                let candidate = format!("{base_name}_{short_uuid}");
                if !used_names.contains(&candidate) {
                    candidate
                } else {
                    let mut suffix = 2u32;
                    loop {
                        let c = format!("{candidate}_{suffix}");
                        if !used_names.contains(&c) {
                            break c;
                        }
                        suffix += 1;
                    }
                }
            };

            used_names.insert(dir_name.clone());

            ino_to_entry.insert(
                synth_ino,
                InodeEntry {
                    identity: NodeIdentity::VolumePath {
                        vol_id: v.vol_id,
                        rel_path: String::new(),
                    },
                    aliases: vec![String::new()],
                    guest_ino: None,
                    nlookup: 1,
                    generation: 1,
                    pinned: true,
                },
            );
            path_to_ino.insert((v.vol_id, String::new()), synth_ino);

            synthetic_by_name.insert(dir_name.clone(), idx);
            synthetic_by_ino.insert(synth_ino, idx);
            synthetic_volumes.push(SyntheticVolumeEntry {
                ino: synth_ino,
                vol_id: v.vol_id,
                dir_name,
                original_name: v.name.clone(),
                uuid: v.uuid.clone(),
                dev_id: v.dev_id.clone(),
                capacity_bytes: v.capacity_bytes,
                free_bytes: v.free_bytes,
                block_size: v.block_size.max(4096),
                read_only: v.read_only,
            });
        }

        let next_ino = FIRST_DYNAMIC_INO.max(FUSE_ROOT_ID + 1 + volumes.len() as u64);
        Ok(Self {
            multi_volume: true,
            synthetic_volumes,
            synthetic_by_name,
            synthetic_by_ino,
            ino_to_entry,
            path_to_ino,
            guest_to_ino,
            next_ino,
            next_generation: 2,
        })
    }

    pub fn is_multi_volume(&self) -> bool {
        self.multi_volume
    }

    pub fn synthetic_volumes(&self) -> &[SyntheticVolumeEntry] {
        &self.synthetic_volumes
    }

    pub fn synthetic_by_name(&self, name: &str) -> Option<&SyntheticVolumeEntry> {
        self.synthetic_by_name
            .get(name)
            .map(|&idx| &self.synthetic_volumes[idx])
    }

    pub fn synthetic_by_ino(&self, ino: u64) -> Option<&SyntheticVolumeEntry> {
        self.synthetic_by_ino
            .get(&ino)
            .map(|&idx| &self.synthetic_volumes[idx])
    }

    pub fn routed_volumes(&self) -> Vec<MountedVolumeRoute> {
        self.synthetic_volumes
            .iter()
            .map(|sv| MountedVolumeRoute {
                vol_id: sv.vol_id,
                name: sv.original_name.clone(),
                uuid: sv.uuid.clone(),
                dev_id: sv.dev_id.clone(),
                mount_subpath: if self.multi_volume {
                    format!("/{}", sv.dir_name)
                } else {
                    "/".to_string()
                },
                capacity_bytes: sv.capacity_bytes,
                free_bytes: sv.free_bytes,
                read_only: sv.read_only,
            })
            .collect()
    }

    /// Returns the `NodeIdentity` associated with `ino`, if known.
    pub fn get(&self, ino: u64) -> Option<&NodeIdentity> {
        self.ino_to_entry.get(&ino).map(|e| &e.identity)
    }

    /// Returns `(ino, generation)` for `(vol_id, rel_path)` (coalescing hardlinks via `guest_ino`),
    /// creating a new inode if absent. When `count_lookup` is true, increments `nlookup`.
    pub fn lookup_or_insert_with_guest(
        &mut self,
        vol_id: u32,
        rel_path: &str,
        guest_ino: u64,
        count_lookup: bool,
    ) -> (u64, u64) {
        let norm = normalize_rel_path(rel_path);
        if let Some(&ino) = self.path_to_ino.get(&(vol_id, norm.clone())) {
            if let Some(entry) = self.ino_to_entry.get_mut(&ino) {
                if count_lookup {
                    entry.nlookup = entry.nlookup.saturating_add(1);
                }
                if guest_ino != 0 && !entry.pinned && entry.guest_ino.is_none() {
                    entry.guest_ino = Some(guest_ino);
                    self.guest_to_ino.entry((vol_id, guest_ino)).or_insert(ino);
                }
                return (ino, entry.generation);
            }
        }

        if guest_ino != 0 {
            if let Some(&ino) = self.guest_to_ino.get(&(vol_id, guest_ino)) {
                if let Some(entry) = self.ino_to_entry.get_mut(&ino) {
                    if !entry.aliases.iter().any(|a| a == &norm) {
                        entry.aliases.push(norm.clone());
                    }
                    if count_lookup {
                        entry.nlookup = entry.nlookup.saturating_add(1);
                    }
                    self.path_to_ino.insert((vol_id, norm), ino);
                    return (ino, entry.generation);
                }
            }
        }

        let ino = self.next_ino;
        self.next_ino += 1;
        let gen = self.next_generation;
        self.next_generation += 1;

        self.path_to_ino.insert((vol_id, norm.clone()), ino);
        let recorded_guest = if guest_ino != 0 {
            self.guest_to_ino.insert((vol_id, guest_ino), ino);
            Some(guest_ino)
        } else {
            None
        };
        self.ino_to_entry.insert(
            ino,
            InodeEntry {
                identity: NodeIdentity::VolumePath {
                    vol_id,
                    rel_path: norm.clone(),
                },
                aliases: vec![norm],
                guest_ino: recorded_guest,
                nlookup: u64::from(count_lookup),
                generation: gen,
                pinned: false,
            },
        );
        (ino, gen)
    }

    /// Convenience wrapper around `lookup_or_insert_with_guest` when `guest_ino` is unknown (`0`).
    pub fn lookup_or_insert(
        &mut self,
        vol_id: u32,
        rel_path: &str,
        count_lookup: bool,
    ) -> (u64, u64) {
        self.lookup_or_insert_with_guest(vol_id, rel_path, 0, count_lookup)
    }

    /// Returns `true` when `guest_ino` is already registered under the same parent directory
    /// `parent_rel` with a different exact leaf filename and cannot be a distinct hardlink
    /// (`is_dir || nlink <= 1`). Prevents case-insensitive APFS/HFS+ lookups from aliasing a
    /// different-case variant to the same FUSE inode (which would cause Linux `vfs_rename` to
    /// short-circuit case-only renames as same-inode hardlink no-ops).
    pub fn has_different_case_sibling(
        &self,
        vol_id: u32,
        parent_rel: &str,
        name: &str,
        guest_ino: u64,
        nlink: u32,
        is_dir: bool,
    ) -> bool {
        if guest_ino == 0 || (!is_dir && nlink > 1) {
            return false;
        }
        let Some(&ino) = self.guest_to_ino.get(&(vol_id, guest_ino)) else {
            return false;
        };
        let Some(entry) = self.ino_to_entry.get(&ino) else {
            return false;
        };
        let norm_parent = normalize_rel_path(parent_rel);
        entry.aliases.iter().any(|alias| {
            let (alias_parent, alias_leaf) = match alias.rsplit_once('/') {
                Some((p, l)) => (p, l),
                None => ("", alias.as_str()),
            };
            alias_parent == norm_parent && alias_leaf != name
        })
    }

    /// Registers a newly created hardlink `new_rel` pointing to `existing_ino` (and records `guest_ino`).
    pub fn link_path(
        &mut self,
        vol_id: u32,
        new_rel: &str,
        existing_ino: u64,
        guest_ino: u64,
        count_lookup: bool,
    ) -> (u64, u64) {
        let norm = normalize_rel_path(new_rel);
        if let Some(entry) = self.ino_to_entry.get_mut(&existing_ino) {
            if matches!(entry.identity, NodeIdentity::VolumePath { vol_id: v, .. } if v == vol_id) {
                if !entry.aliases.iter().any(|a| a == &norm) {
                    entry.aliases.push(norm.clone());
                }
                if guest_ino != 0 && !entry.pinned && entry.guest_ino.is_none() {
                    entry.guest_ino = Some(guest_ino);
                    self.guest_to_ino
                        .entry((vol_id, guest_ino))
                        .or_insert(existing_ino);
                }
                if count_lookup {
                    entry.nlookup = entry.nlookup.saturating_add(1);
                }
                self.path_to_ino.insert((vol_id, norm), existing_ino);
                return (existing_ino, entry.generation);
            }
        }
        self.lookup_or_insert_with_guest(vol_id, &norm, guest_ino, count_lookup)
    }

    /// Looks up `(vol_id, rel_path)` without inserting or mutating `nlookup`.
    pub fn ino_for_path(&self, vol_id: u32, rel_path: &str) -> Option<u64> {
        let norm = normalize_rel_path(rel_path);
        self.path_to_ino.get(&(vol_id, norm)).copied()
    }

    /// Increments `nlookup` for an existing inode (e.g. a cache hit on `LOOKUP`).
    pub fn inc_lookup(&mut self, ino: u64) -> Option<u64> {
        let entry = self.ino_to_entry.get_mut(&ino)?;
        entry.nlookup = entry.nlookup.saturating_add(1);
        Some(entry.generation)
    }

    /// Returns the current `nlookup` refcount for testing/diagnostics.
    #[allow(dead_code)]
    pub fn nlookup(&self, ino: u64) -> Option<u64> {
        self.ino_to_entry.get(&ino).map(|e| e.nlookup)
    }

    /// Applies a kernel `FUSE_FORGET` / `FUSE_BATCH_FORGET` decrement.
    /// Pinned root / synthetic volume root inodes are never evicted.
    pub fn forget(&mut self, ino: u64, nlookup: u64) {
        let Some(entry) = self.ino_to_entry.get_mut(&ino) else {
            return;
        };
        if entry.pinned {
            entry.nlookup = entry.nlookup.saturating_sub(nlookup).max(1);
            return;
        }

        entry.nlookup = entry.nlookup.saturating_sub(nlookup);
        if entry.nlookup == 0 {
            if let Some(removed) = self.ino_to_entry.remove(&ino) {
                if let NodeIdentity::VolumePath { vol_id, rel_path } = removed.identity {
                    if self.path_to_ino.get(&(vol_id, rel_path.clone())) == Some(&ino) {
                        self.path_to_ino.remove(&(vol_id, rel_path));
                    }
                    for alias in removed.aliases {
                        if self.path_to_ino.get(&(vol_id, alias.clone())) == Some(&ino) {
                            self.path_to_ino.remove(&(vol_id, alias));
                        }
                    }
                    if let Some(gino) = removed.guest_ino {
                        if self.guest_to_ino.get(&(vol_id, gino)) == Some(&ino) {
                            self.guest_to_ino.remove(&(vol_id, gino));
                        }
                    }
                }
            }
        }
    }

    /// Detaches an unlinked path from `path_to_ino` and `entry.aliases`.
    /// If another hardlink alias remains, updates `entry.identity` to the surviving alias;
    /// otherwise detaches `(vol_id, guest_ino)` while keeping `ino_to_entry` alive until
    /// `FUSE_FORGET` drops `nlookup` to zero (preserving open file descriptors).
    pub fn unlink_path(&mut self, vol_id: u32, rel_path: &str) -> Option<u64> {
        let norm = normalize_rel_path(rel_path);
        let ino = self.path_to_ino.remove(&(vol_id, norm.clone()))?;
        if let Some(entry) = self.ino_to_entry.get_mut(&ino) {
            entry.aliases.retain(|a| a != &norm);
            if let Some(surviving) = entry.aliases.first().cloned() {
                entry.identity = NodeIdentity::VolumePath {
                    vol_id,
                    rel_path: surviving,
                };
            } else if let Some(gino) = entry.guest_ino.take() {
                if self.guest_to_ino.get(&(vol_id, gino)) == Some(&ino) {
                    self.guest_to_ino.remove(&(vol_id, gino));
                }
            }
        }
        Some(ino)
    }

    /// Updates `(vol_id, old_rel)` and any cached descendant paths `(vol_id, "old_rel/...")`
    /// to `(vol_id, new_rel)` / `(vol_id, "new_rel/...")` after `RENAME` / `RENAME2`.
    pub fn rename_path(&mut self, vol_id: u32, old_rel: &str, new_rel: &str) {
        let old_norm = normalize_rel_path(old_rel);
        let new_norm = normalize_rel_path(new_rel);
        if old_norm == new_norm {
            return;
        }
        // POSIX: if old and new are existing hard links to the same inode, rename() is a no-op.
        if let (Some(old_ino), Some(new_ino)) = (
            self.path_to_ino.get(&(vol_id, old_norm.clone())),
            self.path_to_ino.get(&(vol_id, new_norm.clone())),
        ) {
            if old_ino == new_ino {
                return;
            }
        }

        // Detach any overwritten target path at new_norm (and its descendants if directory).
        let _ = self.unlink_path(vol_id, &new_norm);
        let new_prefix = if new_norm.is_empty() {
            String::new()
        } else {
            format!("{new_norm}/")
        };

        let old_prefix = format!("{old_norm}/");
        let affected: Vec<(String, u64)> = self
            .path_to_ino
            .iter()
            .filter_map(|((v, p), &ino)| {
                if *v != vol_id {
                    return None;
                }
                if p == &old_norm || p.starts_with(&old_prefix) {
                    Some((p.clone(), ino))
                } else {
                    None
                }
            })
            .collect();

        // Remove overwritten descendants under new_norm if any stale mapping exists.
        if !new_prefix.is_empty() {
            let stale_new: Vec<String> = self
                .path_to_ino
                .keys()
                .filter_map(|(v, p)| {
                    if *v == vol_id && p.starts_with(&new_prefix) {
                        Some(p.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for p in stale_new {
                let _ = self.unlink_path(vol_id, &p);
            }
        }

        for (old_p, ino) in affected {
            self.path_to_ino.remove(&(vol_id, old_p.clone()));
            let updated_p = if old_p == old_norm {
                new_norm.clone()
            } else {
                let suffix = &old_p[old_prefix.len()..];
                if new_norm.is_empty() {
                    suffix.to_string()
                } else {
                    format!("{new_norm}/{suffix}")
                }
            };
            self.path_to_ino.insert((vol_id, updated_p.clone()), ino);
            if let Some(entry) = self.ino_to_entry.get_mut(&ino) {
                for alias in &mut entry.aliases {
                    if alias == &old_p {
                        *alias = updated_p.clone();
                    }
                }
                if !entry.aliases.iter().any(|a| a == &updated_p) {
                    entry.aliases.push(updated_p.clone());
                }
                if matches!(
                    &entry.identity,
                    NodeIdentity::VolumePath { vol_id: v, rel_path: rp } if *v == vol_id && rp == &old_p
                ) {
                    entry.identity = NodeIdentity::VolumePath {
                        vol_id,
                        rel_path: updated_p,
                    };
                }
            }
        }
    }

    /// Swaps two path mappings (`RENAME_EXCHANGE` / `RENAME_SWAP`).
    pub fn exchange_paths(&mut self, vol_id: u32, path_a: &str, path_b: &str) {
        let a = normalize_rel_path(path_a);
        let b = normalize_rel_path(path_b);
        if a == b {
            return;
        }
        let temp = format!(".__anymacfs_swap_tmp_{}", self.next_ino);
        self.rename_path(vol_id, &a, &temp);
        self.rename_path(vol_id, &b, &a);
        self.rename_path(vol_id, &temp, &b);
    }

    /// Updates the tracked `guest_ino` for an existing FUSE inode (e.g. after APFS `clonefile(2)`
    /// + atomic `rename(2)` replaces the backing destination vnode while preserving `fuse_ino`).
    pub fn update_guest_ino(&mut self, ino: u64, new_guest_ino: u64) {
        if new_guest_ino == 0 {
            return;
        }
        let Some(entry) = self.ino_to_entry.get_mut(&ino) else {
            return;
        };
        if entry.pinned {
            return;
        }
        let NodeIdentity::VolumePath { vol_id, .. } = entry.identity else {
            return;
        };
        if entry.guest_ino == Some(new_guest_ino) {
            return;
        }
        if let Some(old_gino) = entry.guest_ino.take() {
            if self.guest_to_ino.get(&(vol_id, old_gino)) == Some(&ino) {
                self.guest_to_ino.remove(&(vol_id, old_gino));
            }
        }
        entry.guest_ino = Some(new_guest_ino);
        self.guest_to_ino.insert((vol_id, new_guest_ino), ino);
    }

    pub fn len(&self) -> usize {
        self.ino_to_entry.len()
    }
}

/// Resolves a single child entry name relative to `parent_rel`.
pub fn join_rel_path(parent_rel: &str, name: &str) -> Result<String, i32> {
    if name.is_empty() || name.contains('/') || name.contains('\0') {
        return Err(22); // EINVAL
    }
    let parent = normalize_rel_path(parent_rel);
    if name == "." {
        return Ok(parent);
    }
    if name == ".." {
        if let Some(pos) = parent.rfind('/') {
            return Ok(parent[..pos].to_string());
        }
        return Ok(String::new());
    }
    if parent.is_empty() {
        Ok(name.to_string())
    } else {
        Ok(format!("{parent}/{name}"))
    }
}

/// Normalizes a volume-relative path by trimming leading/trailing slashes.
pub fn normalize_rel_path(path: &str) -> String {
    path.trim_matches('/').to_string()
}

fn sanitize_volume_dir_name(raw: &str, vol_id: u32) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\0' => '_',
            other => other,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("Volume_{vol_id}")
    } else {
        cleaned
    }
}

fn uuid_prefix_8(uuid: &str, vol_id: u32) -> String {
    let hex_only: String = uuid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if hex_only.is_empty() {
        format!("vol{vol_id}")
    } else {
        hex_only
    }
}

#[derive(Debug, Clone)]
pub struct CachedDentry {
    pub ino: u64,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
struct CachedAttr {
    attr: StatAttr,
    expires_at: Instant,
    /// Invalidated (e.g. by a write or child create/unlink): never served by `get_attr`, but the
    /// last known value stays available through `peek_attr_any` for write-behind time updates.
    stale: bool,
    /// `true` while `uid`/`mode`/`flags` are still authoritative within `expires_at` (preserved
    /// across child create/remove which only bump dir mtime, cleared on `invalidate_inode`).
    perm_valid: bool,
}

/// Authoritative child-name set of a directory whose full listing is known
/// (created by `MKDIR` on this mount, or fully enumerated via `READDIR(PLUS)` without any
/// concurrent namespace mutation).
///
/// Tracks both exact names and ASCII-lowercased reference counts so `dir_lacks` is safe on
/// both case-sensitive and case-insensitive APFS volumes.
#[derive(Debug)]
struct CompleteDir {
    names: HashSet<String>,
    lower_counts: HashMap<String, u32>,
    expires_at: Instant,
}

impl CompleteDir {
    fn from_names(names: HashSet<String>, expires_at: Instant) -> Self {
        let mut lower_counts = HashMap::with_capacity(names.len());
        for n in &names {
            if n.is_ascii() {
                *lower_counts.entry(n.to_ascii_lowercase()).or_insert(0) += 1;
            }
        }
        Self {
            names,
            lower_counts,
            expires_at,
        }
    }

    fn insert_name(&mut self, name: &str) -> bool {
        if self.names.insert(name.to_string()) {
            if name.is_ascii() {
                *self.lower_counts.entry(name.to_ascii_lowercase()).or_insert(0) += 1;
            }
            true
        } else {
            false
        }
    }

    fn remove_name(&mut self, name: &str) -> bool {
        if self.names.remove(name) {
            if name.is_ascii() {
                let lower = name.to_ascii_lowercase();
                if let Some(cnt) = self.lower_counts.get_mut(&lower) {
                    if *cnt <= 1 {
                        self.lower_counts.remove(&lower);
                    } else {
                        *cnt -= 1;
                    }
                }
            }
            true
        } else {
            false
        }
    }
}

/// Exclusive-mount local metadata cache (`dentry_cache`, `attr_cache`, `negative_cache`,
/// known-complete directories) with bounded capacity and precise updates on mutating operations.
///
/// Dentries only carry the child inode number; attributes live in `attr_cache` so that an
/// attribute invalidation (`WRITE`, `SETATTR`, ...) is O(1) and never needs a table scan.
///
/// `negative_cache` is bucketed by `(parent_ino, name.to_ascii_lowercase())` holding exact
/// `(name, expires_at)` pairs: exact lookups never false-hit across case on case-sensitive
/// volumes, while creating/renaming any case variant clears the whole bucket in O(1) for
/// case-insensitive APFS volumes.
#[derive(Debug, Default)]
pub struct MetadataCache {
    dentry_cache: HashMap<(u64, String), CachedDentry>,
    attr_cache: HashMap<u64, CachedAttr>,
    negative_cache: HashMap<(u64, String), Vec<(String, Instant)>>,
    complete_dirs: HashMap<u64, CompleteDir>,
    complete_names_total: usize,
    dir_snapshots: DirSnapshotCache,
    /// Bumped by every namespace mutation; lets a directory listing detect concurrent changes.
    mutation_seq: u64,
    /// Bumped by every inode attribute mutation (`WRITE`, `SETATTR`, `FALLOCATE`, `FLUSH`,
    /// `COPY_FILE_RANGE`, `OPEN(O_TRUNC)`, `SETXATTR`, `REMOVEXATTR`) as well as namespace
    /// mutations; prevents stale `READDIRPLUS` prefetch snapshots from overwriting fresher attrs.
    attr_version: AtomicU64,
}

impl MetadataCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `(ino, attr)` only when both the dentry and the child's attributes are fresh.
    pub fn get_dentry(&self, parent_ino: u64, name: &str, now: Instant) -> Option<(u64, StatAttr)> {
        let entry = self.dentry_cache.get(&(parent_ino, name.to_string()))?;
        if now >= entry.expires_at {
            return None;
        }
        let attr = self.get_attr(entry.ino, now)?;
        Some((entry.ino, attr))
    }

    pub fn is_negative(&self, parent_ino: u64, name: &str, now: Instant) -> bool {
        if !name.is_ascii() {
            return false;
        }
        let key = (parent_ino, name.to_ascii_lowercase());
        self.negative_cache
            .get(&key)
            .is_some_and(|bucket| bucket.iter().any(|(n, exp)| n == name && now < *exp))
    }

    /// `true` when `parent_ino` is a known-complete directory that cannot contain `name`
    /// (neither exact match nor ASCII case-folding match; non-ASCII conservatively falls through).
    pub fn dir_lacks(&self, parent_ino: u64, name: &str, now: Instant) -> bool {
        if !name.is_ascii() {
            return false;
        }
        self.complete_dirs.get(&parent_ino).is_some_and(|d| {
            now < d.expires_at && !d.lower_counts.contains_key(&name.to_ascii_lowercase())
        })
    }

    /// `true` when `parent_ino` is a known-complete directory that does NOT contain an entry with
    /// the exact byte-for-byte filename `name` (even if a case-folded variant exists).
    pub fn complete_dir_lacks_exact(&self, parent_ino: u64, name: &str, now: Instant) -> bool {
        self.complete_dirs
            .get(&parent_ino)
            .is_some_and(|d| now < d.expires_at && !d.names.contains(name))
    }

    #[allow(dead_code)]
    pub fn is_dir_complete(&self, dir_ino: u64, now: Instant) -> bool {
        self.complete_dirs
            .get(&dir_ino)
            .is_some_and(|d| now < d.expires_at)
    }

    /// `true` when a write to `ino` reaching `end_offset` requires updating `attr_cache`
    /// (either it is still fresh and must be marked stale, or its recorded size is smaller).
    pub fn needs_write_update(&self, ino: u64, end_offset: u64) -> bool {
        self.attr_cache
            .get(&ino)
            .is_some_and(|e| !e.stale || e.attr.size < end_offset)
    }

    /// Marks `ino`'s cached attributes stale and advances the remembered size to at least
    /// `end_offset` so `peek_attr_any` stays coherent for write-behind time updates.
    pub fn record_write_size(&mut self, ino: u64, end_offset: u64) {
        self.bump_attr_version();
        if let Some(e) = self.attr_cache.get_mut(&ino) {
            e.stale = true;
            if e.attr.size < end_offset {
                e.attr.size = end_offset;
            }
        }
    }

    /// `true` when a fresh (servable) attribute entry exists.
    pub fn has_attr(&self, ino: u64) -> bool {
        self.attr_cache.get(&ino).is_some_and(|e| !e.stale)
    }

    /// Last known attributes regardless of freshness (never use for authoritative answers).
    pub fn peek_attr_any(&self, ino: u64) -> Option<StatAttr> {
        self.attr_cache.get(&ino).map(|e| e.attr)
    }

    pub fn get_attr(&self, ino: u64, now: Instant) -> Option<StatAttr> {
        let entry = self.attr_cache.get(&ino)?;
        if !entry.stale && now < entry.expires_at {
            Some(entry.attr)
        } else {
            None
        }
    }

    /// Returns unexpired parent directory attributes for permission checks (`uid`/`mode`/`flags`),
    /// tolerating `stale` from child create/remove while respecting `invalidate_inode`.
    pub fn get_parent_perm_attr(&self, parent_ino: u64, now: Instant) -> Option<StatAttr> {
        let entry = self.attr_cache.get(&parent_ino)?;
        if entry.perm_valid && now < entry.expires_at {
            Some(entry.attr)
        } else {
            None
        }
    }

    fn clear_negative(&mut self, parent_ino: u64, name: &str) {
        if name.is_ascii() {
            self.negative_cache
                .remove(&(parent_ino, name.to_ascii_lowercase()));
        }
    }

    /// Records a positive lookup result (does not alter directory completeness: callers that
    /// create names must use `record_created`).
    pub fn insert_dentry(
        &mut self,
        parent_ino: u64,
        name: &str,
        ino: u64,
        attr: StatAttr,
        now: Instant,
    ) {
        self.maybe_prune(now);
        self.clear_negative(parent_ino, name);
        let key = (parent_ino, name.to_string());
        self.dentry_cache.insert(
            key,
            CachedDentry {
                ino,
                expires_at: now + ENTRY_TTL,
            },
        );
        self.attr_cache.insert(
            ino,
            CachedAttr {
                attr,
                expires_at: now + ATTR_TTL,
                stale: false,
                perm_valid: true,
            },
        );
    }

    pub fn insert_attr(&mut self, ino: u64, attr: StatAttr, now: Instant) {
        self.maybe_prune(now);
        self.attr_cache.insert(
            ino,
            CachedAttr {
                attr,
                expires_at: now + ATTR_TTL,
                stale: false,
                perm_valid: true,
            },
        );
    }

    pub fn insert_negative(&mut self, parent_ino: u64, name: &str, now: Instant) {
        self.maybe_prune(now);
        self.dentry_cache.remove(&(parent_ino, name.to_string()));
        if !name.is_ascii() {
            return;
        }
        let exp = now + NEGATIVE_TTL;
        let bucket = self
            .negative_cache
            .entry((parent_ino, name.to_ascii_lowercase()))
            .or_default();
        if let Some((_, existing_exp)) = bucket.iter_mut().find(|(n, _)| n == name) {
            *existing_exp = exp;
        } else {
            bucket.push((name.to_string(), exp));
        }
    }

    // ------------------------------------------------------------------
    // Known-complete directory tracking
    // ------------------------------------------------------------------

    /// Token to take **before** sending `OPENDIR` to the guest; a listing may only be promoted
    /// to complete if no namespace mutation happened since.
    pub fn listing_token(&self) -> u64 {
        self.mutation_seq
    }

    /// Monotonic attribute version bumped on inode attribute mutations (`WRITE`, `SETATTR`,
    /// `FALLOCATE`, `FLUSH`, etc.) and namespace mutations.
    #[inline]
    pub fn attr_version(&self) -> u64 {
        self.attr_version.load(Ordering::Acquire)
    }

    /// Lock-free bump of `attr_version` (usable under a shared read lock on `MetadataCache`).
    #[inline]
    pub fn bump_attr_version(&self) {
        self.attr_version.fetch_add(1, Ordering::AcqRel);
    }

    /// Invalidates all directory listing/completeness caches for `dir_ino` and advances
    /// `mutation_seq` / `attr_version` so subsequent lookups re-query the guest.
    pub fn invalidate_dir_listing(&mut self, dir_ino: u64) {
        self.mutation_seq += 1;
        self.bump_attr_version();
        self.drop_dir_state(dir_ino);
    }

    /// Returns a cached complete directory snapshot if fresh and matching `mutation_seq`.
    pub fn get_dir_snapshot(&self, dir_ino: u64, now: Instant) -> Option<(Arc<DirPrefetch>, u64)> {
        let token = self.mutation_seq;
        self.dir_snapshots
            .get(dir_ino, token, now)
            .map(|pf| (pf, token))
    }

    /// Inserts a complete (`start == 0 && eof == true`) directory snapshot if no namespace
    /// mutation occurred since `token`.
    pub fn insert_dir_snapshot(
        &mut self,
        dir_ino: u64,
        prefetch: Arc<DirPrefetch>,
        token: u64,
        now: Instant,
    ) -> bool {
        if token != self.mutation_seq {
            return false;
        }
        self.dir_snapshots.insert(dir_ino, prefetch, token, now)
    }

    /// Actively invalidates any cached directory snapshot for `dir_ino`.
    pub fn invalidate_dir_snapshot(&mut self, dir_ino: u64) {
        self.dir_snapshots.invalidate(dir_ino);
    }

    /// Promotes a fully enumerated directory to known-complete if nothing mutated since `token`.
    pub fn mark_dir_complete(
        &mut self,
        dir_ino: u64,
        names: HashSet<String>,
        token: u64,
        now: Instant,
    ) -> bool {
        if token != self.mutation_seq || names.len() > MAX_COMPLETE_DIR_NAMES {
            return false;
        }
        self.install_complete(dir_ino, names, now);
        true
    }

    /// A directory just created by `MKDIR` on this mount is known to be empty.
    pub fn mark_new_dir_empty(&mut self, dir_ino: u64, now: Instant) {
        self.install_complete(dir_ino, HashSet::new(), now);
    }

    fn install_complete(&mut self, dir_ino: u64, names: HashSet<String>, now: Instant) {
        if self.complete_dirs.len() >= MAX_COMPLETE_DIRS
            || self.complete_names_total + names.len() > MAX_COMPLETE_NAMES_TOTAL
        {
            self.complete_dirs.clear();
            self.complete_names_total = 0;
        }
        let count = names.len();
        self.complete_names_total += count;
        if let Some(old) = self.complete_dirs.insert(
            dir_ino,
            CompleteDir::from_names(names, now + COMPLETE_DIR_TTL),
        ) {
            self.complete_names_total = self.complete_names_total.saturating_sub(old.names.len());
        }
    }

    /// Drops directory completeness state for `dir_ino` (rmdir, replaced by rename, forget).
    pub fn drop_dir_state(&mut self, dir_ino: u64) {
        if let Some(old) = self.complete_dirs.remove(&dir_ino) {
            self.complete_names_total = self.complete_names_total.saturating_sub(old.names.len());
        }
        self.dir_snapshots.invalidate(dir_ino);
    }

    /// Drops everything cached for an inode the kernel no longer references.
    pub fn forget_inode(&mut self, ino: u64) {
        self.attr_cache.remove(&ino);
        self.drop_dir_state(ino);
    }

    fn complete_add(&mut self, parent_ino: u64, name: &str, now: Instant) {
        let expired = self
            .complete_dirs
            .get(&parent_ino)
            .is_some_and(|d| now >= d.expires_at);
        if expired {
            self.drop_dir_state(parent_ino);
            return;
        }
        if let Some(d) = self.complete_dirs.get_mut(&parent_ino) {
            if d.insert_name(name) {
                self.complete_names_total += 1;
            }
            d.expires_at = now + COMPLETE_DIR_TTL;
        }
    }

    fn complete_remove(&mut self, parent_ino: u64, name: &str) {
        if let Some(d) = self.complete_dirs.get_mut(&parent_ino) {
            if d.remove_name(name) {
                self.complete_names_total = self.complete_names_total.saturating_sub(1);
            }
        }
    }

    /// A name was created (create/mknod/mkdir/symlink/link): keeps the parent's name set exact
    /// and installs the positive dentry.
    pub fn record_created(
        &mut self,
        parent_ino: u64,
        name: &str,
        ino: u64,
        attr: StatAttr,
        now: Instant,
    ) {
        self.mutation_seq += 1;
        self.bump_attr_version();
        if let Some(e) = self.attr_cache.get_mut(&parent_ino) {
            e.stale = true;
        }
        self.dir_snapshots.invalidate(parent_ino);
        self.complete_add(parent_ino, name, now);
        self.insert_dentry(parent_ino, name, ino, attr, now);
    }

    /// A name was removed (unlink/rmdir). `removed_ino` loses its cached attributes (nlink
    /// changed or inode gone); a removed directory also loses its completeness state.
    pub fn record_removed(
        &mut self,
        parent_ino: u64,
        name: &str,
        removed_ino: Option<u64>,
        was_dir: bool,
    ) {
        self.mutation_seq += 1;
        self.bump_attr_version();
        self.invalidate_dir_entry(parent_ino, name, removed_ino);
        self.dir_snapshots.invalidate(parent_ino);
        self.complete_remove(parent_ino, name);
        if let (true, Some(ino)) = (was_dir, removed_ino) {
            self.drop_dir_state(ino);
        }
    }

    /// Updates caches after `RENAME`/`RENAME2`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_renamed(
        &mut self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
        moved_ino: Option<u64>,
        replaced_ino: Option<u64>,
        exchange: bool,
        now: Instant,
    ) {
        if !exchange && moved_ino.is_some() && moved_ino == replaced_ino {
            // POSIX: renaming a hardlink onto another hardlink of the same inode is a no-op.
            return;
        }
        self.mutation_seq += 1;
        self.bump_attr_version();
        self.invalidate_rename(
            old_parent,
            old_name,
            new_parent,
            new_name,
            moved_ino,
            replaced_ino,
        );
        self.dir_snapshots.invalidate(old_parent);
        self.dir_snapshots.invalidate(new_parent);
        if let Some(m) = moved_ino {
            self.dir_snapshots.invalidate(m);
        }
        if let Some(r) = replaced_ino {
            self.dir_snapshots.invalidate(r);
        }
        if exchange {
            self.complete_add(old_parent, old_name, now);
            self.complete_add(new_parent, new_name, now);
        } else {
            self.complete_remove(old_parent, old_name);
            self.complete_add(new_parent, new_name, now);
            if let Some(r) = replaced_ino {
                // A replaced directory is gone; a replaced file may stay referenced by handles.
                if Some(r) != moved_ino {
                    self.drop_dir_state(r);
                }
            }
        }
    }

    /// Actively invalidates cached attributes for `ino` (e.g., on `WRITE`, `SETATTR`, `FALLOCATE`,
    /// `SETXATTR`, `REMOVEXATTR`). Dentries pointing at `ino` need no scan: their attributes are
    /// served from `attr_cache`, so a missing attr already forces a fresh lookup.
    pub fn invalidate_inode(&mut self, ino: u64) {
        self.bump_attr_version();
        if let Some(e) = self.attr_cache.get_mut(&ino) {
            e.stale = true;
            e.perm_valid = false;
        }
    }

    /// Actively invalidates a single `(parent_ino, name)` entry and the parent directory's mtime/nlink.
    pub fn invalidate_dir_entry(&mut self, parent_ino: u64, name: &str, child_ino: Option<u64>) {
        let key = (parent_ino, name.to_string());
        if let Some(removed) = self.dentry_cache.remove(&key) {
            self.attr_cache.remove(&removed.ino);
        }
        self.clear_negative(parent_ino, name);
        if let Some(e) = self.attr_cache.get_mut(&parent_ino) {
            e.stale = true;
        }
        if let Some(c) = child_ino {
            self.invalidate_inode(c);
        }
    }

    /// Actively invalidates both source and destination entries on `RENAME` / `RENAME2`.
    pub fn invalidate_rename(
        &mut self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
        moved_ino: Option<u64>,
        replaced_ino: Option<u64>,
    ) {
        self.invalidate_dir_entry(old_parent, old_name, moved_ino);
        self.invalidate_dir_entry(new_parent, new_name, replaced_ino);
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.dentry_cache.clear();
        self.attr_cache.clear();
        self.negative_cache.clear();
        self.complete_dirs.clear();
        self.complete_names_total = 0;
        self.dir_snapshots.clear();
        self.mutation_seq += 1;
        self.bump_attr_version();
    }

    fn maybe_prune(&mut self, now: Instant) {
        if self.dentry_cache.len() > CACHE_PRUNE_THRESHOLD {
            self.dentry_cache.retain(|_, v| now < v.expires_at);
            if self.dentry_cache.len() > CACHE_HARD_CAP {
                self.dentry_cache.clear();
            }
        }
        if self.attr_cache.len() > CACHE_PRUNE_THRESHOLD {
            self.attr_cache.retain(|_, v| now < v.expires_at);
            if self.attr_cache.len() > CACHE_HARD_CAP {
                self.attr_cache.clear();
            }
        }
        if self.negative_cache.len() > CACHE_PRUNE_THRESHOLD {
            self.negative_cache.retain(|_, bucket| {
                bucket.retain(|(_, exp)| now < *exp);
                !bucket.is_empty()
            });
            if self.negative_cache.len() > CACHE_HARD_CAP {
                self.negative_cache.clear();
            }
        }
        if self.complete_dirs.len() > CACHE_PRUNE_THRESHOLD / 8 {
            let mut total = 0usize;
            self.complete_dirs.retain(|_, d| {
                let keep = now < d.expires_at;
                if keep {
                    total += d.names.len();
                }
                keep
            });
            self.complete_names_total = total;
        }
    }
}

// ============================================================================
// Per-Open-Handle Sequential Read Prefetch Cache
// ============================================================================

/// Default host-RAM prefetch window (`1 MiB`) fetched in one RPC once a sequential read stream
/// is detected (coalesces eight non-root `128 KiB` kernel `FUSE_READ` requests into one RPC).
pub const READ_PREFETCH_WINDOW: usize = 1024 * 1024;
/// Minimum read chunk size that participates in sequential stream detection.
/// On Windows, WinFsp's 64 KiB transaction buffer caps non-cached `cb_read` chunks at 60 KiB
/// (`61,440` bytes), so the threshold is 32 KiB (still well above 4K random reads).
#[cfg(target_os = "windows")]
pub const READ_PREFETCH_MIN_CHUNK: usize = 32 * 1024;
#[cfg(not(target_os = "windows"))]
pub const READ_PREFETCH_MIN_CHUNK: usize = 64 * 1024;
/// Consecutive contiguous reads on the same stripe required to arm prefetching.
pub const READ_PREFETCH_SEQ_THRESHOLD: u32 = 2;
/// Minimum contiguous sequential bytes required before arming stripe-0 prefetch
/// (2nd sequential `60 KiB` WinFsp read on Windows, or 2nd `128 KiB` read on Linux).
#[cfg(target_os = "windows")]
pub const READ_PREFETCH_ARM_BYTES: u64 = 120 * 1024;
#[cfg(not(target_os = "windows"))]
pub const READ_PREFETCH_ARM_BYTES: u64 = 256 * 1024;
/// Number of 1 MiB stripe-indexed prefetch slots per open handle (handles `iodepth=8`+
/// concurrent 1 MiB reads and 6-stripe lookahead without slot thrashing).
const READ_PREFETCH_SLOTS: usize = 32;
const READ_PREFETCH_SLOT_MASK: usize = READ_PREFETCH_SLOTS - 1;
/// Hard cap on concurrently allocated per-handle prefetch buffers (`128 * 1 MiB = 128 MiB`).
const MAX_ACTIVE_PREFETCH_BUFFERS: usize = 128;
/// Maximum number of recycled `1 MiB` prefetch buffers retained in [`PrefetchBufPool`].
pub const MAX_POOLED_PREFETCH_BUFFERS: usize = 128;
/// Maximum proactive read-ahead stripe depth on fast disk buses once streak >= 2.
pub const READ_PREFETCH_FAST_BUS_DEPTH: u64 = 6;

/// Free-list pool of recycled `1 MiB` (`READ_PREFETCH_WINDOW`) buffers.
///
/// Reuses buffers across stripe evictions and handle closes so musl/glibc does not repeatedly
/// `mmap`/`munmap` 256-page blocks (avoiding page-zeroing and TLB shootdowns per stripe).
#[derive(Debug)]
pub struct PrefetchBufPool {
    free: Mutex<Vec<Vec<u8>>>,
}

impl Default for PrefetchBufPool {
    fn default() -> Self {
        Self::new()
    }
}

impl PrefetchBufPool {
    pub fn new() -> Self {
        Self {
            free: Mutex::new(Vec::with_capacity(MAX_POOLED_PREFETCH_BUFFERS)),
        }
    }

    /// Takes a cleared buffer with at least `READ_PREFETCH_WINDOW` capacity from the pool,
    /// allocating a fresh `1 MiB` buffer only when the pool is empty.
    pub fn take(&self) -> Vec<u8> {
        if let Some(mut buf) = self.free.lock().unwrap().pop() {
            buf.clear();
            return buf;
        }
        Vec::with_capacity(READ_PREFETCH_WINDOW)
    }

    /// Returns a `1 MiB`-class buffer to the pool (up to `MAX_POOLED_PREFETCH_BUFFERS`).
    pub fn put(&self, mut buf: Vec<u8>) {
        if buf.capacity() >= READ_PREFETCH_WINDOW && buf.capacity() <= READ_PREFETCH_WINDOW * 2 {
            buf.clear();
            let mut free = self.free.lock().unwrap();
            if free.len() < MAX_POOLED_PREFETCH_BUFFERS {
                free.push(buf);
            }
        }
    }

    #[cfg(test)]
    pub fn pooled_len(&self) -> usize {
        self.free.lock().unwrap().len()
    }
}

/// Zero-extra-copy slice view into a prefetched `1 MiB` stripe buffer.
#[derive(Debug, Clone)]
pub struct HitSlice {
    pub buf: Arc<Vec<u8>>,
    pub offset: usize,
    pub len: usize,
}

impl HitSlice {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[self.offset..self.offset + self.len]
    }
}

/// Decision returned by [`HandleReadPrefetch::lookup_or_plan`].
#[derive(Debug, Clone)]
pub enum PrefetchLookup {
    /// Served directly from host RAM without copying into `resp_buf`.
    Hit(HitSlice),
    /// Another concurrent read on this handle is already fetching a window covering `offset`;
    /// caller should await [`HandleReadPrefetch::inflight_notify`] and re-check.
    WaitInflight,
    /// Sequential miss: caller should fetch `[offset .. offset + len)` in one RPC and call
    /// [`HandleReadPrefetch::complete_prefetch`] / [`HandleReadPrefetch::complete_prefetch_arc`]
    /// (or [`HandleReadPrefetch::abort_prefetch`] on error).
    FetchPrefetch { offset: u64, len: usize },
    /// Non-sequential, oversized (`>= 1 MiB`), or cap-limited read: issue a normal RPC directly.
    PassThrough,
}

struct PrefetchSlot {
    stripe: u64,
    buf_start: u64,
    buf: Option<Arc<Vec<u8>>>,
    eof: bool,
    last_end: Option<u64>,
    seq_reads: u32,
    contiguous_bytes: u64,
    inflight: Option<(u64, u64)>,
    holds_global_slot: bool,
}

impl PrefetchSlot {
    fn empty() -> Self {
        Self {
            stripe: u64::MAX,
            buf_start: 0,
            buf: None,
            eof: false,
            last_end: None,
            seq_reads: 0,
            contiguous_bytes: 0,
            inflight: None,
            holds_global_slot: false,
        }
    }

    #[inline]
    fn buf_len(&self) -> usize {
        self.buf.as_ref().map_or(0, |b| b.len())
    }

    #[inline]
    fn buf_is_empty(&self) -> bool {
        self.buf_len() == 0
    }

    fn take_recyclable(&mut self) -> Option<Vec<u8>> {
        let arc = self.buf.take()?;
        Arc::try_unwrap(arc).ok().filter(|v| v.capacity() > 0)
    }
}

struct HandlePrefetchInner {
    slots: [PrefetchSlot; READ_PREFETCH_SLOTS],
    armed: bool,
    /// Number of stripes that have completed sequentially on this handle.
    /// Once `>= 2` on `fast_disk_bus`, proactive prefetch widens from `N+1` to `N+1 ..= N+6`.
    completed_stripes: u32,
    /// End offset of the last sequential read (used for aligned `1 MiB` stripe-to-stripe detection).
    last_read_end: Option<u64>,
}

/// Per-open-handle 32-slot 1-MiB-stripe-indexed sequential read prefetch cache with single-flight
/// coalescing, zero-extra-copy `Arc<Vec<u8>>` slice replies, and multi-stripe `N+1 .. N+6`
/// proactive read-ahead.
pub struct HandleReadPrefetch {
    inner: Mutex<HandlePrefetchInner>,
    inflight_done: Notify,
    global_active: Arc<AtomicUsize>,
    buf_pool: Arc<PrefetchBufPool>,
    empty_buf: Arc<Vec<u8>>,
}

impl HandleReadPrefetch {
    pub fn new(global_active: Arc<AtomicUsize>, buf_pool: Arc<PrefetchBufPool>) -> Self {
        Self {
            inner: Mutex::new(HandlePrefetchInner {
                slots: std::array::from_fn(|_| PrefetchSlot::empty()),
                armed: false,
                completed_stripes: 0,
                last_read_end: None,
            }),
            inflight_done: Notify::new(),
            global_active,
            buf_pool,
            empty_buf: Arc::new(Vec::new()),
        }
    }

    pub fn inflight_notify(&self) -> &Notify {
        &self.inflight_done
    }

    #[inline]
    fn stripe_and_slot(offset: u64) -> (u64, usize) {
        let stripe = offset / READ_PREFETCH_WINDOW as u64;
        (stripe, (stripe as usize) & READ_PREFETCH_SLOT_MASK)
    }

    fn release_slot_locked(global_active: &AtomicUsize, slot: &mut PrefetchSlot) {
        if slot.holds_global_slot {
            slot.holds_global_slot = false;
            global_active.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn try_acquire_slot_locked(global_active: &AtomicUsize, slot: &mut PrefetchSlot) -> bool {
        if slot.holds_global_slot {
            return true;
        }
        let mut cur = global_active.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_ACTIVE_PREFETCH_BUFFERS {
                return false;
            }
            match global_active.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    slot.holds_global_slot = true;
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Pure non-blocking RAM hit check used by the inline sync fast-path.
    ///
    /// Never sets `inflight` or mutates miss state: if this returns `None`, the caller may
    /// safely fall through to async `op_read` (`lookup_or_plan`) without risk of self-deadlock.
    pub fn try_lookup_hit(&self, offset: u64, size: usize) -> Option<HitSlice> {
        let mut inner = self.inner.lock().unwrap();
        let (stripe, slot_idx) = Self::stripe_and_slot(offset);
        let slot = &mut inner.slots[slot_idx];
        if slot.stripe == stripe && (!slot.buf_is_empty() || slot.eof) {
            let buf_len = slot.buf_len();
            let buf_end = slot.buf_start.saturating_add(buf_len as u64);
            if offset >= slot.buf_start && offset < buf_end {
                let rel = (offset - slot.buf_start) as usize;
                let avail = buf_len - rel;
                if avail >= size || slot.eof {
                    let take = avail.min(size);
                    let buf_arc = Arc::clone(slot.buf.as_ref().unwrap());
                    if size >= READ_PREFETCH_MIN_CHUNK {
                        let end = offset.saturating_add(take as u64);
                        slot.last_end = Some(slot.last_end.map_or(end, |prev| prev.max(end)));
                        slot.seq_reads = slot
                            .seq_reads
                            .saturating_add(1)
                            .max(READ_PREFETCH_SEQ_THRESHOLD);
                        slot.contiguous_bytes =
                            slot.contiguous_bytes.saturating_add(take as u64).max(READ_PREFETCH_ARM_BYTES);
                        inner.armed = true;
                        inner.last_read_end = Some(inner.last_read_end.map_or(end, |prev| prev.max(end)));
                    }
                    return Some(HitSlice {
                        buf: buf_arc,
                        offset: rel,
                        len: take,
                    });
                }
            } else if slot.eof && offset == buf_end {
                return Some(HitSlice {
                    buf: Arc::clone(&self.empty_buf),
                    offset: 0,
                    len: 0,
                });
            }
        }
        None
    }

    /// Checks whether `(offset, size)` can be served immediately from RAM, should wait on an
    /// in-flight prefetch, should trigger a new stripe prefetch RPC, or should pass through.
    pub fn lookup_or_plan(
        &self,
        offset: u64,
        size: usize,
        known_file_size: Option<u64>,
    ) -> PrefetchLookup {
        let mut recycled: Option<Vec<u8>> = None;
        let result = {
            let mut inner = self.inner.lock().unwrap();
            let (stripe, slot_idx) = Self::stripe_and_slot(offset);

            // 1. Fast path: check cached buffer in the stripe's slot (including short-read EOF).
            {
                let slot = &mut inner.slots[slot_idx];
                if slot.stripe == stripe && (!slot.buf_is_empty() || slot.eof) {
                    let buf_len = slot.buf_len();
                    let buf_end = slot.buf_start.saturating_add(buf_len as u64);
                    if offset >= slot.buf_start && offset < buf_end {
                        let rel = (offset - slot.buf_start) as usize;
                        let avail = buf_len - rel;
                        if avail >= size || slot.eof {
                            let take = avail.min(size);
                            let buf_arc = Arc::clone(slot.buf.as_ref().unwrap());
                            if size >= READ_PREFETCH_MIN_CHUNK {
                                let end = offset.saturating_add(take as u64);
                                slot.last_end =
                                    Some(slot.last_end.map_or(end, |prev| prev.max(end)));
                                slot.seq_reads = slot
                                    .seq_reads
                                    .saturating_add(1)
                                    .max(READ_PREFETCH_SEQ_THRESHOLD);
                                slot.contiguous_bytes = slot
                                    .contiguous_bytes
                                    .saturating_add(take as u64)
                                    .max(READ_PREFETCH_ARM_BYTES);
                                inner.armed = true;
                                inner.last_read_end =
                                    Some(inner.last_read_end.map_or(end, |prev| prev.max(end)));
                            }
                            return PrefetchLookup::Hit(HitSlice {
                                buf: buf_arc,
                                offset: rel,
                                len: take,
                            });
                        }
                    } else if slot.eof && offset == buf_end {
                        return PrefetchLookup::Hit(HitSlice {
                            buf: Arc::clone(&self.empty_buf),
                            offset: 0,
                            len: 0,
                        });
                    }
                }

                // 2. Single-flight coalescing: wait if another worker on this handle is already
                // fetching a window in this stripe covering `offset`.
                if slot.stripe == stripe {
                    if let Some((inf_start, inf_end)) = slot.inflight {
                        if offset >= inf_start && offset < inf_end {
                            return PrefetchLookup::WaitInflight;
                        }
                    }
                }
            }

            // 3. Small (< 64 KiB) reads reset arming & stripe streak and pass through.
            if size < READ_PREFETCH_MIN_CHUNK {
                inner.armed = false;
                inner.completed_stripes = 0;
                inner.last_read_end = None;
                let slot = &mut inner.slots[slot_idx];
                if slot.stripe == stripe {
                    slot.seq_reads = 0;
                    slot.contiguous_bytes = 0;
                    slot.last_end = None;
                }
                return PrefetchLookup::PassThrough;
            }

            // 4. Full-window (1 MiB) aligned kernel reads: sequential misses arm ahead prefetching
            // (`N+1..=N+6`) so subsequent 1 MiB reads hit host RAM directly without extra copy.
            // Lone or non-sequential 1 MiB reads never arm prefetching.
            if size >= READ_PREFETCH_WINDOW {
                if size == READ_PREFETCH_WINDOW
                    && (offset & (READ_PREFETCH_WINDOW as u64 - 1)) == 0
                {
                    let end = offset.saturating_add(size as u64);
                    if inner.last_read_end == Some(offset) {
                        inner.armed = true;
                        inner.completed_stripes = inner.completed_stripes.max(2);
                    } else {
                        inner.armed = false;
                        inner.completed_stripes = 0;
                    }
                    inner.last_read_end = Some(end);
                } else {
                    inner.armed = false;
                    inner.completed_stripes = 0;
                    inner.last_read_end = None;
                }
                return PrefetchLookup::PassThrough;
            }

            // 5. Boundary-straddling unaligned reads pass through cleanly.
            let stripe_start = stripe.saturating_mul(READ_PREFETCH_WINDOW as u64);
            let stripe_end = stripe_start.saturating_add(READ_PREFETCH_WINDOW as u64);
            if offset.saturating_add(size as u64) > stripe_end {
                return PrefetchLookup::PassThrough;
            }

            // 6. Switch stripe slot if it currently holds an older stripe (skip if older stripe still inflight).
            let armed_before = inner.armed;
            let slot = &mut inner.slots[slot_idx];
            if slot.stripe != stripe {
                if slot.inflight.is_some() {
                    return PrefetchLookup::PassThrough;
                }
                recycled = slot.take_recyclable();
                slot.buf_start = 0;
                slot.eof = false;
                Self::release_slot_locked(&self.global_active, slot);
                slot.stripe = stripe;
                slot.seq_reads = 0;
                slot.contiguous_bytes = 0;
                slot.last_end = None;
            }

            // 7. Update per-stripe sequential streak and handle-level arming.
            if slot.last_end == Some(offset) {
                slot.seq_reads = slot.seq_reads.saturating_add(1);
                slot.contiguous_bytes = slot.contiguous_bytes.saturating_add(size as u64);
            } else {
                slot.seq_reads = 1;
                slot.contiguous_bytes = size as u64;
            }
            let read_end = offset.saturating_add(size as u64);
            slot.last_end = Some(read_end);
            let newly_armed = slot.seq_reads >= READ_PREFETCH_SEQ_THRESHOLD
                && slot.contiguous_bytes >= READ_PREFETCH_ARM_BYTES;

            let should_prefetch =
                (newly_armed || (armed_before && offset == stripe_start)) && slot.inflight.is_none();
            if !should_prefetch {
                inner.last_read_end = Some(read_end);
                if newly_armed {
                    inner.armed = true;
                }
                PrefetchLookup::PassThrough
            } else {
                // 8. Fetch from `offset` up to `stripe_end`, clamped to `known_file_size + 4 KiB` when
                // the file ends inside/at this stripe (and requiring `fetch_len > size`).
                let mut fetch_len = (stripe_end - offset) as usize;
                let mut skip = false;
                if let Some(file_size) = known_file_size {
                    if offset < file_size {
                        let rem_plus_margin = (file_size - offset).saturating_add(4096);
                        if rem_plus_margin < fetch_len as u64 {
                            fetch_len = (rem_plus_margin as usize).max(size);
                        }
                    } else {
                        skip = true;
                    }
                }

                if skip || fetch_len <= size || !Self::try_acquire_slot_locked(&self.global_active, slot)
                {
                    inner.last_read_end = Some(read_end);
                    if newly_armed {
                        inner.armed = true;
                    }
                    PrefetchLookup::PassThrough
                } else {
                    slot.inflight = Some((offset, offset.saturating_add(fetch_len as u64)));
                    inner.last_read_end = Some(read_end);
                    if newly_armed {
                        inner.armed = true;
                    }
                    PrefetchLookup::FetchPrefetch {
                        offset,
                        len: fetch_len,
                    }
                }
            }
        };
        if let Some(buf) = recycled {
            self.buf_pool.put(buf);
        }
        result
    }

    /// Reserves up to `depth` ahead stripes (`current_stripe + 1 ..= current_stripe + depth`)
    /// for proactive background read-ahead.
    ///
    /// On the first armed stripe (`completed_stripes < 2`) or slow buses (`!fast_disk_bus`),
    /// `depth = 1` (`N+1`). Once `completed_stripes >= 2` on `fast_disk_bus`, `depth = 4`
    /// (`N+1 ..= N+4`).
    pub fn reserve_ahead_stripes(
        &self,
        current_stripe: u64,
        fast_disk_bus: bool,
        known_file_size: Option<u64>,
    ) -> Vec<(u64, usize)> {
        let mut recycled: Vec<Vec<u8>> = Vec::new();
        let mut reserved: Vec<(u64, usize)> = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            if !inner.armed {
                return reserved;
            }
            let cur_slot_idx = (current_stripe as usize) & READ_PREFETCH_SLOT_MASK;
            let cur_slot = &inner.slots[cur_slot_idx];
            if cur_slot.stripe == current_stripe && cur_slot.eof {
                return reserved;
            }

            let depth = if fast_disk_bus && inner.completed_stripes >= 2 {
                READ_PREFETCH_FAST_BUS_DEPTH
            } else {
                1
            };

            for step in 1..=depth {
                let Some(next_stripe) = current_stripe.checked_add(step) else {
                    break;
                };
                let Some(next_offset) = next_stripe.checked_mul(READ_PREFETCH_WINDOW as u64) else {
                    break;
                };
                let fetch_len = match known_file_size {
                    Some(file_size) => {
                        if next_offset >= file_size {
                            break;
                        }
                        let rem_plus_margin = (file_size - next_offset).saturating_add(4096);
                        (READ_PREFETCH_WINDOW as u64).min(rem_plus_margin) as usize
                    }
                    None => READ_PREFETCH_WINDOW,
                };
                if fetch_len == 0 {
                    break;
                }

                let next_slot_idx = (next_stripe as usize) & READ_PREFETCH_SLOT_MASK;
                let slot = &mut inner.slots[next_slot_idx];
                if slot.stripe == next_stripe {
                    // Already cached or in-flight; if this cached stripe hit EOF, stop looking further ahead.
                    if slot.eof {
                        break;
                    }
                    continue;
                }
                if slot.inflight.is_some() {
                    continue;
                }
                let slot_free = slot.stripe == u64::MAX
                    || (slot.buf_is_empty() && !slot.eof)
                    || (slot.stripe < next_stripe
                        && slot.last_end.is_some_and(|le| {
                            le >= slot.buf_start.saturating_add(slot.buf_len() as u64)
                        }));
                if !slot_free {
                    continue;
                }
                if !Self::try_acquire_slot_locked(&self.global_active, slot) {
                    break;
                }

                if let Some(old) = slot.take_recyclable() {
                    recycled.push(old);
                }
                slot.stripe = next_stripe;
                slot.buf_start = next_offset;
                slot.eof = false;
                slot.last_end = None;
                slot.seq_reads = 0;
                slot.contiguous_bytes = 0;
                slot.inflight = Some((next_offset, next_offset.saturating_add(fetch_len as u64)));
                reserved.push((next_offset, fetch_len));
            }
        }
        for buf in recycled {
            self.buf_pool.put(buf);
        }
        reserved
    }

    /// Reserves next stripe `current_stripe + 1` for proactive background read-ahead.
    #[allow(dead_code)]
    pub fn reserve_next_stripe(
        &self,
        current_stripe: u64,
        known_file_size: Option<u64>,
    ) -> Option<(u64, usize)> {
        self.reserve_ahead_stripes(current_stripe, false, known_file_size)
            .into_iter()
            .next()
    }

    /// Commits a finished prefetch RPC (wrapped in `Arc<Vec<u8>>`) into host RAM (or discards it
    /// if `epoch_matched == false` or the stripe was replaced) and wakes any concurrent readers.
    pub fn complete_prefetch_arc(
        &self,
        fetch_offset: u64,
        requested_len: usize,
        data: Arc<Vec<u8>>,
        epoch_matched: bool,
    ) {
        let mut to_recycle: [Option<Vec<u8>>; 2] = [None, None];
        {
            let mut inner = self.inner.lock().unwrap();
            let (stripe, slot_idx) = Self::stripe_and_slot(fetch_offset);
            let mut committed = false;
            {
                let slot = &mut inner.slots[slot_idx];
                if slot.stripe == stripe {
                    slot.inflight = None;
                    if epoch_matched {
                        let hit_eof = data.len() < requested_len;
                        let is_empty = data.is_empty();
                        slot.buf_start = fetch_offset;
                        to_recycle[0] = slot.take_recyclable();
                        slot.buf = Some(data);
                        slot.eof = hit_eof;
                        if is_empty && !slot.eof {
                            to_recycle[1] = slot.take_recyclable();
                            Self::release_slot_locked(&self.global_active, slot);
                        } else {
                            committed = true;
                        }
                    } else {
                        to_recycle[0] = Arc::try_unwrap(data).ok().filter(|v| v.capacity() > 0);
                        to_recycle[1] = slot.take_recyclable();
                        slot.buf_start = 0;
                        slot.eof = false;
                        Self::release_slot_locked(&self.global_active, slot);
                    }
                } else {
                    to_recycle[0] = Arc::try_unwrap(data).ok().filter(|v| v.capacity() > 0);
                }
            }
            if committed {
                inner.completed_stripes = inner.completed_stripes.saturating_add(1);
            }
        }
        for buf in to_recycle.into_iter().flatten() {
            self.buf_pool.put(buf);
        }
        self.inflight_done.notify_waiters();
    }

    /// Commits a finished prefetch RPC into host RAM (or discards it if `epoch_matched == false`
    /// or the stripe was replaced) and wakes any concurrent readers waiting on this window.
    pub fn complete_prefetch(
        &self,
        fetch_offset: u64,
        requested_len: usize,
        data: Vec<u8>,
        epoch_matched: bool,
    ) {
        self.complete_prefetch_arc(fetch_offset, requested_len, Arc::new(data), epoch_matched);
    }

    /// Clears in-flight state for `fetch_offset`'s stripe after a failed or cancelled prefetch RPC
    /// and wakes waiters.
    pub fn abort_prefetch(&self, fetch_offset: u64) {
        {
            let mut inner = self.inner.lock().unwrap();
            let (stripe, slot_idx) = Self::stripe_and_slot(fetch_offset);
            let slot = &mut inner.slots[slot_idx];
            if slot.stripe == stripe {
                slot.inflight = None;
                if slot.buf_is_empty() && !slot.eof {
                    slot.stripe = u64::MAX;
                    slot.buf_start = 0;
                    Self::release_slot_locked(&self.global_active, slot);
                }
            }
        }
        self.inflight_done.notify_waiters();
    }

    /// Immediately invalidates and recycles all 32 stripe buffers for this handle.
    pub fn invalidate(&self) {
        let mut recycled: [Option<Vec<u8>>; READ_PREFETCH_SLOTS] = Default::default();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.armed = false;
            inner.completed_stripes = 0;
            inner.last_read_end = None;
            for (slot, dst) in inner.slots.iter_mut().zip(recycled.iter_mut()) {
                *dst = slot.take_recyclable();
                slot.buf_start = 0;
                slot.eof = false;
                slot.last_end = None;
                slot.seq_reads = 0;
                slot.contiguous_bytes = 0;
                if slot.inflight.is_none() {
                    slot.stripe = u64::MAX;
                    Self::release_slot_locked(&self.global_active, slot);
                }
            }
        }
        for buf in recycled.into_iter().flatten() {
            self.buf_pool.put(buf);
        }
    }
}

impl Drop for HandleReadPrefetch {
    fn drop(&mut self) {
        let mut recycled: [Option<Vec<u8>>; READ_PREFETCH_SLOTS] = Default::default();
        {
            let mut inner = self.inner.lock().unwrap();
            for (slot, dst) in inner.slots.iter_mut().zip(recycled.iter_mut()) {
                *dst = slot.take_recyclable();
                Self::release_slot_locked(&self.global_active, slot);
            }
        }
        for buf in recycled.into_iter().flatten() {
            self.buf_pool.put(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_vol(vol_id: u32, name: &str, uuid: &str) -> MountedVolume {
        MountedVolume {
            vol_id,
            name: name.to_string(),
            uuid: uuid.to_string(),
            fs_type: "apfs".to_string(),
            role: "Data".to_string(),
            dev_id: format!("disk3s{vol_id}"),
            guest_mount_path: format!("/Volumes/{name}_{vol_id}"),
            capacity_bytes: 1_000_000_000,
            free_bytes: 500_000_000,
            block_size: 4096,
            read_only: false,
        }
    }

    #[test]
    fn single_volume_maps_root_directly_and_refcounts_forget() {
        let vols = vec![make_vol(1, "Macintosh HD", "11112222-3333-4444")];
        let mut table = InodeTable::new(&vols).unwrap();

        assert!(!table.is_multi_volume());
        assert_eq!(
            table.get(FUSE_ROOT_ID),
            Some(&NodeIdentity::VolumePath {
                vol_id: 1,
                rel_path: String::new(),
            })
        );

        let (ino1, gen1) = table.lookup_or_insert(1, "/foo/bar.txt", true);
        assert!(ino1 >= FIRST_DYNAMIC_INO);
        assert_eq!(table.nlookup(ino1), Some(1));

        // Second lookup on same path returns identical inode and increments nlookup.
        let (ino2, gen2) = table.lookup_or_insert(1, "foo/bar.txt", true);
        assert_eq!(ino1, ino2);
        assert_eq!(gen1, gen2);
        assert_eq!(table.nlookup(ino1), Some(2));

        // Partial forget keeps inode alive.
        table.forget(ino1, 1);
        assert_eq!(table.nlookup(ino1), Some(1));
        assert!(table.get(ino1).is_some());

        // Final forget removes bijective entries.
        table.forget(ino1, 1);
        assert!(table.get(ino1).is_none());
        assert!(table.ino_for_path(1, "foo/bar.txt").is_none());

        // Root cannot be forgotten.
        table.forget(FUSE_ROOT_ID, 999);
        assert!(table.get(FUSE_ROOT_ID).is_some());
    }

    #[test]
    fn multi_volume_synthetic_root_and_dedup_names() {
        let vols = vec![
            make_vol(1, "Data", "AAAAAAAA-1111-2222"),
            make_vol(2, "Data", "BBBBBBBB-3333-4444"),
            make_vol(3, "Archive", "CCCCCCCC-5555-6666"),
        ];
        let mut table = InodeTable::new(&vols).unwrap();

        assert!(table.is_multi_volume());
        assert_eq!(table.get(FUSE_ROOT_ID), Some(&NodeIdentity::VirtualRoot));

        let v1 = table.synthetic_by_name("Data_AAAAAAAA").unwrap().clone();
        let v2 = table.synthetic_by_name("Data_BBBBBBBB").unwrap().clone();
        let v3 = table.synthetic_by_name("Archive").unwrap().clone();

        assert_ne!(v1.ino, v2.ino);
        assert_ne!(v2.ino, v3.ino);
        assert_eq!(v1.vol_id, 1);
        assert_eq!(v2.vol_id, 2);
        assert_eq!(v3.vol_id, 3);

        // Same relative path on two different volumes produces distinct inodes (zero collision).
        let (a_ino, _) = table.lookup_or_insert(1, "notes.txt", true);
        let (b_ino, _) = table.lookup_or_insert(2, "notes.txt", true);
        assert_ne!(a_ino, b_ino);

        // Synthetic volume roots cannot be forgotten.
        table.forget(v1.ino, 100);
        assert!(table.get(v1.ino).is_some());
    }

    #[test]
    fn rename_updates_directory_and_descendant_paths() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();

        let (dir_ino, _) = table.lookup_or_insert(1, "old_dir", true);
        let (child_ino, _) = table.lookup_or_insert(1, "old_dir/sub/file.bin", true);

        table.rename_path(1, "old_dir", "new_dir");

        assert!(table.ino_for_path(1, "old_dir").is_none());
        assert!(table.ino_for_path(1, "old_dir/sub/file.bin").is_none());
        assert_eq!(table.ino_for_path(1, "new_dir"), Some(dir_ino));
        assert_eq!(table.ino_for_path(1, "new_dir/sub/file.bin"), Some(child_ino));
        assert_eq!(
            table.get(child_ino),
            Some(&NodeIdentity::VolumePath {
                vol_id: 1,
                rel_path: "new_dir/sub/file.bin".to_string(),
            })
        );
    }

    #[test]
    fn metadata_cache_ttl_and_active_invalidation() {
        let mut cache = MetadataCache::new();
        let now = Instant::now();
        let attr = StatAttr {
            ino: 42,
            size: 123,
            mode: 0o100644,
            ..Default::default()
        };

        cache.insert_dentry(1, "hello.txt", 1024, attr, now);
        assert_eq!(cache.get_dentry(1, "hello.txt", now).unwrap().0, 1024);
        assert_eq!(cache.get_attr(1024, now).unwrap().size, 123);

        // Negative cache clears positive dentry.
        cache.insert_negative(1, "missing.txt", now);
        assert!(cache.is_negative(1, "missing.txt", now));
        assert!(!cache.is_negative(1, "missing.txt", now + NEGATIVE_TTL + Duration::from_secs(1)));

        // Active invalidation removes child attr, dentry, and parent attr immediately.
        cache.insert_attr(1, StatAttr { mode: 0o040755, ..Default::default() }, now);
        cache.invalidate_dir_entry(1, "hello.txt", Some(1024));
        assert!(cache.get_dentry(1, "hello.txt", now).is_none());
        assert!(cache.get_attr(1024, now).is_none());
        assert!(cache.get_attr(1, now).is_none());

        // Write invalidation removes inode attr and stale dentries pointing to it.
        cache.insert_dentry(1, "file.bin", 2048, attr, now);
        cache.invalidate_inode(2048);
        assert!(cache.get_attr(2048, now).is_none());
        assert!(cache.get_dentry(1, "file.bin", now).is_none());
    }

    #[test]
    fn hardlinks_share_inode_survive_unlink_and_clean_on_forget() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();

        // Two paths sharing APFS guest_ino = 50001 must coalesce to the exact same fuse_ino.
        let (ino_a, gen_a) = table.lookup_or_insert_with_guest(1, "orig.txt", 50001, true);
        let (ino_b, gen_b) = table.lookup_or_insert_with_guest(1, "hardlink.txt", 50001, true);
        assert_eq!(ino_a, ino_b);
        assert_eq!(gen_a, gen_b);
        assert_eq!(table.nlookup(ino_a), Some(2));
        assert_eq!(table.ino_for_path(1, "orig.txt"), Some(ino_a));
        assert_eq!(table.ino_for_path(1, "hardlink.txt"), Some(ino_a));

        // Explicit link_path also shares the inode.
        let (ino_c, _) = table.link_path(1, "dir/third.txt", ino_a, 50001, true);
        assert_eq!(ino_c, ino_a);
        assert_eq!(table.nlookup(ino_a), Some(3));

        // Unlinking primary path switches identity to surviving hardlink alias.
        assert_eq!(table.unlink_path(1, "orig.txt"), Some(ino_a));
        assert!(table.ino_for_path(1, "orig.txt").is_none());
        assert_eq!(table.ino_for_path(1, "hardlink.txt"), Some(ino_a));
        assert_eq!(
            table.get(ino_a),
            Some(&NodeIdentity::VolumePath {
                vol_id: 1,
                rel_path: "hardlink.txt".to_string(),
            })
        );

        // Partial forget decrements refcount but keeps remaining links.
        table.forget(ino_a, 2);
        assert_eq!(table.nlookup(ino_a), Some(1));
        assert_eq!(table.ino_for_path(1, "hardlink.txt"), Some(ino_a));

        // Final forget removes all aliases and guest_to_ino mapping.
        table.forget(ino_a, 1);
        assert!(table.get(ino_a).is_none());
        assert!(table.ino_for_path(1, "hardlink.txt").is_none());
        assert!(table.ino_for_path(1, "dir/third.txt").is_none());

        // New lookup with same guest_ino allocates a fresh fuse_ino after full eviction.
        let (ino_new, _) = table.lookup_or_insert_with_guest(1, "reused.txt", 50001, true);
        assert_ne!(ino_new, ino_a);
    }

    fn file_attr(ino: u64) -> StatAttr {
        StatAttr {
            ino,
            size: 1,
            mode: 0o100644,
            ..Default::default()
        }
    }

    fn names(list: &[&str]) -> HashSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn new_dir_is_known_empty_and_tracks_created_and_removed_names() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.mark_new_dir_empty(10, now);
        assert!(c.dir_lacks(10, "a", now));

        c.record_created(10, "a", 11, file_attr(1), now);
        assert!(!c.dir_lacks(10, "a", now));
        assert!(c.dir_lacks(10, "b", now));
        assert_eq!(c.get_dentry(10, "a", now).unwrap().0, 11);

        c.record_removed(10, "a", Some(11), false);
        assert!(c.dir_lacks(10, "a", now));
        assert!(c.get_dentry(10, "a", now).is_none());
        assert!(c.get_attr(11, now).is_none());

        // Unknown directories never answer authoritatively.
        assert!(!c.dir_lacks(99, "a", now));
    }

    #[test]
    fn listing_is_only_trusted_when_no_mutation_happened_since_token() {
        let mut c = MetadataCache::new();
        let now = Instant::now();

        let token = c.listing_token();
        assert!(c.mark_dir_complete(5, names(&["x", "y"]), token, now));
        assert!(c.dir_lacks(5, "z", now));
        assert!(!c.dir_lacks(5, "x", now));

        // A create anywhere between OPENDIR and EOF invalidates the proof.
        let token = c.listing_token();
        c.record_created(6, "q", 77, file_attr(2), now);
        assert!(!c.mark_dir_complete(8, names(&["a"]), token, now));
        assert!(!c.dir_lacks(8, "b", now));

        // So does an unlink, a rename and a clear.
        let token = c.listing_token();
        c.record_removed(6, "q", Some(77), false);
        assert!(!c.mark_dir_complete(8, names(&[]), token, now));
        let token = c.listing_token();
        c.record_renamed(6, "a", 6, "b", None, None, false, now);
        assert!(!c.mark_dir_complete(8, names(&[]), token, now));
        let token = c.listing_token();
        c.clear();
        assert!(!c.mark_dir_complete(8, names(&[]), token, now));
    }

    #[test]
    fn completeness_expires_and_mutations_refresh_it() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.mark_new_dir_empty(3, now);
        let late = now + COMPLETE_DIR_TTL + Duration::from_secs(1);
        assert!(!c.dir_lacks(3, "a", late));
        // A tracked mutation proves the set is still exact and renews the lease.
        let near_end = now + COMPLETE_DIR_TTL - Duration::from_secs(1);
        c.record_created(3, "a", 4, file_attr(1), near_end);
        assert!(c.dir_lacks(3, "b", near_end + COMPLETE_DIR_TTL - Duration::from_secs(1)));
    }

    #[test]
    fn rename_moves_names_between_complete_dirs_and_handles_replace_and_exchange() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.mark_dir_complete(1, names(&["a", "keep"]), c.listing_token(), now);
        c.mark_dir_complete(2, names(&["b", "sub"]), c.listing_token(), now);
        c.mark_new_dir_empty(30, now); // inode of directory "sub"

        // a (dir 1) -> a2 (dir 2)
        c.record_renamed(1, "a", 2, "a2", Some(100), None, false, now);
        assert!(c.dir_lacks(1, "a", now));
        assert!(!c.dir_lacks(1, "keep", now));
        assert!(!c.dir_lacks(2, "a2", now));

        // replacing directory "sub" (ino 30) by rename drops its completeness state
        c.record_renamed(1, "keep", 2, "sub", Some(101), Some(30), false, now);
        assert!(c.dir_lacks(1, "keep", now));
        assert!(!c.dir_lacks(2, "sub", now));
        assert!(!c.dir_lacks(30, "anything-is-unknown-now", now));

        // exchange keeps both names present on both sides
        c.record_renamed(2, "a2", 2, "b", Some(100), Some(102), true, now);
        assert!(!c.dir_lacks(2, "a2", now));
        assert!(!c.dir_lacks(2, "b", now));
    }

    #[test]
    fn rmdir_and_forget_drop_directory_state() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.mark_new_dir_empty(1, now);
        c.mark_new_dir_empty(40, now);
        c.record_created(1, "d", 40, StatAttr { mode: 0o040755, ino: 9, ..Default::default() }, now);
        assert!(c.dir_lacks(40, "x", now));

        c.record_removed(1, "d", Some(40), true);
        assert!(!c.dir_lacks(40, "x", now), "removed dir must not answer");
        assert!(c.dir_lacks(1, "d", now));

        c.mark_new_dir_empty(41, now);
        c.insert_attr(41, file_attr(1), now);
        c.forget_inode(41);
        assert!(!c.dir_lacks(41, "x", now));
        assert!(c.get_attr(41, now).is_none());
    }

    #[test]
    fn negative_entry_cleared_by_create_and_attr_invalidation_hides_stale_dentry() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.insert_negative(1, "n", now);
        assert!(c.is_negative(1, "n", now));
        c.record_created(1, "n", 50, file_attr(5), now);
        assert!(!c.is_negative(1, "n", now));
        assert!(c.get_dentry(1, "n", now).is_some());

        // a write invalidates the attributes in O(1); the dentry alone is never served
        c.invalidate_inode(50);
        assert!(c.get_dentry(1, "n", now).is_none());

        // hardlink: removing one name invalidates the shared inode attributes
        c.insert_dentry(1, "l1", 60, file_attr(6), now);
        c.insert_dentry(1, "l2", 60, file_attr(6), now);
        c.record_removed(1, "l1", Some(60), false);
        assert!(c.get_dentry(1, "l2", now).is_none(), "nlink changed: re-fetch attrs");
    }

    #[test]
    fn complete_dir_bookkeeping_stays_bounded() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        for ino in 0..(MAX_COMPLETE_DIRS as u64 + 10) {
            c.mark_new_dir_empty(ino + 1000, now);
        }
        assert!(c.complete_dirs.len() <= MAX_COMPLETE_DIRS);
        let huge: HashSet<String> = (0..MAX_COMPLETE_DIR_NAMES + 1).map(|i| i.to_string()).collect();
        assert!(!c.mark_dir_complete(1, huge, c.listing_token(), now));
    }

    #[test]
    fn case_insensitive_and_non_ascii_names_are_handled_safely() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.mark_new_dir_empty(10, now);

        // Negative cache remembers exact case, but creating a different-case variant clears it
        // in O(1) so case-insensitive APFS never observes a stale ENOENT.
        c.insert_negative(10, "foo.txt", now);
        assert!(c.is_negative(10, "foo.txt", now));
        assert!(!c.is_negative(10, "Foo.txt", now));

        c.record_created(10, "Foo.txt", 11, file_attr(1), now);
        assert!(!c.is_negative(10, "foo.txt", now));
        assert!(!c.dir_lacks(10, "Foo.txt", now));
        // Different-case lookup conservatively falls through to guest on complete dir.
        assert!(!c.dir_lacks(10, "foo.txt", now));
        // Truly absent ASCII name still short-circuits locally.
        assert!(c.dir_lacks(10, "bar.txt", now));
        // Non-ASCII names conservatively fall through (APFS/HFS+ Unicode normalization).
        assert!(!c.dir_lacks(10, "café.txt", now));
        c.insert_negative(10, "café.txt", now);
        assert!(!c.is_negative(10, "café.txt", now));

        // When both "Foo.txt" and "foo.txt" exist (case-sensitive volume), removing one keeps
        // the lowercase refcount > 0 until the last case variant is removed.
        c.record_created(10, "foo.txt", 12, file_attr(2), now);
        c.record_removed(10, "Foo.txt", Some(11), false);
        assert!(!c.dir_lacks(10, "FOO.TXT", now));
        c.record_removed(10, "foo.txt", Some(12), false);
        assert!(c.dir_lacks(10, "FOO.TXT", now));
    }

    #[test]
    fn expired_complete_dir_is_dropped_not_resurrected_on_mutation() {
        let mut c = MetadataCache::new();
        let now = Instant::now();
        c.mark_new_dir_empty(7, now);
        let expired = now + COMPLETE_DIR_TTL + Duration::from_secs(1);
        c.record_created(7, "late.txt", 8, file_attr(1), expired);
        assert!(!c.dir_lacks(7, "other.txt", expired));
        assert!(!c.is_dir_complete(7, expired));
    }

    #[test]
    fn handle_read_prefetch_arms_hits_clamps_eof_and_invalidates() {
        let active = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PrefetchBufPool::new());
        let pf = HandleReadPrefetch::new(Arc::clone(&active), Arc::clone(&pool));
        let file_size = 300 * 1024u64; // 300 KiB

        // Small 4K random read never arms prefetch.
        assert!(matches!(
            pf.lookup_or_plan(0, 4096, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        // Oversized >= 1 MiB read passes through without extra copy.
        assert!(matches!(
            pf.lookup_or_plan(0, READ_PREFETCH_WINDOW, Some(4 * 1024 * 1024)),
            PrefetchLookup::PassThrough
        ));

        // First 128 KiB chunk starts sequential streak (seq_reads = 1 -> pass through).
        assert!(matches!(
            pf.lookup_or_plan(0, 128 * 1024, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        // Second contiguous 128 KiB chunk arms prefetch clamped to remaining + 4 KiB margin.
        let plan = pf.lookup_or_plan(128 * 1024, 128 * 1024, Some(file_size));
        assert!(matches!(
            plan,
            PrefetchLookup::FetchPrefetch {
                offset,
                len,
            } if offset == 128 * 1024 && len == (300 - 128 + 4) * 1024
        ));
        assert_eq!(active.load(Ordering::Relaxed), 1);

        // Concurrent read inside in-flight range waits rather than duplicating RPC.
        assert!(matches!(
            pf.lookup_or_plan(256 * 1024, 128 * 1024, Some(file_size)),
            PrefetchLookup::WaitInflight
        ));

        // Guest returns short read (172 KiB < 176 KiB -> EOF recorded).
        let fetched: Vec<u8> = (0..(172 * 1024)).map(|i| (i & 0xff) as u8).collect();
        pf.complete_prefetch(128 * 1024, (300 - 128 + 4) * 1024, fetched.clone(), true);

        // Third chunk (256..384 KiB) hits RAM and cleanly returns exact 44 KiB tail.
        let PrefetchLookup::Hit(slice) = pf.lookup_or_plan(256 * 1024, 128 * 1024, Some(file_size))
        else {
            panic!("expected Hit");
        };
        assert_eq!(slice.len, 44 * 1024);
        assert_eq!(slice.as_slice(), &fetched[128 * 1024..]);
        drop(slice);

        // Exact EOF probe at 300 KiB returns 0 bytes from RAM.
        let PrefetchLookup::Hit(eof_slice) =
            pf.lookup_or_plan(file_size, 128 * 1024, Some(file_size))
        else {
            panic!("expected EOF Hit");
        };
        assert_eq!(eof_slice.len, 0);
        drop(eof_slice);

        // Invalidation clears buffer and releases global active slot.
        pf.invalidate();
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert!(matches!(
            pf.lookup_or_plan(128 * 1024, 128 * 1024, Some(file_size)),
            PrefetchLookup::PassThrough
        ));

        // Epoch mismatch during in-flight prefetch discards potentially stale bytes.
        assert!(matches!(
            pf.lookup_or_plan(256 * 1024, 128 * 1024, Some(4 * 1024 * 1024)),
            PrefetchLookup::FetchPrefetch {
                offset,
                len,
            } if offset == 256 * 1024 && len == READ_PREFETCH_WINDOW - 256 * 1024
        ));
        pf.complete_prefetch(
            256 * 1024,
            READ_PREFETCH_WINDOW - 256 * 1024,
            vec![0xAB; READ_PREFETCH_WINDOW - 256 * 1024],
            false,
        );
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert!(matches!(
            pf.lookup_or_plan(256 * 1024, 128 * 1024, Some(4 * 1024 * 1024)),
            PrefetchLookup::PassThrough
        ));
    }

    #[test]
    fn handle_read_prefetch_iodepth8_interleaved_stripes_no_thrashing() {
        let active = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PrefetchBufPool::new());
        let pf = HandleReadPrefetch::new(Arc::clone(&active), Arc::clone(&pool));
        let file_size = 8 * 1024 * 1024u64; // 8 MiB = 8 stripes x 8 x 128 KiB
        let chunk = 128 * 1024usize;
        let data: Vec<u8> = (0..file_size as usize)
            .map(|i| ((i >> 12) as u8).wrapping_mul(17).wrapping_add(i as u8))
            .collect();

        let mut rpcs = 0usize;
        let mut hits = 0usize;

        // Warm stripe 0 with two contiguous 128 KiB reads (arms handle), then interleave all
        // remaining 128 KiB chunks across all 8 stripes (simulating `fio --bs=1M --iodepth=8`).
        let mut schedule: Vec<u64> = Vec::with_capacity(64);
        schedule.push(0);
        schedule.push(chunk as u64);
        // Interleave first chunk of stripes 1..7, then remaining chunks round-robin across 0..7.
        for stripe in 1..8u64 {
            schedule.push(stripe * READ_PREFETCH_WINDOW as u64);
        }
        for sub in 1..8u64 {
            for stripe in 0..8u64 {
                let off = stripe * READ_PREFETCH_WINDOW as u64 + sub * chunk as u64;
                if stripe == 0 && sub == 1 {
                    continue; // already issued above
                }
                schedule.push(off);
            }
        }
        assert_eq!(schedule.len(), 64);

        for off in schedule {
            match pf.lookup_or_plan(off, chunk, Some(file_size)) {
                PrefetchLookup::Hit(slice) => {
                    hits += 1;
                    assert_eq!(slice.as_slice(), &data[off as usize..off as usize + chunk]);
                }
                PrefetchLookup::FetchPrefetch {
                    offset: foff,
                    len: flen,
                } => {
                    rpcs += 1;
                    let start = foff as usize;
                    let end = (start + flen).min(data.len());
                    let fetched = data[start..end].to_vec();
                    let expected = &data[off as usize..off as usize + chunk];
                    assert_eq!(&fetched[..chunk], expected);
                    pf.complete_prefetch(foff, flen, fetched, true);
                }
                PrefetchLookup::PassThrough => {
                    rpcs += 1;
                }
                PrefetchLookup::WaitInflight => panic!("unexpected WaitInflight in serial simulation"),
            }
        }

        assert!(
            rpcs <= 9,
            "8 MiB (64 x 128 KiB) interleaved across 8 stripes must require <= 9 RPCs, got {rpcs}"
        );
        assert_eq!(hits + rpcs, 64);
        assert_eq!(active.load(Ordering::Relaxed), 8);

        // Next 8 MiB (stripes 8..15) cleanly populate slots 8..15 with exact 8 RPCs.
        let file_size_16 = 16 * 1024 * 1024u64;
        let mut second_rpcs = 0usize;
        for sub in 0..8u64 {
            for stripe in 8..16u64 {
                let off = stripe * READ_PREFETCH_WINDOW as u64 + sub * chunk as u64;
                match pf.lookup_or_plan(off, chunk, Some(file_size_16)) {
                    PrefetchLookup::Hit(slice) => assert_eq!(slice.len, chunk),
                    PrefetchLookup::FetchPrefetch {
                        offset: foff,
                        len: flen,
                    } => {
                        second_rpcs += 1;
                        pf.complete_prefetch(foff, flen, vec![0x5A; flen], true);
                    }
                    PrefetchLookup::PassThrough => second_rpcs += 1,
                    PrefetchLookup::WaitInflight => panic!("unexpected WaitInflight"),
                }
            }
        }
        assert_eq!(second_rpcs, 8, "steady-state 8 MiB interleaved must cost exactly 8 RPCs");
        assert_eq!(active.load(Ordering::Relaxed), 16);

        pf.invalidate();
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn prefetch_buf_pool_recycles_buffers_up_to_cap_and_reuses_allocations() {
        let pool = Arc::new(PrefetchBufPool::new());
        let b1 = pool.take();
        assert!(b1.capacity() >= READ_PREFETCH_WINDOW);
        let ptr1 = b1.as_ptr();
        pool.put(b1);
        assert_eq!(pool.pooled_len(), 1);

        // Next take must return the exact recycled allocation.
        let b2 = pool.take();
        assert_eq!(b2.as_ptr(), ptr1);
        assert_eq!(pool.pooled_len(), 0);
        pool.put(b2);

        // Undersized buffers are never pooled; cap at MAX_POOLED_PREFETCH_BUFFERS (64).
        pool.put(Vec::with_capacity(4096));
        assert_eq!(pool.pooled_len(), 1);
        for _ in 0..(MAX_POOLED_PREFETCH_BUFFERS + 10) {
            pool.put(Vec::with_capacity(READ_PREFETCH_WINDOW));
        }
        assert_eq!(pool.pooled_len(), MAX_POOLED_PREFETCH_BUFFERS);

        // HandleReadPrefetch recycles buffers back into PrefetchBufPool on invalidate & drop.
        let pool2 = Arc::new(PrefetchBufPool::new());
        let active = Arc::new(AtomicUsize::new(0));
        {
            let pf = HandleReadPrefetch::new(Arc::clone(&active), Arc::clone(&pool2));
            assert!(matches!(
                pf.lookup_or_plan(0, 128 * 1024, Some(4 * 1024 * 1024)),
                PrefetchLookup::PassThrough
            ));
            assert!(matches!(
                pf.lookup_or_plan(128 * 1024, 128 * 1024, Some(4 * 1024 * 1024)),
                PrefetchLookup::FetchPrefetch {
                    offset,
                    len,
                } if offset == 128 * 1024 && len == READ_PREFETCH_WINDOW - 128 * 1024
            ));
            let mut buf = pool2.take();
            buf.resize(READ_PREFETCH_WINDOW - 128 * 1024, 0xAB);
            pf.complete_prefetch(128 * 1024, READ_PREFETCH_WINDOW - 128 * 1024, buf, true);
            assert_eq!(pool2.pooled_len(), 0);
            pf.invalidate();
            assert_eq!(pool2.pooled_len(), 1);
        }
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn handle_read_prefetch_reserves_next_stripe_without_thrashing_active_slots() {
        let active = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PrefetchBufPool::new());
        let pf = HandleReadPrefetch::new(Arc::clone(&active), Arc::clone(&pool));
        let file_size = 40 * 1024 * 1024u64;

        // Unarmed handle never reserves next stripe.
        assert_eq!(pf.reserve_next_stripe(0, Some(file_size)), None);

        // Arm handle on stripe 0.
        assert!(matches!(
            pf.lookup_or_plan(0, 128 * 1024, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        assert!(matches!(
            pf.lookup_or_plan(128 * 1024, 128 * 1024, Some(file_size)),
            PrefetchLookup::FetchPrefetch {
                offset,
                len,
            } if offset == 128 * 1024 && len == READ_PREFETCH_WINDOW - 128 * 1024
        ));

        // First armed stripe (completed_stripes == 0): even on fast_disk_bus, depth == 1 (stripe 1).
        assert_eq!(
            pf.reserve_ahead_stripes(0, true, Some(file_size)),
            vec![(READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW)]
        );
        assert_eq!(active.load(Ordering::Relaxed), 2);
        // Duplicate call while inflight returns empty.
        assert!(pf.reserve_ahead_stripes(0, true, Some(file_size)).is_empty());

        // Concurrent foreground reader at 1 MiB waits on inflight N+1 reservation.
        assert!(matches!(
            pf.lookup_or_plan(READ_PREFETCH_WINDOW as u64, 128 * 1024, Some(file_size)),
            PrefetchLookup::WaitInflight
        ));

        // Complete stripe 1 -> foreground hits RAM immediately via zero-copy HitSlice.
        let mut b1 = pool.take();
        b1.resize(READ_PREFETCH_WINDOW, 0x42);
        pf.complete_prefetch(READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW, b1, true);
        let PrefetchLookup::Hit(slice) =
            pf.lookup_or_plan(READ_PREFETCH_WINDOW as u64, 128 * 1024, Some(file_size))
        else {
            panic!("expected Hit on stripe 1");
        };
        assert_eq!(slice.len, 128 * 1024);
        assert!(slice.as_slice().iter().all(|&b| b == 0x42));
        drop(slice);

        // Past EOF (stripe 39 -> next stripe 40 at 40 MiB >= file_size) returns None.
        assert_eq!(pf.reserve_next_stripe(39, Some(file_size)), None);

        // Complete stripe 0 -> completed_stripes reaches 2!
        let mut b0 = pool.take();
        b0.resize(READ_PREFETCH_WINDOW - 128 * 1024, 0x11);
        pf.complete_prefetch(128 * 1024, READ_PREFETCH_WINDOW - 128 * 1024, b0, true);

        // Now on fast_disk_bus, reserve_ahead_stripes(1, true, ...) reserves N+1..=N+6 (stripes 2..=7)!
        let ahead = pf.reserve_ahead_stripes(1, true, Some(file_size));
        assert_eq!(
            ahead,
            vec![
                (2 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW),
                (3 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW),
                (4 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW),
                (5 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW),
                (6 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW),
                (7 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW),
            ]
        );
        for (off, _) in ahead {
            pf.abort_prefetch(off);
        }
        assert_eq!(active.load(Ordering::Relaxed), 2);

        // Verify slot 0 is NOT evicted by stripe 32 while stripe 0 is unconsumed,
        // then IS evicted cleanly once stripe 0 has been fully read up to 1 MiB.
        assert_eq!(
            pf.reserve_next_stripe(31, Some(file_size)),
            None,
            "unconsumed stripe 0 in slot 0 must not be evicted by stripe 32 prefetch"
        );
        // Consume the rest of stripe 0 up to 1 MiB.
        for sub in 2..8u64 {
            assert!(matches!(
                pf.lookup_or_plan(sub * 128 * 1024, 128 * 1024, Some(file_size)),
                PrefetchLookup::Hit(_)
            ));
        }
        assert_eq!(
            pf.reserve_next_stripe(31, Some(file_size)),
            Some((32 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW)),
            "fully consumed stripe 0 in slot 0 must be reclaimed and recycled for stripe 32"
        );
        assert_eq!(pool.pooled_len(), 1);

        pf.abort_prefetch(32 * READ_PREFETCH_WINDOW as u64);
        pf.invalidate();
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn handle_read_prefetch_1mib_aligned_arms_and_hits_without_4k_amplification() {
        let active = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PrefetchBufPool::new());
        let pf = HandleReadPrefetch::new(Arc::clone(&active), Arc::clone(&pool));
        let file_size = 16 * 1024 * 1024u64;

        // Random 4 KiB reads never arm prefetching or reserve ahead stripes.
        for off in [0u64, 4096 * 13, 4096 * 2, 4096 * 99] {
            assert!(matches!(
                pf.lookup_or_plan(off, 4096, Some(file_size)),
                PrefetchLookup::PassThrough
            ));
            assert!(pf.reserve_ahead_stripes(off / READ_PREFETCH_WINDOW as u64, true, Some(file_size)).is_empty());
        }
        assert_eq!(active.load(Ordering::Relaxed), 0);

        // Single 1 MiB aligned read does not arm yet (avoids amplifying a random 1 MiB read).
        assert!(matches!(
            pf.lookup_or_plan(0, READ_PREFETCH_WINDOW, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        assert!(pf.reserve_ahead_stripes(0, true, Some(file_size)).is_empty());

        // Second sequential 1 MiB aligned read arms N+1..=N+6 prefetching!
        assert!(matches!(
            pf.lookup_or_plan(READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        let ahead = pf.reserve_ahead_stripes(1, true, Some(file_size));
        assert_eq!(ahead.len(), READ_PREFETCH_FAST_BUS_DEPTH as usize);
        assert_eq!(ahead[0], (2 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW));
        assert_eq!(ahead[5], (7 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW));

        // Complete stripe 2 and verify subsequent 1 MiB aligned read hits RAM directly via HitSlice.
        let mut b2 = pool.take();
        b2.resize(READ_PREFETCH_WINDOW, 0x7A);
        pf.complete_prefetch(2 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW, b2, true);
        let PrefetchLookup::Hit(slice) =
            pf.lookup_or_plan(2 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW, Some(file_size))
        else {
            panic!("expected 1 MiB Hit on prefetched stripe 2");
        };
        assert_eq!(slice.len, READ_PREFETCH_WINDOW);
        assert!(slice.as_slice().iter().all(|&b| b == 0x7A));
        drop(slice);

        // Random 1 MiB jump disarms immediately; no ahead reservations occur.
        assert!(matches!(
            pf.lookup_or_plan(10 * READ_PREFETCH_WINDOW as u64, READ_PREFETCH_WINDOW, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        assert!(pf.reserve_ahead_stripes(10, true, Some(file_size)).is_empty());

        // Random 4 KiB read also keeps it disarmed.
        assert!(matches!(
            pf.lookup_or_plan(4096 * 7, 4096, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        assert!(pf.reserve_ahead_stripes(0, true, Some(file_size)).is_empty());

        for (off, _) in &ahead[1..] {
            pf.abort_prefetch(*off);
        }
        pf.invalidate();
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dir_snapshot_cache_respects_ttl_token_and_mutation_invalidation() {
        let mut cache = MetadataCache::new();
        let now = Instant::now();
        let token0 = cache.listing_token();

        let partial = Arc::new(DirPrefetch {
            start: 0,
            entries: vec![],
            eof: false,
            fetched_at: now,
            attr_version: cache.attr_version(),
        });
        assert!(
            !cache.insert_dir_snapshot(10, partial, token0, now),
            "non-EOF snapshot must not be cached"
        );

        let complete = Arc::new(DirPrefetch {
            start: 0,
            entries: vec![DirEntryPlus {
                ino: 100,
                off: 1,
                kind: anymacfs_proto::fs::FileKind::Regular,
                name: "a.txt".to_string(),
                attr: StatAttr::default(),
            }],
            eof: true,
            fetched_at: now,
            attr_version: cache.attr_version(),
        });
        assert!(cache.insert_dir_snapshot(10, Arc::clone(&complete), token0, now));
        assert!(cache.get_dir_snapshot(10, now).is_some());
        assert!(cache.get_dir_snapshot(10, now + ENTRY_TTL).is_none());

        // Namespace mutation invalidates directory snapshot and advances listing_token.
        cache.record_created(10, "b.txt", 101, StatAttr::default(), now);
        assert!(cache.get_dir_snapshot(10, now).is_none());
        assert!(
            !cache.insert_dir_snapshot(10, complete, token0, now),
            "stale listing_token must be rejected"
        );
    }

    #[test]
    fn inode_table_update_guest_ino_rebinds_without_changing_fuse_ino() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();

        let (ino, _) = table.lookup_or_insert_with_guest(1, "dst.bin", 500, true);
        table.update_guest_ino(ino, 900);

        // Old guest_ino 500 no longer coalesces to `ino`; new guest_ino 900 does.
        let (other, _) = table.lookup_or_insert_with_guest(1, "other.bin", 500, true);
        assert_ne!(other, ino);
        let (same, _) = table.lookup_or_insert_with_guest(1, "dst_link.bin", 900, true);
        assert_eq!(same, ino);
    }

    #[test]
    fn exchange_paths_updates_directory_descendants() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();

        let (dir_a, _) = table.lookup_or_insert(1, "dir_a", true);
        let (a_file, _) = table.lookup_or_insert(1, "dir_a/file1.txt", true);
        let (a_deep, _) = table.lookup_or_insert(1, "dir_a/sub/deep.txt", true);

        let (dir_b, _) = table.lookup_or_insert(1, "dir_b", true);
        let (b_file, _) = table.lookup_or_insert(1, "dir_b/file2.txt", true);

        // No-op when swapping a path with itself.
        table.exchange_paths(1, "dir_a", "dir_a");
        assert_eq!(table.ino_for_path(1, "dir_a"), Some(dir_a));

        table.exchange_paths(1, "dir_a", "dir_b");

        assert_eq!(table.ino_for_path(1, "dir_a"), Some(dir_b));
        assert_eq!(table.ino_for_path(1, "dir_b"), Some(dir_a));
        assert_eq!(table.ino_for_path(1, "dir_b/file1.txt"), Some(a_file));
        assert_eq!(table.ino_for_path(1, "dir_b/sub/deep.txt"), Some(a_deep));
        assert_eq!(table.ino_for_path(1, "dir_a/file2.txt"), Some(b_file));

        assert!(table.ino_for_path(1, "dir_a/file1.txt").is_none());
        assert!(table.ino_for_path(1, "dir_a/sub/deep.txt").is_none());
        assert!(table.ino_for_path(1, "dir_b/file2.txt").is_none());

        assert_eq!(
            table.get(a_deep),
            Some(&NodeIdentity::VolumePath {
                vol_id: 1,
                rel_path: "dir_b/sub/deep.txt".to_string(),
            })
        );
        assert_eq!(
            table.get(b_file),
            Some(&NodeIdentity::VolumePath {
                vol_id: 1,
                rel_path: "dir_a/file2.txt".to_string(),
            })
        );
    }

    #[test]
    fn rename_path_overwriting_existing_directory_detaches_descendants() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();

        let (src_dir, _) = table.lookup_or_insert(1, "src", true);
        let (src_child, _) = table.lookup_or_insert(1, "src/new_child.txt", true);

        let (dst_dir, _) = table.lookup_or_insert(1, "dst", true);
        let (dst_old_child, _) = table.lookup_or_insert(1, "dst/old_child.txt", true);
        let (dst_old_deep, _) = table.lookup_or_insert(1, "dst/old_sub/leaf.txt", true);

        table.rename_path(1, "src", "dst");

        // Source paths moved to destination.
        assert!(table.ino_for_path(1, "src").is_none());
        assert!(table.ino_for_path(1, "src/new_child.txt").is_none());
        assert_eq!(table.ino_for_path(1, "dst"), Some(src_dir));
        assert_eq!(table.ino_for_path(1, "dst/new_child.txt"), Some(src_child));

        // Overwritten destination descendants are detached from path_to_ino.
        assert!(table.ino_for_path(1, "dst/old_child.txt").is_none());
        assert!(table.ino_for_path(1, "dst/old_sub/leaf.txt").is_none());

        // Overwritten inodes stay alive until FUSE_FORGET drops nlookup to 0.
        assert!(table.get(dst_dir).is_some());
        assert!(table.get(dst_old_child).is_some());
        assert!(table.get(dst_old_deep).is_some());

        table.forget(dst_dir, 1);
        table.forget(dst_old_child, 1);
        table.forget(dst_old_deep, 1);
        assert!(table.get(dst_dir).is_none());
        assert!(table.get(dst_old_child).is_none());
        assert!(table.get(dst_old_deep).is_none());

        // Surviving moved nodes are unaffected by forgetting overwritten nodes.
        assert_eq!(table.ino_for_path(1, "dst"), Some(src_dir));
        assert_eq!(table.ino_for_path(1, "dst/new_child.txt"), Some(src_child));
    }

    #[test]
    fn metadata_cache_maybe_prune_threshold_and_hard_cap_eviction() {
        let mut cache = MetadataCache::new();
        let t0 = Instant::now();
        let attr = StatAttr {
            ino: 1,
            size: 16,
            mode: 0o100644,
            ..Default::default()
        };

        // 1. Prune threshold (> 16_384): expired entries are evicted while fresh entry survives.
        for i in 0..=(CACHE_PRUNE_THRESHOLD as u64) {
            cache.dentry_cache.insert(
                (1, format!("exp_{i}")),
                CachedDentry {
                    ino: 10_000 + i,
                    expires_at: t0 + ENTRY_TTL,
                },
            );
            cache.attr_cache.insert(
                10_000 + i,
                CachedAttr {
                    attr,
                    expires_at: t0 + ATTR_TTL,
                    stale: false,
                    perm_valid: true,
                },
            );
            cache
                .negative_cache
                .insert((1, format!("neg_{i}")), vec![(format!("neg_{i}"), t0 + NEGATIVE_TTL)]);
        }
        assert!(cache.dentry_cache.len() > CACHE_PRUNE_THRESHOLD);
        assert!(cache.attr_cache.len() > CACHE_PRUNE_THRESHOLD);
        assert!(cache.negative_cache.len() > CACHE_PRUNE_THRESHOLD);

        let after_ttl = t0 + ENTRY_TTL + Duration::from_secs(1);
        cache.insert_dentry(1, "fresh.txt", 999_999, attr, after_ttl);
        assert_eq!(cache.dentry_cache.len(), 1);
        assert_eq!(cache.attr_cache.len(), 1);
        assert_eq!(cache.negative_cache.len(), 0);
        assert_eq!(cache.get_dentry(1, "fresh.txt", after_ttl).unwrap().0, 999_999);

        // 2. Hard cap (> 65_536): even unexpired entries are cleared when exceeding CACHE_HARD_CAP.
        let mut cap_cache = MetadataCache::new();
        let now = Instant::now();
        for i in 0..=(CACHE_HARD_CAP as u64) {
            cap_cache.dentry_cache.insert(
                (1, format!("live_{i}")),
                CachedDentry {
                    ino: 20_000 + i,
                    expires_at: now + ENTRY_TTL,
                },
            );
            cap_cache.attr_cache.insert(
                20_000 + i,
                CachedAttr {
                    attr,
                    expires_at: now + ATTR_TTL,
                    stale: false,
                    perm_valid: true,
                },
            );
            cap_cache.negative_cache.insert(
                (1, format!("liveneg_{i}")),
                vec![(format!("liveneg_{i}"), now + NEGATIVE_TTL)],
            );
        }
        assert!(cap_cache.dentry_cache.len() > CACHE_HARD_CAP);
        assert!(cap_cache.attr_cache.len() > CACHE_HARD_CAP);
        assert!(cap_cache.negative_cache.len() > CACHE_HARD_CAP);

        // Inserting one more dentry triggers maybe_prune -> clears all > 65_536 tables, then inserts.
        cap_cache.insert_dentry(1, "survivor.txt", 777_777, attr, now);
        assert_eq!(cap_cache.dentry_cache.len(), 1);
        assert_eq!(cap_cache.attr_cache.len(), 1);
        assert_eq!(cap_cache.negative_cache.len(), 0);
        assert_eq!(cap_cache.get_dentry(1, "survivor.txt", now).unwrap().0, 777_777);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn handle_read_prefetch_concurrent_abort_and_invalidate_safety() {
        let active = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(PrefetchBufPool::new());
        let pf = Arc::new(HandleReadPrefetch::new(
            Arc::clone(&active),
            Arc::clone(&pool),
        ));
        let file_size = 16 * 1024 * 1024u64;

        // 1. Verify WaitInflight waiter wakes cleanly on abort_prefetch without hanging.
        assert!(matches!(
            pf.lookup_or_plan(0, 128 * 1024, Some(file_size)),
            PrefetchLookup::PassThrough
        ));
        let PrefetchLookup::FetchPrefetch { offset, .. } =
            pf.lookup_or_plan(128 * 1024, 128 * 1024, Some(file_size))
        else {
            panic!("expected FetchPrefetch");
        };
        assert_eq!(offset, 128 * 1024);

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let pf_wait = Arc::clone(&pf);
        let waiter = tokio::spawn(async move {
            let notified = pf_wait.inflight_notify().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            assert!(matches!(
                pf_wait.lookup_or_plan(256 * 1024, 128 * 1024, Some(file_size)),
                PrefetchLookup::WaitInflight
            ));
            let _ = ready_tx.send(());
            notified.await;
        });

        ready_rx.await.unwrap();
        pf.abort_prefetch(128 * 1024);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must wake on abort_prefetch")
            .unwrap();
        assert_eq!(active.load(Ordering::Relaxed), 0);

        // 2. Concurrent stress: readers, prefetchers (completing or aborting), and invalidators
        //    running simultaneously across stripes must never panic, deadlock, or leak active slots.
        let mut tasks = Vec::new();
        for tid in 0..4u64 {
            let pf_c = Arc::clone(&pf);
            let pool_c = Arc::clone(&pool);
            tasks.push(tokio::spawn(async move {
                for iter in 0..200u64 {
                    let stripe = (iter + tid * 3) % 12;
                    let off = stripe * READ_PREFETCH_WINDOW as u64 + ((iter % 4) * 128 * 1024);
                    let _ = pf_c.try_lookup_hit(off, 128 * 1024);
                    match pf_c.lookup_or_plan(off, 128 * 1024, Some(file_size)) {
                        PrefetchLookup::FetchPrefetch { offset: foff, len } => {
                            if (iter + tid) % 2 == 0 {
                                pf_c.abort_prefetch(foff);
                            } else {
                                let mut b = pool_c.take();
                                b.resize(len, (iter & 0xff) as u8);
                                pf_c.complete_prefetch(foff, len, b, (iter % 3) != 0);
                            }
                        }
                        PrefetchLookup::WaitInflight => {
                            tokio::task::yield_now().await;
                        }
                        PrefetchLookup::Hit(_) | PrefetchLookup::PassThrough => {}
                    }
                    let ahead = pf_c.reserve_ahead_stripes(stripe, true, Some(file_size));
                    for (aoff, alen) in ahead {
                        if (aoff / READ_PREFETCH_WINDOW as u64) % 2 == 0 {
                            pf_c.abort_prefetch(aoff);
                        } else {
                            let mut b = pool_c.take();
                            b.resize(alen, 0xCC);
                            pf_c.complete_prefetch(aoff, alen, b, true);
                        }
                    }
                    if iter % 7 == 0 {
                        pf_c.invalidate();
                    }
                }
            }));
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            for t in tasks {
                t.await.unwrap();
            }
        })
        .await
        .expect("concurrent prefetch abort/invalidate stress must not deadlock");

        pf.invalidate();
        assert_eq!(active.load(Ordering::Relaxed), 0);
        drop(pf);
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn same_inode_hardlink_rename_is_noop_in_inode_table_and_metadata_cache() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();

        // Create two hardlinks `dir/a` and `dir/b` pointing to the same guest inode (42).
        let (ino_a, _) = table.lookup_or_insert_with_guest(1, "dir/a", 42, true);
        let (ino_b, _) = table.lookup_or_insert_with_guest(1, "dir/b", 42, true);
        assert_eq!(ino_a, ino_b);

        // POSIX: rename(a, b) where a and b refer to the same inode is a no-op.
        table.rename_path(1, "dir/a", "dir/b");
        assert_eq!(table.ino_for_path(1, "dir/a"), Some(ino_a));
        assert_eq!(table.ino_for_path(1, "dir/b"), Some(ino_a));
        assert!(table.get(ino_a).is_some());

        // Unlinking one hardlink afterwards still leaves the other intact.
        assert_eq!(table.unlink_path(1, "dir/a"), Some(ino_a));
        assert_eq!(table.ino_for_path(1, "dir/a"), None);
        assert_eq!(table.ino_for_path(1, "dir/b"), Some(ino_a));

        // MetadataCache::record_renamed with same moved_ino and replaced_ino (non-exchange) is a no-op.
        let mut cache = MetadataCache::new();
        let now = Instant::now();
        let dir_ino = 500u64;
        let attr = StatAttr {
            ino: 42,
            size: 128,
            mode: 0o100644,
            nlink: 2,
            ..Default::default()
        };
        let names: HashSet<String> = ["a", "b"].into_iter().map(String::from).collect();
        let tok0 = cache.listing_token();
        assert!(cache.mark_dir_complete(dir_ino, names, tok0, now));
        cache.insert_dentry(dir_ino, "a", ino_a, attr, now);
        cache.insert_dentry(dir_ino, "b", ino_a, attr, now);

        cache.record_renamed(dir_ino, "a", dir_ino, "b", Some(ino_a), Some(ino_a), false, now);

        assert_eq!(cache.listing_token(), tok0);
        assert!(!cache.dir_lacks(dir_ino, "a", now));
        assert!(!cache.dir_lacks(dir_ino, "b", now));
        assert_eq!(cache.get_dentry(dir_ino, "a", now), Some((ino_a, attr)));
        assert_eq!(cache.get_dentry(dir_ino, "b", now), Some((ino_a, attr)));
    }

    #[test]
    fn different_case_sibling_detection_preserves_hardlinks_and_blocks_single_link_aliasing() {
        let vols = vec![make_vol(1, "Vol", "12345678")];
        let mut table = InodeTable::new(&vols).unwrap();
        let _ = table.lookup_or_insert_with_guest(1, "edges/CaseMixItem.txt", 77, true);

        // Single-link file (nlink=1) in same parent with different case -> blocked as case alias.
        assert!(table.has_different_case_sibling(1, "edges", "casemixitem.txt", 77, 1, false));
        // Exact same case -> not a different-case sibling.
        assert!(!table.has_different_case_sibling(1, "edges", "CaseMixItem.txt", 77, 1, false));
        // True multi-link hardlink (nlink=2) -> allowed so distinct hardlinks still coalesce.
        assert!(!table.has_different_case_sibling(1, "edges", "hl_other.txt", 77, 2, false));
        // Directory even with nlink >= 2 cannot have distinct hardlinks -> blocked as case alias.
        assert!(table.has_different_case_sibling(1, "edges", "casemixitem.txt", 77, 3, true));

        let mut cache = MetadataCache::new();
        let now = Instant::now();
        let names: HashSet<String> = ["CaseMixItem.txt"].into_iter().map(String::from).collect();
        assert!(cache.mark_dir_complete(900, names, cache.listing_token(), now));
        assert!(!cache.complete_dir_lacks_exact(900, "CaseMixItem.txt", now));
        assert!(cache.complete_dir_lacks_exact(900, "casemixitem.txt", now));
    }
}
