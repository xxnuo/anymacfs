// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Valid, malformed and hostile space managers. The synthetic builder copies
//! the layout `mkapfs` makes (measured in A1: `y3-apfs-write.md`, "Changes
//! during build"); the `#[ignore]` test reads real `mkapfs` images.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use super::*;
use crate::container::Container;
use atlas_fs_core::error::Result as FsResult;
use atlas_fs_core::io::block::{BlockSource, check_range};

const BS: usize = 4096;
const BPC: u64 = 32768;
const IP_BM_BASE: u64 = 8;
const IP_BASE: u64 = 24;
/// Sets or clears one bit of a test bitmap.
fn set_bit(bm: &mut [u8], i: u64, on: bool) {
    set_range(bm, i..i + 1, on).unwrap();
}

/// A sparse block source: blocks never written read as zeros.
struct Sparse {
    total: u64,
    blocks: Mutex<HashMap<u64, Vec<u8>>>,
}

impl BlockSource for Sparse {
    fn len(&self) -> u64 {
        self.total * BS as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> FsResult<()> {
        check_range(offset, buf.len(), self.len())?;
        let map = self.blocks.lock().unwrap();
        for (i, out) in buf.iter_mut().enumerate() {
            let at = offset + i as u64;
            *out = map
                .get(&(at / BS as u64))
                .map_or(0, |b| b[(at % BS as u64) as usize]);
        }
        Ok(())
    }
}

impl Sparse {
    fn put(&self, paddr: u64, data: &[u8]) {
        self.blocks.lock().unwrap().insert(paddr, data.to_vec());
    }
    fn apply(&self, plan: &CommitPlan) {
        for w in &plan.writes {
            self.put(w.paddr, &w.data);
        }
    }
    fn blocks(self: &Arc<Self>) -> Blocks {
        Blocks::new(self.clone(), BS as u32, self.total)
    }
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn physical(b: &mut [u8], paddr: u64, kind: u16) {
    put64(b, 8, paddr);
    put64(b, 16, 1);
    put32(b, 24, u32::from(kind) | OBJ_PHYSICAL);
    object::seal(b);
}

/// A container's space manager in the layout `mkapfs` makes: chunk 0 used up
/// to the end of the pool, every other chunk untouched (no bitmap), a pool
/// bitmap ring of 16 slots with slot 0 live. Returns the image and the
/// space manager object. `cab`: put address blocks over the CIBs.
fn build(total: u64, ip_count: u64, cab: bool) -> (Arc<Sparse>, Vec<u8>) {
    let img = Arc::new(Sparse {
        total,
        blocks: Mutex::new(HashMap::new()),
    });
    let chunks = total.div_ceil(BPC) as usize;
    let cibs = chunks.div_ceil(126);
    let cabs = if cab { cibs.div_ceil(507) } else { 0 };
    assert!(ip_count as usize > cibs + cabs);
    let mut raw = vec![0u8; BS];
    put64(&mut raw, 8, 1024);
    put64(&mut raw, 16, 1);
    put32(&mut raw, 24, 0x8000_0005);
    put32(&mut raw, SM_BLOCK_SIZE, BS as u32);
    put32(&mut raw, SM_BLOCKS_PER_CHUNK, BPC as u32);
    put32(&mut raw, SM_CHUNKS_PER_CIB, 126);
    put32(&mut raw, SM_CIBS_PER_CAB, 507);
    put64(&mut raw, DEV_BLOCK_COUNT, total);
    put64(&mut raw, DEV_CHUNK_COUNT, chunks as u64);
    put32(&mut raw, DEV_CIB_COUNT, cibs as u32);
    put32(&mut raw, DEV_CAB_COUNT, cabs as u32);
    put32(&mut raw, DEV_ADDR_OFFSET, 384);
    put64(&mut raw, SM_IP_BLOCK_COUNT, ip_count);
    put32(&mut raw, SM_IP_BM_SIZE_BLOCKS, 1);
    put32(&mut raw, SM_IP_BM_BLOCK_COUNT, 16);
    put64(&mut raw, SM_IP_BM_BASE, IP_BM_BASE);
    put64(&mut raw, SM_IP_BASE, IP_BASE);
    put32(&mut raw, 148, 16);
    raw[SM_IP_FREE_HEAD..SM_IP_FREE_HEAD + 2].copy_from_slice(&1u16.to_le_bytes());
    raw[SM_IP_FREE_TAIL..SM_IP_FREE_TAIL + 2].copy_from_slice(&15u16.to_le_bytes());
    put32(&mut raw, SM_IP_XID_OFFSET, 336);
    put32(&mut raw, SM_IP_BITMAP_OFFSET, 344);
    put32(&mut raw, SM_IP_FREE_NEXT_OFFSET, 352);
    put64(&mut raw, 336, 1);
    // Free queue trees: ids and node limits (the pool queue is one node).
    for (i, limit) in [1u16, 8].into_iter().enumerate() {
        put64(&mut raw, SM_FQ + i * FQ_LEN + 8, 7000 + i as u64);
        raw[SM_FQ + i * FQ_LEN + 24..SM_FQ + i * FQ_LEN + 26].copy_from_slice(&limit.to_le_bytes());
    }
    for i in 0..16usize {
        let next = if i == 0 || i == 15 {
            RING_END
        } else {
            (i + 1) as u16
        };
        raw[352 + i * 2..354 + i * 2].copy_from_slice(&next.to_le_bytes());
    }
    // Pool: chunk 0's bitmap, then the CIBs, then the CABs.
    let bm0 = IP_BASE;
    let cib_at = |i: usize| IP_BASE + 1 + i as u64;
    let cab_at = |i: usize| IP_BASE + 1 + cibs as u64 + i as u64;
    let used0 = IP_BASE + ip_count;
    let mut bitmap0 = vec![0u8; BS];
    for b in 0..used0 {
        set_bit(&mut bitmap0, b, true);
    }
    img.put(bm0, &bitmap0);
    let mut ip_bm = vec![0u8; BS];
    for b in 0..(1 + cibs + cabs) as u64 {
        set_bit(&mut ip_bm, b, true);
    }
    img.put(IP_BM_BASE, &ip_bm);
    let mut free_total = 0u64;
    for i in 0..cibs {
        let lo = i * 126;
        let hi = (lo + 126).min(chunks);
        let mut b = vec![0u8; BS];
        put32(&mut b, 32, i as u32);
        put32(&mut b, 36, (hi - lo) as u32);
        for (k, ci) in (lo..hi).enumerate() {
            let first = ci as u64 * BPC;
            let blocks = BPC.min(total - first);
            let free = if ci == 0 { blocks - used0 } else { blocks };
            free_total += free;
            let at = 40 + k * 32;
            put64(&mut b, at, 1);
            put64(&mut b, at + 8, first);
            put32(&mut b, at + 16, blocks as u32);
            put32(&mut b, at + 20, free as u32);
            put64(&mut b, at + 24, if ci == 0 { bm0 } else { 0 });
        }
        physical(&mut b, cib_at(i), TYPE_SPACEMAN_CIB);
        img.put(cib_at(i), &b);
    }
    for i in 0..cabs {
        let lo = i * 507;
        let hi = (lo + 507).min(cibs);
        let mut b = vec![0u8; BS];
        put32(&mut b, 32, i as u32);
        put32(&mut b, 36, (hi - lo) as u32);
        for (k, c) in (lo..hi).enumerate() {
            put64(&mut b, 40 + k * 8, cib_at(c));
        }
        physical(&mut b, cab_at(i), TYPE_SPACEMAN_CAB);
        img.put(cab_at(i), &b);
    }
    put64(&mut raw, DEV_FREE_COUNT, free_total);
    if cab {
        for i in 0..cabs {
            put64(&mut raw, 384 + i * 8, cab_at(i));
        }
    } else {
        for i in 0..cibs {
            put64(&mut raw, 384 + i * 8, cib_at(i));
        }
    }
    object::seal(&mut raw);
    (img, raw)
}

fn load(img: &Arc<Sparse>, raw: &[u8]) -> Result<SpacemanWriter> {
    SpacemanWriter::load(raw.to_vec(), &img.blocks())
}

/// The object with its free queue counts cleared and resealed: the queue
/// trees are A2's, so a reloaded plan must not look queued.
fn without_queues(raw: &[u8]) -> Vec<u8> {
    let mut r = raw.to_vec();
    for i in 0..2 {
        put64(&mut r, SM_FQ + i * FQ_LEN, 0);
        put64(&mut r, SM_FQ + i * FQ_LEN + 16, 0);
    }
    object::seal(&mut r);
    r
}

fn damaged(r: Result<SpacemanWriter>) -> bool {
    matches!(r, Err(SpaceError::Damaged(_)))
}

#[test]
fn loads_and_re_emits_byte_identical() {
    for (total, ip, cab) in [
        (16384, 6, false),
        (262_144, 27, false),
        (20_000_000, 40, false),
        (20_000_000, 40, true),
    ] {
        let (img, raw) = build(total, ip, cab);
        let sm = load(&img, &raw).unwrap();
        assert_eq!(sm.emit(None), raw, "{total} blocks, cab {cab}");
        // Chunk-info and address blocks regenerate to what was read.
        let b = img.blocks();
        for (i, &a) in sm.cib_addrs.iter().enumerate() {
            assert_eq!(sm.cib_block(i, a, sm.cib_xids[i]), b.block(a).unwrap());
        }
        for (i, &a) in sm.cab_addrs.iter().enumerate() {
            assert_eq!(sm.cab_block(i, a, sm.cab_xids[i]), b.block(a).unwrap());
        }
        assert_eq!(sm.free_count(), total - IP_BASE - ip);
        assert_eq!(sm.chunks.len() as u64, total.div_ceil(BPC));
    }
}

#[test]
fn allocation_is_contiguous_next_fit_and_stays_in_the_chunk() {
    let (img, raw) = build(16384, 6, false); // one partial chunk: 16384 of 32768 blocks
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    let first_free = IP_BASE + 6;
    let a = sm.alloc(&b, 100, 8).unwrap();
    assert_eq!(
        a,
        vec![Extent {
            paddr: first_free,
            count: 100
        }]
    );
    let c = sm.alloc(&b, 50, 8).unwrap();
    assert_eq!(
        c,
        vec![Extent {
            paddr: first_free + 100,
            count: 50
        }]
    );
    // Everything left is the tail: never a block past the container.
    let rest = sm.free_count();
    let all = sm.alloc(&b, rest, 8).unwrap();
    assert_eq!(all.iter().map(|e| e.count).sum::<u64>(), rest);
    assert!(all.iter().all(|e| e.paddr + e.count <= 16384));
    assert_eq!(sm.free_count(), 0);
    assert!(matches!(
        sm.alloc(&b, 1, 8),
        Err(SpaceError::Fs(Error::NoSpace { .. }))
    ));
    assert!(matches!(
        sm.alloc(&b, 0, 8),
        Err(SpaceError::Fs(Error::NoSpace { .. }))
    ));
}

#[test]
fn fragmented_allocation_takes_largest_runs_and_honours_the_cap() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    // Take everything, give back runs of 10, 20 and 30 blocks between used ones.
    let all = sm.alloc(&b, sm.free_count(), 8).unwrap();
    assert_eq!(all.len(), 1);
    for (p, n) in [(1000u64, 10u64), (2000, 20), (3000, 30)] {
        sm.mark(&b, p, n, false).unwrap();
    }
    sm.hint = 0;
    let got = sm.alloc(&b, 55, 8).unwrap();
    assert_eq!(got.iter().map(|e| e.count).sum::<u64>(), 55);
    assert_eq!(got.len(), 3);
    assert_eq!(sm.free_count(), 5);
    // Over the extent cap: refused, nothing taken.
    sm.mark(&b, 3000, 30, false).unwrap();
    sm.mark(&b, 2000, 20, false).unwrap();
    let before = sm.free_count();
    let r = sm.alloc(&b, 50, 1);
    assert!(
        matches!(
            r,
            Err(SpaceError::Fs(Error::NoSpace {
                what: "too fragmented",
                ..
            }))
        ),
        "{r:?}"
    );
    assert_eq!(sm.free_count(), before);
}

#[test]
fn a_block_taken_and_freed_in_one_transaction_never_queues() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    sm.begin(2);
    let free0 = sm.free_count();
    let e = sm.alloc(&b, 40, 8).unwrap()[0];
    sm.free(&b, e.paddr + 10, 20).unwrap();
    assert!(sm.queued().0.is_empty());
    assert_eq!(sm.free_count(), free0 - 20);
    // An older block is queued under this transaction.
    sm.free(&b, 5, 1).unwrap();
    assert_eq!(
        sm.queued().0,
        &[FreeEntry {
            xid: 2,
            paddr: 5,
            count: 1
        }]
    );
    // A range past the container is an error, not a panic.
    assert!(sm.free(&b, 16380, 10).is_err());
}

