// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The B-tree writer (design `y3-apfs-write.md` §5.3).
//!
//! One writer for every APFS tree the transaction changes: the object map's
//! physical trees (fixed 16-byte keys and values), the file-system tree and
//! the other virtual trees (variable keys and values), and the extent
//! reference tree. A tree is changed through [`TreeWriter`]: nodes are read
//! (and validated as the reader validates them, by `Node::parse`), decoded
//! into records, changed in memory, and written once, at commit, by
//! [`TreeWriter::flush`].
//!
//! **Copy-on-write.** A node the last checkpoint can reach is never written.
//! The first change to a node in a transaction moves it to a new block (the
//! old block goes to the free queue through [`BlockIo::free`]). In a physical
//! tree the node's id is its block address, so its parent is changed too, up
//! to the root, and [`TreeWriter::root_id`] moves; in a virtual tree the id
//! stays and the object map gets a new mapping ([`VirtualMap::remap`]).
//!
//! **Encoding.** A changed node is always re-encoded whole and compact: the
//! records in order, keys growing up from the table of contents, values
//! growing down from the end (or from the tree info in a root), empty free
//! lists. That is always valid (design §5.3) and needs no free-list
//! bookkeeping. Records are moved byte for byte: unknown record types are kept.
//!
//! The arithmetic in this file is on node offsets that `Node::parse` (reading)
//! or the size checks below (writing) bound, so the arithmetic and indexing
//! lints are relaxed here only.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use super::spaceman::BlockWrite;
use crate::btree::{
    BTNODE_FIXED, BTNODE_LEAF, BTNODE_ROOT, BTREE_EPHEMERAL, BTREE_PHYSICAL, INFO_LEN, Layout,
    MAX_LEVEL, NODE_HEADER_END, Node, NodeSpec, TreeInfo,
};
use crate::bytes::le_u64;
use crate::crypt::VolumeCipher;
use crate::object::{self, TYPE_BTREE, TYPE_BTREE_NODE};
use crate::omap::OMAP_VAL_ENCRYPTED;
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

/// `BTREE_KV_NONALIGNED`: keys and values need not start on 8-byte boundaries.
const BTREE_KV_NONALIGNED: u32 = 0x40;
/// Every `BTREE_*` flag the Reference names (0x1 to 0x100); a tree with
/// another bit set was written by a macOS that knows more than this writer.
const KNOWN_TREE_FLAGS: u32 = 0x1FF;
/// `BTREE_HASHED` and `BTREE_NOHEADER`: sealed-volume trees, never written here.
const BTREE_UNWRITABLE: u32 = 0x80 | 0x100;
/// The table of contents grows in steps of this many entries
/// (`BTREE_TOC_ENTRY_INCREMENT`).
const TOC_STEP: usize = 8;
/// Entries a variable tree's table starts with (measured: an empty `mkapfs`
/// root has 16, as has the four-record file-system root).
const TOC_MIN: usize = 16;
/// A fixed tree's "no value" offset (a ghost record).
const GHOST: u16 = 0xFFFF;
/// An empty free list's offset.
const NO_LIST: u16 = 0xFFFF;
/// Clean nodes kept between operations; past this they are dropped.
const CLEAN_NODE_LIMIT: usize = 16_384;
/// Bytes of an index value: the child id.
const CHILD_LEN: usize = 8;

/// A key comparator: orders a stored key against another.
pub(crate) type KeyCmp = Arc<dyn Fn(&[u8], &[u8]) -> Ordering + Send + Sync>;

/// What the writer needs of the transaction below it: blocks.
pub(crate) trait BlockIo {
    /// Bytes per block (and per node).
    fn block_size(&self) -> usize;
    /// The open transaction.
    fn xid(&self) -> u64;
    /// Reads a block as the last checkpoint (or this transaction) has it.
    fn read(&mut self, paddr: u64) -> Result<Vec<u8>>;
    /// A new block for a node.
    fn alloc(&mut self) -> Result<u64>;
    /// The new state no longer reaches `paddr`: the space manager queues it
    /// (or frees it at once when this transaction allocated it).
    fn free(&mut self, paddr: u64) -> Result<()>;
    /// A new virtual object id (`nx_next_oid`).
    fn new_oid(&mut self) -> Result<u64>;
}

/// The object map a virtual tree's nodes are mapped through.
pub(crate) trait VirtualMap {
    /// Where `oid` is as of the open transaction: its block and its mapping's
    /// flags (`OMAP_VAL_*`).
    fn resolve(&mut self, io: &mut dyn BlockIo, oid: u64) -> Result<(u64, u32)>;
    /// `oid` now lives at `paddr` (a changed or a new object), stored
    /// encrypted when `encrypted` says so. Handles the previous block under
    /// the snapshot rule (design §5.2).
    fn remap(&mut self, io: &mut dyn BlockIo, oid: u64, paddr: u64, encrypted: bool) -> Result<()>;
    /// `oid` is gone (an emptied node).
    fn unmap(&mut self, io: &mut dyn BlockIo, oid: u64) -> Result<()>;
}

/// The services a tree operation uses.
pub(crate) struct Ctx<'a> {
    pub io: &'a mut dyn BlockIo,
    /// Present for a virtual tree.
    pub map: Option<&'a mut dyn VirtualMap>,
}

