// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The space manager writer (design `y3-apfs-write.md` §4.3, §5.1).
//!
//! Chunk bitmaps (one raw block per chunk, least significant bit first), the
//! chunk-info blocks (CIB) and address blocks (CAB) behind them, the internal
//! pool (the blocks the space manager keeps its own structures in) with its
//! ring of bitmap slots, and the free queues' release rule. Nothing here
//! touches the disk: [`SpacemanWriter::commit`] returns the blocks to write
//! and the new space manager object, and the transaction (A3) writes them in
//! the order of design §4.2.
//!
//! Every value read from the disk is validated in [`SpacemanWriter::load`]
//! (that is the "free-space map is damaged" check of design §3). The code
//! after it works on indexes and counts that load has bounded, so the
//! arithmetic and indexing lints are relaxed in this file only.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::collections::{BTreeMap, BTreeSet};

use super::freequeue::{self, EphObject};
use crate::bytes::{le_u16, le_u32, le_u64};
use crate::container::Blocks;
use crate::object::{self, OBJ_PHYSICAL, TYPE_SPACEMAN, TYPE_SPACEMAN_CAB, TYPE_SPACEMAN_CIB};
use atlas_fs_core::alloc::{BitOrder, Bitmap, SliceStore};
use atlas_fs_core::error::Error;

// Offsets in the space manager object (Apple File System Reference, `spaceman_phys_t`).
const SM_BLOCK_SIZE: usize = 32;
const SM_BLOCKS_PER_CHUNK: usize = 36;
const SM_CHUNKS_PER_CIB: usize = 40;
const SM_CIBS_PER_CAB: usize = 44;
const SM_DEV0: usize = 48;
const DEV_BLOCK_COUNT: usize = SM_DEV0;
const DEV_CHUNK_COUNT: usize = SM_DEV0 + 8;
const DEV_CIB_COUNT: usize = SM_DEV0 + 16;
const DEV_CAB_COUNT: usize = SM_DEV0 + 20;
const DEV_FREE_COUNT: usize = SM_DEV0 + 24;
const DEV_ADDR_OFFSET: usize = SM_DEV0 + 32;
const SM_DEV1_CHUNKS: usize = SM_DEV0 + 48 + 8;
const SM_IP_BLOCK_COUNT: usize = 152;
const SM_IP_BM_SIZE_BLOCKS: usize = 160;
const SM_IP_BM_BLOCK_COUNT: usize = 164;
const SM_IP_BM_BASE: usize = 168;
const SM_IP_BASE: usize = 176;
/// The three free queues start here, 40 bytes each: IP, main, second tier.
const SM_FQ: usize = 200;
const FQ_LEN: usize = 40;
const SM_IP_FREE_HEAD: usize = 320;
const SM_IP_FREE_TAIL: usize = 322;
const SM_IP_XID_OFFSET: usize = 324;
const SM_IP_BITMAP_OFFSET: usize = 328;
const SM_IP_FREE_NEXT_OFFSET: usize = 332;

/// End of a ring's free list.
const RING_END: u16 = u16::MAX;
/// Bytes before the chunk-info records and address entries of a CIB or CAB.
const CIB_HEADER: usize = 40;
const CHUNK_INFO_LEN: usize = 32;
/// A tier-2 device (Fusion) is refused by the container checks; seeing one here is damage.
const STRUCTURE_CHUNK_LIMIT: u64 = 1 << 32;

/// Why the space manager cannot be used or changed.
#[derive(Debug)]
pub(crate) enum SpaceError {
    /// The free-space map breaks a rule the writer needs (design §3: "The
    /// free-space map is damaged: run First Aid on a Mac").
    Damaged(&'static str),
    /// Valid, but something the writer does not handle yet.
    Unsupported(&'static str),
    /// An I/O or allocation error: `Error::NoSpace` for a full container.
    Fs(Error),
}

impl From<Error> for SpaceError {
    fn from(e: Error) -> Self {
        Self::Fs(e)
    }
}

type Result<T> = std::result::Result<T, SpaceError>;

fn no_space(needed: u64, free: u64, what: &'static str) -> SpaceError {
    SpaceError::Fs(Error::NoSpace { needed, free, what })
}

/// The space manager's account of the container, for the checker.
#[derive(Debug)]
pub(crate) struct Audit {
    /// Bit `b` set: block `b` of the main device is marked used.
    pub main_used: Vec<u64>,
    /// Pool blocks marked used.
    pub pool_used: Vec<u64>,
    /// Chunk bitmaps, chunk-info and address blocks (all in the pool).
    pub structure: Vec<u64>,
    /// `(first block, count)` of the internal pool.
    pub pool: (u64, u64),
    /// `(first block, slots)` of the pool bitmap ring.
    pub pool_bitmaps: (u64, u64),
    pub free: u64,
    /// Queued frees: main device, pool.
    pub queued: (Vec<FreeEntry>, Vec<FreeEntry>),
}

/// A run of blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Extent {
    pub paddr: u64,
    pub count: u64,
}

/// A block run the transaction `xid` stopped using (a free queue record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FreeEntry {
    pub xid: u64,
    pub paddr: u64,
    pub count: u64,
}

/// One block to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockWrite {
    pub paddr: u64,
    pub data: Vec<u8>,
}

/// What a commit of the space manager produces.
#[derive(Debug)]
pub(crate) struct CommitPlan {
    /// Chunk bitmaps, chunk-info and address blocks, the internal pool's
    /// bitmap slot: physical blocks, each in a new home.
    pub writes: Vec<BlockWrite>,
    /// The new space manager object, sealed, for the checkpoint data ring.
    pub spaceman: Vec<u8>,
    /// The free queue trees' nodes, ephemeral objects for the checkpoint
    /// data ring: each queue's root keeps its object id.
    pub queues: Vec<EphObject>,
}

#[derive(Debug, Clone)]
struct Chunk {
    first: u64,
    blocks: u32,
    free: u32,
    /// `ci_xid`: the transaction that last changed the chunk.
    xid: u64,
    /// Where the bitmap is; 0 for a chunk that has never been touched (all free).
    bitmap_addr: u64,
    bitmap: Option<Vec<u8>>,
    dirty: bool,
}

