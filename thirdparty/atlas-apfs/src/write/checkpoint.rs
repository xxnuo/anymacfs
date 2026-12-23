// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Checkpoints (design `y3-apfs-write.md` §4.1, §4.2): the descriptor ring
//! (checkpoint map blocks, then the container superblock), the data ring
//! (the ephemeral objects), and the choice of slots for a new checkpoint.
//!
//! A checkpoint of this writer occupies one run of each ring that does not
//! wrap: `xp_desc_index`/`xp_desc_len` cover its own map blocks and its
//! superblock, `xp_data_index`/`xp_data_len` its ephemeral objects. It is
//! placed after the newest checkpoint, or at the start of the ring, and never
//! over the newest two checkpoints.
//!
//! Every value read from the disk is validated before use (the reader's
//! rules, plus the ring bounds the writer needs).
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::sync::Arc;

use super::spaceman::BlockWrite;
use crate::bytes::{le_u32, le_u64};
use crate::container::Blocks;
use crate::object::{
    self, OBJ_PHYSICAL, ObjHeader, TYPE_CHECKPOINT_MAP, TYPE_NX_SUPERBLOCK, fletcher64,
};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

// Offsets in the container superblock (Apple File System Reference, `nx_superblock_t`).
pub(crate) const SB_UUID: usize = 72;
pub(crate) const SB_NEXT_OID: usize = 88;
pub(crate) const SB_NEXT_XID: usize = 96;
pub(crate) const SB_DESC_BLOCKS: usize = 104;
pub(crate) const SB_DATA_BLOCKS: usize = 108;
pub(crate) const SB_DESC_BASE: usize = 112;
pub(crate) const SB_DATA_BASE: usize = 120;
pub(crate) const SB_DESC_NEXT: usize = 128;
pub(crate) const SB_DATA_NEXT: usize = 132;
pub(crate) const SB_DESC_INDEX: usize = 136;
pub(crate) const SB_DESC_LEN: usize = 140;
pub(crate) const SB_DATA_INDEX: usize = 144;
pub(crate) const SB_DATA_LEN: usize = 148;
pub(crate) const SB_OMAP_OID: usize = 160;

/// Bytes before the entries of a checkpoint map block.
const MAP_HEADER: usize = 40;
/// Bytes of one checkpoint map entry.
const MAP_ENTRY: usize = 40;
/// `CHECKPOINT_MAP_LAST`: this map block is the last of its checkpoint.
const MAP_LAST: u32 = 1;
/// Descriptor blocks scanned per read.
const SCAN_BLOCKS: u64 = 256;
const STRUCTURE: &str = "checkpoint";

fn bad(paddr: u64, what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        STRUCTURE,
        Location::Block(paddr),
        CorruptKind::Other(what),
    ))
}

/// One entry of a checkpoint map: where an ephemeral object is (`checkpoint_mapping_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MapEntry {
    pub type_and_flags: u32,
    pub subtype: u32,
    /// Bytes the object occupies.
    pub size: u32,
    pub fs_oid: u64,
    pub oid: u64,
    pub paddr: u64,
}

impl MapEntry {
    fn parse(block: &[u8], at: usize) -> Option<Self> {
        Some(Self {
            type_and_flags: le_u32(block, at)?,
            subtype: le_u32(block, at + 4)?,
            size: le_u32(block, at + 8)?,
            fs_oid: le_u64(block, at + 16)?,
            oid: le_u64(block, at + 24)?,
            paddr: le_u64(block, at + 32)?,
        })
    }

    fn put(&self, block: &mut [u8], at: usize) {
        block[at..at + 4].copy_from_slice(&self.type_and_flags.to_le_bytes());
        block[at + 4..at + 8].copy_from_slice(&self.subtype.to_le_bytes());
        block[at + 8..at + 12].copy_from_slice(&self.size.to_le_bytes());
        block[at + 12..at + 16].copy_from_slice(&0u32.to_le_bytes());
        block[at + 16..at + 24].copy_from_slice(&self.fs_oid.to_le_bytes());
        block[at + 24..at + 32].copy_from_slice(&self.oid.to_le_bytes());
        block[at + 32..at + 40].copy_from_slice(&self.paddr.to_le_bytes());
    }