/// A tree's fixed properties.
#[derive(Clone)]
pub(crate) struct Config {
    pub layout: Layout,
    /// Child ids are object ids resolved through the object map.
    pub virtual_tree: bool,
    /// The storage flags of `o_type` of every node (physical: `OBJ_PHYSICAL`).
    pub storage: u32,
    /// `o_subtype` of every node.
    pub subtype: u16,
    pub cmp: KeyCmp,
    pub structure: &'static str,
    /// Set for the file-system tree of an encrypted volume: every node it
    /// writes is encrypted with it, and its mapping says so.
    pub cipher: Option<Arc<VolumeCipher>>,
}

/// One record. `val` is `None` for a ghost (a fixed tree's key without a value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rec {
    pub key: Vec<u8>,
    pub val: Option<Vec<u8>>,
}

#[derive(Debug)]
struct WNode {
    /// Block address (physical tree) or object id (virtual tree).
    id: u64,
    /// Where the node is stored now: its new block once it is dirty.
    paddr: u64,
    level: u16,
    recs: Vec<Rec>,
    /// Must be written at flush.
    dirty: bool,
    /// Allocated in this transaction: changes in place, freed at once.
    fresh: bool,
}

/// How [`TreeWriter::put`] treats an existing key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PutMode {
    /// `AlreadyExists` when the key is there.
    Insert,
    /// `NotFound` when the key is not there.
    Replace,
    /// Either.
    Upsert,
}

/// One tree under change.
pub(crate) struct TreeWriter {
    cfg: Config,
    bs: usize,
    root: u64,
    info: TreeInfo,
    nodes: HashMap<u64, WNode>,
}

fn corrupt(structure: &'static str, at: u64, what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        structure,
        Location::Block(at),
        CorruptKind::Other(what),
    ))
}

fn child_id(rec: &Rec) -> Option<u64> {
    le_u64(rec.val.as_deref()?, 0)
}

fn index_rec(key: Vec<u8>, id: u64) -> Rec {
    Rec {
        key,
        val: Some(id.to_le_bytes().to_vec()),
    }
}

impl TreeWriter {
    /// Opens the tree whose root is `root` (a block address for a physical
    /// tree, an object id for a virtual one), checking it as the reader does
    /// and refusing what the writer does not write.
    pub fn open(ctx: &mut Ctx<'_>, cfg: Config, root: u64) -> Result<Self> {
        let bs = ctx.io.block_size();
        let structure = cfg.structure;
        let (node, info) = Self::read_node(ctx, &cfg, root, None)?;
        let info = info.ok_or_else(|| corrupt(structure, root, "the root has no tree info"))?;
        if info.node_size as usize != bs {
            return Err(corrupt(structure, root, "tree node size"));
        }
        if let Layout::Fixed { key, value } = cfg.layout
            && (info.key_size != u32::from(key) || info.value_size != u32::from(value))
        {
            return Err(corrupt(structure, root, "tree key or value size"));
        }
        if info.flags & !KNOWN_TREE_FLAGS != 0 {
            return Err(Error::ReadOnly {
                reason: "Written by a newer macOS than Disk Atlas knows".into(),
            });
        }
        if info.flags & BTREE_UNWRITABLE != 0 {
            return Err(Error::unsupported(
                "a sealed-volume tree (hashed or without headers)",
            ));
        }
        if info.flags & BTREE_EPHEMERAL != 0 {
            return Err(Error::unsupported("an ephemeral tree in the node writer"));
        }
        if (info.flags & BTREE_PHYSICAL != 0) == cfg.virtual_tree {
            return Err(corrupt(structure, root, "tree flags against its kind"));
        }
        let mut nodes = HashMap::new();
        nodes.insert(root, node);
        Ok(Self {
            cfg,
            bs,
            root,
            info,
            nodes,
        })
    }

    /// A new tree: one empty root leaf, written at the next flush. The
    /// caller stores [`Self::root_id`] in the object that owns the tree.
    pub fn create(ctx: &mut Ctx<'_>, cfg: Config, tree_flags: u32) -> Result<Self> {
        let bs = ctx.io.block_size();
        let (key_size, value_size) = match cfg.layout {
            Layout::Fixed { key, value } => (u32::from(key), u32::from(value)),
            Layout::Variable => (0, 0),
        };
        let mut w = Self {
            cfg,
            bs,
            root: 0,
            info: TreeInfo {
                flags: tree_flags,
                node_size: bs as u32,
                key_size,
                value_size,
                longest_key: 0,
                longest_value: 0,
                key_count: 0,
                node_count: 0,
            },
            nodes: HashMap::new(),
        };
        w.root = w.new_node(ctx, 0, Vec::new())?;
        Ok(w)
    }

    /// The tree's own flags (`btree_info_t.bt_flags`).
    #[cfg(test)]
    pub fn tree_flags(&self) -> u32 {
        self.info.flags
    }

    /// The root's id: a block address (physical) or an object id (virtual).
    pub fn root_id(&self) -> u64 {
        self.root
    }

    /// Records in the tree (the info's `bt_key_count`).
    pub fn key_count(&self) -> u64 {
        self.info.key_count
    }

    /// Nodes in the tree (`bt_node_count`).
    pub fn node_count(&self) -> u64 {
        self.info.node_count
    }

    /// True when a flush would write something.
    pub fn is_dirty(&self) -> bool {
        self.nodes.values().any(|n| n.dirty)
    }

    fn nonaligned(&self) -> bool {
        self.info.flags & BTREE_KV_NONALIGNED != 0
    }