/// The container's space manager, loaded, strictly checked and changeable.
#[derive(Debug)]
pub(crate) struct SpacemanWriter {
    raw: Vec<u8>,
    bs: usize,
    bpc: u32,
    per_cib: usize,
    per_cab: usize,
    block_count: u64,
    chunks: Vec<Chunk>,
    cib_addrs: Vec<u64>,
    cib_xids: Vec<u64>,
    cab_addrs: Vec<u64>,
    cab_xids: Vec<u64>,
    addr_offset: usize,
    ip_base: u64,
    ip_count: u64,
    ip_bm_base: u64,
    ip_slots: usize,
    /// Blocks of one pool bitmap slot (`ip_bm_size_in_blocks`).
    ip_bm_blocks: usize,
    ip_bitmap: Vec<u8>,
    /// The ring blocks holding the live pool bitmap, in bitmap order.
    ip_live: Vec<u16>,
    ip_xid: u64,
    ip_head: u16,
    ip_tail: u16,
    ip_next: Vec<u16>,
    main_queue: BTreeMap<u64, FreeEntry>,
    /// Blocks never allocated and never freed: block 0, the pool and its ring, the checkpoint rings.
    reserved: Vec<(u64, u64)>,
    ip_queue: Vec<FreeEntry>,
    xid: u64,
    hint: u64,
    tx_alloc: Vec<Extent>,
    tx_ip: BTreeSet<u64>,
}

// Bitmap helpers over the shared `atlas_fs_core::alloc::Bitmap`: bit `i` is
// `(bm[i / 8] >> (i % 8)) & 1`, a set bit is a used block.
fn shared(bm: &mut [u8]) -> Result<Bitmap<SliceStore<'_>>> {
    let bits = bm.len() as u64 * 8;
    Bitmap::new(SliceStore::new(bm), bits, BitOrder::Lsb).map_err(|_| SpaceError::Damaged("bitmap"))
}

fn bad_bitmap<T>(_: T) -> SpaceError {
    SpaceError::Damaged("bitmap")
}

/// Whether block `i` is used. A bit past the bitmap is an error.
fn is_used(bm: &mut [u8], i: u64) -> Result<bool> {
    shared(bm)?.get(i).map_err(bad_bitmap)
}

/// Used blocks among `range`.
fn used_in(bm: &mut [u8], range: std::ops::Range<u64>) -> Result<u64> {
    shared(bm)?.count_set(range).map_err(bad_bitmap)
}

/// Set bits among the first `nbits`.
fn popcount(bm: &mut [u8], nbits: u64) -> Result<u64> {
    used_in(bm, 0..nbits)
}

/// Marks `range` used or free.
fn set_range(bm: &mut [u8], range: std::ops::Range<u64>, used: bool) -> Result<()> {
    let mut b = shared(bm)?;
    if used {
        b.mark_used(range)
    } else {
        b.mark_free(range)
    }
    .map_err(bad_bitmap)
}

/// The used blocks among the first `nbits`, in order.
fn used_blocks(bm: &mut [u8], nbits: u64) -> Result<Vec<u64>> {
    let mut b = shared(bm)?;
    let mut out = Vec::new();
    let mut at = 0;
    while at < nbits {
        let Some(s) = b.find(at..nbits, true).map_err(bad_bitmap)? else {
            break;
        };
        out.push(s);
        at = s + 1;
    }
    Ok(out)
}

/// The next run of clear bits at or after `from` among the first `nbits`:
/// `(start, length)`.
fn next_zero_run(bm: &mut [u8], nbits: u64, from: u64) -> Result<Option<(u64, u64)>> {
    if from >= nbits {
        return Ok(None);
    }
    let mut b = shared(bm)?;
    let Some(start) = b.find(from..nbits, false).map_err(bad_bitmap)? else {
        return Ok(None);
    };
    let end = b
        .find(start..nbits, true)
        .map_err(bad_bitmap)?
        .unwrap_or(nbits);
    Ok(Some((start, end - start)))
}

fn block_field(raw: &[u8], at: usize) -> Result<u64> {
    le_u64(raw, at).ok_or(SpaceError::Damaged("space manager is truncated"))
}

fn word(raw: &[u8], at: usize) -> Result<u32> {
    le_u32(raw, at).ok_or(SpaceError::Damaged("space manager is truncated"))
}

impl SpacemanWriter {
    /// Where the chunk-info address blocks are (none on small containers).
    #[cfg(test)]
    pub(crate) fn cab_addrs(&self) -> Vec<u64> {
        self.cab_addrs.clone()
    }

    /// Per chunk: (blocks, free, bitmap block), for tests.
    #[cfg(test)]
    pub(crate) fn chunk_summary(&self) -> Vec<(u32, u32, u64)> {
        self.chunks
            .iter()
            .map(|c| (c.blocks, c.free, c.bitmap_addr))
            .collect()
    }

    /// Parses the space manager object `raw` (read from its checkpoint slot)
    /// and checks it against the bitmaps and chunk-info blocks on `blocks`.
    pub fn load(raw: Vec<u8>, blocks: &Blocks) -> Result<Self> {
        Self::load_with(raw, blocks, None)
    }