#[test]
fn release_waits_for_the_fallback_checkpoint() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    sm.begin(2);
    let e = sm.alloc(&b, 8, 8).unwrap()[0];
    sm.commit(2).unwrap();
    // Tx 3 stops using the run: queued under 3.
    sm.begin(3);
    sm.free(&b, e.paddr, 8).unwrap();
    let held = sm.free_count();
    sm.commit(3).unwrap();
    // Checkpoints 3 and 2 are the newest two at the start of tx 4: held.
    sm.begin(4);
    sm.release(&b, 2).unwrap();
    assert_eq!(sm.free_count(), held);
    sm.commit(4).unwrap();
    // At the start of tx 5 the newest two are 4 and 3: the fallback is 3.
    sm.begin(5);
    sm.release(&b, 3).unwrap();
    assert_eq!(sm.free_count(), held + 8);
    assert!(sm.queued().0.is_empty());
}

#[test]
fn a_hundred_commits_on_the_smallest_pool_never_run_out_and_always_reload() {
    // mkapfs's 64 MiB container: a pool of 6 blocks, 2 of them live.
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    let mut prev: Vec<Extent> = Vec::new();
    for x in 2..=120u64 {
        sm.begin(x);
        sm.release(&b, x.saturating_sub(2)).unwrap();
        let got = sm.alloc(&b, 37, 64).unwrap();
        for e in &prev {
            sm.free(&b, e.paddr, e.count).unwrap();
        }
        let plan = sm.commit(x).unwrap_or_else(|e| panic!("tx {x}: {e:?}"));
        img.apply(&plan);
        let again = SpacemanWriter::load(without_queues(&plan.spaceman), &b)
            .unwrap_or_else(|e| panic!("tx {x}: {e:?}"));
        assert_eq!(again.free_count(), sm.free_count(), "tx {x}");
        assert_eq!(again.ip_live, sm.ip_live);
        prev = got;
    }
    let in_use = 16384 - sm.free_count();
    assert!(
        in_use < IP_BASE + 6 + 37 * 3 + 8,
        "blocks leak: {in_use} in use"
    );
}