    // ---- reading -------------------------------------------------------

    /// Reads and validates node `id`; `level` is what its parent says it is.
    fn read_node(
        ctx: &mut Ctx<'_>,
        cfg: &Config,
        id: u64,
        level: Option<u16>,
    ) -> Result<(WNode, Option<TreeInfo>)> {
        let (paddr, flags) = if cfg.virtual_tree {
            ctx.map
                .as_mut()
                .ok_or_else(|| corrupt(cfg.structure, id, "a virtual tree without an object map"))?
                .resolve(&mut *ctx.io, id)?
        } else {
            (id, 0)
        };
        let mut data = ctx.io.read(paddr)?;
        if flags & OMAP_VAL_ENCRYPTED != 0 {
            let cipher = cfg
                .cipher
                .as_ref()
                .ok_or_else(|| Error::unsupported("encrypted volume"))?;
            let first = cipher
                .first_unit(paddr)
                .ok_or_else(|| corrupt(cfg.structure, paddr, "block address"))?;
            cipher.decrypt(first, &mut data);
        }
        let header = object::verify(
            &data,
            paddr,
            cfg.structure,
            &[TYPE_BTREE, TYPE_BTREE_NODE],
            Some(id),
        )?;
        if header.subtype != u32::from(cfg.subtype) {
            return Err(corrupt(cfg.structure, paddr, "node subtype"));
        }
        let spec = NodeSpec {
            oid: Some(id),
            headers: true,
            layout: cfg.layout,
            subtype: cfg.subtype,
            structure: cfg.structure,
        };
        let node = Node::parse(data.into_boxed_slice(), paddr, &spec)?;
        if let Some(want) = level
            && (node.level != want || node.flags & BTNODE_ROOT != 0)
        {
            return Err(corrupt(
                cfg.structure,
                paddr,
                "child node level or root flag",
            ));
        }
        let mut recs = Vec::with_capacity(node.len());
        for i in 0..node.len() {
            recs.push(Rec {
                key: node.key(i).to_vec(),
                val: node.value(i).map(<[u8]>::to_vec),
            });
        }
        Ok((
            WNode {
                id,
                paddr,
                level: node.level,
                recs,
                dirty: false,
                fresh: false,
            },
            node.info,
        ))
    }

    /// Makes sure node `id` is in memory.
    fn load(&mut self, ctx: &mut Ctx<'_>, id: u64, level: u16) -> Result<()> {
        if !self.nodes.contains_key(&id) {
            let (node, _) = Self::read_node(ctx, &self.cfg, id, Some(level))?;
            self.nodes.insert(id, node);
        }
        Ok(())
    }

    fn node(&mut self, id: u64) -> Result<&mut WNode> {
        let structure = self.cfg.structure;
        self.nodes
            .get_mut(&id)
            .ok_or_else(|| corrupt(structure, id, "node is not loaded"))
    }

    fn evict(&mut self) {
        if self.nodes.len() > CLEAN_NODE_LIMIT {
            let root = self.root;
            self.nodes.retain(|&id, n| n.dirty || n.fresh || id == root);
        }
    }

    /// Position of `key` among `recs`: `Ok(i)` when present, `Err(i)` where it goes.
    fn search(&self, recs: &[Rec], key: &[u8]) -> std::result::Result<usize, usize> {
        let cmp = &self.cfg.cmp;
        let at = recs.partition_point(|r| cmp(&r.key, key) == Ordering::Less);
        match recs.get(at) {
            Some(r) if cmp(&r.key, key) == Ordering::Equal => Ok(at),
            _ => Err(at),
        }
    }

    /// The path from the root to the leaf that holds (or would hold) `key`:
    /// each entry is a node id and the index chosen in it (for the leaf, the
    /// record position). Reads only.
    fn descend(&mut self, ctx: &mut Ctx<'_>, key: &[u8]) -> Result<Vec<(u64, usize)>> {
        let mut path = Vec::new();
        let mut id = self.root;
        let mut level = self.node(id)?.level;
        loop {
            if level == 0 {
                let n = &self.nodes[&id];
                let (Ok(pos) | Err(pos)) = self.search(&n.recs, key);
                path.push((id, pos));
                return Ok(path);
            }
            let n = &self.nodes[&id];
            let cmp = &self.cfg.cmp;
            let upper = n
                .recs
                .partition_point(|r| cmp(&r.key, key) != Ordering::Greater);
            let idx = upper.saturating_sub(1);
            let child =
                n.recs.get(idx).and_then(child_id).ok_or_else(|| {
                    corrupt(self.cfg.structure, id, "index entry without a child")
                })?;
            path.push((id, idx));
            if path.len() > usize::from(MAX_LEVEL) + 1 {
                return Err(corrupt(self.cfg.structure, id, "tree is too deep"));
            }
            level -= 1;
            self.load(ctx, child, level)?;
            id = child;
        }
    }

    /// The value stored under `key`.
    pub fn get(&mut self, ctx: &mut Ctx<'_>, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.evict();
        let path = self.descend(ctx, key)?;
        let (leaf, pos) = path[path.len() - 1];
        let n = &self.nodes[&leaf];
        Ok(match n.recs.get(pos) {
            Some(r) if (self.cfg.cmp)(&r.key, key) == Ordering::Equal => {
                Some(r.val.clone().unwrap_or_default())
            }
            _ => None,
        })
    }

