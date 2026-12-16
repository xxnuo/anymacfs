use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anymacfs_proto::control::MountedVolume;
use anymacfs_proto::fs::StatAttr;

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
const CACHE_PRUNE_THRESHOLD: usize = 16_384;
const CACHE_HARD_CAP: usize = 65_536;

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

    pub fn len(&self) -> usize {
        self.ino_to_entry.len()
    }
}

/// Resolves a single child entry name relative to `parent_rel`.
pub fn join_rel_path(parent_rel: &str, name: &str) -> Result<String, i32> {
    if name.is_empty() || name.contains('/') || name.contains('\0') {
        return Err(libc::EINVAL);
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
    pub attr: StatAttr,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
struct CachedAttr {
    attr: StatAttr,
    expires_at: Instant,
}

/// Exclusive-mount local metadata cache (`dentry_cache`, `attr_cache`, `negative_cache`)
/// with bounded capacity and active invalidation on mutating operations.
#[derive(Debug, Default)]
pub struct MetadataCache {
    dentry_cache: HashMap<(u64, String), CachedDentry>,
    attr_cache: HashMap<u64, CachedAttr>,
    negative_cache: HashMap<(u64, String), Instant>,
}

impl MetadataCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_dentry(&self, parent_ino: u64, name: &str, now: Instant) -> Option<(u64, StatAttr)> {
        let entry = self.dentry_cache.get(&(parent_ino, name.to_string()))?;
        if now < entry.expires_at {
            Some((entry.ino, entry.attr))
        } else {
            None
        }
    }

    pub fn is_negative(&self, parent_ino: u64, name: &str, now: Instant) -> bool {
        self.negative_cache
            .get(&(parent_ino, name.to_string()))
            .is_some_and(|&exp| now < exp)
    }

    pub fn get_attr(&self, ino: u64, now: Instant) -> Option<StatAttr> {
        let entry = self.attr_cache.get(&ino)?;
        if now < entry.expires_at {
            Some(entry.attr)
        } else {
            None
        }
    }

    pub fn insert_dentry(
        &mut self,
        parent_ino: u64,
        name: &str,
        ino: u64,
        attr: StatAttr,
        now: Instant,
    ) {
        self.maybe_prune(now);
        let key = (parent_ino, name.to_string());
        self.negative_cache.remove(&key);
        self.dentry_cache.insert(
            key,
            CachedDentry {
                ino,
                attr,
                expires_at: now + ENTRY_TTL,
            },
        );
        self.attr_cache.insert(
            ino,
            CachedAttr {
                attr,
                expires_at: now + ATTR_TTL,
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
            },
        );
    }

    pub fn insert_negative(&mut self, parent_ino: u64, name: &str, now: Instant) {
        self.maybe_prune(now);
        let key = (parent_ino, name.to_string());
        self.dentry_cache.remove(&key);
        self.negative_cache.insert(key, now + NEGATIVE_TTL);
    }

    /// Actively invalidates cached attributes for `ino` (e.g., on `WRITE`, `SETATTR`, `FALLOCATE`,
    /// `SETXATTR`, `REMOVEXATTR`). Also refreshes any cached dentries pointing to `ino` by
    /// removing them if `clear_dentries` is requested.
    pub fn invalidate_inode(&mut self, ino: u64) {
        self.attr_cache.remove(&ino);
        // Ensure stale StatAttr embedded in any dentry entry for `ino` is not served on lookup.
        self.dentry_cache.retain(|_, v| v.ino != ino);
    }

    /// Actively invalidates a single `(parent_ino, name)` entry and the parent directory's mtime/nlink.
    pub fn invalidate_dir_entry(&mut self, parent_ino: u64, name: &str, child_ino: Option<u64>) {
        let key = (parent_ino, name.to_string());
        if let Some(removed) = self.dentry_cache.remove(&key) {
            self.attr_cache.remove(&removed.ino);
        }
        self.negative_cache.remove(&key);
        self.attr_cache.remove(&parent_ino);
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
            self.negative_cache.retain(|_, &mut exp| now < exp);
            if self.negative_cache.len() > CACHE_HARD_CAP {
                self.negative_cache.clear();
            }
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
}