    /// The object's type without the storage flags.
    pub fn kind(&self) -> u16 {
        (self.type_and_flags & object::TYPE_MASK) as u16
    }
}

/// A run of a ring: `len` blocks from `index`, wrapping at the ring's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Region {
    pub index: u32,
    pub len: u32,
}

impl Region {
    /// The (at most two) block intervals `[lo, hi)` the region covers in a ring of `n`.
    fn intervals(&self, n: u32) -> [(u64, u64); 2] {
        let (i, l, n) = (u64::from(self.index), u64::from(self.len), u64::from(n));
        if i + l <= n {
            [(i, i + l), (0, 0)]
        } else {
            [(i, n), (0, i + l - n)]
        }
    }

    fn overlaps(&self, other: &Region, n: u32) -> bool {
        self.intervals(n).iter().any(|a| {
            other
                .intervals(n)
                .iter()
                .any(|b| a.0 < a.1 && b.0 < b.1 && a.0 < b.1 && b.0 < a.1)
        })
    }
}

/// The two rings' places in the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rings {
    pub desc_base: u64,
    pub desc_blocks: u32,
    pub data_base: u64,
    pub data_blocks: u32,
}

/// One checkpoint as the ring holds it.
#[derive(Debug, Clone)]
pub(crate) struct Checkpoint {
    pub xid: u64,
    /// The container superblock, as stored in the ring.
    pub sb: Vec<u8>,
    pub desc: Region,
    pub data: Region,
    /// The checkpoint map: every ephemeral object.
    pub maps: Vec<MapEntry>,
}

/// What a scan of the descriptor ring found.
#[derive(Debug)]
pub(crate) struct Scan {
    /// Verified superblocks of this container, `(xid, paddr)`, newest first.
    pub valid: Vec<(u64, u64)>,
    /// The newest xid of any block that says it is a superblock but does not
    /// verify (or is another container's), 0 for none.
    pub newest_unverified: u64,
}

impl Rings {
    /// Reads the ring geometry from a verified container superblock.
    pub fn of(sb: &[u8], block_count: u64) -> Result<Self> {
        let short = || bad(0, "container superblock is short");
        let desc_raw = le_u32(sb, SB_DESC_BLOCKS).ok_or_else(short)?;
        let rings = Self {
            desc_base: le_u64(sb, SB_DESC_BASE).ok_or_else(short)?,
            desc_blocks: desc_raw & 0x7FFF_FFFF,
            data_base: le_u64(sb, SB_DATA_BASE).ok_or_else(short)?,
            data_blocks: le_u32(sb, SB_DATA_BLOCKS).ok_or_else(short)? & 0x7FFF_FFFF,
        };
        let inside = |base: u64, n: u32| {
            n != 0
                && base
                    .checked_add(u64::from(n))
                    .is_some_and(|end| end <= block_count)
        };
        if desc_raw & 0x8000_0000 != 0
            || le_u32(sb, SB_DATA_BLOCKS).ok_or_else(short)? & 0x8000_0000 != 0
        {
            return Err(Error::unsupported(
                "an APFS container whose checkpoint areas are not contiguous",
            ));
        }
        if !inside(rings.desc_base, rings.desc_blocks)
            || !inside(rings.data_base, rings.data_blocks)
        {
            return Err(bad(0, "checkpoint area outside the container"));
        }
        let (d0, d1) = (
            rings.desc_base,
            rings.desc_base + u64::from(rings.desc_blocks),
        );
        let (e0, e1) = (
            rings.data_base,
            rings.data_base + u64::from(rings.data_blocks),
        );
        if d0 < e1 && e0 < d1 {
            return Err(bad(0, "checkpoint areas overlap"));
        }
        Ok(rings)
    }