#[test]
fn commits_across_several_cibs_and_with_address_blocks_reload() {
    for cab in [false, true] {
        let total = 400 * BPC; // 400 chunks: 4 CIBs
        let (img, raw) = build(total, 40, cab);
        let b = img.blocks();
        let mut sm = load(&img, &raw).unwrap();
        assert_eq!(sm.cib_addrs.len(), 4);
        sm.begin(2);
        // Touch chunks in every CIB.
        for ci in [0u64, 130, 260, 399] {
            sm.hint = ci * BPC;
            let e = sm.alloc(&b, 1000, 8).unwrap();
            assert_eq!(e[0].paddr / BPC, ci);
        }
        let plan = sm.commit(2).unwrap();
        // 4 bitmaps + 4 CIBs + the pool slot (+ 1 CAB).
        assert_eq!(plan.writes.len(), 9 + usize::from(cab));
        img.apply(&plan);
        let again = SpacemanWriter::load(without_queues(&plan.spaceman), &b).unwrap();
        assert_eq!(again.free_count(), sm.free_count());
        assert_ne!(again.chunks[399].bitmap_addr, 0);
        sm.begin(3);
        sm.hint = 130 * BPC;
        sm.alloc(&b, 10, 8).unwrap();
        let plan = sm.commit(3).unwrap();
        img.apply(&plan);
        SpacemanWriter::load(without_queues(&plan.spaceman), &b).unwrap();
    }
}

