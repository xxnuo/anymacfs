// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The container writer and its transaction (design `y3-apfs-write.md` §2,
//! §3, §4).
//!
//! [`ContainerWriter`] owns what every volume of a container shares: the
//! target, the space manager, the container object map, the checkpoint
//! rings. An operation runs inside the open transaction; [`commit`] writes it
//! in the order of design §4.2 (data, then the new objects, then the
//! ephemeral objects with their map, then the superblock, a flush between
//! each step; block 0 is not rewritten) so a crash leaves the previous
//! checkpoint the newest valid one.
//!
//! A transaction that fails half way is dropped by reopening the container
//! from the disk; a commit that fails after it began writing poisons the
//! writer (every later call fails) because only the disk knows what state it
//! is in.
//!
//! [`commit`]: ContainerWriter::commit
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::btree::BlockIo;
use super::checkpoint::{self, Checkpoint, Header, MapEntry, NewObject, Rings};
use super::fs::{
    Op, SB_ALLOC_COUNT, SB_BLOCKS_ALLOCED, SB_BLOCKS_FREED, SB_EXTREF_OID, SB_OMAP_OID, VolState,
};
use super::omap::OmapWriter;
use super::spaceman::{BlockWrite, SpaceError, SpacemanWriter};
use crate::bytes::{le_u32, le_u64};
use crate::container::{Blocks, Container};
use crate::crypt::VolumeCipher;
use crate::object::{self, ObjHeader, TYPE_BTREE, TYPE_BTREE_NODE, TYPE_FS, TYPE_NX_SUPERBLOCK};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::io::block::{BlockSource, BlockTarget};

/// An open transaction commits itself after this long (design §2).
pub(crate) const COMMIT_AFTER: Duration = Duration::from_secs(1);
/// Or when this much metadata is dirty.
pub(crate) const COMMIT_DIRTY_BYTES: u64 = 64 << 20;
/// `o_subtype` of a free queue tree's nodes.
const FREE_QUEUE_SUBTYPE: u32 = 0x9;

const REFUSED_FREE_SPACE: &str = "The free-space map is damaged: run First Aid on a Mac";
const REFUSED_UNCLEAN: &str =
    "This disk was not ejected cleanly. Connect it to a Mac, or let Disk Atlas open it read-only";

pub(crate) fn read_only(reason: &'static str) -> Error {
    Error::ReadOnly {
        reason: reason.into(),
    }
}

fn corrupt(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "space manager",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// A space manager error as the caller sees it: damage found while loading
/// is a refusal, damage found by a later change is corruption.
pub(crate) fn space_err(e: SpaceError, loading: bool) -> Error {
    match e {
        SpaceError::Damaged(_) if loading => read_only(REFUSED_FREE_SPACE),
        SpaceError::Damaged(what) => corrupt(what),
        SpaceError::Unsupported(what) => Error::unsupported(what),
        SpaceError::Fs(e) => e,
    }
}

/// A volume superblock changed in this transaction.
struct StagedVolume {
    paddr: u64,
    data: Vec<u8>,
}

/// The open transaction.
struct Tx {
    xid: u64,
    opened: Instant,
    /// Anything changed (a block taken or given back, an object staged).
    touched: bool,
    /// Blocks the transaction took for metadata.
    meta_blocks: u64,
    volumes: BTreeMap<u64, StagedVolume>,
}

/// What a container writer is made of, loaded from the disk.
pub(crate) struct ContainerWriter {
    target: Arc<dyn BlockTarget>,
    blocks: Arc<Blocks>,
    bs: usize,
    rings: Rings,
    newest: Checkpoint,
    fallback: Option<Checkpoint>,
    next_oid: u64,
    sm: SpacemanWriter,
    omap: OmapWriter,
    tx: Option<Tx>,
    poisoned: bool,
    /// Volumes changed in the open transaction (design §4.1).
    vols: BTreeMap<u64, VolState>,
    /// The ciphers of the encrypted volumes unlocked for writing, by oid.
    keys: BTreeMap<u64, Arc<VolumeCipher>>,
}

/// The services trees and the object map use, over the writer's parts.
pub(crate) struct Io<'a> {
    pub(crate) sm: &'a mut SpacemanWriter,
    pub(crate) blocks: &'a Blocks,
    xid: u64,
    next_oid: &'a mut u64,
    touched: &'a mut bool,
    meta_blocks: &'a mut u64,
    staged: &'a BTreeMap<u64, StagedVolume>,
    /// Blocks taken and given back for the volume being changed
    /// (`apfs_fs_alloc_count` and the totals follow them).
    pub(crate) delta: Option<&'a mut BlockDelta>,
}