    /// Every superblock in the descriptor ring: those that verify and carry
    /// this container's identity, and the newest that do not.
    pub fn scan(&self, blocks: &Blocks, uuid: &[u8]) -> Result<Scan> {
        let bs = blocks.block_size as usize;
        let mut valid = Vec::new();
        let mut newest_unverified = 0u64;
        let mut at = 0u64;
        let total = u64::from(self.desc_blocks);
        while at < total {
            let n = SCAN_BLOCKS.min(total - at);
            let mut buf = vec![0u8; n as usize * bs];
            blocks.read(self.desc_base + at, &mut buf)?;
            for (i, block) in buf.chunks_exact(bs).enumerate() {
                let paddr = self.desc_base + at + i as u64;
                let Some(h) = ObjHeader::read(block) else {
                    continue;
                };
                if h.kind() != TYPE_NX_SUPERBLOCK {
                    continue;
                }
                let ours = object::verify(block, paddr, STRUCTURE, &[TYPE_NX_SUPERBLOCK], None)
                    .is_ok()
                    && block.get(SB_UUID..SB_UUID + 16) == Some(uuid);
                if ours {
                    valid.push((h.xid, paddr));
                } else {
                    newest_unverified = newest_unverified.max(h.xid);
                }
            }
            at += n;
        }
        valid.sort_by_key(|&(xid, _)| std::cmp::Reverse(xid));
        Ok(Scan {
            valid,
            newest_unverified,
        })
    }

    /// Reads and validates the checkpoint whose superblock is at `sb_paddr`.
    pub fn read_checkpoint(&self, blocks: &Blocks, sb_paddr: u64) -> Result<Checkpoint> {
        let bs = blocks.block_size as usize;
        let sb = blocks.block(sb_paddr)?;
        let h = object::verify(&sb, sb_paddr, STRUCTURE, &[TYPE_NX_SUPERBLOCK], None)?;
        let short = || bad(sb_paddr, "container superblock is short");
        let desc = Region {
            index: le_u32(&sb, SB_DESC_INDEX).ok_or_else(short)?,
            len: le_u32(&sb, SB_DESC_LEN).ok_or_else(short)?,
        };
        let data = Region {
            index: le_u32(&sb, SB_DATA_INDEX).ok_or_else(short)?,
            len: le_u32(&sb, SB_DATA_LEN).ok_or_else(short)?,
        };
        // A region starts inside its ring and is no longer than it; it may wrap.
        if desc.len == 0
            || desc.index >= self.desc_blocks
            || desc.len > self.desc_blocks
            || data.index >= self.data_blocks
            || data.len > self.data_blocks
        {
            return Err(bad(sb_paddr, "checkpoint region outside its ring"));
        }
        // The superblock is the last block of its region.
        if self.desc_pos(desc.index, desc.len - 1) != sb_paddr {
            return Err(bad(sb_paddr, "superblock is not at the end of its region"));
        }
        let per_block = (bs - MAP_HEADER) / MAP_ENTRY;
        let mut maps = Vec::new();
        for k in 0..desc.len - 1 {
            let paddr = self.desc_pos(desc.index, k);
            let block = blocks.block(paddr)?;
            let mh = object::verify(
                &block,
                paddr,
                "checkpoint map",
                &[TYPE_CHECKPOINT_MAP],
                Some(paddr),
            )?;
            if mh.xid != h.xid {
                return Err(bad(paddr, "checkpoint map from another transaction"));
            }
            let count = le_u32(&block, 36).unwrap_or(u32::MAX) as usize;
            if count > per_block {
                return Err(bad(paddr, "checkpoint map entry count"));
            }
            for i in 0..count {
                let e = MapEntry::parse(&block, MAP_HEADER + i * MAP_ENTRY)
                    .ok_or_else(|| bad(paddr, "checkpoint map entry"))?;
                self.check_entry(&e, &data, bs, paddr)?;
                if maps.iter().any(|m: &MapEntry| m.oid == e.oid) {
                    return Err(bad(paddr, "an ephemeral object is mapped twice"));
                }
                maps.push(e);
            }
        }
        Ok(Checkpoint {
            xid: h.xid,
            sb,
            desc,
            data,
            maps,
        })
    }