#[test]
fn damaged_maps_are_refused_with_a_reason() {
    let (img, raw) = build(262_144, 27, false);
    let b = img.blocks();
    // The free count of the device is wrong.
    let mut r = raw.clone();
    put64(&mut r, DEV_FREE_COUNT, 5);
    object::seal(&mut r);
    assert!(damaged(SpacemanWriter::load(r, &b)));
    // A bitmap bit that the free count does not explain.
    let mut bm = b.block(IP_BASE).unwrap();
    bm[4000] |= 1;
    img.put(IP_BASE, &bm);
    assert!(damaged(load(&img, &raw)));
    // A queued free: not supported yet, and not damage.
    let (img, raw) = build(16384, 6, false);
    let mut r = raw.clone();
    put64(&mut r, SM_FQ + FQ_LEN, 1);
    object::seal(&mut r);
    assert!(matches!(load(&img, &r), Err(SpaceError::Unsupported(_))));
    // A chunk bitmap outside the pool.
    let mut cib = img.blocks().block(IP_BASE + 1).unwrap();
    put64(&mut cib, 40 + 24, 9000);
    object::seal(&mut cib);
    img.put(IP_BASE + 1, &cib);
    assert!(damaged(load(&img, &raw)));
}

#[test]
fn hostile_bytes_never_panic() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for cab in [false, true] {
        let (img, raw) = build(5 * BPC, 12, cab);
        // Every bit of the object's fields, resealed so the checksum passes.
        for bit_at in 0..(420 * 8) {
            let mut r = raw.clone();
            r[bit_at / 8] ^= 1 << (bit_at % 8);
            object::seal(&mut r);
            if let Ok(mut sm) = load(&img, &r) {
                // A flip that survives the checks must still allocate and commit safely.
                let b = img.blocks();
                sm.begin(2);
                let _ = sm.alloc(&b, 10, 4);
                let _ = sm.commit(2);
            }
        }
        // Random bytes in the CIB, CAB, bitmaps and the pool bitmap.
        for _ in 0..3000 {
            let blocks = img.blocks.lock().unwrap().clone();
            let c = Arc::new(Sparse {
                total: img.total,
                blocks: Mutex::new(blocks),
            });
            let target = [IP_BM_BASE, IP_BASE, IP_BASE + 1, IP_BASE + 2][(next() % 4) as usize];
            let mut blk = c
                .blocks
                .lock()
                .unwrap()
                .get(&target)
                .cloned()
                .unwrap_or_else(|| vec![0; BS]);
            blk[(next() % 200) as usize] = next() as u8;
            c.put(target, &blk);
            if let Ok(mut sm) = SpacemanWriter::load(raw.clone(), &c.blocks()) {
                sm.begin(2);
                let _ = sm.alloc(&c.blocks(), 10, 4);
                let _ = sm.commit(2);
            }
        }
    }
}