/// What a volume took and gave back in the open transaction.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BlockDelta {
    pub taken: u64,
    pub given: u64,
}

impl BlockIo for Io<'_> {
    fn block_size(&self) -> usize {
        self.blocks.block_size as usize
    }
    fn xid(&self) -> u64 {
        self.xid
    }
    fn read(&mut self, paddr: u64) -> Result<Vec<u8>> {
        if let Some(v) = self.staged.values().find(|v| v.paddr == paddr) {
            return Ok(v.data.clone());
        }
        self.blocks.block(paddr)
    }
    fn alloc(&mut self) -> Result<u64> {
        let e = self
            .sm
            .alloc(self.blocks, 1, 1)
            .map_err(|e| space_err(e, false))?;
        *self.touched = true;
        *self.meta_blocks += 1;
        if let Some(d) = self.delta.as_deref_mut() {
            d.taken += 1;
        }
        e.first()
            .map(|x| x.paddr)
            .ok_or_else(|| corrupt("allocation returned nothing"))
    }
    fn free(&mut self, paddr: u64) -> Result<()> {
        *self.touched = true;
        if let Some(d) = self.delta.as_deref_mut() {
            d.given += 1;
        }
        self.sm
            .free(self.blocks, paddr, 1)
            .map_err(|e| space_err(e, false))
    }
    fn new_oid(&mut self) -> Result<u64> {
        let oid = *self.next_oid;
        *self.next_oid = oid.checked_add(1).ok_or_else(|| corrupt("object ids"))?;
        *self.touched = true;
        Ok(oid)
    }
}

impl Io<'_> {
    /// Takes `count` blocks for file data: one run if there is one, else at
    /// most `max_extents` runs. `NoSpace` comes before any change.
    pub(crate) fn take_blocks(
        &mut self,
        count: u64,
        max_extents: usize,
    ) -> Result<Vec<super::spaceman::Extent>> {
        let e = self
            .sm
            .alloc(self.blocks, count, max_extents)
            .map_err(|e| space_err(e, false))?;
        *self.touched = true;
        if let Some(d) = self.delta.as_deref_mut() {
            d.taken += count;
        }
        Ok(e)
    }

    /// Gives `count` blocks at `paddr` back (queued, or at once when this
    /// transaction took them).
    pub(crate) fn give_blocks(&mut self, paddr: u64, count: u64) -> Result<()> {
        *self.touched = true;
        if let Some(d) = self.delta.as_deref_mut() {
            d.given += count;
        }
        self.sm
            .free(self.blocks, paddr, count)
            .map_err(|e| space_err(e, false))
    }

    /// Free blocks on the main device.
    pub(crate) fn free_blocks(&self) -> u64 {
        self.sm.free_count()
    }
}

/// Object ids stop here, so a transaction never runs a counter off its end.
const ID_LIMIT: u64 = u64::MAX - (1 << 32);

/// The xid of the next transaction: after the newest checkpoint and not
/// before what its superblock says is next.
fn next_xid(newest: &Checkpoint) -> Result<u64> {
    let hinted = le_u64(&newest.sb, checkpoint::SB_NEXT_XID).unwrap_or(0);
    newest
        .xid
        .checked_add(1)
        .map(|n| n.max(hinted))
        .filter(|&x| x < ID_LIMIT)
        .ok_or_else(|| corrupt("transaction ids are used up"))
}

/// The ephemeral object `entry` as its checkpoint stored it.
fn read_ephemeral(blocks: &Blocks, entry: &MapEntry) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; entry.size as usize];
    blocks.read(entry.paddr, &mut buf)?;
    Ok(buf)
}

