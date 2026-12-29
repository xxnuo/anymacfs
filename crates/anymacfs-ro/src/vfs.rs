// SPDX-License-Identifier: Apache-2.0

//! Platform-independent read-only POSIX VFS over one or more mounted `atlas_fs_core::FileSystem`
//! volumes, using deterministic `u64` inode encoding and a bounded file-handle table.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use atlas_fs_core::fs::{
    DirBatch, DirProgress, FileSystem, Metadata, NodeId, NodeKind, Stream, Timestamp,
};
use atlas_fs_core::io::block::BlockSource;
use unicode_normalization::UnicodeNormalization;

use crate::container::RoVolumeInfo;
use crate::error::{Result, RoError};

/// Root inode ID mandated by Linux FUSE ABI.
pub const FUSE_ROOT_ID: u64 = 1;

/// Default upper bound on simultaneously open file handles.
pub const DEFAULT_MAX_OPEN_HANDLES: usize = 4096;

/// Number of independent `RwLock` shards for the open file-handle table.
const HANDLE_SHARDS: usize = 16;

/// Maximum number of active directories kept in the bounded LRU `readdir` snapshot cache.
const DIR_CACHE_CAPACITY: usize = 16;

/// Bit shift separating volume index tag from filesystem node ID in deterministic inodes.
/// Tag occupies bits 54..63 (values 1..=511); bit 63 marks fallback table inodes.
const NODE_ID_BITS: u32 = 54;
const NODE_ID_MASK: u64 = (1u64 << NODE_ID_BITS) - 1;
const MAX_INLINE_VOLUMES: usize = 511;
const FALLBACK_INO_BASE: u64 = 1u64 << 63;

/// POSIX file type bits (`S_IF*`).
const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

/// POSIX `access(2)` mode flags.
pub const ACCESS_R_OK: u32 = 4;
pub const ACCESS_W_OK: u32 = 2;
pub const ACCESS_X_OK: u32 = 1;

/// Options controlling permission synthesis and handle limits in [`RoVfs`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RoVfsOptions {
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    /// `0` selects [`DEFAULT_MAX_OPEN_HANDLES`].
    pub max_open_handles: usize,
}

/// Platform-independent file kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoFileKind {
    Directory,
    RegularFile,
    Symlink,
    Other,
}

impl From<NodeKind> for RoFileKind {
    fn from(kind: NodeKind) -> Self {
        match kind {
            NodeKind::Directory => RoFileKind::Directory,
            NodeKind::File => RoFileKind::RegularFile,
            NodeKind::Symlink => RoFileKind::Symlink,
            NodeKind::Other => RoFileKind::Other,
        }
    }
}

/// Platform-independent POSIX file attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: i64,
    pub atime_nsec: u32,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub ctime: i64,
    pub ctime_nsec: u32,
    pub crtime: i64,
    pub crtime_nsec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub blksize: u32,
    pub kind: RoFileKind,
}

/// One directory entry returned by [`RoVfs::readdir`] / [`RoVfs::readdirplus`].
///
/// `off` is a 1-based resume cursor (`offset` argument for the next call).
/// Entries do not include `.` or `..`; callers prepend them if desired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoDirEntry {
    pub ino: u64,
    pub off: u64,
    pub name: String,
    pub kind: RoFileKind,
    pub attr: Option<RoAttr>,
}

/// Filesystem capacity and block statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoStatFs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}

struct MountedVol {
    info: RoVolumeInfo,
    dir_name: String,
    synth_ino: u64,
    fs: Arc<dyn FileSystem>,
    root_node: NodeId,
}

struct OpenHandle {
    source: Arc<dyn BlockSource>,
    size: u64,
}

struct FallbackInodeEntry {
    vol_idx: usize,
    node: NodeId,
    nlookup: u64,
}

struct FallbackInodes {
    next_ino: u64,
    by_key: HashMap<(usize, u64), u64>,
    by_ino: HashMap<u64, FallbackInodeEntry>,
}

impl Default for FallbackInodes {
    fn default() -> Self {
        Self {
            next_ino: FALLBACK_INO_BASE,
            by_key: HashMap::new(),
            by_ino: HashMap::new(),
        }
    }
}

enum ResolvedInode {
    VirtualRoot,
    VolumeNode { vol_idx: usize, node: NodeId },
}

struct CachedDirEntry {
    node: NodeId,
    name: String,
    kind: RoFileKind,
}

#[derive(Default)]
struct DirSnapshotCache {
    /// Ordered from least-recently-used (front) to most-recently-used (back).
    entries: Vec<((usize, NodeId), Arc<[CachedDirEntry]>)>,
}

impl DirSnapshotCache {
    fn get(&mut self, key: (usize, NodeId)) -> Option<Arc<[CachedDirEntry]>> {
        let pos = self.entries.iter().position(|(k, _)| *k == key)?;
        let last = self.entries.len() - 1;
        if pos != last {
            self.entries[pos..].rotate_left(1);
        }
        Some(Arc::clone(&self.entries[last].1))
    }

    fn insert(&mut self, key: (usize, NodeId), snapshot: Arc<[CachedDirEntry]>) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries[pos].1 = snapshot;
            let last = self.entries.len() - 1;
            if pos != last {
                self.entries[pos..].rotate_left(1);
            }
            return;
        }
        if self.entries.len() >= DIR_CACHE_CAPACITY {
            self.entries.remove(0);
        }
        self.entries.push((key, snapshot));
    }
}

/// Read-only POSIX VFS over one or more mounted Apple volumes.
///
/// Inode mapping is deterministic and lock-free for all volumes with `vol_idx < 511`
/// and `node_id < 2^54`, keeping memory bounded regardless of directory tree size.
pub struct RoVfs {
    multi_volume: bool,
    vols: Vec<MountedVol>,
    volume_infos: Vec<RoVolumeInfo>,
    vol_by_name: HashMap<String, usize>,
    vol_by_synth_ino: HashMap<u64, usize>,
    opts: RoVfsOptions,
    max_open_handles: usize,
    next_fh: AtomicU64,
    handles: [RwLock<HashMap<u64, OpenHandle>>; HANDLE_SHARDS],
    open_handle_count: AtomicUsize,
    fallback_inodes: Mutex<FallbackInodes>,
    dir_parents: Mutex<HashMap<u64, u64>>,
    dir_cache: Mutex<DirSnapshotCache>,
}