#[test]
fn hostile_frees_are_refused_and_change_nothing() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    sm.begin(2);
    let before = sm.emit(None);
    let free0 = sm.free_count();
    // Block 0, the pool bitmap ring, the pool, a free block, past the end, empty.
    for (p, n) in [
        (0u64, 1u64),
        (IP_BM_BASE, 3),
        (IP_BASE, 2),
        (IP_BASE - 3, 10),
        (9000, 4),
        (16380, 10),
        (5, 0),
    ] {
        assert!(damaged_free(sm.free(&b, p, n)), "free {p}+{n}");
    }
    assert_eq!(sm.emit(None), before);
    assert_eq!(sm.free_count(), free0);
    assert!(sm.queued().0.is_empty());
    // A used block frees once; the same block, or a range over it, is a double free.
    sm.free(&b, 5, 3).unwrap();
    assert!(damaged_free(sm.free(&b, 6, 1)));
    assert!(damaged_free(sm.free(&b, 4, 3)));
    assert!(damaged_free(sm.free(&b, 7, 2)));
    assert_eq!(sm.queued().0.len(), 1);
    // The pool: a free block cannot be given up, nor one twice.
    assert!(sm.free_ip(IP_BASE + 4).is_err());
    sm.free_ip(IP_BASE).unwrap();
    assert!(sm.free_ip(IP_BASE).is_err());
    // The allocator never hands out the pool or the ring even when its bitmap says free.
    let mut bm = b.block(IP_BASE).unwrap();
    for bit_at in IP_BM_BASE..IP_BASE + 6 {
        set_bit(&mut bm, bit_at, false);
    }
    sm.chunks[0].bitmap = Some(bm);
    sm.chunks[0].free += (IP_BASE + 6 - IP_BM_BASE) as u32;
    sm.hint = 0;
    let got = sm.alloc(&b, 100, 8).unwrap();
    assert!(
        got.iter()
            .all(|e| e.paddr + e.count <= IP_BM_BASE || e.paddr >= IP_BASE + 6)
    );
}

fn damaged_free(r: Result<()>) -> bool {
    matches!(r, Err(SpaceError::Damaged(_)))
}

#[test]
fn a_release_that_would_fail_releases_nothing() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    sm.begin(2);
    sm.free(&b, 5, 2).unwrap();
    // A due entry over blocks that are already free (as a hostile double free would leave it).
    sm.main_queue.insert(
        9000,
        FreeEntry {
            xid: 2,
            paddr: 9000,
            count: 3,
        },
    );
    let (free0, queued0) = (sm.free_count(), sm.queued());
    assert!(sm.release(&b, 2).is_err());
    assert_eq!(sm.free_count(), free0);
    assert_eq!(sm.queued(), queued0);
}