    /// As [`Self::load`], reading the free queue trees through `fetch`, which
    /// gives the block of an ephemeral object (the checkpoint map's answer).
    /// Without it a container whose queues hold entries is `Unsupported`.
    pub fn load_with(
        raw: Vec<u8>,
        blocks: &Blocks,
        fetch: Option<&dyn Fn(u64) -> Option<Vec<u8>>>,
    ) -> Result<Self> {
        let bs = blocks.block_size as usize;
        if bs < 4096 || !bs.is_power_of_two() || raw.len() < bs || !raw.len().is_multiple_of(bs) {
            return Err(SpaceError::Damaged("space manager size"));
        }
        let hdr =
            object::ObjHeader::read(&raw).ok_or(SpaceError::Damaged("space manager header"))?;
        if hdr.kind() != TYPE_SPACEMAN || object::fletcher64(&raw) != hdr.cksum {
            return Err(SpaceError::Damaged("space manager object"));
        }
        if word(&raw, SM_BLOCK_SIZE)? as usize != bs {
            return Err(SpaceError::Damaged("space manager block size"));
        }
        let bpc = word(&raw, SM_BLOCKS_PER_CHUNK)?;
        let per_cib = word(&raw, SM_CHUNKS_PER_CIB)? as usize;
        let per_cab = word(&raw, SM_CIBS_PER_CAB)? as usize;
        // The chunk's bitmap is one block, and a CIB or CAB fills one block.
        if bpc == 0
            || u64::from(bpc) > bs as u64 * 8
            || per_cib != (bs - CIB_HEADER) / CHUNK_INFO_LEN
            || per_cab != (bs - CIB_HEADER) / 8
        {
            return Err(SpaceError::Damaged("chunk geometry"));
        }
        let block_count = block_field(&raw, DEV_BLOCK_COUNT)?;
        let chunk_count = block_field(&raw, DEV_CHUNK_COUNT)?;
        let cib_count = word(&raw, DEV_CIB_COUNT)? as usize;
        let cab_count = word(&raw, DEV_CAB_COUNT)? as usize;
        let dev_free = block_field(&raw, DEV_FREE_COUNT)?;
        let addr_offset = word(&raw, DEV_ADDR_OFFSET)? as usize;
        if block_count == 0
            || block_count > blocks.block_count
            || chunk_count != block_count.div_ceil(u64::from(bpc))
            || chunk_count > STRUCTURE_CHUNK_LIMIT
            || cib_count as u64 != chunk_count.div_ceil(per_cib as u64)
            || cab_count
                != if cab_count == 0 {
                    0
                } else {
                    cib_count.div_ceil(per_cab)
                }
            || dev_free > block_count
        {
            return Err(SpaceError::Damaged("device counts"));
        }
        if block_field(&raw, SM_DEV1_CHUNKS)? != 0 {
            return Err(SpaceError::Unsupported("second device"));
        }
        let addr_entries = if cab_count == 0 { cib_count } else { cab_count };
        if addr_offset < SM_IP_FREE_NEXT_OFFSET + 4
            || addr_offset
                .checked_add(addr_entries * 8)
                .is_none_or(|e| e > raw.len())
        {
            return Err(SpaceError::Damaged("address array"));
        }
        let first_level: Vec<u64> = (0..addr_entries)
            .map(|i| block_field(&raw, addr_offset + i * 8))
            .collect::<Result<_>>()?;
        let ip_base = block_field(&raw, SM_IP_BASE)?;
        let ip_count = block_field(&raw, SM_IP_BLOCK_COUNT)?;
        let ip_bm_base = block_field(&raw, SM_IP_BM_BASE)?;
        let ip_slots = word(&raw, SM_IP_BM_BLOCK_COUNT)? as usize;
        let ip_bm_blocks = word(&raw, SM_IP_BM_SIZE_BLOCKS)? as usize;
        if ip_count == 0
            || ip_bm_blocks == 0
            || ip_bm_blocks > 64
            || ip_count > bs as u64 * 8 * ip_bm_blocks as u64
            || ip_base
                .checked_add(ip_count)
                .is_none_or(|e| e > block_count)
            || ip_slots == 0
            || ip_slots > 4096
            || ip_bm_base
                .checked_add(ip_slots as u64)
                .is_none_or(|e| e > block_count)
        {
            return Err(SpaceError::Damaged("internal pool geometry"));
        }
        let ip_in_pool = |a: u64| a >= ip_base && a - ip_base < ip_count;
        // CABs, then CIBs.
        let (mut cab_addrs, mut cab_xids) = (Vec::new(), Vec::new());
        let mut cib_addrs = Vec::with_capacity(cib_count);
        if cab_count == 0 {
            cib_addrs = first_level;
        } else {
            for (i, &paddr) in first_level.iter().enumerate() {
                let block = blocks
                    .block(paddr)
                    .map_err(|_| SpaceError::Damaged("address block"))?;
                let h = object::verify(
                    &block,
                    paddr,
                    "space manager",
                    &[TYPE_SPACEMAN_CAB],
                    Some(paddr),
                )
                .map_err(|_| SpaceError::Damaged("address block"))?;
                let want = per_cab.min(cib_count - i * per_cab);
                if word(&block, 32)? as usize != i || word(&block, 36)? as usize != want {
                    return Err(SpaceError::Damaged("address block index"));
                }
                for k in 0..want {
                    cib_addrs.push(block_field(&block, CIB_HEADER + k * 8)?);
                }
                cab_addrs.push(paddr);
                cab_xids.push(h.xid);
            }
        }
        let mut chunks = Vec::with_capacity(chunk_count as usize);
        let mut cib_xids = Vec::with_capacity(cib_count);
        for (i, &paddr) in cib_addrs.iter().enumerate() {
            let block = blocks
                .block(paddr)
                .map_err(|_| SpaceError::Damaged("chunk-info block"))?;
            let h = object::verify(
                &block,
                paddr,
                "space manager",
                &[TYPE_SPACEMAN_CIB],
                Some(paddr),
            )
            .map_err(|_| SpaceError::Damaged("chunk-info block"))?;
            let want = per_cib.min(chunk_count as usize - i * per_cib);
            if word(&block, 32)? as usize != i || word(&block, 36)? as usize != want {
                return Err(SpaceError::Damaged("chunk-info block index"));
            }
            cib_xids.push(h.xid);
            for k in 0..want {
                let at = CIB_HEADER + k * CHUNK_INFO_LEN;
                let idx = (i * per_cib + k) as u64;
                let first = idx * u64::from(bpc);
                let nblocks = u64::from(bpc).min(block_count - first);
                let c = Chunk {
                    xid: block_field(&block, at)?,
                    first: block_field(&block, at + 8)?,
                    blocks: word(&block, at + 16)?,
                    free: word(&block, at + 20)?,
                    bitmap_addr: block_field(&block, at + 24)?,
                    bitmap: None,
                    dirty: false,
                };
                if c.first != first || u64::from(c.blocks) != nblocks || c.free > c.blocks {
                    return Err(SpaceError::Damaged("chunk record"));
                }
                chunks.push(c);
            }
        }
        // The bitmaps: each popcount equals the chunk's used count, the
        // device's free count equals the sum.
        let mut sum_free = 0u64;
        let mut ip_used: Vec<u64> = cab_addrs.iter().chain(&cib_addrs).copied().collect();
        for c in &chunks {
            sum_free += u64::from(c.free);
            if c.bitmap_addr == 0 {
                if c.free != c.blocks {
                    return Err(SpaceError::Damaged("chunk without a bitmap is not free"));
                }
                continue;
            }
            ip_used.push(c.bitmap_addr);
            let mut bm = blocks
                .block(c.bitmap_addr)
                .map_err(|_| SpaceError::Damaged("chunk bitmap"))?;
            if popcount(&mut bm, u64::from(c.blocks))? != u64::from(c.blocks - c.free) {
                return Err(SpaceError::Damaged("bitmap and free count differ"));
            }
        }
        if sum_free != dev_free {
            return Err(SpaceError::Damaged(
                "free count and chunk free counts differ",
            ));
        }
        // The internal pool: its bitmap slot, its ring, and every block the space manager
        // keeps there is marked.
        let slot_at = word(&raw, SM_IP_BITMAP_OFFSET)? as usize;
        // The live bitmap's blocks: `ip_bm_size_in_blocks` ring positions (measured on a
        // 2 TiB `mkapfs` container: the ring has one entry per block, not per bitmap).
        let ip_live: Vec<u16> = (0..ip_bm_blocks)
            .map(|k| le_u16(&raw, slot_at + k * 2).ok_or(SpaceError::Damaged("pool bitmap slot")))
            .collect::<Result<_>>()?;
        let ip_xid = block_field(&raw, word(&raw, SM_IP_XID_OFFSET)? as usize)?;
        if ip_live.iter().any(|&l| l as usize >= ip_slots)
            || ip_live
                .iter()
                .enumerate()
                .any(|(i, l)| ip_live[..i].contains(l))
        {
            return Err(SpaceError::Damaged("pool bitmap slot"));
        }
        let mut ip_bitmap = vec![0u8; bs * ip_bm_blocks];
        for (k, &l) in ip_live.iter().enumerate() {
            blocks
                .read(
                    ip_bm_base + u64::from(l),
                    &mut ip_bitmap[k * bs..(k + 1) * bs],
                )
                .map_err(|_| SpaceError::Damaged("pool bitmap"))?;
        }
        for &a in &ip_used {
            if !ip_in_pool(a) || !is_used(&mut ip_bitmap, a - ip_base)? {
                return Err(SpaceError::Damaged(
                    "a space manager block is outside the pool",
                ));
            }
        }
        let next_at = word(&raw, SM_IP_FREE_NEXT_OFFSET)? as usize;
        let ip_next: Vec<u16> = (0..ip_slots)
            .map(|i| le_u16(&raw, next_at + i * 2).ok_or(SpaceError::Damaged("pool ring")))
            .collect::<Result<_>>()?;
        let ip_head = le_u16(&raw, SM_IP_FREE_HEAD).ok_or(SpaceError::Damaged("pool ring"))?;
        let ip_tail = le_u16(&raw, SM_IP_FREE_TAIL).ok_or(SpaceError::Damaged("pool ring"))?;
        // Walk the free list: bounded, ends at the tail, never holds the live slot.
        let mut at = ip_head;
        let mut steps = 0usize;
        let mut last = RING_END;
        while at != RING_END {
            steps += 1;
            if at as usize >= ip_slots || ip_live.contains(&at) || steps > ip_slots {
                return Err(SpaceError::Damaged("pool ring list"));
            }
            last = at;
            at = ip_next[at as usize];
        }
        if last != ip_tail {
            return Err(SpaceError::Damaged("pool ring tail"));
        }
        // The free queues: ip (index 0) and main (index 1).
        let mut ip_queue = Vec::new();
        let mut main_queue = BTreeMap::new();
        for i in 0..2 {
            let at = SM_FQ + i * FQ_LEN;
            let count = block_field(&raw, at)?;
            let tree = block_field(&raw, at + 8)?;
            let limit = u64::from(le_u16(&raw, at + 24).ok_or(SpaceError::Damaged("free queue"))?);
            if count == 0 && tree == 0 {
                continue;
            }
            let Some(fetch) = fetch else {
                if count != 0 {
                    return Err(SpaceError::Unsupported("a free queue that holds entries"));
                }
                continue;
            };
            if tree == 0 {
                return Err(SpaceError::Damaged("free queue without a tree"));
            }
            let entries = freequeue::read(bs, tree, limit, fetch)
                .map_err(|_| SpaceError::Damaged("free queue tree"))?;
            for e in entries {
                let end = e.paddr.checked_add(e.count);
                if i == 0 {
                    // Pool blocks, each its own entry.
                    if e.paddr < ip_base || end.is_none_or(|x| x > ip_base + ip_count) {
                        return Err(SpaceError::Damaged("pool queue entry outside the pool"));
                    }
                    for p in e.paddr..e.paddr + e.count {
                        ip_queue.push(FreeEntry {
                            xid: e.xid,
                            paddr: p,
                            count: 1,
                        });
                    }
                } else {
                    if end.is_none_or(|x| x > block_count) {
                        return Err(SpaceError::Damaged("queue entry outside the container"));
                    }
                    main_queue.insert(e.paddr, e);
                }
            }
        }
        // No two queued runs overlap.
        let mut prev_end = 0u64;
        for e in main_queue.values() {
            if e.paddr < prev_end {
                return Err(SpaceError::Damaged("queued runs overlap"));
            }
            prev_end = e.paddr + e.count;
        }
        let mut seen = BTreeSet::new();
        if !ip_queue.iter().all(|e| seen.insert(e.paddr)) {
            return Err(SpaceError::Damaged("pool queued twice"));
        }
        Ok(Self {
            raw,
            bs,
            bpc,
            per_cib,
            per_cab,
            block_count,
            chunks,
            cib_addrs,
            cib_xids,
            cab_addrs,
            cab_xids,
            addr_offset,
            ip_base,
            ip_count,
            ip_bm_base,
            ip_slots,
            ip_bm_blocks,
            ip_bitmap,
            ip_live,
            ip_xid,
            ip_head,
            ip_tail,
            ip_next,
            main_queue,
            reserved: vec![
                (0, 1),
                (ip_bm_base, ip_bm_base + ip_slots as u64),
                (ip_base, ip_base + ip_count),
            ],
            ip_queue,
            xid: hdr.xid,
            hint: 0,
            tx_alloc: Vec::new(),
            tx_ip: BTreeSet::new(),
        })
    }