impl ContainerWriter {
    /// The space manager, for tests that look inside it.
    #[cfg(test)]
    pub(crate) fn space(&self) -> &SpacemanWriter {
        &self.sm
    }

    /// Opens the container in `target` for writing: the reader's mount, then
    /// the container-level refusals of design §3, all before anything is written.
    pub(crate) fn open(target: Arc<dyn BlockTarget>) -> Result<Self> {
        let source: Arc<dyn BlockSource> = target.clone();
        let container = Container::open(source)?;
        let blocks = Arc::clone(&container.blocks);
        let bs = blocks.block_size as usize;
        let sb = &container.superblock;
        let uuid = sb.uuid;
        let rings = {
            let raw0 = blocks.block(0)?;
            Rings::of(&raw0, blocks.block_count)?
        };
        let scan = rings.scan(&blocks, &uuid)?;
        // The checkpoint the reader chose must be the newest the ring holds,
        // and in the ring (not block 0's fallback).
        let Some(&(_, sb_paddr)) = scan.valid.iter().find(|&&(x, _)| x == container.xid()) else {
            return Err(read_only(REFUSED_UNCLEAN));
        };
        if scan.newest_unverified > container.xid()
            || scan
                .valid
                .first()
                .is_some_and(|&(x, _)| x > container.xid())
        {
            return Err(read_only(REFUSED_UNCLEAN));
        }
        let newest = rings.read_checkpoint(&blocks, sb_paddr)?;
        let raw0 = blocks.block(0)?;
        if ObjHeader::read(&raw0).is_some_and(|h| h.xid > newest.xid) {
            return Err(read_only(REFUSED_UNCLEAN));
        }
        // The fallback: the next valid checkpoint down whose maps verify.
        let fallback = scan
            .valid
            .iter()
            .filter(|&&(x, _)| x < newest.xid)
            .find_map(|&(_, p)| rings.read_checkpoint(&blocks, p).ok());
        refuse_container(&newest, &blocks, &rings, target.len())?;
        let xid = next_xid(&newest)?;
        let next_oid = le_u64(&newest.sb, checkpoint::SB_NEXT_OID)
            .filter(|&o| o != 0 && o < ID_LIMIT)
            .ok_or_else(|| corrupt("next object id"))?;
        let spaceman_oid = le_u64(&newest.sb, 152).unwrap_or(0);
        let entry = newest
            .maps
            .iter()
            .find(|m| m.oid == spaceman_oid)
            .ok_or_else(|| corrupt("the space manager is not in the checkpoint map"))?;
        let raw = read_ephemeral(&blocks, entry)?;
        let fetch = |oid: u64| {
            let e = newest.maps.iter().find(|m| m.oid == oid)?;
            read_ephemeral(&blocks, e).ok()
        };
        let mut sm = SpacemanWriter::load_with(raw, &blocks, Some(&fetch))
            .map_err(|e| space_err(e, true))?;
        sm.reserve(
            rings.desc_base,
            rings.desc_base + u64::from(rings.desc_blocks),
        );
        sm.reserve(
            rings.data_base,
            rings.data_base + u64::from(rings.data_blocks),
        );
        // The keys of an encrypted container: never handed out, never given
        // back. A map that calls one of their blocks free is damaged.
        let (ranges, _) = crate::crypt::key_ranges(&blocks, container.superblock.keylocker, &uuid);
        for (start, len) in ranges {
            sm.require_used_run(&blocks, start, len)
                .map_err(|e| space_err(e, true))?;
            sm.reserve(start, start.saturating_add(len));
        }
        let omap_paddr = le_u64(&newest.sb, checkpoint::SB_OMAP_OID).unwrap_or(0);
        let omap = {
            let mut touched = false;
            let mut meta = 0;
            let mut oid = next_oid;
            let mut io = Io {
                sm: &mut sm,
                blocks: &blocks,
                xid,
                next_oid: &mut oid,
                touched: &mut touched,
                meta_blocks: &mut meta,
                staged: &BTreeMap::new(),
                delta: None,
            };
            OmapWriter::open(&mut io, omap_paddr)?
        };
        Ok(Self {
            target,
            blocks,
            bs,
            rings,
            newest,
            fallback,
            next_oid,
            sm,
            omap,
            tx: None,
            poisoned: false,
            vols: BTreeMap::new(),
            keys: BTreeMap::new(),
        })
    }

