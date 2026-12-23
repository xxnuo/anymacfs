// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The object map writer (design `y3-apfs-write.md` §5.2).
//!
//! An object map is a physical B-tree of `(oid, xid) -> (flags, size, paddr)`
//! behind an `omap_phys_t` object. [`OmapWriter`] changes it inside a
//! transaction: a virtual object that changes gets a mapping at the
//! transaction's xid, and the previous mapping goes away **unless a snapshot
//! needs it** (design §5.2: its xid is not above the newest snapshot's, read
//! from `om_most_recent_snap`), in which case the entry and its block stay.
//! A deleted object whose older mappings must stay for a snapshot gets a
//! tombstone (`OMAP_VAL_DELETED`) at the transaction's xid. The snapshot tree
//! itself is read, never changed.
//!
//! The writer is the [`VirtualMap`] of every virtual tree of its volume.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::sync::Arc;

use super::btree::{BlockIo, Config, Ctx, KeyCmp, PutMode, TreeWriter, VirtualMap};
use super::spaceman::BlockWrite;
use crate::btree::Layout;
use crate::bytes::{le_u32, le_u64};
use crate::object::{self, OBJ_PHYSICAL, TYPE_BTREE, TYPE_OMAP, TYPE_OMAP_TREE};
use crate::omap::{Mapping, OMAP_VAL_DELETED, OMAP_VAL_ENCRYPTED};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

const OM_FLAGS: usize = 32;
const OM_SNAP_COUNT: usize = 36;
const OM_TREE_TYPE: usize = 40;
const OM_TREE_OID: usize = 48;
const OM_MOST_RECENT_SNAP: usize = 64;
const OM_REVERT_MIN: usize = 72;
const OM_REVERT_MAX: usize = 80;
/// `OMAP_ENCRYPTING | OMAP_DECRYPTING | OMAP_KEYROLLING | OMAP_CRYPTO_GENERATION`.
const OM_CRYPTO_FLAGS: u32 = 0x2 | 0x4 | 0x8 | 0x10;
const STRUCTURE: &str = "object map";

fn bad(paddr: u64, what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        STRUCTURE,
        Location::Block(paddr),
        CorruptKind::Other(what),
    ))
}

fn pair(k: &[u8]) -> (u64, u64) {
    (le_u64(k, 0).unwrap_or(0), le_u64(k, 8).unwrap_or(0))
}

fn omap_key(oid: u64, xid: u64) -> Vec<u8> {
    let mut k = oid.to_le_bytes().to_vec();
    k.extend_from_slice(&xid.to_le_bytes());
    k
}

fn omap_val(flags: u32, size: u32, paddr: u64) -> Vec<u8> {
    let mut v = flags.to_le_bytes().to_vec();
    v.extend_from_slice(&size.to_le_bytes());
    v.extend_from_slice(&paddr.to_le_bytes());
    v
}

/// The tree configuration every object map shares.
pub(crate) fn tree_config() -> Config {
    let cmp: KeyCmp = Arc::new(|a: &[u8], b: &[u8]| pair(a).cmp(&pair(b)));
    Config {
        layout: Layout::Fixed { key: 16, value: 16 },
        virtual_tree: false,
        storage: OBJ_PHYSICAL,
        subtype: TYPE_OMAP_TREE,
        cmp,
        structure: "object map tree",
        cipher: None,
    }
}

/// One object map under change.
pub(crate) struct OmapWriter {
    /// The `omap_phys_t` block.
    paddr: u64,
    phys: Vec<u8>,
    /// `om_tree_oid` as the stored `omap_phys_t` has it.
    stored_tree: u64,
    tree: TreeWriter,
    newest_snap: u64,
    /// The `omap_phys_t` changed beside the tree (a snapshot was recorded).
    phys_dirty: bool,
    phys_fresh: bool,
    block_size: u32,
}

/// An entry as stored.
#[derive(Debug, Clone, Copy)]
struct Entry {
    xid: u64,
    flags: u32,
    size: u32,
    paddr: u64,
}

impl Entry {
    fn deleted(&self) -> bool {
        self.flags & OMAP_VAL_DELETED != 0
    }
}