    /// Free blocks on the main device, as the chunk counts have them now.
    pub fn free_count(&self) -> u64 {
        self.chunks.iter().map(|c| u64::from(c.free)).sum()
    }

    /// What the checker compares the reachable blocks with (design §9.1).
    pub fn audit(&mut self, blocks: &Blocks) -> Result<Audit> {
        let mut main_used = vec![0u64; (self.block_count as usize).div_ceil(64)];
        for ci in 0..self.chunks.len() {
            let (first, n) = (self.chunks[ci].first, u64::from(self.chunks[ci].blocks));
            for b in used_blocks(self.bitmap(blocks, ci)?, n)? {
                let at = first + b;
                main_used[(at / 64) as usize] |= 1 << (at % 64);
            }
        }
        let ip_base = self.ip_base;
        let pool_used: Vec<u64> = used_blocks(&mut self.ip_bitmap, self.ip_count)?
            .into_iter()
            .map(|b| ip_base + b)
            .collect();
        let mut structure: Vec<u64> = self
            .chunks
            .iter()
            .map(|c| c.bitmap_addr)
            .filter(|&a| a != 0)
            .collect();
        structure.extend(&self.cib_addrs);
        structure.extend(&self.cab_addrs);
        Ok(Audit {
            main_used,
            pool_used,
            structure,
            pool: (self.ip_base, self.ip_count),
            pool_bitmaps: (self.ip_bm_base, self.ip_slots as u64),
            free: self.free_count(),
            queued: self.queued(),
        })
    }

    /// Errors unless every block of the run of `count` at `paddr` is marked
    /// used.
    pub fn require_used_run(&mut self, blocks: &Blocks, paddr: u64, count: u64) -> Result<()> {
        let end = paddr
            .checked_add(count)
            .filter(|&end| end <= self.block_count)
            .ok_or(SpaceError::Damaged("block range"))?;
        self.require_used(blocks, paddr, end)
    }