    /// Takes the cipher the encrypted volume `oid` was unlocked with, once the
    /// writer has opened the volume with it. Nothing is written.
    pub(crate) fn unlock(&mut self, oid: u64, cipher: Arc<VolumeCipher>) -> Result<()> {
        let sb = self.volume_superblock(oid)?;
        let xid = self.tx.as_ref().map_or(self.newest.xid, |t| t.xid);
        let mut touched = false;
        let mut meta = 0;
        let mut io = Io {
            sm: &mut self.sm,
            blocks: &self.blocks,
            xid,
            next_oid: &mut self.next_oid,
            touched: &mut touched,
            meta_blocks: &mut meta,
            staged: &BTreeMap::new(),
            delta: None,
        };
        VolState::load(&mut io, oid, sb, Some(Arc::clone(&cipher)))?;
        self.keys.insert(oid, cipher);
        Ok(())
    }

    /// The cipher of the volume `oid`, if it was unlocked.
    pub(crate) fn key(&self, oid: u64) -> Option<Arc<VolumeCipher>> {
        self.keys.get(&oid).cloned()
    }

    /// Every unlocked volume's cipher, by oid.
    pub(crate) fn keys(&self) -> BTreeMap<u64, Arc<VolumeCipher>> {
        self.keys.clone()
    }

    pub(crate) fn blocks(&self) -> &Arc<Blocks> {
        &self.blocks
    }

    /// The xid of the newest checkpoint.
    pub(crate) fn xid(&self) -> u64 {
        self.newest.xid
    }

    /// The volumes' virtual oids, in slot order.
    pub(crate) fn fs_oids(&self) -> Vec<u64> {
        let max_fs = le_u32(&self.newest.sb, 180).unwrap_or(0) as usize;
        (0..max_fs.min(100))
            .filter_map(|i| le_u64(&self.newest.sb, 184 + i * 8))
            .filter(|&o| o != 0)
            .collect()
    }

    fn check_usable(&self) -> Result<()> {
        if self.poisoned {
            return Err(read_only(
                "The disk changed while writing: close it and open it again",
            ));
        }
        Ok(())
    }

    /// Starts a transaction unless one is open: the space manager learns the
    /// xid and releases the blocks the two newest checkpoints no longer reach.
    pub(crate) fn begin(&mut self) -> Result<u64> {
        self.check_usable()?;
        if let Some(tx) = &self.tx {
            return Ok(tx.xid);
        }
        let xid = next_xid(&self.newest)?;
        if self.next_oid >= ID_LIMIT {
            return Err(corrupt("object ids are used up"));
        }
        self.sm.begin(xid);
        let boundary = self.fallback.as_ref().map_or(0, |c| c.xid);
        self.sm
            .release(&self.blocks, boundary)
            .map_err(|e| space_err(e, false))?;
        self.tx = Some(Tx {
            xid,
            opened: Instant::now(),
            touched: false,
            meta_blocks: 0,
            volumes: BTreeMap::new(),
        });
        Ok(xid)
    }

    /// Drops the open transaction and everything it changed in memory: the
    /// container is read again from the disk, which is the last checkpoint.
    /// Also clears a poisoned writer.
    pub(crate) fn abort(&mut self) -> Result<()> {
        let mut fresh = Self::open(Arc::clone(&self.target))?;
        fresh.keys = std::mem::take(&mut self.keys);
        *self = fresh;
        Ok(())
    }