#[test]
fn a_commit_without_pool_room_changes_nothing() {
    // 4 chunks, a pool of 3 blocks: bitmap 0 and the CIB live, one free.
    let (img, raw) = build(4 * BPC, 3, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    sm.begin(2);
    for ci in 0..4u64 {
        sm.hint = ci * BPC;
        sm.alloc(&b, 5, 4).unwrap();
    }
    let before = sm.emit(None);
    let (cibs, slot, head) = (sm.cib_addrs.clone(), sm.ip_live.clone(), sm.ip_head);
    let r = sm.commit(2);
    assert!(matches!(
        r,
        Err(SpaceError::Fs(Error::NoSpace {
            what: "internal pool full",
            ..
        }))
    ));
    assert_eq!(sm.emit(None), before);
    assert_eq!(
        (sm.cib_addrs.clone(), sm.ip_live.clone(), sm.ip_head),
        (cibs, slot, head)
    );
    assert!(sm.chunks.iter().all(|c| c.dirty));
}

/// `mkapfs` sizes the pool at 3 x (chunks + CIBs) (measured: 6, 27, 486 blocks
/// for 1, 8, 160 chunks): live homes, homes queued by the previous
/// transaction, and the new ones. Dirtying every chunk in every transaction
/// needs exactly that with the release at "not newer than the older of the
/// two newest checkpoints" and runs out one generation later if it waited
/// for "older than".
#[test]
fn the_pool_mkapfs_sizes_holds_the_release_rule_and_no_less() {
    fn run(lag: u64) -> Option<u64> {
        let chunks = 5u64;
        let (img, raw) = build(chunks * BPC, 3 * (chunks + 1), false);
        let b = img.blocks();
        let mut sm = load(&img, &raw).unwrap();
        let mut prev: Vec<u64> = Vec::new();
        for x in 2..=14u64 {
            sm.begin(x);
            sm.release(&b, x.saturating_sub(lag)).unwrap();
            let mut mine = Vec::new();
            for ci in 0..chunks {
                sm.hint = ci * BPC;
                mine.push(sm.alloc(&b, 1, 4).unwrap()[0].paddr);
            }
            for p in &prev {
                sm.free(&b, *p, 1).unwrap();
            }
            match sm.commit(x) {
                Ok(plan) => img.apply(&plan),
                Err(SpaceError::Fs(Error::NoSpace { .. })) => return Some(x),
                Err(e) => panic!("tx {x}: {e:?}"),
            }
            prev = mine;
        }
        None
    }
    assert_eq!(run(2), None, "not newer than the older fallback");
    assert!(
        run(3).is_some(),
        "waiting for strictly older needs a fourth generation"
    );
}

/// Real `mkapfs` containers: set `ATLAS_APFS_IMAGES` to a folder with
/// `s64M.img`, `s1G.img`, `cs.img` and `big.img` (a 20 GiB sparse one).
#[test]
#[ignore = "needs mkapfs images (A1 measurements)"]
#[allow(clippy::print_stderr)]
fn real_mkapfs_images_load_and_re_emit() {
    use atlas_fs_core::io::file::FileSource;
    let dir = std::env::var("ATLAS_APFS_IMAGES").expect("ATLAS_APFS_IMAGES");
    for name in ["s64M.img", "s1G.img", "big.img", "cs.img"] {
        let path = std::path::Path::new(&dir).join(name);
        let c = Container::open(Arc::new(FileSource::open(&path).unwrap())).unwrap();
        let m = c.ephemeral(c.superblock.spaceman_oid).unwrap();
        let mut raw = vec![0u8; m.size as usize];
        c.blocks.read(m.paddr, &mut raw).unwrap();
        let mut sm = SpacemanWriter::load(raw.clone(), &c.blocks)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(sm.emit(None), raw, "{name}");
        for (i, &a) in sm.cib_addrs.iter().enumerate() {
            assert_eq!(
                sm.cib_block(i, a, sm.cib_xids[i]),
                c.blocks.block(a).unwrap(),
                "{name} CIB {i}"
            );
        }
        eprintln!(
            "{name}: {} chunks, {} free, pool {} free",
            sm.chunks.len(),
            sm.free_count(),
            sm.pool_free().unwrap()
        );
    }
}

/// Writes what the space manager commits over copies of the real 64 MiB image
/// (`a1-rotate.img`: an empty transaction; `a1-rewrite.img`: one chunk's
/// bitmap and CIB moved) for `apfsck` to judge. The space manager object goes
/// over its old block at the same xid: a structure check, not a crash-safe
/// commit (that is A3's). `ATLAS_APFS_OUT` is the folder to write to.
#[test]
#[ignore = "needs mkapfs images and WSL's apfsck (A1 measurements)"]
fn real_mkapfs_commit_for_apfsck() {
    use atlas_fs_core::io::file::FileSource;
    use std::io::{Seek, SeekFrom, Write};
    let dir = std::env::var("ATLAS_APFS_IMAGES").expect("ATLAS_APFS_IMAGES");
    let out = std::env::var("ATLAS_APFS_OUT").expect("ATLAS_APFS_OUT");
    let src = std::path::Path::new(&dir).join("s64M.img");
    for (name, rewrite, rounds) in [
        ("a1-rotate.img", false, 1),
        ("a1-rotate3.img", false, 3),
        ("a1-rewrite.img", true, 1),
    ] {
        let dst = std::path::Path::new(&out).join(name);
        std::fs::copy(&src, &dst).unwrap();
        let c = Container::open(Arc::new(FileSource::open(&dst).unwrap())).unwrap();
        let m = c.ephemeral(c.superblock.spaceman_oid).unwrap();
        let mut raw = vec![0u8; m.size as usize];
        c.blocks.read(m.paddr, &mut raw).unwrap();
        let mut sm = SpacemanWriter::load(raw, &c.blocks).unwrap();
        let mut f = std::fs::OpenOptions::new().write(true).open(&dst).unwrap();
        for _ in 0..rounds {
            sm.begin(1);
            if rewrite {
                // Dirty chunk 0 with no net change.
                let e = sm.alloc(&c.blocks, 4, 4).unwrap()[0];
                sm.free(&c.blocks, e.paddr, e.count).unwrap();
            }
            let mut plan = sm.commit(1).unwrap();
            // The free queue trees are A2's: stand in for "released" by clearing the
            // old homes in the pool bitmap, so the pool shows what apfsck can check.
            let ip_live = plan.writes.last_mut().unwrap();
            for e in sm.queued().1 {
                set_bit(&mut ip_live.data, e.paddr - sm.ip_base, false);
            }
            sm.ip_queue.clear();
            sm.ip_bitmap = ip_live.data.clone();
            for w in &plan.writes {
                f.seek(SeekFrom::Start(w.paddr * BS as u64)).unwrap();
                f.write_all(&w.data).unwrap();
            }
            f.seek(SeekFrom::Start(m.paddr * BS as u64)).unwrap();
            f.write_all(&without_queues(&plan.spaceman)).unwrap();
        }
        f.sync_all().unwrap();
    }
}

/// Every (transaction, block) a queue holds, as a set.
type Blocks2 = (BTreeSet<(u64, u64)>, BTreeSet<(u64, u64)>);

fn queued_blocks(sm: &SpacemanWriter) -> Blocks2 {
    let (main, ip) = sm.queued();
    let expand = |v: Vec<FreeEntry>| {
        v.iter()
            .flat_map(|e| (e.paddr..e.paddr + e.count).map(move |p| (e.xid, p)))
            .collect::<BTreeSet<_>>()
    };
    (expand(main), expand(ip))
}

#[test]
fn the_queues_survive_every_commit_through_their_trees() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    let mut prev: Vec<Extent> = Vec::new();
    let mut seen_main = false;
    let mut seen_ip = false;
    for x in 2..=80u64 {
        sm.begin(x);
        sm.release(&b, x.saturating_sub(2)).unwrap();
        let mut got = Vec::new();
        for k in 0..5u64 {
            got.extend(sm.alloc(&b, 3 + k, 8).unwrap());
        }
        // Free half of what the last transaction took, in pieces.
        for e in prev.iter().filter(|e| e.paddr % 2 == 0) {
            sm.free(&b, e.paddr, e.count).unwrap();
        }
        let plan = sm
            .commit_with(x, None)
            .unwrap_or_else(|e| panic!("tx {x}: {e:?}"));
        img.apply(&plan);
        let objects: HashMap<u64, Vec<u8>> = plan
            .queues
            .iter()
            .map(|o| (o.oid, o.data.clone()))
            .collect();
        let again = SpacemanWriter::load_with(
            plan.spaceman.clone(),
            &b,
            Some(&|o| objects.get(&o).cloned()),
        )
        .unwrap_or_else(|e| panic!("tx {x}: {e:?}"));
        assert_eq!(queued_blocks(&again), queued_blocks(&sm), "tx {x}");
        let (m, i) = queued_blocks(&sm);
        seen_main |= !m.is_empty();
        seen_ip |= !i.is_empty();
        // The reloaded manager keeps going exactly as the live one would.
        assert_eq!(again.free_count(), sm.free_count());
        prev = got;
    }
    assert!(seen_main && seen_ip, "the run must have queued both kinds");
}