    /// True when a commit would write something: a chunk changed.
    pub fn is_dirty(&self) -> bool {
        self.chunks.iter().any(|c| c.dirty)
    }

    /// Free blocks in the internal pool.
    pub fn pool_free(&mut self) -> Result<u64> {
        Ok(self.ip_count - popcount(&mut self.ip_bitmap, self.ip_count)?)
    }

    /// Blocks queued to be freed, main device and pool.
    pub fn queued(&self) -> (Vec<FreeEntry>, Vec<FreeEntry>) {
        (
            self.main_queue.values().copied().collect(),
            self.ip_queue.clone(),
        )
    }

    /// Starts transaction `xid`: later frees are queued under it.
    pub fn begin(&mut self, xid: u64) {
        self.xid = xid;
        self.tx_alloc.clear();
        self.tx_ip.clear();
    }

    fn bitmap(&mut self, blocks: &Blocks, ci: usize) -> Result<&mut Vec<u8>> {
        let bs = self.bs;
        let c = self
            .chunks
            .get_mut(ci)
            .ok_or(SpaceError::Damaged("chunk index"))?;
        if c.bitmap.is_none() {
            c.bitmap = Some(if c.bitmap_addr == 0 {
                vec![0u8; bs]
            } else {
                blocks
                    .block(c.bitmap_addr)
                    .map_err(|_| SpaceError::Damaged("chunk bitmap"))?
            });
        }
        c.bitmap.as_mut().ok_or(SpaceError::Damaged("chunk bitmap"))
    }

    /// Marks `[paddr, paddr + count)` used (or free again), chunk by chunk.
    fn mark(&mut self, blocks: &Blocks, paddr: u64, count: u64, used: bool) -> Result<()> {
        let mut at = paddr;
        let end = paddr
            .checked_add(count)
            .ok_or(SpaceError::Damaged("block range"))?;
        if end > self.block_count {
            return Err(SpaceError::Damaged("block range"));
        }
        while at < end {
            let ci = (at / u64::from(self.bpc)) as usize;
            let (first, cblocks) = {
                let c = self
                    .chunks
                    .get(ci)
                    .ok_or(SpaceError::Damaged("chunk index"))?;
                (c.first, u64::from(c.blocks))
            };
            let upto = end.min(first + cblocks);
            let bm = self.bitmap(blocks, ci)?;
            // Every block of the piece is in the opposite state, or nothing changes.
            let range = at - first..upto - first;
            let already = used_in(bm, range.clone())?;
            if (used && already != 0) || (!used && already != upto - at) {
                return Err(SpaceError::Damaged(if used {
                    "allocating a block that is in use"
                } else {
                    "freeing a block that is free"
                }));
            }
            set_range(bm, range, used)?;
            let n = (upto - at) as u32;
            let c = &mut self.chunks[ci];
            c.free = if used { c.free - n } else { c.free + n };
            c.dirty = true;
            at = upto;
        }
        Ok(())
    }

    /// Marks `[lo, hi)` as blocks the allocator never hands out and `free`
    /// refuses (the checkpoint rings, which the transaction layer knows).
    pub fn reserve(&mut self, lo: u64, hi: u64) {
        self.reserved.push((lo, hi));
    }

    fn touches_reserved(&self, lo: u64, hi: u64) -> bool {
        self.reserved.iter().any(|&(a, b)| lo < b && a < hi)
    }

    /// `[paddr, paddr + len)` without the reserved blocks: usually one piece.
    fn pieces(&self, paddr: u64, len: u64) -> Vec<(u64, u64)> {
        let mut out = vec![(paddr, paddr + len)];
        for &(a, b) in &self.reserved {
            out = out
                .into_iter()
                .flat_map(|(lo, hi)| {
                    if lo >= b || a >= hi {
                        return vec![(lo, hi)];
                    }
                    let mut v = Vec::new();
                    if lo < a {
                        v.push((lo, a));
                    }
                    if b < hi {
                        v.push((b, hi));
                    }
                    v
                })
                .collect();
        }
        out.into_iter().map(|(lo, hi)| (lo, hi - lo)).collect()
    }

    /// Every block of `[lo, hi)` is in use now.
    fn require_used(&mut self, blocks: &Blocks, lo: u64, hi: u64) -> Result<()> {
        if hi > self.block_count || lo >= hi {
            return Err(SpaceError::Damaged("block range"));
        }
        let mut at = lo;
        while at < hi {
            let ci = (at / u64::from(self.bpc)) as usize;
            let first = self
                .chunks
                .get(ci)
                .ok_or(SpaceError::Damaged("chunk index"))?
                .first;
            let upto = hi.min(first + u64::from(self.chunks[ci].blocks));
            let bm = self.bitmap(blocks, ci)?;
            if used_in(bm, at - first..upto - first)? != upto - at {
                return Err(SpaceError::Damaged("freeing a block that is free"));
            }
            at = upto;
        }
        Ok(())
    }

    /// Allocates `count` blocks for data or objects: one contiguous run
    /// first (next fit from the last allocation), else the largest free runs,
    /// at most `max_extents` of them. Never a reserved block (block 0, the
    /// pool, its bitmap ring, what `reserve` added). `NoSpace` is decided
    /// before any bit changes.
    pub fn alloc(
        &mut self,
        blocks: &Blocks,
        count: u64,
        max_extents: usize,
    ) -> Result<Vec<Extent>> {
        let free = self.free_count();
        if count == 0 || count > free {
            return Err(no_space(count, free, "volume full"));
        }
        let n = self.chunks.len();
        let start = ((self.hint / u64::from(self.bpc)) as usize).min(n - 1);
        for pass in 0..=n {
            let ci = (start + pass) % n;
            let (first, cblocks, cfree) = {
                let c = &self.chunks[ci];
                (c.first, u64::from(c.blocks), u64::from(c.free))
            };
            if cfree < count || count > cblocks {
                continue;
            }
            let from = if pass == 0 && self.hint >= first {
                self.hint - first
            } else {
                0
            };
            // The last pass is the start chunk again, from its beginning.
            if pass == n && from == 0 {
                continue;
            }
            let mut at = from;
            loop {
                let bm = self.bitmap(blocks, ci)?;
                let Some((s, len)) = next_zero_run(bm, cblocks, at)? else {
                    break;
                };
                at = s + len;
                if let Some(&(paddr, _)) = self
                    .pieces(first + s, len)
                    .iter()
                    .find(|&&(_, plen)| plen >= count)
                {
                    self.take(blocks, paddr, count)?;
                    return Ok(vec![Extent { paddr, count }]);
                }
            }
        }
        // Fragmented: the largest runs first.
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for ci in 0..n {
            if self.chunks[ci].free == 0 {
                continue;
            }
            let (first, cblocks) = (self.chunks[ci].first, u64::from(self.chunks[ci].blocks));
            let mut at = 0;
            loop {
                let bm = self.bitmap(blocks, ci)?;
                let Some((s, len)) = next_zero_run(bm, cblocks, at)? else {
                    break;
                };
                runs.extend(self.pieces(first + s, len));
                at = s + len;
            }
        }
        runs.sort_by_key(|&(p, len)| (std::cmp::Reverse(len), p));
        let mut out = Vec::new();
        let mut need = count;
        for (paddr, len) in runs {
            if need == 0 {
                break;
            }
            let take = len.min(need);
            out.push(Extent { paddr, count: take });
            need -= take;
        }
        if need != 0 {
            return Err(no_space(count, free, "volume full"));
        }
        if out.len() > max_extents {
            return Err(no_space(count, free, "too fragmented"));
        }
        out.sort_by_key(|e| e.paddr);
        for e in &out {
            self.take(blocks, e.paddr, e.count)?;
        }
        Ok(out)
    }