impl RoVfs {
    pub fn new(volumes: Vec<(RoVolumeInfo, Arc<dyn FileSystem>)>, opts: RoVfsOptions) -> Result<Self> {
        if volumes.is_empty() {
            return Err(RoError::InvalidArgument(
                "RoVfs requires at least one mounted volume".to_string(),
            ));
        }

        let multi_volume = volumes.len() > 1;
        let max_open_handles = if opts.max_open_handles == 0 {
            DEFAULT_MAX_OPEN_HANDLES
        } else {
            opts.max_open_handles
        };

        let raw_names: Vec<String> = volumes
            .iter()
            .map(|(v, _)| sanitize_volume_dir_name(&v.name, v.vol_id))
            .collect();
        let mut name_counts: HashMap<String, usize> = HashMap::new();
        for name in &raw_names {
            *name_counts.entry(name.clone()).or_insert(0) += 1;
        }

        let mut used_names = HashSet::new();
        let mut vols = Vec::with_capacity(volumes.len());
        let mut volume_infos = Vec::with_capacity(volumes.len());
        let mut vol_by_name = HashMap::new();
        let mut vol_by_synth_ino = HashMap::new();

        for (idx, ((info, fs), base_name)) in volumes
            .into_iter()
            .zip(raw_names.into_iter())
            .enumerate()
        {
            let root_node = fs.root();
            let (dir_name, synth_ino) = if !multi_volume {
                ("/".to_string(), FUSE_ROOT_ID)
            } else {
                let needs_dedup = name_counts.get(base_name.as_str()).copied().unwrap_or(0) > 1
                    || used_names.contains(&base_name);
                let final_name = if !needs_dedup {
                    base_name
                } else {
                    let short = uuid_prefix_8(&info.uuid, info.vol_id);
                    let candidate = format!("{base_name}_{short}");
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
                used_names.insert(final_name.clone());
                let ino = FUSE_ROOT_ID + 1 + idx as u64;
                vol_by_name.insert(final_name.clone(), idx);
                vol_by_synth_ino.insert(ino, idx);
                (final_name, ino)
            };

            volume_infos.push(info.clone());
            vols.push(MountedVol {
                info,
                dir_name,
                synth_ino,
                fs,
                root_node,
            });
        }

        let mut dir_parents = HashMap::new();
        dir_parents.insert(FUSE_ROOT_ID, FUSE_ROOT_ID);
        if multi_volume {
            for vol in &vols {
                dir_parents.insert(vol.synth_ino, FUSE_ROOT_ID);
            }
        }

        Ok(Self {
            multi_volume,
            vols,
            volume_infos,
            vol_by_name,
            vol_by_synth_ino,
            opts,
            max_open_handles,
            next_fh: AtomicU64::new(1),
            handles: std::array::from_fn(|_| RwLock::new(HashMap::new())),
            open_handle_count: AtomicUsize::new(0),
            fallback_inodes: Mutex::new(FallbackInodes::default()),
            dir_parents: Mutex::new(dir_parents),
            dir_cache: Mutex::new(DirSnapshotCache::default()),
        })
    }

    pub fn is_multi_volume(&self) -> bool {
        self.multi_volume
    }

    pub fn volumes(&self) -> &[RoVolumeInfo] {
        &self.volume_infos
    }

    pub fn open_handle_count(&self) -> usize {
        self.open_handle_count.load(Ordering::Relaxed)
    }

    #[inline]
    fn handle_shard(&self, fh: u64) -> &RwLock<HashMap<u64, OpenHandle>> {
        &self.handles[(fh as usize) & (HANDLE_SHARDS - 1)]
    }

    /// Resolve `name` inside directory `parent`, performing NFC/NFD fallback lookup
    /// when an exact lookup misses.
    pub fn lookup(&self, parent: u64, name: &str) -> Result<(u64, RoAttr)> {
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return Err(RoError::NotFound(name.to_string()));
        }

        match self.resolve(parent)? {
            ResolvedInode::VirtualRoot => {
                if name == "." || name == ".." {
                    return Ok((FUSE_ROOT_ID, self.virtual_root_attr()));
                }
                let idx = self
                    .vol_by_name
                    .get(name)
                    .copied()
                    .or_else(|| {
                        let nfc: String = name.nfc().collect();
                        self.vol_by_name.get(&nfc).copied()
                    })
                    .or_else(|| {
                        let nfd: String = name.nfd().collect();
                        self.vol_by_name.get(&nfd).copied()
                    })
                    .ok_or_else(|| RoError::NotFound(name.to_string()))?;
                let vol = &self.vols[idx];
                let attr = self.volume_root_attr(vol);
                Ok((vol.synth_ino, attr))
            }
            ResolvedInode::VolumeNode { vol_idx, node } => {
                let vol = &self.vols[vol_idx];
                if name == "." {
                    let attr = self.volume_node_attr(vol_idx, parent, node)?;
                    return Ok((parent, attr));
                }
                if name == ".." {
                    if self.multi_volume && node == vol.root_node {
                        return Ok((FUSE_ROOT_ID, self.virtual_root_attr()));
                    }
                    if node == vol.root_node {
                        let attr = self.volume_node_attr(vol_idx, FUSE_ROOT_ID, node)?;
                        return Ok((FUSE_ROOT_ID, attr));
                    }
                    let parent_ino = {
                        let parents = self
                            .dir_parents
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        parents.get(&parent).copied()
                    };
                    if let Some(p_ino) = parent_ino {
                        if let Ok(attr) = self.getattr(p_ino) {
                            self.bump_fallback_nlookup(p_ino);
                            return Ok((p_ino, attr));
                        }
                    }
                    let attr = self.volume_node_attr(vol_idx, parent, node)?;
                    return Ok((parent, attr));
                }
                let child = lookup_nfc_nfd(vol.fs.as_ref(), node, name)?
                    .ok_or_else(|| RoError::NotFound(name.to_string()))?;
                let child_ino = self.encode_inode(vol_idx, child, true);
                let attr = self.volume_node_attr(vol_idx, child_ino, child)?;
                if attr.kind == RoFileKind::Directory {
                    self.record_dir_parent(child_ino, parent);
                }
                Ok((child_ino, attr))
            }
        }
    }