    /// True when an open transaction has changes a commit would write.
    pub(crate) fn is_dirty(&self) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|t| t.touched || !t.volumes.is_empty())
            || self.vols.values().any(VolState::is_dirty)
            || self.sm.is_dirty()
    }

    /// True when the transaction has been open for a second or holds 64 MiB of metadata.
    pub(crate) fn commit_due(&self) -> bool {
        self.tx.as_ref().is_some_and(|t| {
            self.is_dirty()
                && (t.opened.elapsed() >= COMMIT_AFTER
                    || t.meta_blocks.saturating_mul(self.bs as u64) >= COMMIT_DIRTY_BYTES)
        })
    }

    /// Changes the volume superblock `oid` (a virtual object of the container
    /// map) with `edit`: copy-on-write into a new block, mapped at this
    /// transaction's xid; changed again in the same transaction it is edited in place.
    pub(crate) fn edit_volume_superblock(
        &mut self,
        oid: u64,
        edit: impl FnOnce(&mut [u8]),
    ) -> Result<()> {
        let xid = self.begin()?;
        let tx = self.tx.as_mut().ok_or_else(|| corrupt("no transaction"))?;
        if let Some(v) = tx.volumes.get_mut(&oid) {
            edit(&mut v.data);
            return Ok(());
        }
        let mut io = Io {
            sm: &mut self.sm,
            blocks: &self.blocks,
            xid,
            next_oid: &mut self.next_oid,
            touched: &mut tx.touched,
            meta_blocks: &mut tx.meta_blocks,
            staged: &tx.volumes,
            delta: None,
        };
        let mapping = self.omap.lookup(&mut io, oid, xid)?.ok_or_else(|| {
            Error::Corrupt(Corruption::new(
                "container object map",
                Location::Object(oid),
                CorruptKind::Other("volume is not in the container's object map"),
            ))
        })?;
        let mut data = io.read(mapping.paddr)?;
        object::verify(
            &data,
            mapping.paddr,
            "volume superblock",
            &[TYPE_FS],
            Some(oid),
        )?;
        edit(&mut data);
        let paddr = io.alloc()?;
        self.omap
            .remap_with(&mut io, oid, paddr, mapping.flags, mapping.size)?;
        tx.volumes.insert(oid, StagedVolume { paddr, data });
        Ok(())
    }

    /// Runs `f` on the volume `oid` inside the open transaction (opened if
    /// need be). An error after `f` changed a tree drops the whole
    /// transaction (the container is read again from the disk): the changes
    /// of earlier operations in it are lost with this one.
    pub(crate) fn operate<R>(
        &mut self,
        oid: u64,
        now: u64,
        f: impl FnOnce(&mut Op<'_>) -> Result<R>,
    ) -> Result<R> {
        self.check_usable()?;
        let xid = self.begin()?;
        if !self.vols.contains_key(&oid) {
            let sb = self.volume_superblock(oid)?;
            let cipher = self.key(oid);
            let tx = self.tx.as_mut().ok_or_else(|| corrupt("no transaction"))?;
            let mut io = Io {
                sm: &mut self.sm,
                blocks: &self.blocks,
                xid,
                next_oid: &mut self.next_oid,
                touched: &mut tx.touched,
                meta_blocks: &mut tx.meta_blocks,
                staged: &tx.volumes,
                delta: None,
            };
            let v = VolState::load(&mut io, oid, sb, cipher)?;
            self.vols.insert(oid, v);
        }
        let tx = self.tx.as_mut().ok_or_else(|| corrupt("no transaction"))?;
        let vol = self
            .vols
            .get_mut(&oid)
            .ok_or_else(|| corrupt("volume state"))?;
        let before = vol.mutations;
        let mut delta = vol.delta;
        let (result, mutations) = {
            let mut op = Op {
                io: Io {
                    sm: &mut self.sm,
                    blocks: &self.blocks,
                    xid,
                    next_oid: &mut self.next_oid,
                    touched: &mut tx.touched,
                    meta_blocks: &mut tx.meta_blocks,
                    staged: &tx.volumes,
                    delta: Some(&mut delta),
                },
                vol,
                target: self.target.as_ref(),
                now,
            };
            let r = f(&mut op);
            (r, op.vol.mutations)
        };
        if let Some(v) = self.vols.get_mut(&oid) {
            v.delta = delta;
        }
        match result {
            Ok(r) => Ok(r),
            Err(e) => {
                if mutations != before {
                    // Half an operation is in memory: only the disk knows the
                    // last good state.
                    if let Err(e2) = self.abort() {
                        self.poisoned = true;
                        return Err(e2);
                    }
                }
                Err(e)
            }
        }
    }

    /// Writes each changed volume's trees, object map and superblock into
    /// the transaction (before it is taken for the commit): the trees first
    /// (they point nowhere new), the object map last (it holds every
    /// mapping the trees made), then the superblock with the new roots and
    /// counters. Returns the blocks to write.
    fn prepare_volumes(&mut self) -> Result<Vec<BlockWrite>> {
        let mut writes = Vec::new();
        let oids: Vec<u64> = self
            .vols
            .iter()
            .filter(|(_, v)| v.is_dirty())
            .map(|(&o, _)| o)
            .collect();
        for oid in oids {
            let xid = self.begin()?;
            let mut vol = self
                .vols
                .remove(&oid)
                .ok_or_else(|| corrupt("volume state"))?;
            let tx = self.tx.as_mut().ok_or_else(|| corrupt("no transaction"))?;
            let mut delta = vol.delta;
            let flushed = {
                let mut io = Io {
                    sm: &mut self.sm,
                    blocks: &self.blocks,
                    xid,
                    next_oid: &mut self.next_oid,
                    touched: &mut tx.touched,
                    meta_blocks: &mut tx.meta_blocks,
                    staged: &tx.volumes,
                    delta: Some(&mut delta),
                };
                (|| -> Result<Vec<BlockWrite>> {
                    let mut w = vol.fs.flush(&io)?;
                    w.extend(vol.extref.flush(&io)?);
                    w.extend(vol.omap.flush(&mut io)?);
                    Ok(w)
                })()
            };
            vol.delta = delta;
            writes.extend(flushed?);
            // The superblock: roots and counters (the modification time and
            // the other counters were set by the operations).
            let alloc = le_u64(&vol.sb, SB_ALLOC_COUNT)
                .unwrap_or(0)
                .saturating_add(vol.delta.taken)
                .saturating_sub(vol.delta.given);
            vol.sb[SB_ALLOC_COUNT..SB_ALLOC_COUNT + 8].copy_from_slice(&alloc.to_le_bytes());
            for (at, add) in [
                (SB_BLOCKS_ALLOCED, vol.delta.taken),
                (SB_BLOCKS_FREED, vol.delta.given),
            ] {
                let v = le_u64(&vol.sb, at).unwrap_or(0).saturating_add(add);
                vol.sb[at..at + 8].copy_from_slice(&v.to_le_bytes());
            }
            vol.sb[SB_OMAP_OID..SB_OMAP_OID + 8].copy_from_slice(&vol.omap.paddr().to_le_bytes());
            vol.sb[SB_EXTREF_OID..SB_EXTREF_OID + 8]
                .copy_from_slice(&vol.extref.root_id().to_le_bytes());
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| u64::try_from(d.as_nanos()).ok())
                .unwrap_or(0);
            super::fs::stamp_modified(&mut vol.sb, xid, now);
            let sb = vol.sb.clone();
            // The deltas are in the superblock now.
            vol.delta = BlockDelta::default();
            self.vols.insert(oid, vol);
            self.edit_volume_superblock(oid, |b| b.copy_from_slice(&sb))?;
        }
        Ok(writes)
    }

    /// Reads the volume superblock `oid` as the open transaction has it.
    pub(crate) fn volume_superblock(&mut self, oid: u64) -> Result<Vec<u8>> {
        self.check_usable()?;
        let xid = self.tx.as_ref().map_or(self.newest.xid, |t| t.xid);
        if let Some(v) = self.tx.as_ref().and_then(|t| t.volumes.get(&oid)) {
            return Ok(v.data.clone());
        }
        let mut touched = false;
        let mut meta = 0;
        let mut io = Io {
            sm: &mut self.sm,
            blocks: &self.blocks,
            xid,
            next_oid: &mut self.next_oid,
            touched: &mut touched,
            meta_blocks: &mut meta,
            staged: &BTreeMap::new(),
            delta: None,
        };
        let m = self
            .omap
            .lookup(&mut io, oid, xid)?
            .ok_or_else(|| corrupt("volume is not in the object map"))?;
        io.read(m.paddr)
    }

    /// Commits the open transaction (design §4.2). `force` writes a
    /// checkpoint even when nothing changed. Returns the new xid, or `None`
    /// when there was nothing to write.
    pub(crate) fn commit(&mut self, force: bool) -> Result<Option<u64>> {
        self.check_usable()?;
        if self.tx.is_none() && force {
            self.begin()?;
        }
        if self.tx.is_none() || (!force && !self.is_dirty()) {
            self.tx = None;
            return Ok(None);
        }
        match self.commit_inner() {
            Ok(xid) => Ok(Some(xid)),
            Err(e) => {
                self.poisoned = true;
                self.tx = None;
                Err(e)
            }
        }
    }

    fn write_all(&self, writes: &[BlockWrite]) -> Result<()> {
        let bs = self.bs as u64;
        for w in writes {
            let at = w
                .paddr
                .checked_mul(bs)
                .ok_or_else(|| corrupt("block address"))?;
            self.target.write_at(at, &w.data)?;
        }
        Ok(())
    }

    fn commit_inner(&mut self) -> Result<u64> {
        let volume_writes = self.prepare_volumes()?;
        let tx = self.tx.take().ok_or_else(|| corrupt("no transaction"))?;
        let xid = tx.xid;
        let mut touched = tx.touched;
        let mut meta = tx.meta_blocks;
        // Step 1: file data.
        self.target.flush()?;
        // Step 2: every new object. Volume superblocks, then the container
        // object map (its flush allocates and frees), then the space manager
        // last (it sees every allocation).
        let mut writes: Vec<BlockWrite> = volume_writes;
        for v in tx.volumes.values() {
            let mut data = v.data.clone();
            data[16..24].copy_from_slice(&xid.to_le_bytes());
            object::seal(&mut data);
            writes.push(BlockWrite {
                paddr: v.paddr,
                data,
            });
        }
        let omap_writes = {
            let mut io = Io {
                sm: &mut self.sm,
                blocks: &self.blocks,
                xid,
                next_oid: &mut self.next_oid,
                touched: &mut touched,
                meta_blocks: &mut meta,
                staged: &tx.volumes,
                delta: None,
            };
            self.omap.flush(&mut io)?
        };
        writes.extend(omap_writes);
        let next_oid = &mut self.next_oid;
        let mut take_oid = || {
            // `begin` keeps `next_oid` far enough below the end for a commit's needs.
            let v = *next_oid;
            *next_oid = v.saturating_add(1);
            v
        };
        let plan = self
            .sm
            .commit_with(xid, Some(&mut take_oid))
            .map_err(|e| space_err(e, false))?;
        writes.extend(plan.writes);
        self.write_all(&writes)?;
        self.target.flush()?;
        // Step 3: the ephemeral objects and their map.
        let spaceman_oid = le_u64(&self.newest.sb, 152).unwrap_or(0);
        let mut objects: Vec<NewObject> = Vec::new();
        for m in &self.newest.maps {
            if m.oid == spaceman_oid {
                objects.push(NewObject {
                    entry: MapEntry {
                        size: plan.spaceman.len() as u32,
                        ..*m
                    },
                    data: plan.spaceman.clone(),
                });
            } else if matches!(m.kind(), TYPE_BTREE | TYPE_BTREE_NODE)
                && m.subtype == FREE_QUEUE_SUBTYPE
            {
                // A free queue node: the queues are rebuilt whole.
            } else {
                // Carried over unchanged, but a checkpoint holds only objects
                // of its own transaction (`apfsck`: "Ephemeral object: not
                // part of latest transaction"): the header gets the new xid.
                let mut data = read_ephemeral(&self.blocks, m)?;
                if data.len() >= 32 {
                    data[16..24].copy_from_slice(&xid.to_le_bytes());
                    object::seal(&mut data);
                }
                objects.push(NewObject { entry: *m, data });
            }
        }
        for q in plan.queues {
            let h = ObjHeader::read(&q.data).ok_or_else(|| corrupt("free queue node"))?;
            objects.push(NewObject {
                entry: MapEntry {
                    type_and_flags: h.type_and_flags,
                    subtype: h.subtype,
                    size: q.data.len() as u32,
                    fs_oid: 0,
                    oid: q.oid,
                    paddr: 0,
                },
                data: q.data,
            });
        }
        let mut keep = vec![(self.newest.desc, self.newest.data)];
        if let Some(f) = &self.fallback {
            keep.push((f.desc, f.data));
        }
        let built = checkpoint::build(
            &self.rings,
            self.bs,
            &self.newest,
            &keep,
            &Header {
                xid,
                next_oid: self.next_oid,
                omap_paddr: self.omap.paddr(),
            },
            objects,
        )?;
        self.write_all(&built.data_writes)?;
        let (sb_write, maps) = built
            .desc_writes
            .split_last()
            .ok_or_else(|| corrupt("checkpoint without a superblock"))?;
        self.write_all(maps)?;
        self.target.flush()?;
        // Step 4: the superblock. The transaction is durable once it lands.
        self.write_all(std::slice::from_ref(sb_write))?;
        self.target.flush()?;
        // Block 0 is never rewritten (Julian, A3: a torn write of it would make the
        // container unmountable; it only gives the geometry, which never changes, and
        // a reader takes the newest valid superblock from the ring).
        let previous = std::mem::replace(&mut self.newest, built.checkpoint);
        self.fallback = Some(previous);
        self.omap.end_transaction();
        for v in self.vols.values_mut() {
            v.end_transaction();
        }
        let _ = (touched, meta);
        Ok(xid)
    }

    /// Our own check of the container object map.
    pub(crate) fn check_omap(&mut self) -> Result<()> {
        let xid = self.newest.xid + 1;
        let mut touched = false;
        let mut meta = 0;
        let mut io = Io {
            sm: &mut self.sm,
            blocks: &self.blocks,
            xid,
            next_oid: &mut self.next_oid,
            touched: &mut touched,
            meta_blocks: &mut meta,
            staged: &BTreeMap::new(),
            delta: None,
        };
        self.omap.check(&mut io)
    }

    /// Free blocks on the main device (the space manager's own count).
    pub(crate) fn free_blocks(&self) -> u64 {
        self.sm.free_count()
    }

    /// Writes `data` into blocks the transaction allocated, straight to the
    /// target (design §2: file data goes to its new blocks before the commit
    /// that makes them reachable).
    pub(crate) fn write_data(&self, paddr: u64, data: &[u8]) -> Result<()> {
        self.check_usable()?;
        let at = paddr
            .checked_mul(self.bs as u64)
            .ok_or_else(|| corrupt("block address"))?;
        self.target.write_at(at, data)
    }

    /// The map entries of the newest checkpoint (the ephemeral objects).
    #[cfg(test)]
    pub(crate) fn ephemeral_entries(&self) -> &[MapEntry] {
        &self.newest.maps
    }

    #[cfg(test)]
    pub(crate) fn checkpoints(&self) -> (&Checkpoint, Option<&Checkpoint>) {
        (&self.newest, self.fallback.as_ref())
    }
}