    fn take(&mut self, blocks: &Blocks, paddr: u64, count: u64) -> Result<()> {
        self.mark(blocks, paddr, count, true)?;
        self.tx_alloc.push(Extent { paddr, count });
        self.hint = paddr + count;
        Ok(())
    }

    /// Frees `[paddr, paddr + count)`. Blocks this transaction allocated go
    /// straight back; anything else may still be reached by the previous
    /// checkpoint and is queued under this transaction's xid (design §4.3).
    ///
    /// The range comes from file system records, which are hostile: it is
    /// refused (`Damaged`, nothing changed) when it is empty, leaves the
    /// container, touches a reserved block, holds a block that is already
    /// free, or overlaps a run already queued (a block freed twice).
    pub fn free(&mut self, blocks: &Blocks, paddr: u64, count: u64) -> Result<()> {
        let end = paddr
            .checked_add(count)
            .ok_or(SpaceError::Damaged("block range"))?;
        if count == 0 || end > self.block_count {
            return Err(SpaceError::Damaged("block range"));
        }
        if self.touches_reserved(paddr, end) {
            return Err(SpaceError::Damaged("freeing a reserved block"));
        }
        let before = self.main_queue.range(..paddr).next_back();
        let after = self.main_queue.range(paddr..).next();
        if before.is_some_and(|(_, e)| e.paddr + e.count > paddr)
            || after.is_some_and(|(_, e)| e.paddr < end)
        {
            return Err(SpaceError::Damaged("freeing a block twice"));
        }
        self.require_used(blocks, paddr, end)?;
        // From here nothing can fail. The parts allocated in this transaction:
        let mut direct: Vec<Extent> = Vec::new();
        let mut kept: Vec<Extent> = Vec::new();
        for t in std::mem::take(&mut self.tx_alloc) {
            let (lo, hi) = (t.paddr.max(paddr), (t.paddr + t.count).min(end));
            if lo >= hi {
                kept.push(t);
                continue;
            }
            direct.push(Extent {
                paddr: lo,
                count: hi - lo,
            });
            if t.paddr < lo {
                kept.push(Extent {
                    paddr: t.paddr,
                    count: lo - t.paddr,
                });
            }
            if hi < t.paddr + t.count {
                kept.push(Extent {
                    paddr: hi,
                    count: t.paddr + t.count - hi,
                });
            }
        }
        self.tx_alloc = kept;
        for d in &direct {
            self.mark(blocks, d.paddr, d.count, false)?;
        }
        // What is left of the range goes to the queue.
        direct.sort_by_key(|e| e.paddr);
        let mut at = paddr;
        let xid = self.xid;
        let mut queue = |lo: u64, hi: u64| {
            if lo < hi {
                self.main_queue.insert(
                    lo,
                    FreeEntry {
                        xid,
                        paddr: lo,
                        count: hi - lo,
                    },
                );
            }
        };
        for d in &direct {
            queue(at, d.paddr);
            at = d.paddr + d.count;
        }
        queue(at, end);
        Ok(())
    }

    /// Releases every queued run whose transaction is not newer than
    /// `oldest_fallback_xid`, the older of the two newest checkpoints. A run
    /// queued by transaction `x` holds blocks only checkpoint `x - 1` and
    /// earlier reach, so it is free to reuse once `x - 1` stops being one of
    /// the two newest (design §4.3, measured in A1). Every due run is
    /// checked before the first bit changes.
    pub fn release(&mut self, blocks: &Blocks, oldest_fallback_xid: u64) -> Result<()> {
        let due: Vec<FreeEntry> = self
            .main_queue
            .values()
            .filter(|e| e.xid <= oldest_fallback_xid)
            .copied()
            .collect();
        for e in &due {
            self.require_used(blocks, e.paddr, e.paddr + e.count)?;
        }
        let ip_due: Vec<FreeEntry> = self
            .ip_queue
            .iter()
            .filter(|e| e.xid <= oldest_fallback_xid)
            .copied()
            .collect();
        for e in &ip_due {
            if !is_used(&mut self.ip_bitmap, e.paddr - self.ip_base)? {
                return Err(SpaceError::Damaged("releasing a pool block that is free"));
            }
        }
        for e in &due {
            self.main_queue.remove(&e.paddr);
            self.mark(blocks, e.paddr, e.count, false)?;
        }
        self.ip_queue.retain(|e| e.xid > oldest_fallback_xid);
        for e in &ip_due {
            let at = e.paddr - self.ip_base;
            set_range(&mut self.ip_bitmap, at..at + 1, false)?;
        }
        Ok(())
    }

    /// One block of the internal pool.
    pub fn alloc_ip(&mut self) -> Result<u64> {
        let (s, _) = next_zero_run(&mut self.ip_bitmap, self.ip_count, 0)?
            .ok_or_else(|| no_space(1, 0, "internal pool full"))?;
        set_range(&mut self.ip_bitmap, s..s + 1, true)?;
        self.tx_ip.insert(self.ip_base + s);
        Ok(self.ip_base + s)
    }

    /// Gives a pool block up: straight back when this transaction took it.
    pub fn free_ip(&mut self, paddr: u64) -> Result<()> {
        if paddr < self.ip_base || paddr - self.ip_base >= self.ip_count {
            return Err(SpaceError::Damaged("pool block"));
        }
        if !is_used(&mut self.ip_bitmap, paddr - self.ip_base)?
            || self.ip_queue.iter().any(|e| e.paddr == paddr)
        {
            return Err(SpaceError::Damaged("freeing a pool block that is free"));
        }
        if self.tx_ip.remove(&paddr) {
            let at = paddr - self.ip_base;
            set_range(&mut self.ip_bitmap, at..at + 1, false)?;
        } else {
            self.ip_queue.push(FreeEntry {
                xid: self.xid,
                paddr,
                count: 1,
            });
        }
        Ok(())
    }