#[test]
fn a_hostile_queue_is_refused_not_trusted() {
    let (img, raw) = build(16384, 6, false);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    sm.begin(2);
    let e = sm.alloc(&b, 8, 8).unwrap()[0];
    let first = sm.commit(2).unwrap();
    img.apply(&first);
    sm.begin(3);
    sm.free(&b, e.paddr, 8).unwrap();
    let plan = sm.commit(3).unwrap();
    img.apply(&plan);
    let good: HashMap<u64, Vec<u8>> = plan
        .queues
        .iter()
        .map(|o| (o.oid, o.data.clone()))
        .collect();
    let tries = |objects: &HashMap<u64, Vec<u8>>| {
        SpacemanWriter::load_with(
            plan.spaceman.clone(),
            &b,
            Some(&|o| objects.get(&o).cloned()),
        )
    };
    tries(&good).unwrap();
    // A queue tree missing from the checkpoint map.
    let mut missing = good.clone();
    missing.remove(&7001);
    assert!(damaged(tries(&missing)));
    // Flipped bits in either tree, resealed or not: refused or loaded, never a panic.
    let mut rng = crate::write::btree::tests::Rng(21);
    for _ in 0..300 {
        let mut o = good.clone();
        let oid = if rng.next().is_multiple_of(2) {
            7000
        } else {
            7001
        };
        let blk = o.get_mut(&oid).unwrap();
        blk[(rng.next() % 4096) as usize] ^= 1 << (rng.next() % 8);
        if rng.next().is_multiple_of(2) {
            object::seal(blk);
        }
        let _ = tries(&o);
    }
    // A queued run outside the container, one that overlaps another.
    let bad_run = |paddr: u64, count: u64| {
        let es = [FreeEntry {
            xid: 3,
            paddr,
            count,
        }];
        let built = crate::write::freequeue::build(4096, 7001, 3, &es, 8, &mut || None).unwrap();
        let mut o = good.clone();
        o.insert(7001, built.objects[0].data.clone());
        tries(&o)
    };
    assert!(damaged(bad_run(1 << 40, 4)));
    assert!(damaged(bad_run(16380, 100)));
}