    /// An entry's object lies inside the checkpoint's own data region.
    fn check_entry(&self, e: &MapEntry, data: &Region, bs: usize, at: u64) -> Result<()> {
        let n = u64::from(self.data_blocks);
        let blocks = u64::from(e.size).div_ceil(bs as u64);
        // Where the object starts in the ring, and how far into the region.
        let offset = e.paddr.checked_sub(self.data_base).filter(|&o| o < n);
        let within = offset.map(|o| (o + n - u64::from(data.index)) % n);
        let ok = e.size != 0
            && offset.is_some_and(|o| o.checked_add(blocks).is_some_and(|end| end <= n))
            && within.is_some_and(|w| {
                w.checked_add(blocks)
                    .is_some_and(|end| end <= u64::from(data.len))
            });
        if ok {
            Ok(())
        } else {
            Err(bad(at, "an ephemeral object lies outside its checkpoint"))
        }
    }

    /// Block `k` of a descriptor region that starts at `index` (wrapping).
    fn desc_pos(&self, index: u32, k: u32) -> u64 {
        self.desc_base + (u64::from(index) + u64::from(k)) % u64::from(self.desc_blocks)
    }

    /// Where a checkpoint needing `need` blocks goes in a ring of `n` blocks:
    /// after `newest`'s region, else at the start, never over a region in `keep`.
    /// The new region does not wrap.
    fn place(n: u32, need: u32, newest: &Region, keep: &[Region]) -> Option<u32> {
        let after =
            ((u64::from(newest.index) + u64::from(newest.len)) % u64::from(n.max(1))) as u32;
        for start in [after, 0] {
            if u64::from(start) + u64::from(need) > u64::from(n) {
                continue;
            }
            let at = Region {
                index: start,
                len: need,
            };
            if !keep.iter().any(|k| k.overlaps(&at, n)) {
                return Some(start);
            }
        }
        None
    }
}

/// An ephemeral object of the new checkpoint (its `paddr` is filled in by [`build`]).
pub(crate) struct NewObject {
    pub entry: MapEntry,
    pub data: Vec<u8>,
}

/// A checkpoint ready to write.
pub(crate) struct Built {
    /// The ephemeral objects in the data ring.
    pub data_writes: Vec<BlockWrite>,
    /// The map blocks, then the superblock last.
    pub desc_writes: Vec<BlockWrite>,
    /// The superblock alone (block 0 gets a copy).
    pub sb: Vec<u8>,
    /// The checkpoint as a reader will find it.
    pub checkpoint: Checkpoint,
}

/// Everything about the container the new checkpoint's superblock changes.
pub(crate) struct Header {
    pub xid: u64,
    pub next_oid: u64,
    /// The container object map's block.
    pub omap_paddr: u64,
}