    pub fn getattr(&self, ino: u64) -> Result<RoAttr> {
        match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => Ok(self.virtual_root_attr()),
            ResolvedInode::VolumeNode { vol_idx, node } => {
                if self.multi_volume && node == self.vols[vol_idx].root_node {
                    return Ok(self.volume_root_attr(&self.vols[vol_idx]));
                }
                self.volume_node_attr(vol_idx, ino, node)
            }
        }
    }

    pub fn readdir(
        &self,
        dir_ino: u64,
        offset: u64,
        max_entries: usize,
    ) -> Result<Vec<RoDirEntry>> {
        self.read_dir_impl(dir_ino, offset, max_entries, false)
    }

    pub fn readdirplus(
        &self,
        dir_ino: u64,
        offset: u64,
        max_entries: usize,
    ) -> Result<Vec<RoDirEntry>> {
        self.read_dir_impl(dir_ino, offset, max_entries, true)
    }

    fn record_dir_parent(&self, child_ino: u64, parent_ino: u64) {
        if child_ino == FUSE_ROOT_ID || child_ino == parent_ino {
            return;
        }
        self.dir_parents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(child_ino, parent_ino);
    }

    fn record_dir_parents(&self, child_inos: &[u64], parent_ino: u64) {
        if child_inos.is_empty() {
            return;
        }
        let mut parents = self.dir_parents.lock().unwrap_or_else(|e| e.into_inner());
        for &child_ino in child_inos {
            if child_ino != FUSE_ROOT_ID && child_ino != parent_ino {
                parents.insert(child_ino, parent_ino);
            }
        }
    }

    fn bump_fallback_nlookup(&self, ino: u64) {
        if ino < FALLBACK_INO_BASE {
            return;
        }
        let mut fb = self.fallback_inodes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = fb.by_ino.get_mut(&ino) {
            entry.nlookup = entry.nlookup.saturating_add(1);
        }
    }

    fn load_dir_snapshot(&self, vol_idx: usize, node: NodeId) -> Result<Arc<[CachedDirEntry]>> {
        let key = (vol_idx, node);
        if let Some(hit) = self
            .dir_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return Ok(hit);
        }

        let vol = &self.vols[vol_idx];
        let mut stream = vol.fs.read_dir(node).map_err(RoError::from)?;
        let mut batch = DirBatch::with_capacity(256, 256 * 24);
        let mut collected = Vec::new();

        loop {
            batch.clear();
            let progress = stream.next_batch(&mut batch, 256).map_err(RoError::from)?;
            for entry in batch.iter() {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                collected.push(CachedDirEntry {
                    node: entry.node,
                    name: entry.name.to_string(),
                    kind: RoFileKind::from(entry.kind),
                });
            }
            if progress == DirProgress::Done {
                break;
            }
        }

        let snapshot: Arc<[CachedDirEntry]> = collected.into();
        self.dir_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, Arc::clone(&snapshot));
        Ok(snapshot)
    }

    /// Read all entries of `dir_ino` in a single `FileSystem::read_dir` stream pass.
    ///
    /// Unlike paginated [`Self::readdir`] / [`Self::readdirplus`], this never restarts the
    /// directory cursor when a directory contains more than 4096 entries, avoiding `O(N^2)` scans.
    pub fn read_dir_all(&self, dir_ino: u64, with_attr: bool) -> Result<Vec<RoDirEntry>> {
        match self.resolve(dir_ino)? {
            ResolvedInode::VirtualRoot => {
                let mut out = Vec::with_capacity(self.vols.len());
                for (idx, vol) in self.vols.iter().enumerate() {
                    let attr = with_attr.then(|| self.volume_root_attr(vol));
                    out.push(RoDirEntry {
                        ino: vol.synth_ino,
                        off: idx as u64 + 1,
                        name: vol.dir_name.clone(),
                        kind: RoFileKind::Directory,
                        attr,
                    });
                }
                Ok(out)
            }
            ResolvedInode::VolumeNode { vol_idx, node } => {
                let snapshot = self.load_dir_snapshot(vol_idx, node)?;
                let mut out = Vec::with_capacity(snapshot.len());
                let mut dir_children = Vec::new();
                for (idx, entry) in snapshot.iter().enumerate() {
                    let child_ino = self.encode_inode(vol_idx, entry.node, with_attr);
                    let attr = if with_attr {
                        Some(self.volume_node_attr(vol_idx, child_ino, entry.node)?)
                    } else {
                        None
                    };
                    if entry.kind == RoFileKind::Directory && child_ino != dir_ino {
                        dir_children.push(child_ino);
                    }
                    out.push(RoDirEntry {
                        ino: child_ino,
                        off: idx as u64 + 1,
                        name: entry.name.clone(),
                        kind: entry.kind,
                        attr,
                    });
                }
                self.record_dir_parents(&dir_children, dir_ino);
                Ok(out)
            }
        }
    }

    fn read_dir_impl(
        &self,
        dir_ino: u64,
        offset: u64,
        max_entries: usize,
        with_attr: bool,
    ) -> Result<Vec<RoDirEntry>> {
        let limit = if max_entries == 0 {
            4096
        } else {
            max_entries.min(4096)
        };

        match self.resolve(dir_ino)? {
            ResolvedInode::VirtualRoot => {
                let mut out = Vec::new();
                for (idx, vol) in self.vols.iter().enumerate() {
                    let cur = idx as u64;
                    if cur < offset {
                        continue;
                    }
                    if out.len() >= limit {
                        break;
                    }
                    let attr = with_attr.then(|| self.volume_root_attr(vol));
                    out.push(RoDirEntry {
                        ino: vol.synth_ino,
                        off: cur + 1,
                        name: vol.dir_name.clone(),
                        kind: RoFileKind::Directory,
                        attr,
                    });
                }
                Ok(out)
            }
            ResolvedInode::VolumeNode { vol_idx, node } => {
                let snapshot = self.load_dir_snapshot(vol_idx, node)?;
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                if start >= snapshot.len() {
                    return Ok(Vec::new());
                }
                let end = start.saturating_add(limit).min(snapshot.len());
                let slice = &snapshot[start..end];
                let mut out = Vec::with_capacity(slice.len());
                let mut dir_children = Vec::new();
                for (i, entry) in slice.iter().enumerate() {
                    let cur = offset + i as u64;
                    let child_ino = self.encode_inode(vol_idx, entry.node, with_attr);
                    let attr = if with_attr {
                        Some(self.volume_node_attr(vol_idx, child_ino, entry.node)?)
                    } else {
                        None
                    };
                    if entry.kind == RoFileKind::Directory && child_ino != dir_ino {
                        dir_children.push(child_ino);
                    }
                    out.push(RoDirEntry {
                        ino: child_ino,
                        off: cur + 1,
                        name: entry.name.clone(),
                        kind: entry.kind,
                        attr,
                    });
                }
                self.record_dir_parents(&dir_children, dir_ino);
                Ok(out)
            }
        }
    }

    /// Open a regular file or symlink for reading and return a handle ID (`fh`).
    pub fn open(&self, ino: u64) -> Result<u64> {
        let (vol_idx, node) = match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => return Err(RoError::IsADirectory(ino)),
            ResolvedInode::VolumeNode { vol_idx, node } => (vol_idx, node),
        };
        let vol = &self.vols[vol_idx];
        let src = vol.fs.open(node, Stream::Data).map_err(RoError::from)?;
        let size = src.len();

        let mut cur = self.open_handle_count.load(Ordering::Acquire);
        loop {
            if cur >= self.max_open_handles {
                return Err(RoError::TooManyOpenFiles(self.max_open_handles));
            }
            match self.open_handle_count.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        let mut handles = self
            .handle_shard(fh)
            .write()
            .unwrap_or_else(|e| e.into_inner());
        handles.insert(fh, OpenHandle { source: src, size });
        Ok(fh)
    }

    #[inline]
    fn lookup_handle(&self, fh: u64) -> Result<(Arc<dyn BlockSource>, u64)> {
        let handles = self
            .handle_shard(fh)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let h = handles
            .get(&fh)
            .ok_or_else(|| RoError::InvalidArgument(format!("unknown file handle {fh}")))?;
        Ok((Arc::clone(&h.source), h.size))
    }

    #[inline]
    fn read_from_source(source: &dyn BlockSource, offset: u64, dst: &mut [u8]) -> Result<()> {
        // Use read_bulk for larger reads so sequential streaming does not churn the LRU cache.
        if dst.len() >= 64 * 1024 {
            source.read_bulk(offset, dst).map_err(RoError::from)
        } else {
            source.read_at(offset, dst).map_err(RoError::from)
        }
    }

    /// Read bytes at `offset` directly into `dst` without allocating an intermediate `Vec`.
    ///
    /// Returns the actual number of bytes read (`Ok(0)` at or past EOF or when `dst` is empty).
    pub fn read_into(&self, fh: u64, offset: u64, dst: &mut [u8]) -> Result<usize> {
        let (source, file_len) = self.lookup_handle(fh)?;
        if dst.is_empty() || offset >= file_len {
            return Ok(0);
        }
        let remain = file_len - offset;
        let to_read = remain.min(dst.len() as u64) as usize;
        Self::read_from_source(source.as_ref(), offset, &mut dst[..to_read])?;
        Ok(to_read)
    }

    /// Read up to `size` bytes at `offset` from an open file handle.
    ///
    /// Returns a short (or empty) `Vec` when reading at or past EOF.
    pub fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>> {
        let (source, file_len) = self.lookup_handle(fh)?;
        if size == 0 || offset >= file_len {
            return Ok(Vec::new());
        }
        let remain = file_len - offset;
        let to_read = (remain.min(u64::from(size))).min(16 * 1024 * 1024) as usize;
        let mut buf = vec![0u8; to_read];
        Self::read_from_source(source.as_ref(), offset, &mut buf)?;
        Ok(buf)
    }

    /// Release a previously opened file handle.
    pub fn release(&self, fh: u64) {
        let removed = {
            let mut handles = self
                .handle_shard(fh)
                .write()
                .unwrap_or_else(|e| e.into_inner());
            handles.remove(&fh).is_some()
        };
        if removed {
            self.open_handle_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub fn readlink(&self, ino: u64) -> Result<String> {
        let (vol_idx, node) = match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => return Err(RoError::InvalidArgument("root is a directory".to_string())),
            ResolvedInode::VolumeNode { vol_idx, node } => (vol_idx, node),
        };
        let vol = &self.vols[vol_idx];
        let meta = vol.fs.metadata(node).map_err(RoError::from)?;
        if meta.kind != NodeKind::Symlink {
            return Err(RoError::InvalidArgument(format!(
                "node {ino} is not a symlink"
            )));
        }
        if let Some(target) = meta.link_target {
            return Ok(target);
        }
        let src = vol.fs.open(node, Stream::Data).map_err(RoError::from)?;
        let len = src.len().min(4096) as usize;
        let mut buf = vec![0u8; len];
        src.read_at(0, &mut buf).map_err(RoError::from)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    pub fn listxattr(&self, ino: u64) -> Result<Vec<String>> {
        match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => Ok(Vec::new()),
            ResolvedInode::VolumeNode { vol_idx, node } => {
                let vol = &self.vols[vol_idx];
                let list = vol.fs.xattrs(node).map_err(RoError::from)?;
                Ok(list.into_iter().map(|x| x.name).collect())
            }
        }
    }

    /// Query the byte length of extended attribute `name` without allocating its value.
    pub fn getxattr_size(&self, ino: u64, name: &str) -> Result<Option<u64>> {
        match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => Ok(None),
            ResolvedInode::VolumeNode { vol_idx, node } => {
                let vol = &self.vols[vol_idx];
                let list = vol.fs.xattrs(node).map_err(RoError::from)?;
                Ok(list.into_iter().find(|x| x.name == name).map(|x| x.size))
            }
        }
    }

    /// Read extended attribute `name` up to `max_bytes`.
    ///
    /// Returns `Ok(None)` when absent, or `Err(RoError::BufferTooSmall)` when the attribute
    /// value exceeds `max_bytes`.
    pub fn getxattr(&self, ino: u64, name: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => Ok(None),
            ResolvedInode::VolumeNode { vol_idx, node } => {
                let vol = &self.vols[vol_idx];
                match vol.fs.read_xattr(node, name, max_bytes) {
                    Ok(v) => Ok(v),
                    Err(atlas_fs_core::error::Error::Unsupported(msg)) => {
                        if let Ok(Some(size)) = self.getxattr_size(ino, name) {
                            if size > max_bytes as u64 {
                                let needed = usize::try_from(size)
                                    .unwrap_or(max_bytes.saturating_add(1));
                                return Err(RoError::BufferTooSmall {
                                    needed,
                                    max: max_bytes,
                                });
                            }
                        }
                        Err(RoError::Unsupported(msg.into_owned()))
                    }
                    Err(e) => Err(RoError::from(e)),
                }
            }
        }
    }

    pub fn statfs(&self, ino: u64) -> Result<RoStatFs> {
        match self.resolve(ino)? {
            ResolvedInode::VirtualRoot => {
                let bsize = 4096u32;
                let mut total_bytes = 0u64;
                let mut free_bytes = 0u64;
                for v in &self.vols {
                    total_bytes = total_bytes.saturating_add(v.info.capacity_bytes);
                    free_bytes = free_bytes.saturating_add(v.info.free_bytes);
                }
                let bs = u64::from(bsize);
                Ok(RoStatFs {
                    blocks: total_bytes / bs,
                    bfree: free_bytes / bs,
                    bavail: free_bytes / bs,
                    files: 0,
                    ffree: 0,
                    bsize,
                    namelen: 255,
                    frsize: bsize,
                })
            }
            ResolvedInode::VolumeNode { vol_idx, .. } => {
                let info = &self.vols[vol_idx].info;
                let bsize = info.block_size.max(4096);
                let bs = u64::from(bsize);
                Ok(RoStatFs {
                    blocks: info.capacity_bytes / bs,
                    bfree: info.free_bytes / bs,
                    bavail: info.free_bytes / bs,
                    files: 0,
                    ffree: 0,
                    bsize,
                    namelen: 255,
                    frsize: bsize,
                })
            }
        }
    }

    /// Check read-only POSIX access rights for `mask` (`R_OK`/`W_OK`/`X_OK`).
    pub fn access(&self, ino: u64, mask: u32, uid: u32, gid: u32) -> Result<()> {
        let attr = self.getattr(ino)?;
        if mask & ACCESS_W_OK != 0 {
            return Err(RoError::ReadOnly);
        }
        if mask == 0 || self.opts.ignore_permissions || uid == 0 {
            return Ok(());
        }
        let perm_bits = if uid == attr.uid {
            (attr.mode >> 6) & 0o7
        } else if gid == attr.gid {
            (attr.mode >> 3) & 0o7
        } else {
            attr.mode & 0o7
        };
        if (mask & ACCESS_R_OK != 0 && perm_bits & 0o4 == 0)
            || (mask & ACCESS_X_OK != 0 && perm_bits & 0o1 == 0)
        {
            return Err(RoError::PermissionDenied(format!("access denied on inode {ino}")));
        }
        Ok(())
    }

    /// Release kernel lookup references for fallback (out-of-inline-range) inodes
    /// and clean up cached parent-directory pointers.
    pub fn forget(&self, ino: u64, nlookup: u64) {
        if ino < FALLBACK_INO_BASE {
            if nlookup > 0 && ino != FUSE_ROOT_ID && !self.vol_by_synth_ino.contains_key(&ino) {
                self.dir_parents
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&ino);
            }
            return;
        }
        let mut fb = self.fallback_inodes.lock().unwrap_or_else(|e| e.into_inner());
        let remove = if let Some(entry) = fb.by_ino.get_mut(&ino) {
            entry.nlookup = entry.nlookup.saturating_sub(nlookup);
            entry.nlookup == 0
        } else {
            false
        };
        if remove {
            if let Some(entry) = fb.by_ino.remove(&ino) {
                fb.by_key.remove(&(entry.vol_idx, entry.node.0));
            }
            drop(fb);
            self.dir_parents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&ino);
        }
    }

    fn resolve(&self, ino: u64) -> Result<ResolvedInode> {
        if ino == FUSE_ROOT_ID {
            return if self.multi_volume {
                Ok(ResolvedInode::VirtualRoot)
            } else {
                Ok(ResolvedInode::VolumeNode {
                    vol_idx: 0,
                    node: self.vols[0].root_node,
                })
            };
        }
        if self.multi_volume {
            if let Some(&vol_idx) = self.vol_by_synth_ino.get(&ino) {
                return Ok(ResolvedInode::VolumeNode {
                    vol_idx,
                    node: self.vols[vol_idx].root_node,
                });
            }
        }
        if ino >= FALLBACK_INO_BASE {
            let fb = self.fallback_inodes.lock().unwrap_or_else(|e| e.into_inner());
            let entry = fb
                .by_ino
                .get(&ino)
                .ok_or_else(|| RoError::NotFound(format!("inode {ino}")))?;
            return Ok(ResolvedInode::VolumeNode {
                vol_idx: entry.vol_idx,
                node: entry.node,
            });
        }
        let tag = ino >> NODE_ID_BITS;
        let raw_node = ino & NODE_ID_MASK;
        if tag == 0 {
            return Err(RoError::NotFound(format!("inode {ino}")));
        }
        let vol_idx = (tag - 1) as usize;
        if vol_idx >= self.vols.len() {
            return Err(RoError::NotFound(format!("inode {ino}")));
        }
        Ok(ResolvedInode::VolumeNode {
            vol_idx,
            node: NodeId(raw_node),
        })
    }

    fn encode_inode(&self, vol_idx: usize, node: NodeId, add_lookup: bool) -> u64 {
        let vol = &self.vols[vol_idx];
        if node == vol.root_node {
            return vol.synth_ino;
        }
        if vol_idx < MAX_INLINE_VOLUMES && node.0 <= NODE_ID_MASK {
            return ((vol_idx as u64 + 1) << NODE_ID_BITS) | node.0;
        }
        let mut fb = self.fallback_inodes.lock().unwrap_or_else(|e| e.into_inner());
        let key = (vol_idx, node.0);
        if let Some(&existing) = fb.by_key.get(&key) {
            if add_lookup {
                if let Some(entry) = fb.by_ino.get_mut(&existing) {
                    entry.nlookup = entry.nlookup.saturating_add(1);
                }
            }
            return existing;
        }
        let ino = fb.next_ino;
        fb.next_ino = fb.next_ino.saturating_add(1);
        fb.by_key.insert(key, ino);
        fb.by_ino.insert(
            ino,
            FallbackInodeEntry {
                vol_idx,
                node,
                nlookup: u64::from(add_lookup),
            },
        );
        ino
    }

    fn virtual_root_attr(&self) -> RoAttr {
        RoAttr {
            ino: FUSE_ROOT_ID,
            size: 0,
            blocks: 0,
            atime: 0,
            atime_nsec: 0,
            mtime: 0,
            mtime_nsec: 0,
            ctime: 0,
            ctime_nsec: 0,
            crtime: 0,
            crtime_nsec: 0,
            mode: S_IFDIR | 0o555,
            nlink: 2 + self.vols.len() as u32,
            uid: self.opts.puid,
            gid: self.opts.pgid,
            blksize: 4096,
            kind: RoFileKind::Directory,
        }
    }

    fn volume_root_attr(&self, vol: &MountedVol) -> RoAttr {
        let mut attr = self
            .volume_node_attr_for_fs(vol.fs.as_ref(), vol.synth_ino, vol.root_node, vol.info.block_size)
            .unwrap_or(RoAttr {
                ino: vol.synth_ino,
                size: 0,
                blocks: 0,
                atime: 0,
                atime_nsec: 0,
                mtime: 0,
                mtime_nsec: 0,
                ctime: 0,
                ctime_nsec: 0,
                crtime: 0,
                crtime_nsec: 0,
                mode: S_IFDIR | 0o555,
                nlink: 2,
                uid: self.opts.puid,
                gid: self.opts.pgid,
                blksize: vol.info.block_size.max(4096),
                kind: RoFileKind::Directory,
            });
        attr.kind = RoFileKind::Directory;
        if attr.mode & S_IFMT == 0 {
            attr.mode = S_IFDIR | 0o555;
        }
        attr
    }

    fn volume_node_attr(&self, vol_idx: usize, ino: u64, node: NodeId) -> Result<RoAttr> {
        let vol = &self.vols[vol_idx];
        self.volume_node_attr_for_fs(vol.fs.as_ref(), ino, node, vol.info.block_size)
    }

    fn volume_node_attr_for_fs(
        &self,
        fs: &dyn FileSystem,
        ino: u64,
        node: NodeId,
        block_size: u32,
    ) -> Result<RoAttr> {
        let meta = fs.metadata(node).map_err(RoError::from)?;
        Ok(metadata_to_attr(ino, &meta, block_size, &self.opts))
    }
}