impl OmapWriter {
    /// Opens the object map whose `omap_phys_t` is at `paddr`.
    pub fn open(io: &mut dyn BlockIo, paddr: u64) -> Result<Self> {
        let phys = io.read(paddr)?;
        object::verify(&phys, paddr, STRUCTURE, &[TYPE_OMAP], Some(paddr))?;
        let short = || bad(paddr, "object map is too short");
        let flags = le_u32(&phys, OM_FLAGS).ok_or_else(short)?;
        let tree_type = le_u32(&phys, OM_TREE_TYPE).ok_or_else(short)?;
        let tree_oid = le_u64(&phys, OM_TREE_OID).ok_or_else(short)?;
        let newest_snap = le_u64(&phys, OM_MOST_RECENT_SNAP).ok_or_else(short)?;
        // `OMAP_MANUALLY_MANAGED`, the three encryption flags, `OMAP_CRYPTO_GENERATION`.
        if flags & !0x1F != 0 {
            return Err(Error::ReadOnly {
                reason: "Written by a newer macOS than Disk Atlas knows".into(),
            });
        }
        if flags & OM_CRYPTO_FLAGS != 0 {
            return Err(Error::unsupported("an object map that is being encrypted"));
        }
        if le_u64(&phys, OM_REVERT_MIN).ok_or_else(short)? != 0
            || le_u64(&phys, OM_REVERT_MAX).ok_or_else(short)? != 0
        {
            return Err(Error::unsupported("an object map with a pending revert"));
        }
        // A physical B-tree with headers.
        if tree_type != (u32::from(TYPE_BTREE) | OBJ_PHYSICAL) {
            return Err(bad(paddr, "object map tree type"));
        }
        let block_size = io.block_size() as u32;
        let tree = {
            let mut ctx = Ctx { io, map: None };
            TreeWriter::open(&mut ctx, tree_config(), tree_oid)?
        };
        Ok(Self {
            paddr,
            phys,
            stored_tree: tree_oid,
            tree,
            newest_snap,
            phys_dirty: false,
            phys_fresh: false,
            block_size,
        })
    }

    /// A new object map whose tree is one empty root, for a test or a new
    /// volume; written at the next flush.
    #[cfg(test)]
    pub fn create(io: &mut dyn BlockIo, newest_snap: u64) -> Result<Self> {
        let block_size = io.block_size() as u32;
        let tree = {
            let mut ctx = Ctx {
                io: &mut *io,
                map: None,
            };
            TreeWriter::create(&mut ctx, tree_config(), 0x4 | 0x10)?
        };
        let paddr = io.alloc()?;
        let mut phys = vec![0u8; io.block_size()];
        phys[OM_TREE_TYPE..OM_TREE_TYPE + 4]
            .copy_from_slice(&(u32::from(TYPE_BTREE) | OBJ_PHYSICAL).to_le_bytes());
        phys[44..48].copy_from_slice(&(u32::from(TYPE_BTREE) | OBJ_PHYSICAL).to_le_bytes());
        phys[OM_MOST_RECENT_SNAP..OM_MOST_RECENT_SNAP + 8]
            .copy_from_slice(&newest_snap.to_le_bytes());
        let mut w = Self {
            paddr,
            phys,
            stored_tree: 0,
            tree,
            newest_snap,
            phys_dirty: false,
            phys_fresh: true,
            block_size,
        };
        w.put_phys_header(io.xid());
        Ok(w)
    }

    /// The object map's block (it moves at each transaction that changes it).
    pub fn paddr(&self) -> u64 {
        self.paddr
    }

    /// Mappings stored (tombstones and retained entries included).
    pub fn entry_count(&self) -> u64 {
        self.tree.key_count()
    }

    /// The newest snapshot's xid (`om_most_recent_snap`); 0 for none.
    pub fn newest_snapshot(&self) -> u64 {
        self.newest_snap
    }

    /// `om_snapshot_tree_oid`: the tree of snapshots, 0 for none.
    #[cfg(test)]
    pub fn snapshot_tree_oid(&self) -> u64 {
        le_u64(&self.phys, 56).unwrap_or(0)
    }

    /// Records a snapshot taken at `xid` whose entry is in the snapshot tree
    /// `tree_oid` (a test fixture: the writer never creates snapshots).
    #[cfg(test)]
    pub fn record_snapshot(&mut self, tree_oid: u64, xid: u64) {
        let count = self.snapshot_count() + 1;
        self.phys[OM_SNAP_COUNT..OM_SNAP_COUNT + 4].copy_from_slice(&count.to_le_bytes());
        self.phys[44..48].copy_from_slice(&(u32::from(TYPE_BTREE) | OBJ_PHYSICAL).to_le_bytes());
        self.phys[56..64].copy_from_slice(&tree_oid.to_le_bytes());
        self.phys[OM_MOST_RECENT_SNAP..OM_MOST_RECENT_SNAP + 8].copy_from_slice(&xid.to_le_bytes());
        self.newest_snap = xid;
        self.phys_dirty = true;
    }