/// Lays out the checkpoint of transaction `header.xid`: `objects` into the
/// data ring, their map into the descriptor ring, and a superblock derived
/// from `newest`'s. `keep` are the regions of the checkpoints that must stay
/// intact, `(descriptor, data)` of the newest two.
pub(crate) fn build(
    rings: &Rings,
    bs: usize,
    newest: &Checkpoint,
    keep: &[(Region, Region)],
    header: &Header,
    mut objects: Vec<NewObject>,
) -> Result<Built> {
    let per_block = (bs - MAP_HEADER) / MAP_ENTRY;
    let data_need: u64 = objects
        .iter()
        .map(|o| (o.data.len() as u64).div_ceil(bs as u64))
        .sum();
    let maps_need = objects.len().div_ceil(per_block).max(1);
    let full = |what| Error::NoSpace {
        needed: 0,
        free: 0,
        what,
    };
    let data_need = u32::try_from(data_need).map_err(|_| full("checkpoint area full"))?;
    let desc_need = u32::try_from(maps_need + 1).map_err(|_| full("checkpoint area full"))?;
    let keep_data: Vec<Region> = keep.iter().map(|k| k.1).collect();
    let keep_desc: Vec<Region> = keep.iter().map(|k| k.0).collect();
    let data_at = Rings::place(rings.data_blocks, data_need, &newest.data, &keep_data)
        .ok_or_else(|| full("checkpoint area full"))?;
    let desc_at = Rings::place(rings.desc_blocks, desc_need, &newest.desc, &keep_desc)
        .ok_or_else(|| full("checkpoint area full"))?;
    let mut data_writes = Vec::with_capacity(objects.len());
    let mut at = rings.data_base + u64::from(data_at);
    for o in &mut objects {
        o.entry.paddr = at;
        o.entry.size = u32::try_from(o.data.len()).map_err(|_| full("checkpoint area full"))?;
        data_writes.push(BlockWrite {
            paddr: at,
            data: o.data.clone(),
        });
        at += (o.data.len() as u64).div_ceil(bs as u64);
    }
    let mut desc_writes = Vec::with_capacity(maps_need + 1);
    let entries: Vec<MapEntry> = objects.iter().map(|o| o.entry).collect();
    for (k, group) in
        (0..maps_need).zip(entries.chunks(per_block).chain(std::iter::repeat(&[][..])))
    {
        let paddr = rings.desc_base + u64::from(desc_at) + k as u64;
        let mut block = vec![0u8; bs];
        block[8..16].copy_from_slice(&paddr.to_le_bytes());
        block[16..24].copy_from_slice(&header.xid.to_le_bytes());
        block[24..28]
            .copy_from_slice(&(u32::from(TYPE_CHECKPOINT_MAP) | OBJ_PHYSICAL).to_le_bytes());
        let flags = if k + 1 == maps_need { MAP_LAST } else { 0 };
        block[32..36].copy_from_slice(&flags.to_le_bytes());
        block[36..40].copy_from_slice(&(group.len() as u32).to_le_bytes());
        for (i, e) in group.iter().enumerate() {
            e.put(&mut block, MAP_HEADER + i * MAP_ENTRY);
        }
        object::seal(&mut block);
        desc_writes.push(BlockWrite { paddr, data: block });
    }
    let sb_paddr = rings.desc_base + u64::from(desc_at) + maps_need as u64;
    let desc = Region {
        index: desc_at,
        len: desc_need,
    };
    let data = Region {
        index: data_at,
        len: data_need,
    };
    let mut sb = newest.sb.clone();
    let put64 =
        |sb: &mut Vec<u8>, at: usize, v: u64| sb[at..at + 8].copy_from_slice(&v.to_le_bytes());
    let put32 =
        |sb: &mut Vec<u8>, at: usize, v: u32| sb[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put64(&mut sb, 16, header.xid);
    put64(&mut sb, SB_NEXT_OID, header.next_oid);
    put64(&mut sb, SB_NEXT_XID, header.xid.saturating_add(1));
    put32(
        &mut sb,
        SB_DESC_NEXT,
        (desc_at + desc_need) % rings.desc_blocks,
    );
    put32(
        &mut sb,
        SB_DATA_NEXT,
        (data_at + data_need) % rings.data_blocks,
    );
    put32(&mut sb, SB_DESC_INDEX, desc.index);
    put32(&mut sb, SB_DESC_LEN, desc.len);
    put32(&mut sb, SB_DATA_INDEX, data.index);
    put32(&mut sb, SB_DATA_LEN, data.len);
    put64(&mut sb, SB_OMAP_OID, header.omap_paddr);
    object::seal(&mut sb);
    debug_assert_eq!(fletcher64(&sb), ObjHeader::read(&sb).map_or(0, |h| h.cksum));
    desc_writes.push(BlockWrite {
        paddr: sb_paddr,
        data: sb.clone(),
    });
    Ok(Built {
        data_writes,
        desc_writes,
        checkpoint: Checkpoint {
            xid: header.xid,
            sb: sb.clone(),
            desc,
            data,
            maps: entries,
        },
        sb,
    })
}

/// Shorthand the transaction layer uses for the source it reads through.
pub(crate) type SharedBlocks = Arc<Blocks>;

#[cfg(test)]
mod tests;