/// The container-level refusals of design §3 that need the superblock.
fn refuse_container(
    newest: &Checkpoint,
    blocks: &Blocks,
    rings: &Rings,
    target_len: u64,
) -> Result<()> {
    let sb = &newest.sb;
    let bs = u64::from(blocks.block_size);
    let claimed = le_u64(sb, 40).unwrap_or(0);
    if target_len / bs < claimed {
        return Err(read_only("The image is shorter than the container"));
    }
    if le_u64(sb, 56).unwrap_or(1) != 0 {
        return Err(read_only("This APFS container uses a newer feature"));
    }
    if le_u64(sb, 64).unwrap_or(0) & 0x100 != 0 {
        return Err(read_only("Fusion Drives are read-only"));
    }
    let _ = (rings, TYPE_NX_SUPERBLOCK);
    // The reaper: work in progress means macOS was deleting something.
    let reaper = le_u64(sb, 168).unwrap_or(0);
    if reaper != 0 {
        let entry = newest.maps.iter().find(|m| m.oid == reaper);
        let Some(entry) = entry else {
            return Err(read_only(REFUSED_UNCLEAN));
        };
        let data = read_ephemeral(blocks, entry)?;
        // nr_rlcount: reap list entries; nr_head/nr_tail: the list.
        if le_u32(&data, 68).unwrap_or(1) != 0 {
            return Err(read_only(
                "macOS is still deleting something on this disk. Connect it to a Mac first",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