    /// Snapshots the map knows (`om_snap_count`).
    pub fn snapshot_count(&self) -> u32 {
        le_u32(&self.phys, OM_SNAP_COUNT).unwrap_or(0)
    }

    /// Our own check of the tree under the map.
    pub fn check(&mut self, io: &mut dyn BlockIo) -> Result<()> {
        let mut ctx = Ctx { io, map: None };
        self.tree.check(&mut ctx)
    }

    fn newest(&mut self, io: &mut dyn BlockIo, oid: u64) -> Result<Option<Entry>> {
        self.entry_le(io, oid, u64::MAX)
    }

    /// The entry of `oid` with the highest xid not above `max_xid`.
    fn entry_le(&mut self, io: &mut dyn BlockIo, oid: u64, max_xid: u64) -> Result<Option<Entry>> {
        let mut ctx = Ctx { io, map: None };
        let Some(rec) = self.tree.last_le(&mut ctx, &omap_key(oid, max_xid))? else {
            return Ok(None);
        };
        let (found, xid) = pair(&rec.key);
        if found != oid {
            return Ok(None);
        }
        let v = rec.val.unwrap_or_default();
        let short = || bad(self.paddr, "object map record is too short");
        Ok(Some(Entry {
            xid,
            flags: le_u32(&v, 0).ok_or_else(short)?,
            size: le_u32(&v, 4).ok_or_else(short)?,
            paddr: le_u64(&v, 8).ok_or_else(short)?,
        }))
    }

    fn older_exists(&mut self, io: &mut dyn BlockIo, oid: u64, below_xid: u64) -> Result<bool> {
        match below_xid.checked_sub(1) {
            Some(max) => Ok(self.entry_le(io, oid, max)?.is_some()),
            None => Ok(false),
        }
    }

    fn put(
        &mut self,
        io: &mut dyn BlockIo,
        oid: u64,
        xid: u64,
        e: Entry,
        mode: PutMode,
    ) -> Result<()> {
        let mut ctx = Ctx { io, map: None };
        self.tree.put(
            &mut ctx,
            &omap_key(oid, xid),
            Some(&omap_val(e.flags, e.size, e.paddr)),
            mode,
        )?;
        Ok(())
    }

    fn drop_entry(&mut self, io: &mut dyn BlockIo, oid: u64, xid: u64) -> Result<()> {
        let mut ctx = Ctx { io, map: None };
        self.tree.remove(&mut ctx, &omap_key(oid, xid))?;
        Ok(())
    }

    /// Where `oid` is as of `max_xid`, as the reader resolves it.
    pub fn lookup(
        &mut self,
        io: &mut dyn BlockIo,
        oid: u64,
        max_xid: u64,
    ) -> Result<Option<Mapping>> {
        Ok(self
            .entry_le(io, oid, max_xid)?
            .filter(|e| !e.deleted())
            .map(|e| Mapping {
                paddr: e.paddr,
                flags: e.flags,
                size: e.size,
                xid: e.xid,
            }))
    }

    /// Maps `oid` to `paddr` with the object's flags and size (a new object).
    pub fn remap_with(
        &mut self,
        io: &mut dyn BlockIo,
        oid: u64,
        paddr: u64,
        flags: u32,
        size: u32,
    ) -> Result<()> {
        let xid = io.xid();
        let cur = self.newest(io, oid)?;
        let new = Entry {
            xid,
            flags,
            size,
            paddr,
        };
        match cur {
            Some(old) if old.xid == xid => {
                // Changed twice in one transaction: one entry, and the block
                // the first change took goes straight back.
                if !old.deleted() {
                    io.free(old.paddr)?;
                }
                self.put(io, oid, xid, new, PutMode::Upsert)
            }
            Some(old) => {
                self.put(io, oid, xid, new, PutMode::Insert)?;
                // The old entry stays when a snapshot reaches it.
                if old.xid > self.newest_snap {
                    self.drop_entry(io, oid, old.xid)?;
                    if !old.deleted() {
                        io.free(old.paddr)?;
                    }
                }
                Ok(())
            }
            None => self.put(io, oid, xid, new, PutMode::Insert),
        }
    }