    fn cib_block(&self, i: usize, paddr: u64, xid: u64) -> Vec<u8> {
        let mut b = vec![0u8; self.bs];
        b[8..16].copy_from_slice(&paddr.to_le_bytes());
        b[16..24].copy_from_slice(&xid.to_le_bytes());
        b[24..28].copy_from_slice(&(u32::from(TYPE_SPACEMAN_CIB) | OBJ_PHYSICAL).to_le_bytes());
        let lo = i * self.per_cib;
        let hi = (lo + self.per_cib).min(self.chunks.len());
        b[32..36].copy_from_slice(&(i as u32).to_le_bytes());
        b[36..40].copy_from_slice(&((hi - lo) as u32).to_le_bytes());
        for (k, c) in self.chunks[lo..hi].iter().enumerate() {
            let at = CIB_HEADER + k * CHUNK_INFO_LEN;
            b[at..at + 8].copy_from_slice(&c.xid.to_le_bytes());
            b[at + 8..at + 16].copy_from_slice(&c.first.to_le_bytes());
            b[at + 16..at + 20].copy_from_slice(&c.blocks.to_le_bytes());
            b[at + 20..at + 24].copy_from_slice(&c.free.to_le_bytes());
            b[at + 24..at + 32].copy_from_slice(&c.bitmap_addr.to_le_bytes());
        }
        object::seal(&mut b);
        b
    }

    fn cab_block(&self, i: usize, paddr: u64, xid: u64) -> Vec<u8> {
        let mut b = vec![0u8; self.bs];
        b[8..16].copy_from_slice(&paddr.to_le_bytes());
        b[16..24].copy_from_slice(&xid.to_le_bytes());
        b[24..28].copy_from_slice(&(u32::from(TYPE_SPACEMAN_CAB) | OBJ_PHYSICAL).to_le_bytes());
        let lo = i * self.per_cab;
        let hi = (lo + self.per_cab).min(self.cib_addrs.len());
        b[32..36].copy_from_slice(&(i as u32).to_le_bytes());
        b[36..40].copy_from_slice(&((hi - lo) as u32).to_le_bytes());
        for (k, a) in self.cib_addrs[lo..hi].iter().enumerate() {
            b[CIB_HEADER + k * 8..CIB_HEADER + k * 8 + 8].copy_from_slice(&a.to_le_bytes());
        }
        object::seal(&mut b);
        b
    }

    /// The space manager object with the current state patched into the
    /// bytes it was loaded from, so fields this writer does not know survive.
    /// `xid` is written into the header when given; the object is sealed.
    fn emit(&self, xid: Option<u64>) -> Vec<u8> {
        let mut r = self.raw.clone();
        let put64 =
            |r: &mut [u8], at: usize, v: u64| r[at..at + 8].copy_from_slice(&v.to_le_bytes());
        put64(&mut r, DEV_FREE_COUNT, self.free_count());
        let first_level = if self.cab_addrs.is_empty() {
            &self.cib_addrs
        } else {
            &self.cab_addrs
        };
        for (i, a) in first_level.iter().enumerate() {
            put64(&mut r, self.addr_offset + i * 8, *a);
        }
        // `sfq_count` is the number of blocks queued (measured with `apfsck`).
        let ip = (
            freequeue::block_count(&self.ip_queue),
            self.ip_queue.iter().map(|e| e.xid).min(),
        );
        let main_runs: Vec<FreeEntry> = self.main_queue.values().copied().collect();
        let main = (
            freequeue::block_count(&main_runs),
            main_runs.iter().map(|e| e.xid).min(),
        );
        for (i, (n, oldest)) in [ip, main].into_iter().enumerate() {
            let at = SM_FQ + i * FQ_LEN;
            put64(&mut r, at, n);
            put64(&mut r, at + 16, oldest.unwrap_or(0));
        }
        r[SM_IP_FREE_HEAD..SM_IP_FREE_HEAD + 2].copy_from_slice(&self.ip_head.to_le_bytes());
        r[SM_IP_FREE_TAIL..SM_IP_FREE_TAIL + 2].copy_from_slice(&self.ip_tail.to_le_bytes());
        let xid_at = le_u32(&r, SM_IP_XID_OFFSET).unwrap_or(0) as usize;
        put64(&mut r, xid_at, self.ip_xid);
        let slot_at = le_u32(&r, SM_IP_BITMAP_OFFSET).unwrap_or(0) as usize;
        for (k, l) in self.ip_live.iter().enumerate() {
            r[slot_at + k * 2..slot_at + k * 2 + 2].copy_from_slice(&l.to_le_bytes());
        }
        let next_at = le_u32(&r, SM_IP_FREE_NEXT_OFFSET).unwrap_or(0) as usize;
        for (i, n) in self.ip_next.iter().enumerate() {
            r[next_at + i * 2..next_at + i * 2 + 2].copy_from_slice(&n.to_le_bytes());
        }
        if let Some(xid) = xid {
            put64(&mut r, 16, xid);
        }
        object::seal(&mut r);
        r
    }

    /// Writes the transaction's space changes: every changed chunk bitmap, the
    /// chunk-info blocks over them (and address blocks) and the pool's bitmap
    /// slot go to new homes in the internal pool; the old homes are queued.
    /// Returns the blocks and the new space manager object.
    pub fn commit(&mut self, xid: u64) -> Result<CommitPlan> {
        self.commit_with(xid, None)
    }