fn lookup_nfc_nfd(fs: &dyn FileSystem, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
    if let Some(found) = fs.lookup(dir, name).map_err(RoError::from)? {
        return Ok(Some(found));
    }
    let nfc: String = name.nfc().collect();
    if nfc != name {
        if let Some(found) = fs.lookup(dir, &nfc).map_err(RoError::from)? {
            return Ok(Some(found));
        }
    }
    let nfd: String = name.nfd().collect();
    if nfd != name && nfd != nfc {
        if let Some(found) = fs.lookup(dir, &nfd).map_err(RoError::from)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn split_ts(ts: Option<Timestamp>) -> (i64, u32) {
    ts.map(|t| (t.unix_seconds(), t.subsec_nanos()))
        .unwrap_or((0, 0))
}

fn metadata_to_attr(ino: u64, meta: &Metadata, block_size: u32, opts: &RoVfsOptions) -> RoAttr {
    let kind = RoFileKind::from(meta.kind);
    let type_bits = match kind {
        RoFileKind::Directory => S_IFDIR,
        RoFileKind::RegularFile => S_IFREG,
        RoFileKind::Symlink => S_IFLNK,
        RoFileKind::Other => S_IFREG,
    };
    let (raw_uid, raw_gid, raw_mode) = match meta.owner {
        Some(owner) => (owner.user, owner.group, u32::from(owner.mode)),
        None => (0, 0, 0),
    };
    let default_perm = match kind {
        RoFileKind::Directory => 0o555,
        RoFileKind::Symlink => 0o777,
        RoFileKind::RegularFile | RoFileKind::Other => 0o444,
    };
    let mode = if opts.ignore_permissions {
        let perm = if raw_mode & 0o111 != 0 && kind == RoFileKind::RegularFile {
            0o555
        } else {
            default_perm
        };
        type_bits | perm
    } else if raw_mode == 0 {
        type_bits | default_perm
    } else if raw_mode & S_IFMT == 0 {
        type_bits | (raw_mode & 0o7777)
    } else {
        raw_mode
    };
    let (uid, gid) = if opts.ignore_permissions {
        (opts.puid, opts.pgid)
    } else {
        (raw_uid, raw_gid)
    };
    let size = match kind {
        RoFileKind::Symlink => meta
            .link_target
            .as_ref()
            .map(|s| s.len() as u64)
            .or(meta.size)
            .unwrap_or(0),
        _ => meta.size.unwrap_or(0),
    };
    let (mtime, mtime_nsec) = split_ts(meta.modified);
    let (atime, atime_nsec) = split_ts(meta.accessed.or(meta.modified));
    let (crtime, crtime_nsec) = split_ts(meta.created.or(meta.modified));

    RoAttr {
        ino,
        size,
        blocks: size.div_ceil(512),
        atime,
        atime_nsec,
        mtime,
        mtime_nsec,
        ctime: mtime,
        ctime_nsec: mtime_nsec,
        crtime,
        crtime_nsec,
        mode,
        nlink: if kind == RoFileKind::Directory { 2 } else { 1 },
        uid,
        gid,
        blksize: block_size.max(4096),
        kind,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::RoFsKind;
    use atlas_fs_core::error::{Error as AtlasError, Result as AtlasResult};
    use atlas_fs_core::fs::{DirEntry, DirStream, EntryFlags, VolumeInfo as AtlasVolumeInfo};
    use atlas_fs_core::io::block::MemSource;

    struct MockNode {
        kind: NodeKind,
        data: Vec<u8>,
        children: Vec<(String, NodeId)>,
    }

    struct MockFs {
        name: String,
        root: NodeId,
        nodes: HashMap<NodeId, MockNode>,
        read_dir_calls: AtomicUsize,
    }

    impl MockFs {
        fn new(name: &str, root: NodeId) -> Self {
            let mut nodes = HashMap::new();
            nodes.insert(
                root,
                MockNode {
                    kind: NodeKind::Directory,
                    data: Vec::new(),
                    children: Vec::new(),
                },
            );
            Self {
                name: name.to_string(),
                root,
                nodes,
                read_dir_calls: AtomicUsize::new(0),
            }
        }

        fn add_dir(&mut self, parent: NodeId, id: NodeId, name: &str) {
            self.nodes.insert(
                id,
                MockNode {
                    kind: NodeKind::Directory,
                    data: Vec::new(),
                    children: Vec::new(),
                },
            );
            self.nodes
                .get_mut(&parent)
                .unwrap()
                .children
                .push((name.to_string(), id));
        }

        fn add_file(&mut self, parent: NodeId, id: NodeId, name: &str, data: &[u8]) {
            self.nodes.insert(
                id,
                MockNode {
                    kind: NodeKind::File,
                    data: data.to_vec(),
                    children: Vec::new(),
                },
            );
            self.nodes
                .get_mut(&parent)
                .unwrap()
                .children
                .push((name.to_string(), id));
        }
    }

    struct MockDirStream {
        entries: Vec<(String, NodeId, NodeKind, Option<u64>)>,
        pos: usize,
    }

    impl DirStream for MockDirStream {
        fn next_batch(&mut self, out: &mut DirBatch, max: usize) -> AtlasResult<DirProgress> {
            let mut pushed = 0;
            while self.pos < self.entries.len() && pushed < max {
                let (ref name, node, kind, size) = self.entries[self.pos];
                out.push(DirEntry {
                    node,
                    name,
                    kind,
                    size,
                    resource_size: None,
                    modified: None,
                    flags: EntryFlags::EMPTY,
                });
                self.pos += 1;
                pushed += 1;
            }
            if self.pos >= self.entries.len() {
                Ok(DirProgress::Done)
            } else {
                Ok(DirProgress::More)
            }
        }
    }

    impl FileSystem for MockFs {
        fn info(&self) -> AtlasVolumeInfo {
            AtlasVolumeInfo::new(self.name.clone())
        }

        fn root(&self) -> NodeId {
            self.root
        }

        fn metadata(&self, node: NodeId) -> AtlasResult<Metadata> {
            let n = self
                .nodes
                .get(&node)
                .ok_or(AtlasError::NotFound { node: node.0 })?;
            Ok(Metadata {
                node,
                kind: n.kind,
                size: (n.kind == NodeKind::File).then_some(n.data.len() as u64),
                resource_size: None,
                created: None,
                modified: None,
                accessed: None,
                flags: EntryFlags::EMPTY,
                link_target: None,
                finder_codes: None,
                owner: None,
                attributes: None,
                finder_info: None,
            })
        }

        fn lookup(&self, dir: NodeId, name: &str) -> AtlasResult<Option<NodeId>> {
            let n = self
                .nodes
                .get(&dir)
                .ok_or(AtlasError::NotFound { node: dir.0 })?;
            if n.kind != NodeKind::Directory {
                return Err(AtlasError::NotADirectory { node: dir.0 });
            }
            Ok(n.children.iter().find(|(k, _)| k == name).map(|(_, id)| *id))
        }

        fn read_dir(&self, dir: NodeId) -> AtlasResult<Box<dyn DirStream>> {
            self.read_dir_calls.fetch_add(1, Ordering::Relaxed);
            let n = self
                .nodes
                .get(&dir)
                .ok_or(AtlasError::NotFound { node: dir.0 })?;
            if n.kind != NodeKind::Directory {
                return Err(AtlasError::NotADirectory { node: dir.0 });
            }
            let entries = n
                .children
                .iter()
                .map(|(name, id)| {
                    let child = &self.nodes[id];
                    let size = (child.kind == NodeKind::File).then_some(child.data.len() as u64);
                    (name.clone(), *id, child.kind, size)
                })
                .collect();
            Ok(Box::new(MockDirStream { entries, pos: 0 }))
        }

        fn open(&self, node: NodeId, _stream: Stream) -> AtlasResult<Arc<dyn BlockSource>> {
            let n = self
                .nodes
                .get(&node)
                .ok_or(AtlasError::NotFound { node: node.0 })?;
            if n.kind == NodeKind::Directory {
                return Err(AtlasError::IsADirectory { node: node.0 });
            }
            Ok(Arc::new(MemSource::new(n.data.clone())))
        }
    }

    fn mock_vol_info(vol_id: u32, name: &str, uuid: &str) -> RoVolumeInfo {
        RoVolumeInfo {
            vol_id,
            name: name.to_string(),
            uuid: uuid.to_string(),
            fs_type: "apfs".to_string(),
            role: "Data".to_string(),
            encrypted: false,
            locked: false,
            capacity_bytes: 1024 * 1024,
            free_bytes: 512 * 1024,
            block_size: 4096,
            read_only: true,
            container_kind: RoFsKind::Apfs,
            snapshot: None,
            password_hint: None,
            cipher: None,
            dev_id: format!("disk0p1s{vol_id}"),
        }
    }

    #[test]
    fn inline_inode_bit_layout_never_overflows() {
        assert!(FALLBACK_INO_BASE > FUSE_ROOT_ID);
        let max_tag = MAX_INLINE_VOLUMES as u64;
        let max_inline = (max_tag << NODE_ID_BITS) | NODE_ID_MASK;
        assert!(max_inline < FALLBACK_INO_BASE);
        assert_eq!(max_inline >> NODE_ID_BITS, max_tag);
        assert_eq!(max_inline & NODE_ID_MASK, NODE_ID_MASK);
    }

    #[test]
    fn fallback_inodes_plain_readdir_does_not_leak_nlookup_and_forget_releases() {
        let root_id = NodeId(2);
        let huge_node = NodeId((1u64 << NODE_ID_BITS) + 42);
        let mut fs = MockFs::new("HugeVol", root_id);
        fs.add_file(root_id, huge_node, "huge.bin", b"fallback-data");

        let vfs = RoVfs::new(
            vec![(mock_vol_info(1, "HugeVol", "AAAA1111-0000"), Arc::new(fs))],
            RoVfsOptions::default(),
        )
        .unwrap();

        // Plain readdir and read_dir_all(..., false) must NOT increment nlookup
        let entries1 = vfs.readdir(FUSE_ROOT_ID, 0, 16).unwrap();
        assert_eq!(entries1.len(), 1);
        let ino = entries1[0].ino;
        assert!(ino >= FALLBACK_INO_BASE);

        for _ in 0..5 {
            let entries = vfs.readdir(FUSE_ROOT_ID, 0, 16).unwrap();
            assert_eq!(entries[0].ino, ino);
            let all = vfs.read_dir_all(FUSE_ROOT_ID, false).unwrap();
            assert_eq!(all[0].ino, ino);
        }
        {
            let fb = vfs.fallback_inodes.lock().unwrap();
            assert_eq!(fb.by_ino[&ino].nlookup, 0);
        }

        // lookup increments nlookup from 0 -> 1 and returns same fallback inode
        let (looked_ino, attr) = vfs.lookup(FUSE_ROOT_ID, "huge.bin").unwrap();
        assert_eq!(looked_ino, ino);
        assert_eq!(attr.size, 13);

        // Another plain readdir after lookup still must not increment nlookup
        let _ = vfs.readdir(FUSE_ROOT_ID, 0, 16).unwrap();
        {
            let fb = vfs.fallback_inodes.lock().unwrap();
            assert_eq!(fb.by_ino[&ino].nlookup, 1);
        }

        // Open and read works on fallback inode
        let fh = vfs.open(ino).unwrap();
        assert_eq!(vfs.read(fh, 0, 64).unwrap(), b"fallback-data");
        vfs.release(fh);

        // Single forget(ino, 1) releases the fallback entry completely
        vfs.forget(ino, 1);
        {
            let fb = vfs.fallback_inodes.lock().unwrap();
            assert!(fb.by_ino.is_empty());
            assert!(fb.by_key.is_empty());
        }
        assert!(matches!(vfs.getattr(ino), Err(RoError::NotFound(_))));

        // readdirplus + read_dir_all(..., true) DO increment nlookup (2 refs)
        let plus = vfs.readdirplus(FUSE_ROOT_ID, 0, 16).unwrap();
        let ino2 = plus[0].ino;
        assert!(ino2 >= FALLBACK_INO_BASE);
        let all_plus = vfs.read_dir_all(FUSE_ROOT_ID, true).unwrap();
        assert_eq!(all_plus[0].ino, ino2);
        {
            let fb = vfs.fallback_inodes.lock().unwrap();
            assert_eq!(fb.by_ino[&ino2].nlookup, 2);
        }
        vfs.forget(ino2, 1);
        assert!(vfs.getattr(ino2).is_ok());
        vfs.forget(ino2, 1);
        assert!(matches!(vfs.getattr(ino2), Err(RoError::NotFound(_))));
    }

    #[test]
    fn lookup_dotdot_at_multi_volume_root_returns_fuse_root() {
        let fs_a = MockFs::new("VolA", NodeId(2));
        let fs_b = MockFs::new("VolB", NodeId(2));
        let vfs = RoVfs::new(
            vec![
                (mock_vol_info(1, "VolA", "11111111-AAAA"), Arc::new(fs_a)),
                (mock_vol_info(2, "VolB", "22222222-BBBB"), Arc::new(fs_b)),
            ],
            RoVfsOptions::default(),
        )
        .unwrap();
        assert!(vfs.is_multi_volume());

        let (vol_a_ino, _) = vfs.lookup(FUSE_ROOT_ID, "VolA").unwrap();
        assert_ne!(vol_a_ino, FUSE_ROOT_ID);

        // ".." at a volume root in multi-volume mode must return FUSE_ROOT_ID and virtual root attr
        let (parent_ino, parent_attr) = vfs.lookup(vol_a_ino, "..").unwrap();
        assert_eq!(parent_ino, FUSE_ROOT_ID);
        assert_eq!(parent_attr.ino, FUSE_ROOT_ID);
        assert_eq!(parent_attr.nlink, 4); // 2 + 2 volumes

        // "." at volume root still returns the volume root itself
        let (self_ino, _) = vfs.lookup(vol_a_ino, ".").unwrap();
        assert_eq!(self_ino, vol_a_ino);

        // Single-volume mode: ".." at root stays at FUSE_ROOT_ID
        let single_vfs = RoVfs::new(
            vec![(
                mock_vol_info(1, "Solo", "33333333-CCCC"),
                Arc::new(MockFs::new("Solo", NodeId(2))),
            )],
            RoVfsOptions::default(),
        )
        .unwrap();
        assert!(!single_vfs.is_multi_volume());
        let (solo_parent, _) = single_vfs.lookup(FUSE_ROOT_ID, "..").unwrap();
        assert_eq!(solo_parent, FUSE_ROOT_ID);
    }

    #[test]
    fn volume_name_sanitization_and_duplicate_disambiguation() {
        assert_eq!(sanitize_volume_dir_name("", 1), "Volume_1");
        assert_eq!(sanitize_volume_dir_name("   ", 2), "Volume_2");
        assert_eq!(sanitize_volume_dir_name(".", 3), "Volume_3");
        assert_eq!(sanitize_volume_dir_name("..", 4), "Volume_4");
        assert_eq!(sanitize_volume_dir_name("Mac/HD\0X", 5), "Mac_HD_X");
        assert_eq!(sanitize_volume_dir_name(" Macintosh HD ", 6), "Macintosh HD");

        // Multi-volume duplicate & colliding UUID prefix disambiguation
        let vfs = RoVfs::new(
            vec![
                (
                    mock_vol_info(1, "Data", "AABBCCDD-1111-2222"),
                    Arc::new(MockFs::new("Data", NodeId(2))),
                ),
                (
                    mock_vol_info(2, "Data", "11223344-5555-6666"),
                    Arc::new(MockFs::new("Data", NodeId(2))),
                ),
                (
                    mock_vol_info(3, "Data", "AABBCCDD-9999-0000"),
                    Arc::new(MockFs::new("Data", NodeId(2))),
                ),
                (
                    mock_vol_info(4, "..", "DEADBEEF-0000"),
                    Arc::new(MockFs::new("..", NodeId(2))),
                ),
                (
                    mock_vol_info(5, "A/B", "CAFEBABE-0000"),
                    Arc::new(MockFs::new("A/B", NodeId(2))),
                ),
            ],
            RoVfsOptions::default(),
        )
        .unwrap();

        let entries = vfs.readdir(FUSE_ROOT_ID, 0, 32).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Data_AABBCCDD",
                "Data_11223344",
                "Data_AABBCCDD_2",
                "Volume_4",
                "A_B",
            ]
        );
        for name in names {
            let (ino, attr) = vfs.lookup(FUSE_ROOT_ID, name).unwrap();
            assert_eq!(attr.kind, RoFileKind::Directory);
            assert_eq!(vfs.lookup(ino, "..").unwrap().0, FUSE_ROOT_ID);
        }
    }

    #[test]
    fn lookup_dotdot_returns_true_parent_in_nested_directories_and_cleans_on_forget() {
        // Single-volume nested hierarchy: / -> dir_a -> dir_b -> dir_c
        let root = NodeId(2);
        let dir_a = NodeId(10);
        let dir_b = NodeId(11);
        let dir_c = NodeId(12);
        let mut fs = MockFs::new("Single", root);
        fs.add_dir(root, dir_a, "a");
        fs.add_dir(dir_a, dir_b, "b");
        fs.add_dir(dir_b, dir_c, "c");

        let vfs = RoVfs::new(
            vec![(mock_vol_info(1, "Single", "AAAA-1111"), Arc::new(fs))],
            RoVfsOptions::default(),
        )
        .unwrap();

        let (a_ino, _) = vfs.lookup(FUSE_ROOT_ID, "a").unwrap();
        let (b_ino, _) = vfs.lookup(a_ino, "b").unwrap();
        let (c_ino, _) = vfs.lookup(b_ino, "c").unwrap();

        let (p_of_c, p_of_c_attr) = vfs.lookup(c_ino, "..").unwrap();
        assert_eq!(p_of_c, b_ino);
        assert_eq!(p_of_c_attr.ino, b_ino);
        assert_eq!(p_of_c_attr.kind, RoFileKind::Directory);

        let (p_of_b, p_of_b_attr) = vfs.lookup(b_ino, "..").unwrap();
        assert_eq!(p_of_b, a_ino);
        assert_eq!(p_of_b_attr.ino, a_ino);

        let (p_of_a, p_of_a_attr) = vfs.lookup(a_ino, "..").unwrap();
        assert_eq!(p_of_a, FUSE_ROOT_ID);
        assert_eq!(p_of_a_attr.ino, FUSE_ROOT_ID);

        let (p_of_root, _) = vfs.lookup(FUSE_ROOT_ID, "..").unwrap();
        assert_eq!(p_of_root, FUSE_ROOT_ID);

        // forget removes cached parent; untraversed/forgotten dir safely falls back to itself.
        vfs.forget(c_ino, 1);
        let (fallback_parent, _) = vfs.lookup(c_ino, "..").unwrap();
        assert_eq!(fallback_parent, c_ino);

        // Multi-volume nested hierarchy discovered via readdir + lookup:
        // FUSE_ROOT_ID -> VolA -> sub1 -> sub2
        let mut fs_a = MockFs::new("VolA", NodeId(2));
        fs_a.add_dir(NodeId(2), NodeId(20), "sub1");
        fs_a.add_dir(NodeId(20), NodeId(21), "sub2");
        let fs_b = MockFs::new("VolB", NodeId(2));
        let mvfs = RoVfs::new(
            vec![
                (mock_vol_info(1, "VolA", "1111-AAAA"), Arc::new(fs_a)),
                (mock_vol_info(2, "VolB", "2222-BBBB"), Arc::new(fs_b)),
            ],
            RoVfsOptions::default(),
        )
        .unwrap();

        let (vol_a_ino, _) = mvfs.lookup(FUSE_ROOT_ID, "VolA").unwrap();
        // Discover sub1 via readdir (without calling lookup(vol_a_ino, "sub1")).
        let vol_entries = mvfs.readdir(vol_a_ino, 0, 16).unwrap();
        assert_eq!(vol_entries.len(), 1);
        let sub1_ino = vol_entries[0].ino;
        let (sub2_ino, _) = mvfs.lookup(sub1_ino, "sub2").unwrap();

        assert_eq!(mvfs.lookup(sub2_ino, "..").unwrap().0, sub1_ino);
        assert_eq!(mvfs.lookup(sub1_ino, "..").unwrap().0, vol_a_ino);
        assert_eq!(mvfs.lookup(vol_a_ino, "..").unwrap().0, FUSE_ROOT_ID);
    }

    #[test]
    fn paginated_readdir_matches_read_dir_all_and_uses_bounded_lru_cache() {
        let root = NodeId(2);
        let mut fs = MockFs::new("BigDir", root);
        let big_dir = NodeId(100);
        fs.add_dir(root, big_dir, "big");
        for i in 0..25u64 {
            fs.add_file(
                big_dir,
                NodeId(1000 + i),
                &format!("file_{i:02}.txt"),
                format!("content-{i}").as_bytes(),
            );
        }
        // Add DIR_CACHE_CAPACITY + 2 extra directories to verify bounded LRU eviction.
        let extra_dirs: Vec<NodeId> = (0..(DIR_CACHE_CAPACITY + 2))
            .map(|i| NodeId(200 + i as u64))
            .collect();
        for (i, &dir_id) in extra_dirs.iter().enumerate() {
            fs.add_dir(root, dir_id, &format!("d{i:02}"));
            fs.add_file(dir_id, NodeId(3000 + i as u64), "only.txt", b"ok");
        }

        let fs = Arc::new(fs);
        let vfs = RoVfs::new(
            vec![(
                mock_vol_info(1, "BigDir", "CCCC-3333"),
                Arc::clone(&fs) as Arc<dyn FileSystem>,
            )],
            RoVfsOptions::default(),
        )
        .unwrap();

        let (big_ino, _) = vfs.lookup(FUSE_ROOT_ID, "big").unwrap();
        assert_eq!(fs.read_dir_calls.load(Ordering::Relaxed), 0);

        // Paginate with small page size (4 entries per page).
        let mut paginated = Vec::new();
        let mut offset = 0u64;
        loop {
            let page = vfs.readdir(big_ino, offset, 4).unwrap();
            if page.is_empty() {
                break;
            }
            offset = page.last().unwrap().off;
            paginated.extend(page);
        }
        assert_eq!(paginated.len(), 25);
        // Only ONE underlying FileSystem::read_dir call across all 7 pages!
        assert_eq!(fs.read_dir_calls.load(Ordering::Relaxed), 1);

        // Matches read_dir_all(..., false) exactly and stays cached.
        let all_plain = vfs.read_dir_all(big_ino, false).unwrap();
        assert_eq!(paginated, all_plain);
        assert_eq!(fs.read_dir_calls.load(Ordering::Relaxed), 1);

        // Paginated readdirplus matches read_dir_all(..., true) and reuses cached snapshot.
        let mut paginated_plus = Vec::new();
        let mut offset = 0u64;
        loop {
            let page = vfs.readdirplus(big_ino, offset, 6).unwrap();
            if page.is_empty() {
                break;
            }
            offset = page.last().unwrap().off;
            paginated_plus.extend(page);
        }
        let all_plus = vfs.read_dir_all(big_ino, true).unwrap();
        assert_eq!(paginated_plus, all_plus);
        assert_eq!(fs.read_dir_calls.load(Ordering::Relaxed), 1);

        // Out-of-bounds offset returns empty without extra scan.
        assert!(vfs.readdir(big_ino, 10_000, 16).unwrap().is_empty());
        assert_eq!(fs.read_dir_calls.load(Ordering::Relaxed), 1);

        // Exercise bounded LRU eviction across DIR_CACHE_CAPACITY + 2 directories.
        let mut extra_inos = Vec::with_capacity(extra_dirs.len());
        for i in 0..extra_dirs.len() {
            let (d_ino, _) = vfs.lookup(FUSE_ROOT_ID, &format!("d{i:02}")).unwrap();
            let entries = vfs.readdir(d_ino, 0, 16).unwrap();
            assert_eq!(entries.len(), 1);
            extra_inos.push(d_ino);
        }
        {
            let cache = vfs.dir_cache.lock().unwrap();
            assert_eq!(cache.entries.len(), DIR_CACHE_CAPACITY);
        }
        let calls_after_fill = fs.read_dir_calls.load(Ordering::Relaxed);
        assert_eq!(calls_after_fill, 1 + extra_dirs.len());

        // Most-recently-used directory is still cached (no extra read_dir call).
        let _ = vfs.readdir(*extra_inos.last().unwrap(), 0, 16).unwrap();
        assert_eq!(fs.read_dir_calls.load(Ordering::Relaxed), calls_after_fill);

        // Oldest directory (`big_ino`) was evicted -> reading it triggers 1 new read_dir call.
        let _ = vfs.readdir(big_ino, 0, 4).unwrap();
        assert_eq!(
            fs.read_dir_calls.load(Ordering::Relaxed),
            calls_after_fill + 1
        );
    }
}