    fn tombstone(&mut self, io: &mut dyn BlockIo, oid: u64, mode: PutMode) -> Result<()> {
        let xid = io.xid();
        let e = Entry {
            xid,
            flags: OMAP_VAL_DELETED,
            size: 0,
            paddr: 0,
        };
        self.put(io, oid, xid, e, mode)
    }

    // ---- committing ----------------------------------------------------

    fn put_phys_header(&mut self, xid: u64) {
        self.phys[8..16].copy_from_slice(&self.paddr.to_le_bytes());
        self.phys[16..24].copy_from_slice(&xid.to_le_bytes());
        let t = u32::from(TYPE_OMAP) | OBJ_PHYSICAL;
        self.phys[24..28].copy_from_slice(&t.to_le_bytes());
        self.phys[28..32].copy_from_slice(&0u32.to_le_bytes());
    }

    /// True when a flush would write something.
    pub fn is_dirty(&self) -> bool {
        self.tree.is_dirty() || self.tree.root_id() != self.stored_tree || self.phys_dirty
    }

    /// The blocks of the changed tree nodes, leaves first, then the object
    /// map object in its new block (it moves when the tree's root did).
    /// After it, [`Self::paddr`] is where the volume (or the container) must
    /// point.
    pub fn flush(&mut self, io: &mut dyn BlockIo) -> Result<Vec<BlockWrite>> {
        let mut out = self.tree.flush(&*io)?;
        let root = self.tree.root_id();
        if root != self.stored_tree || self.phys_dirty {
            if !self.phys_fresh {
                let new = io.alloc()?;
                io.free(self.paddr)?;
                self.paddr = new;
                self.phys_fresh = true;
            }
            self.phys[OM_TREE_OID..OM_TREE_OID + 8].copy_from_slice(&root.to_le_bytes());
            self.put_phys_header(io.xid());
            let mut block = self.phys.clone();
            object::seal(&mut block);
            out.push(BlockWrite {
                paddr: self.paddr,
                data: block,
            });
            self.stored_tree = root;
            self.phys_dirty = false;
        }
        Ok(out)
    }

    /// Ends the transaction.
    pub fn end_transaction(&mut self) {
        self.tree.end_transaction();
        self.phys_dirty = false;
        self.phys_fresh = false;
    }

    /// Bytes an object of this map takes (the volume's block size).
    pub fn block_size(&self) -> u32 {
        self.block_size
    }
}

impl VirtualMap for OmapWriter {
    fn resolve(&mut self, io: &mut dyn BlockIo, oid: u64) -> Result<(u64, u32)> {
        let xid = io.xid();
        let found = self.lookup(io, oid, xid)?.map(|m| (m.paddr, m.flags));
        found.ok_or_else(|| {
            Error::Corrupt(Corruption::new(
                STRUCTURE,
                Location::Object(oid),
                CorruptKind::Other("virtual object is not in the object map"),
            ))
        })
    }

    fn remap(&mut self, io: &mut dyn BlockIo, oid: u64, paddr: u64, encrypted: bool) -> Result<()> {
        // A changed object keeps its flags and size; a new one is a plain
        // block-sized object. Either way the mapping says when the block is
        // written encrypted.
        let (flags, size) = match self.newest(io, oid)? {
            Some(e) if !e.deleted() => (e.flags, e.size),
            _ => (0, self.block_size),
        };
        let encrypted = if encrypted { OMAP_VAL_ENCRYPTED } else { 0 };
        self.remap_with(io, oid, paddr, flags | encrypted, size)
    }

    fn unmap(&mut self, io: &mut dyn BlockIo, oid: u64) -> Result<()> {
        let xid = io.xid();
        let Some(cur) = self.newest(io, oid)? else {
            return Ok(());
        };
        if cur.deleted() {
            return Ok(());
        }
        if cur.xid == xid {
            // Mapped in this transaction: its block goes straight back, and
            // an older mapping a snapshot keeps must not show through.
            self.drop_entry(io, oid, xid)?;
            io.free(cur.paddr)?;
            if self.older_exists(io, oid, xid)? {
                self.tombstone(io, oid, PutMode::Insert)?;
            }
        } else if cur.xid <= self.newest_snap {
            self.tombstone(io, oid, PutMode::Insert)?;
        } else {
            self.drop_entry(io, oid, cur.xid)?;
            io.free(cur.paddr)?;
            if self.older_exists(io, oid, cur.xid)? {
                self.tombstone(io, oid, PutMode::Insert)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