    /// As [`Self::commit`]; `new_oid`, when there is one, gives ephemeral
    /// object ids for a free queue tree that needs more than its root node
    /// (it is called only when the tree is built, never for the dry run that
    /// comes first).
    pub fn commit_with(
        &mut self,
        xid: u64,
        mut new_oid: Option<&mut dyn FnMut() -> u64>,
    ) -> Result<CommitPlan> {
        let dirty: Vec<usize> = (0..self.chunks.len())
            .filter(|&i| self.chunks[i].dirty)
            .collect();
        // The pool must have room for every new home before anything moves:
        // a commit that cannot finish changes nothing.
        let cibs: BTreeSet<usize> = dirty.iter().map(|&ci| ci / self.per_cib).collect();
        let cabs: BTreeSet<usize> = if self.cab_addrs.is_empty() {
            BTreeSet::new()
        } else {
            cibs.iter().map(|&i| i / self.per_cab).collect()
        };
        let need = (dirty.len() + cibs.len() + cabs.len()) as u64;
        let pool_free = self.pool_free()?;
        if need > pool_free || self.ip_head == RING_END {
            return Err(no_space(need, pool_free, "internal pool full"));
        }
        // The queue trees must hold what this commit queues (the old home of
        // every block it moves): a dry run with those exact entries, before
        // anything moves.
        self.check_queues_fit(xid, new_oid.is_some())?;
        self.xid = xid;
        let mut writes = Vec::new();
        let mut dirty_cibs: BTreeSet<usize> = BTreeSet::new();
        for &ci in &dirty {
            let new = self.alloc_ip()?;
            let old = self.chunks[ci].bitmap_addr;
            if old != 0 {
                self.free_ip(old)?;
            }
            let c = &mut self.chunks[ci];
            c.bitmap_addr = new;
            c.xid = xid;
            let data = c
                .bitmap
                .clone()
                .ok_or(SpaceError::Damaged("chunk bitmap"))?;
            writes.push(BlockWrite { paddr: new, data });
            dirty_cibs.insert(ci / self.per_cib);
        }
        let mut dirty_cabs: BTreeSet<usize> = BTreeSet::new();
        for &i in &dirty_cibs {
            let new = self.alloc_ip()?;
            self.free_ip(self.cib_addrs[i])?;
            self.cib_addrs[i] = new;
            self.cib_xids[i] = xid;
            writes.push(BlockWrite {
                paddr: new,
                data: self.cib_block(i, new, xid),
            });
            if !self.cab_addrs.is_empty() {
                dirty_cabs.insert(i / self.per_cab);
            }
        }
        for &i in &dirty_cabs {
            let new = self.alloc_ip()?;
            self.free_ip(self.cab_addrs[i])?;
            self.cab_addrs[i] = new;
            self.cab_xids[i] = xid;
            writes.push(BlockWrite {
                paddr: new,
                data: self.cab_block(i, new, xid),
            });
        }
        // The pool's bitmap goes to the head of the ring's free list (as many ring
        // blocks as the bitmap has); the blocks it replaces join the tail (never
        // rewrite the live ones).
        let bs = self.bs;
        let mut new_live: Vec<u16> = Vec::new();
        for _ in 0..self.ip_bm_blocks {
            if self.ip_head == RING_END {
                return Err(no_space(1, 0, "internal pool full"));
            }
            let b = self.ip_head;
            self.ip_head = self.ip_next[b as usize];
            // A live block has no successor: `apfsck` counts any other value as free (measured in A1).
            self.ip_next[b as usize] = RING_END;
            new_live.push(b);
        }
        for &old in &self.ip_live {
            self.ip_next[old as usize] = RING_END;
            if self.ip_head == RING_END {
                self.ip_head = old;
            } else {
                self.ip_next[self.ip_tail as usize] = old;
            }
            self.ip_tail = old;
        }
        self.ip_live = new_live;
        self.ip_xid = xid;
        for (k, &b) in self.ip_live.iter().enumerate() {
            writes.push(BlockWrite {
                paddr: self.ip_bm_base + u64::from(b),
                data: self.ip_bitmap[k * bs..(k + 1) * bs].to_vec(),
            });
        }
        for c in &mut self.chunks {
            c.dirty = false;
        }
        self.tx_alloc.clear();
        self.tx_ip.clear();
        let queues = self.queue_objects(xid, &mut new_oid)?;
        Ok(CommitPlan {
            writes,
            spaceman: self.emit(Some(xid)),
            queues,
        })
    }

    /// `(root oid, sfq_tree_node_limit)` of free queue `i` (0 pool, 1 main).
    fn queue_tree(&self, i: usize) -> (u64, u64) {
        let at = SM_FQ + i * FQ_LEN;
        (
            le_u64(&self.raw, at + 8).unwrap_or(0),
            u64::from(le_u16(&self.raw, at + 24).unwrap_or(0)),
        )
    }

    /// The old homes a commit would move: bitmaps of dirty chunks, their
    /// chunk-info blocks and address blocks.
    fn old_homes(&self) -> Vec<u64> {
        let dirty: Vec<usize> = (0..self.chunks.len())
            .filter(|&i| self.chunks[i].dirty)
            .collect();
        let cibs: BTreeSet<usize> = dirty.iter().map(|&ci| ci / self.per_cib).collect();
        let mut homes: Vec<u64> = dirty
            .iter()
            .map(|&ci| self.chunks[ci].bitmap_addr)
            .filter(|&a| a != 0)
            .collect();
        homes.extend(cibs.iter().map(|&i| self.cib_addrs[i]));
        if !self.cab_addrs.is_empty() {
            let cabs: BTreeSet<usize> = cibs.iter().map(|&i| i / self.per_cab).collect();
            homes.extend(cabs.iter().map(|&i| self.cab_addrs[i]));
        }
        homes
    }

    /// Whether a commit now would fit the free queue trees' node limits.
    /// `NoSpace` ("free queue full") when it would not: the pool's queue has
    /// room for about 140 runs of blocks (its tree is one node on every
    /// container measured), so a transaction that has moved more space map
    /// blocks than that must be committed before it takes more work.
    pub fn commit_fits(&self, xid: u64, have_oids: bool) -> Result<()> {
        self.check_queues_fit(xid, have_oids)
    }

    fn check_queues_fit(&self, xid: u64, have_oids: bool) -> Result<()> {
        let main: Vec<FreeEntry> = self.main_queue.values().copied().collect();
        let mut ip = self.ip_queue.clone();
        ip.extend(self.old_homes().into_iter().map(|paddr| FreeEntry {
            xid,
            paddr,
            count: 1,
        }));
        for (i, entries) in [(0usize, &ip), (1, &main)] {
            let (root, limit) = self.queue_tree(i);
            if root == 0 {
                if entries.is_empty() {
                    continue;
                }
                return Err(SpaceError::Unsupported("a free queue without a tree"));
            }
            // Dry run: made-up ids, none taken from the caller.
            let mut fake = 1u64 << 62;
            let mut ids = || {
                have_oids.then(|| {
                    fake += 1;
                    fake
                })
            };
            freequeue::build(self.bs, root, xid, entries, limit, &mut ids)?;
        }
        Ok(())
    }

    fn queue_objects(
        &self,
        xid: u64,
        new_oid: &mut Option<&mut dyn FnMut() -> u64>,
    ) -> Result<Vec<EphObject>> {
        let main: Vec<FreeEntry> = self.main_queue.values().copied().collect();
        let mut out = Vec::new();
        for (i, entries) in [(0usize, &self.ip_queue), (1, &main)] {
            let (root, limit) = self.queue_tree(i);
            if root == 0 {
                continue;
            }
            let mut ids = || new_oid.as_mut().map(|f| f());
            let built = freequeue::build(self.bs, root, xid, entries, limit, &mut ids)?;
            out.extend(built.objects);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