#[test]
#[allow(clippy::print_stderr)]
fn the_queues_hold_the_worst_case_on_a_big_container() {
    // 611 chunks and 5 chunk-info blocks (a 20 GiB container); a pool of
    // 3 x (chunks + CIBs) as mkapfs sizes it, and its one-node pool queue.
    let chunks = 611u64;
    let (img, mut raw) = build(20_000_000, 3 * (chunks + 5), false);
    // The main queue's node limit scales with the device (116 on 1 GiB).
    raw[SM_FQ + FQ_LEN + 24..SM_FQ + FQ_LEN + 26].copy_from_slice(&116u16.to_le_bytes());
    object::seal(&mut raw);
    let b = img.blocks();
    let mut sm = load(&img, &raw).unwrap();
    let mut prev: Vec<u64> = Vec::new();
    let mut next_oid = 9000u64;
    let (mut ip_max, mut main_max) = (0u64, 0u64);
    for x in 2..=9u64 {
        sm.begin(x);
        sm.release(&b, x.saturating_sub(2)).unwrap();
        let mut mine = Vec::new();
        for ci in 0..chunks {
            sm.hint = ci * BPC;
            mine.push(sm.alloc(&b, 1, 4).unwrap()[0].paddr);
        }
        for p in &prev {
            sm.free(&b, *p, 1).unwrap();
        }
        let mut ids = || {
            next_oid += 1;
            next_oid
        };
        let plan = sm
            .commit_with(x, Some(&mut ids))
            .unwrap_or_else(|e| panic!("tx {x}: {e:?}"));
        img.apply(&plan);
        let (main, ip) = sm.queued();
        ip_max = ip_max.max(crate::write::freequeue::block_count(&ip));
        main_max = main_max.max(crate::write::freequeue::block_count(&main));
        prev = mine;
    }
    eprintln!("queued blocks at most: pool {ip_max}, main {main_max}");
}