    /// The last record whose key is not greater than `key`.
    pub fn last_le(&mut self, ctx: &mut Ctx<'_>, key: &[u8]) -> Result<Option<Rec>> {
        self.evict();
        let path = self.descend(ctx, key)?;
        let (leaf, pos) = path[path.len() - 1];
        let cmp = &self.cfg.cmp;
        let recs = &self.nodes[&leaf].recs;
        let upper = recs.partition_point(|r| cmp(&r.key, key) != Ordering::Greater);
        let _ = pos;
        Ok(upper.checked_sub(1).map(|i| recs[i].clone()))
    }

    /// Calls `f` with each record from the first whose key is not less than
    /// the target (`from` orders a stored key against it), in key order,
    /// until `f` returns false.
    pub fn scan(
        &mut self,
        ctx: &mut Ctx<'_>,
        from: &mut dyn FnMut(&[u8]) -> Ordering,
        f: &mut dyn FnMut(&Rec) -> Result<bool>,
    ) -> Result<()> {
        self.evict();
        let root = self.root;
        let level = self.node(root)?.level;
        let mut budget = self.info.node_count.saturating_add(1).max(1);
        self.scan_node(ctx, root, level, true, from, f, &mut budget)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_node(
        &mut self,
        ctx: &mut Ctx<'_>,
        id: u64,
        level: u16,
        bounded: bool,
        from: &mut dyn FnMut(&[u8]) -> Ordering,
        f: &mut dyn FnMut(&Rec) -> Result<bool>,
        budget: &mut u64,
    ) -> Result<bool> {
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| corrupt(self.cfg.structure, id, "more nodes than the tree has"))?;
        self.load(ctx, id, level)?;
        if level == 0 {
            let start = if bounded {
                self.nodes[&id]
                    .recs
                    .partition_point(|r| from(&r.key) == Ordering::Less)
            } else {
                0
            };
            let n = &self.nodes[&id];
            for r in &n.recs[start..] {
                if !f(r)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let (start, children): (usize, Vec<Option<u64>>) = {
            let n = &self.nodes[&id];
            let start = if bounded {
                n.recs
                    .partition_point(|r| from(&r.key) == Ordering::Less)
                    .saturating_sub(1)
            } else {
                0
            };
            (start, n.recs.iter().map(child_id).collect())
        };
        for (i, child) in children.into_iter().enumerate().skip(start) {
            let child = child.ok_or_else(|| corrupt(self.cfg.structure, id, "index entry"))?;
            let sub_bounded = bounded && i == start;
            if !self.scan_node(ctx, child, level - 1, sub_bounded, from, f, budget)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // ---- sizes ---------------------------------------------------------

    fn slot(&self, len: usize) -> usize {
        if self.nonaligned() {
            len
        } else {
            len.next_multiple_of(8)
        }
    }

    fn entry_size(&self) -> usize {
        match self.cfg.layout {
            Layout::Fixed { .. } => 4,
            Layout::Variable => 8,
        }
    }

    fn rec_bytes(&self, r: &Rec) -> usize {
        self.slot(r.key.len()) + self.slot(r.val.as_ref().map_or(0, Vec::len))
    }

    /// Bytes a node of these records takes in a block.
    fn size_of(&self, recs: &[Rec], leaf: bool, root: bool) -> usize {
        node_size(
            self.cfg.layout,
            self.bs,
            self.nonaligned(),
            leaf,
            recs,
            root,
        )
    }

    fn fits(&self, recs: &[Rec], leaf: bool, root: bool) -> bool {
        self.size_of(recs, leaf, root) <= self.bs
    }

    /// Splits records into pieces that each fit a non-root node, at byte
    /// midpoints, recursively.
    fn pieces(&self, mut recs: Vec<Rec>, leaf: bool) -> Vec<Vec<Rec>> {
        if recs.len() < 2 || self.fits(&recs, leaf, false) {
            return vec![recs];
        }
        let total: usize = recs.iter().map(|r| self.rec_bytes(r) + 8).sum();
        let mut acc = 0usize;
        let mut cut = 1usize;
        let mut best = usize::MAX;
        for (i, r) in recs.iter().enumerate().take(recs.len() - 1) {
            acc += self.rec_bytes(r) + 8;
            let diff = acc.abs_diff(total - acc);
            if diff < best {
                best = diff;
                cut = i + 1;
            }
        }
        let right = recs.split_off(cut);
        let mut out = self.pieces(recs, leaf);
        out.extend(self.pieces(right, leaf));
        out
    }

    /// Checks one record against the tree's layout and node capacity.
    fn check_rec(&self, key: &[u8], val: Option<&[u8]>) -> Result<()> {
        let vlen = val.map_or(0, <[u8]>::len);
        match self.cfg.layout {
            Layout::Fixed { key: k, value: v } => {
                if key.len() != usize::from(k) || (val.is_some() && vlen != usize::from(v)) {
                    return Err(Error::unsupported(
                        "a record of the wrong size for its tree",
                    ));
                }
            }
            Layout::Variable => {
                if val.is_none()
                    || key.len() > usize::from(u16::MAX)
                    || vlen > usize::from(u16::MAX)
                {
                    return Err(Error::unsupported("a record too large for its tree"));
                }
            }
        }
        // An index entry (key and child id) must fit three to a node, so a
        // level always has fewer nodes than the one below; a whole record
        // must fit a node of its own.
        let index_entry = self.slot(key.len()) + self.slot(CHILD_LEN) + self.entry_size();
        let leaf_entry = self.slot(key.len()) + self.slot(vlen) + self.entry_size();
        let room = self.bs - NODE_HEADER_END - INFO_LEN - TOC_STEP * self.entry_size();
        if index_entry * 3 > room || leaf_entry > room {
            return Err(Error::unsupported("a record too large for a node"));
        }
        Ok(())
    }

    // ---- copy-on-write -------------------------------------------------

    /// Gives every node on `path` its new block, top down, patching the
    /// parent's child pointer in a physical tree. Ids in `path` are updated.
    fn touch(&mut self, ctx: &mut Ctx<'_>, path: &mut [(u64, usize)]) -> Result<()> {
        for i in 0..path.len() {
            let (id, _) = path[i];
            let fresh = self.node(id)?.fresh;
            if fresh {
                self.node(id)?.dirty = true;
                continue;
            }
            let new = ctx.io.alloc()?;
            if self.cfg.virtual_tree {
                let map = ctx.map.as_mut().ok_or_else(|| {
                    corrupt(
                        self.cfg.structure,
                        id,
                        "a virtual tree without an object map",
                    )
                })?;
                map.remap(&mut *ctx.io, id, new, self.cfg.cipher.is_some())?;
                let n = self.node(id)?;
                n.paddr = new;
                n.fresh = true;
                n.dirty = true;
            } else {
                let mut n = self
                    .nodes
                    .remove(&id)
                    .ok_or_else(|| corrupt(self.cfg.structure, id, "node is not loaded"))?;
                ctx.io.free(n.paddr)?;
                n.id = new;
                n.paddr = new;
                n.fresh = true;
                n.dirty = true;
                self.nodes.insert(new, n);
                path[i].0 = new;
                if i == 0 {
                    self.root = new;
                } else {
                    let (pid, pidx) = path[i - 1];
                    let structure = self.cfg.structure;
                    let parent = self.node(pid)?;
                    let rec = parent
                        .recs
                        .get_mut(pidx)
                        .ok_or_else(|| corrupt(structure, pid, "child index"))?;
                    let val = rec
                        .val
                        .as_mut()
                        .filter(|v| v.len() >= CHILD_LEN)
                        .ok_or_else(|| corrupt(structure, pid, "index value"))?;
                    val[..CHILD_LEN].copy_from_slice(&new.to_le_bytes());
                    parent.dirty = true;
                }
            }
        }
        Ok(())
    }

    /// A new node of `level` holding `recs`; its id.
    fn new_node(&mut self, ctx: &mut Ctx<'_>, level: u16, recs: Vec<Rec>) -> Result<u64> {
        let paddr = ctx.io.alloc()?;
        let id = if self.cfg.virtual_tree {
            let oid = ctx.io.new_oid()?;
            let map = ctx.map.as_mut().ok_or_else(|| {
                corrupt(
                    self.cfg.structure,
                    oid,
                    "a virtual tree without an object map",
                )
            })?;
            map.remap(&mut *ctx.io, oid, paddr, self.cfg.cipher.is_some())?;
            oid
        } else {
            paddr
        };
        self.nodes.insert(
            id,
            WNode {
                id,
                paddr,
                level,
                recs,
                dirty: true,
                fresh: true,
            },
        );
        self.info.node_count += 1;
        Ok(id)
    }

    /// Drops node `id` from the tree and gives its block back.
    fn free_node(&mut self, ctx: &mut Ctx<'_>, id: u64) -> Result<()> {
        let n = self
            .nodes
            .remove(&id)
            .ok_or_else(|| corrupt(self.cfg.structure, id, "node is not loaded"))?;
        if self.cfg.virtual_tree {
            let map = ctx.map.as_mut().ok_or_else(|| {
                corrupt(
                    self.cfg.structure,
                    id,
                    "a virtual tree without an object map",
                )
            })?;
            map.unmap(&mut *ctx.io, id)?;
        } else {
            ctx.io.free(n.paddr)?;
        }
        self.info.node_count = self.info.node_count.saturating_sub(1);
        Ok(())
    }

    // ---- changes -------------------------------------------------------

    /// Stores `key` with `val` (`None` makes a ghost in a fixed tree).
    /// Returns whether the key was already there.
    pub fn put(
        &mut self,
        ctx: &mut Ctx<'_>,
        key: &[u8],
        val: Option<&[u8]>,
        mode: PutMode,
    ) -> Result<bool> {
        self.check_rec(key, val)?;
        self.evict();
        let mut path = self.descend(ctx, key)?;
        let (leaf, pos) = path[path.len() - 1];
        let found = {
            let recs = &self.nodes[&leaf].recs;
            matches!(recs.get(pos), Some(r) if (self.cfg.cmp)(&r.key, key) == Ordering::Equal)
        };
        match (found, mode) {
            (true, PutMode::Insert) => {
                return Err(Error::AlreadyExists {
                    name: key.iter().map(|b| format!("{b:02x}")).collect(),
                });
            }
            (false, PutMode::Replace) => return Err(Error::NotFound { node: 0 }),
            _ => {}
        }
        self.touch(ctx, &mut path)?;
        let leaf = path[path.len() - 1].0;
        let rec = Rec {
            key: key.to_vec(),
            val: val.map(<[u8]>::to_vec),
        };
        let n = self.node(leaf)?;
        if found {
            n.recs[pos] = rec;
        } else {
            n.recs.insert(pos, rec);
            self.info.key_count += 1;
        }
        self.info.longest_key = self.info.longest_key.max(key.len() as u32);
        self.info.longest_value = self
            .info
            .longest_value
            .max(val.map_or(0, <[u8]>::len) as u32);
        self.settle(ctx, path)?;
        Ok(found)
    }

    /// Removes `key`. Returns whether it was there.
    pub fn remove(&mut self, ctx: &mut Ctx<'_>, key: &[u8]) -> Result<bool> {
        self.evict();
        let mut path = self.descend(ctx, key)?;
        let (leaf, pos) = path[path.len() - 1];
        let found = {
            let recs = &self.nodes[&leaf].recs;
            matches!(recs.get(pos), Some(r) if (self.cfg.cmp)(&r.key, key) == Ordering::Equal)
        };
        if !found {
            return Ok(false);
        }
        self.touch(ctx, &mut path)?;
        let leaf = path[path.len() - 1].0;
        self.node(leaf)?.recs.remove(pos);
        self.info.key_count = self.info.key_count.saturating_sub(1);
        self.settle(ctx, path)?;
        Ok(true)
    }

    /// Restores the tree's shape after the leaf at the end of `path` changed:
    /// splits what no longer fits, drops what is empty, keeps every index
    /// key equal to its child's first key, and grows or collapses the root.
    fn settle(&mut self, ctx: &mut Ctx<'_>, path: Vec<(u64, usize)>) -> Result<()> {
        let mut i = path.len();
        while i > 1 {
            let (id, _) = path[i - 1];
            let (pid, pidx) = path[i - 2];
            if self.node(id)?.recs.is_empty() {
                self.free_node(ctx, id)?;
                let p = self.node(pid)?;
                p.recs.remove(pidx);
                p.dirty = true;
                i -= 1;
                continue;
            }
            let fits = self.fits(&self.nodes[&id].recs, self.nodes[&id].level == 0, false);
            if !fits {
                let level = self.nodes[&id].level;
                let recs = std::mem::take(&mut self.node(id)?.recs);
                let mut pieces = self.pieces(recs, level == 0).into_iter();
                let first = pieces.next().unwrap_or_default();
                let first_key = first[0].key.clone();
                let n = self.node(id)?;
                n.recs = first;
                n.dirty = true;
                let mut entries = Vec::new();
                for piece in pieces {
                    let key = piece[0].key.clone();
                    let nid = self.new_node(ctx, level, piece)?;
                    entries.push(index_rec(key, nid));
                }
                let p = self.node(pid)?;
                p.recs[pidx].key = first_key;
                let at = pidx + 1;
                p.recs.splice(at..at, entries);
                p.dirty = true;
                i -= 1;
                continue;
            }
            let first = self.nodes[&id].recs[0].key.clone();
            let p = self.node(pid)?;
            if p.recs[pidx].key == first {
                // Nothing above changes because of this node.
                return self.settle_root_if_needed(ctx);
            }
            p.recs[pidx].key = first;
            p.dirty = true;
            i -= 1;
        }
        self.settle_root_if_needed(ctx)
    }

    fn settle_root_if_needed(&mut self, ctx: &mut Ctx<'_>) -> Result<()> {
        loop {
            let root = self.root;
            let (level, count, fits) = {
                let n = self.node(root)?;
                (n.level, n.recs.len(), true)
            };
            let _ = fits;
            if level > 0 && count == 0 {
                let n = self.node(root)?;
                n.level = 0;
                n.dirty = true;
                return Ok(());
            }
            if level > 0 && count == 1 {
                let child = child_id(&self.nodes[&root].recs[0])
                    .ok_or_else(|| corrupt(self.cfg.structure, root, "index entry"))?;
                self.load(ctx, child, level - 1)?;
                if self.fits(&self.nodes[&child].recs, level == 1, true) {
                    let (clevel, recs) = {
                        let c = self.node(child)?;
                        (c.level, std::mem::take(&mut c.recs))
                    };
                    self.free_node(ctx, child)?;
                    let n = self.node(root)?;
                    n.level = clevel;
                    n.recs = recs;
                    n.dirty = true;
                    continue;
                }
            }
            if !self.fits(&self.nodes[&root].recs, level == 0, true) {
                if level + 1 > MAX_LEVEL {
                    return Err(Error::unsupported("a tree deeper than the format allows"));
                }
                let recs = std::mem::take(&mut self.node(root)?.recs);
                let mut entries = Vec::new();
                for piece in self.pieces(recs, level == 0) {
                    let key = piece[0].key.clone();
                    let nid = self.new_node(ctx, level, piece)?;
                    entries.push(index_rec(key, nid));
                }
                let n = self.node(root)?;
                n.level = level + 1;
                n.recs = entries;
                n.dirty = true;
            }
            return Ok(());
        }
    }

    // ---- writing -------------------------------------------------------

    /// Encodes every changed node, leaves first. The caller writes the blocks
    /// in that order (design §4.2 step 2).
    pub fn flush(&mut self, io: &dyn BlockIo) -> Result<Vec<BlockWrite>> {
        let xid = io.xid();
        let mut ids: Vec<(u16, u64)> = self
            .nodes
            .values()
            .filter(|n| n.dirty)
            .map(|n| (n.level, n.id))
            .collect();
        ids.sort_unstable();
        let mut out = Vec::with_capacity(ids.len());
        for (_, id) in ids {
            let mut data = self.encode(&self.nodes[&id], id == self.root, xid)?;
            let paddr = self.nodes[&id].paddr;
            // The checksum is over the plain node; the disk holds it encrypted.
            if let Some(cipher) = &self.cfg.cipher
                && !cipher.encrypt_at(paddr, &mut data)
            {
                return Err(corrupt(self.cfg.structure, paddr, "block address"));
            }
            out.push(BlockWrite { paddr, data });
            self.node(id)?.dirty = false;
        }
        Ok(out)
    }

    /// Ends the transaction: nodes written are no longer "this transaction's".
    pub fn end_transaction(&mut self) {
        for n in self.nodes.values_mut() {
            n.fresh = false;
        }
    }

    fn encode(&self, n: &WNode, root: bool, xid: u64) -> Result<Vec<u8>> {
        let kind = if root { TYPE_BTREE } else { TYPE_BTREE_NODE };
        encode_node(
            &NodeShape {
                bs: self.bs,
                layout: self.cfg.layout,
                nonaligned: self.nonaligned(),
                level: n.level,
                root_info: root.then_some(&self.info),
                oid: n.id,
                xid,
                obj_type: u32::from(kind) | self.cfg.storage,
                subtype: self.cfg.subtype,
                paddr: n.paddr,
                structure: self.cfg.structure,
            },
            &n.recs,
        )
    }

    // ---- checking ------------------------------------------------------

    /// Walks the whole tree and checks what the writer promises: keys in
    /// order across the tree, every index key equal to its child's first
    /// key, levels, no empty non-root node, and the info's counts.
    pub fn check(&mut self, ctx: &mut Ctx<'_>) -> Result<()> {
        let root = self.root;
        let level = self.node(root)?.level;
        let (mut keys, mut nodes) = (0u64, 0u64);
        let mut last: Option<Vec<u8>> = None;
        self.check_node(ctx, root, level, None, &mut last, &mut keys, &mut nodes)?;
        if keys != self.info.key_count || nodes != self.info.node_count {
            return Err(corrupt(self.cfg.structure, root, "tree info counts"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_node(
        &mut self,
        ctx: &mut Ctx<'_>,
        id: u64,
        level: u16,
        parent_key: Option<&[u8]>,
        last: &mut Option<Vec<u8>>,
        keys: &mut u64,
        nodes: &mut u64,
    ) -> Result<()> {
        let st = self.cfg.structure;
        self.load(ctx, id, level)?;
        *nodes += 1;
        let recs = self.nodes[&id].recs.clone();
        let root = id == self.root;
        if recs.is_empty() && !root {
            return Err(corrupt(st, id, "an empty node"));
        }
        if !self.fits(&recs, level == 0, root) {
            return Err(corrupt(st, id, "a node over its size"));
        }
        if let (Some(pk), Some(first)) = (parent_key, recs.first())
            && pk != first.key.as_slice()
        {
            return Err(corrupt(
                st,
                id,
                "index key differs from the child's first key",
            ));
        }
        if level == 0 {
            for r in &recs {
                if let Some(prev) = last.as_deref()
                    && (self.cfg.cmp)(prev, &r.key) != Ordering::Less
                {
                    return Err(corrupt(st, id, "keys out of order"));
                }
                *last = Some(r.key.clone());
                *keys += 1;
            }
            return Ok(());
        }
        for r in &recs {
            let child = child_id(r).ok_or_else(|| corrupt(st, id, "index entry"))?;
            self.check_node(ctx, child, level - 1, Some(&r.key), last, keys, nodes)?;
        }
        Ok(())
    }
}

/// Everything about one node that is not its records.
pub(crate) struct NodeShape<'a> {
    pub bs: usize,
    pub layout: Layout,
    pub nonaligned: bool,
    pub level: u16,
    /// The tree info, for a root.
    pub root_info: Option<&'a TreeInfo>,
    pub oid: u64,
    pub xid: u64,
    /// `o_type` with its storage flags.
    pub obj_type: u32,
    pub subtype: u16,
    /// Where the node goes, for errors.
    pub paddr: u64,
    pub structure: &'static str,
}

/// Bytes of the table of contents of a node with `count` records. A fixed
/// tree reserves room for as many entries as the node could ever hold
/// (rounded up to the increment): measured on `mkapfs` trees, 112 entries
/// for 16-byte keys and values and 144 for a free queue's 16 and 8 at 4 KiB.
/// A variable tree's table starts at 16 entries and grows in steps of the increment.
pub(crate) fn toc_bytes(layout: Layout, bs: usize, leaf: bool, count: usize) -> usize {
    match layout {
        Layout::Fixed { key, value } => {
            // An index node's values are 8-byte child ids.
            let value = if leaf { usize::from(value) } else { CHILD_LEN };
            let per = 4 + usize::from(key) + value;
            ((bs - NODE_HEADER_END - INFO_LEN) / per).next_multiple_of(TOC_STEP) * 4
        }
        Layout::Variable => count.max(TOC_MIN).next_multiple_of(TOC_STEP) * 8,
    }
}

/// Bytes a node with these records takes (table of contents, keys, values,
/// header, and the tree info of a root).
pub(crate) fn node_size(
    layout: Layout,
    bs: usize,
    nonaligned: bool,
    leaf: bool,
    recs: &[Rec],
    root: bool,
) -> usize {
    let slot = |n: usize| if nonaligned { n } else { n.next_multiple_of(8) };
    let body: usize = recs
        .iter()
        .map(|r| slot(r.key.len()) + slot(r.val.as_ref().map_or(0, Vec::len)))
        .sum();
    let toc = toc_bytes(layout, bs, leaf, recs.len());
    // A fixed table holds only so many entries.
    let overfull = matches!(layout, Layout::Fixed { .. }) && recs.len() * 4 > toc;
    if overfull {
        return usize::MAX;
    }
    NODE_HEADER_END + toc + body + if root { INFO_LEN } else { 0 }
}

/// Encodes one node: the records in order, compact, sealed.
pub(crate) fn encode_node(shape: &NodeShape<'_>, recs: &[Rec]) -> Result<Vec<u8>> {
    let bs = shape.bs;
    let root = shape.root_info.is_some();
    let slot = |n: usize| {
        if shape.nonaligned {
            n
        } else {
            n.next_multiple_of(8)
        }
    };
    let fixed = matches!(shape.layout, Layout::Fixed { .. });
    let entry = if fixed { 4 } else { 8 };
    let count = recs.len();
    let toc_len = toc_bytes(shape.layout, bs, shape.level == 0, count);
    if count * entry > toc_len {
        return Err(corrupt(
            shape.structure,
            shape.paddr,
            "table of contents overflow",
        ));
    }
    let val_end = bs - if root { INFO_LEN } else { 0 };
    let key_start = NODE_HEADER_END + toc_len;
    let overflow = || corrupt(shape.structure, shape.paddr, "node overflow");
    if key_start > val_end {
        return Err(overflow());
    }
    let mut block = vec![0u8; bs];
    let (mut koff, mut voff) = (0usize, 0usize);
    for (i, r) in recs.iter().enumerate() {
        let at = NODE_HEADER_END + i * entry;
        let klen = r.key.len();
        let vlen = r.val.as_ref().map_or(0, Vec::len);
        let k_at = key_start + koff;
        if k_at + klen > val_end {
            return Err(overflow());
        }
        block[k_at..k_at + klen].copy_from_slice(&r.key);
        let ghost = r.val.is_none();
        if let Some(v) = &r.val {
            voff += slot(vlen);
            let v_at = val_end
                .checked_sub(voff)
                .filter(|&v| v >= k_at + slot(klen))
                .ok_or_else(overflow)?;
            block[v_at..v_at + vlen].copy_from_slice(v);
        }
        let v_field = if ghost { GHOST } else { voff as u16 };
        if fixed {
            block[at..at + 2].copy_from_slice(&(koff as u16).to_le_bytes());
            block[at + 2..at + 4].copy_from_slice(&v_field.to_le_bytes());
        } else {
            block[at..at + 2].copy_from_slice(&(koff as u16).to_le_bytes());
            block[at + 2..at + 4].copy_from_slice(&(klen as u16).to_le_bytes());
            block[at + 4..at + 6].copy_from_slice(&v_field.to_le_bytes());
            block[at + 6..at + 8].copy_from_slice(&(vlen as u16).to_le_bytes());
        }
        koff += slot(klen);
    }
    if key_start + koff > val_end - voff {
        return Err(overflow());
    }
    let free_len = (val_end - voff) - (key_start + koff);
    block[8..16].copy_from_slice(&shape.oid.to_le_bytes());
    block[16..24].copy_from_slice(&shape.xid.to_le_bytes());
    block[24..28].copy_from_slice(&shape.obj_type.to_le_bytes());
    block[28..32].copy_from_slice(&u32::from(shape.subtype).to_le_bytes());
    let mut flags = 0u16;
    if root {
        flags |= BTNODE_ROOT;
    }
    if shape.level == 0 {
        flags |= BTNODE_LEAF;
    }
    if fixed {
        flags |= BTNODE_FIXED;
    }
    block[32..34].copy_from_slice(&flags.to_le_bytes());
    block[34..36].copy_from_slice(&shape.level.to_le_bytes());
    block[36..40].copy_from_slice(&(count as u32).to_le_bytes());
    block[40..42].copy_from_slice(&0u16.to_le_bytes());
    block[42..44].copy_from_slice(&(toc_len as u16).to_le_bytes());
    block[44..46].copy_from_slice(&(koff as u16).to_le_bytes());
    block[46..48].copy_from_slice(&(free_len as u16).to_le_bytes());
    for at in [48usize, 52] {
        block[at..at + 2].copy_from_slice(&NO_LIST.to_le_bytes());
        block[at + 2..at + 4].copy_from_slice(&0u16.to_le_bytes());
    }
    if let Some(i) = shape.root_info {
        let f = bs - INFO_LEN;
        block[f..f + 4].copy_from_slice(&i.flags.to_le_bytes());
        block[f + 4..f + 8].copy_from_slice(&i.node_size.to_le_bytes());
        block[f + 8..f + 12].copy_from_slice(&i.key_size.to_le_bytes());
        block[f + 12..f + 16].copy_from_slice(&i.value_size.to_le_bytes());
        block[f + 16..f + 20].copy_from_slice(&i.longest_key.to_le_bytes());
        block[f + 20..f + 24].copy_from_slice(&i.longest_value.to_le_bytes());
        block[f + 24..f + 32].copy_from_slice(&i.key_count.to_le_bytes());
        block[f + 32..f + 40].copy_from_slice(&i.node_count.to_le_bytes());
    }
    object::seal(&mut block);
    Ok(block)
}

#[cfg(test)]
pub(crate) mod tests;
