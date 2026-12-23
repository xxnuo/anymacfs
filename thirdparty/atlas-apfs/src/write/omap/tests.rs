// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the object map writer.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::cmp::Ordering;

use super::*;
use crate::write::btree::tests::{BS, MemIo, Rng};
use crate::write::btree::{Config, PutMode, TreeWriter};

fn commit(io: &mut MemIo, omap: &mut OmapWriter) {
    let w = omap.flush(io).unwrap();
    io.apply(w);
    omap.end_transaction();
}

fn reader_lookup(io: &MemIo, paddr: u64, oid: u64, xid: u64) -> Option<(u64, u64)> {
    let top = io.blocks.keys().max().copied().unwrap_or(0) + 1;
    let mut image = vec![0u8; top as usize * BS];
    for (p, b) in &io.blocks {
        image[*p as usize * BS..(*p as usize + 1) * BS].copy_from_slice(b);
    }
    let blocks = crate::test_container::Built::blocks_over(image);
    let omap = crate::omap::Omap::open(&blocks, paddr).unwrap();
    omap.lookup(&blocks, oid, xid)
        .unwrap()
        .map(|m| (m.paddr, m.xid))
}

fn at(omap: &mut OmapWriter, io: &mut MemIo, oid: u64, xid: u64) -> Option<(u64, u64)> {
    omap.lookup(io, oid, xid).unwrap().map(|m| (m.paddr, m.xid))
}

#[test]
fn a_changed_object_replaces_its_mapping_and_frees_its_block() {
    let mut io = MemIo::new();
    let mut omap = OmapWriter::create(&mut io, 0).unwrap();
    commit(&mut io, &mut omap);
    io.next_transaction();
    let (a, b) = (io.alloc().unwrap(), io.alloc().unwrap());
    omap.remap(&mut io, 40, a, false).unwrap();
    omap.remap(&mut io, 41, b, false).unwrap();
    commit(&mut io, &mut omap);
    io.next_transaction();
    // The next transaction changes 40: one entry, the old block queued.
    let x = io.xid;
    let c = io.alloc().unwrap();
    omap.remap(&mut io, 40, c, false).unwrap();
    assert!(io.queued.contains(&a));
    assert_eq!(omap.entry_count(), 2);
    assert_eq!(at(&mut omap, &mut io, 40, x), Some((c, x)));
    assert_eq!(at(&mut omap, &mut io, 40, x - 1), None);
    // Changed again in the same transaction: the first new block goes straight back.
    let d = io.alloc().unwrap();
    omap.remap(&mut io, 40, d, false).unwrap();
    assert!(io.released.contains(&c));
    assert_eq!(omap.entry_count(), 2);
    commit(&mut io, &mut omap);
    omap.check(&mut io).unwrap();
    assert_eq!(reader_lookup(&io, omap.paddr(), 40, x), Some((d, x)));
    assert_eq!(reader_lookup(&io, omap.paddr(), 41, x), Some((b, x - 1)));
    assert_eq!(reader_lookup(&io, omap.paddr(), 42, x), None);
}

#[test]
fn a_snapshot_keeps_the_mappings_it_reaches() {
    let mut io = MemIo::new();
    io.xid = 3;
    let mut omap = OmapWriter::create(&mut io, 0).unwrap();
    let (a, b) = (io.alloc().unwrap(), io.alloc().unwrap());
    omap.remap(&mut io, 10, a, false).unwrap();
    omap.remap(&mut io, 11, b, false).unwrap();
    commit(&mut io, &mut omap);
    // A snapshot was taken at xid 5 (by macOS; we never take one).
    omap.newest_snap = 5;
    io.next_transaction();
    io.xid = 6;
    let c = io.alloc().unwrap();
    omap.remap(&mut io, 10, c, false).unwrap();
    assert!(!io.queued.contains(&a), "block a is the snapshot's");
    assert_eq!(at(&mut omap, &mut io, 10, 5), Some((a, 3)));
    assert_eq!(at(&mut omap, &mut io, 10, 6), Some((c, 6)));
    commit(&mut io, &mut omap);
    io.next_transaction();
    // Changed again after the snapshot: the xid-6 entry is nobody's, so it goes.
    io.xid = 7;
    let d = io.alloc().unwrap();
    omap.remap(&mut io, 10, d, false).unwrap();
    assert!(io.queued.contains(&c));
    assert_eq!(omap.entry_count(), 3, "(10,3) (10,7) (11,3)");
    commit(&mut io, &mut omap);
    io.next_transaction();
    // Deleting 10: the newest entry goes, a tombstone hides the one the snapshot keeps.
    io.xid = 8;
    omap.unmap(&mut io, 10).unwrap();
    assert!(io.queued.contains(&d));
    assert_eq!(at(&mut omap, &mut io, 10, 8), None);
    assert_eq!(at(&mut omap, &mut io, 10, 5), Some((a, 3)));
    // Deleting 11, whose only entry the snapshot reaches: kept, tombstoned.
    omap.unmap(&mut io, 11).unwrap();
    assert!(io.queued.contains(&d));
    assert_eq!(at(&mut omap, &mut io, 11, 8), None);
    assert_eq!(at(&mut omap, &mut io, 11, 5), Some((b, 3)));
    commit(&mut io, &mut omap);
    omap.check(&mut io).unwrap();
    // The reader resolves the same way.
    for (oid, xid) in [(10, 5), (10, 8), (11, 5), (11, 8), (12, 8)] {
        assert_eq!(
            reader_lookup(&io, omap.paddr(), oid, xid),
            at(&mut omap, &mut io, oid, xid),
            "oid {oid} at {xid}"
        );
    }
    // Recreating a deleted object works and hides nothing wrong.
    io.next_transaction();
    io.xid = 9;
    let e = io.alloc().unwrap();
    omap.remap(&mut io, 10, e, false).unwrap();
    assert_eq!(at(&mut omap, &mut io, 10, 9), Some((e, 9)));
    // The snapshot still sees what it saw.
    assert_eq!(at(&mut omap, &mut io, 10, 5), Some((a, 3)));
}

#[test]
fn without_a_snapshot_a_deleted_object_leaves_nothing() {
    let mut io = MemIo::new();
    let mut omap = OmapWriter::create(&mut io, 0).unwrap();
    let a = io.alloc().unwrap();
    omap.remap(&mut io, 7, a, false).unwrap();
    commit(&mut io, &mut omap);
    io.next_transaction();
    omap.unmap(&mut io, 7).unwrap();
    assert!(io.queued.contains(&a));
    assert_eq!(omap.entry_count(), 0);
    // Mapped and unmapped in one transaction: the block goes straight back.
    let b = io.alloc().unwrap();
    omap.remap(&mut io, 8, b, false).unwrap();
    omap.unmap(&mut io, 8).unwrap();
    assert!(io.released.contains(&b));
    assert_eq!(omap.entry_count(), 0);
    // Unmapping what is not there is a no-op.
    omap.unmap(&mut io, 99).unwrap();
}

#[test]
fn many_objects_over_many_transactions_match_a_model() {
    let mut io = MemIo::new();
    io.xid = 4;
    let mut omap = OmapWriter::create(&mut io, 0).unwrap();
    let mut rng = Rng(77);
    // The model: for each oid, its history of (xid, paddr or deleted).
    let mut model: std::collections::BTreeMap<u64, Vec<(u64, Option<u64>)>> = Default::default();
    for tx in 0..30u64 {
        if tx == 12 {
            omap.newest_snap = io.xid - 1;
        }
        let snap = omap.newest_snap;
        for _ in 0..200 {
            let oid = 1000 + rng.next() % 400;
            let hist = model.entry(oid).or_default();
            let live = matches!(hist.last(), Some((_, Some(_))));
            if live && rng.next().is_multiple_of(4) {
                omap.unmap(&mut io, oid).unwrap();
                // The model of the rule: the newest entry goes unless the
                // snapshot reaches it; then a tombstone covers what remains.
                let (x, _) = *hist.last().unwrap();
                if x == io.xid || x > snap {
                    hist.pop();
                }
                if !hist.is_empty() {
                    hist.push((io.xid, None));
                } else if x <= snap {
                    panic!("a deleted entry with no history");
                }
            } else {
                let p = io.alloc().unwrap();
                omap.remap(&mut io, oid, p, false).unwrap();
                match hist.last().copied() {
                    Some((x, _)) if x == io.xid => {
                        hist.pop();
                    }
                    Some((x, _)) if x > snap => {
                        hist.pop();
                    }
                    _ => {}
                }
                hist.push((io.xid, Some(p)));
            }
        }
        commit(&mut io, &mut omap);
        omap.check(&mut io).unwrap();
        // Every oid resolves, at every xid since the start, as the model says.
        for (oid, hist) in &model {
            for xid in [io.xid - 1, io.xid - 3, snap.max(1)] {
                let want = hist
                    .iter()
                    .rev()
                    .find(|(x, _)| *x <= xid)
                    .and_then(|(x, p)| p.map(|p| (p, *x)));
                assert_eq!(
                    at(&mut omap, &mut io, *oid, xid),
                    want,
                    "oid {oid} at {xid}"
                );
            }
        }
        io.next_transaction();
    }
    // The reader agrees on a sample.
    let last = io.xid - 1;
    for oid in [1000u64, 1101, 1250, 1399] {
        assert_eq!(
            reader_lookup(&io, omap.paddr(), oid, last),
            at(&mut omap, &mut io, oid, last)
        );
    }
}

fn fs_config() -> Config {
    Config {
        layout: Layout::Variable,
        virtual_tree: true,
        storage: 0,
        subtype: object::TYPE_FSTREE,
        cmp: Arc::new(|a: &[u8], b: &[u8]| a.cmp(b)),
        structure: "test fs tree",
        cipher: None,
    }
}

#[test]
fn a_virtual_tree_over_the_object_map_round_trips_through_the_reader() {
    let mut io = MemIo::new();
    let mut omap = OmapWriter::create(&mut io, 0).unwrap();
    let mut tree = {
        let mut ctx = Ctx {
            io: &mut io,
            map: Some(&mut omap),
        };
        TreeWriter::create(&mut ctx, fs_config(), 0x4).unwrap()
    };
    let mut rng = Rng(3);
    let mut want = std::collections::BTreeMap::new();
    for tx in 0..5u64 {
        for _ in 0..500 {
            let k = format!("name-{:04}", rng.next() % 900).into_bytes();
            let mut ctx = Ctx {
                io: &mut io,
                map: Some(&mut omap),
            };
            if rng.next().is_multiple_of(3) {
                tree.remove(&mut ctx, &k).unwrap();
                want.remove(&k);
            } else {
                let v = vec![(tx & 0xFF) as u8; (rng.next() % 300) as usize];
                tree.put(&mut ctx, &k, Some(&v), PutMode::Upsert).unwrap();
                want.insert(k, v);
            }
        }
        {
            let mut ctx = Ctx {
                io: &mut io,
                map: Some(&mut omap),
            };
            tree.check(&mut ctx).unwrap();
        }
        let w = tree.flush(&io).unwrap();
        io.apply(w);
        tree.end_transaction();
        commit(&mut io, &mut omap);
        omap.check(&mut io).unwrap();
        // Each tree node has one mapping; nothing else is mapped.
        assert_eq!(omap.entry_count(), tree.node_count());
        // The reader walks the virtual tree through the omap.
        let top = io.blocks.keys().max().copied().unwrap() + 1;
        let mut image = vec![0u8; top as usize * BS];
        for (p, b) in &io.blocks {
            image[*p as usize * BS..(*p as usize + 1) * BS].copy_from_slice(b);
        }
        let blocks = crate::test_container::Built::blocks_over(image);
        let ro = Arc::new(crate::omap::Omap::open(&blocks, omap.paddr()).unwrap());
        let xid = io.xid;
        let root_paddr = ro
            .lookup(&blocks, tree.root_id(), xid)
            .unwrap()
            .unwrap()
            .paddr;
        let rt = crate::btree::Tree::open(
            &blocks,
            crate::btree::TreeSpec {
                root: root_paddr,
                root_oid: tree.root_id(),
                headers: true,
                layout: Layout::Variable,
                subtype: object::TYPE_FSTREE,
                structure: "test fs tree",
                omap: Some((ro, xid)),
            },
        )
        .unwrap();
        let mut cursor = rt
            .seek(Arc::clone(&blocks), &mut |_| Ok(Ordering::Greater))
            .unwrap();
        let mut got = Vec::new();
        while let Some((k, v)) = cursor.next().unwrap() {
            got.push((k.to_vec(), v.to_vec()));
        }
        let exp: Vec<_> = want.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(got, exp, "transaction {tx}");
        io.next_transaction();
    }
}

// ---- apfsck oracle (ignored: needs mkapfs images and WSL's apfsck) ---------

mod real {
    use std::io::{Seek, SeekFrom, Write};

    use super::*;
    use crate::container::Container;
    use crate::volume::ApfsSuperblock;
    use crate::write::spaceman::{SpaceError, SpacemanWriter};
    use atlas_fs_core::io::file::FileSource;

    fn se(e: SpaceError) -> Error {
        match e {
            SpaceError::Fs(e) => e,
            other => Error::unsupported(format!("{other:?}")),
        }
    }

    /// The test transaction: reads the image, allocates from the space manager.
    struct FileIo {
        c: Arc<Container>,
        sm: SpacemanWriter,
        next_oid: u64,
    }

    impl BlockIo for FileIo {
        fn block_size(&self) -> usize {
            BS
        }
        fn xid(&self) -> u64 {
            1
        }
        fn read(&mut self, paddr: u64) -> Result<Vec<u8>> {
            self.c.blocks.block(paddr)
        }
        fn alloc(&mut self) -> Result<u64> {
            Ok(self.sm.alloc(&self.c.blocks, 1, 1).map_err(se)?[0].paddr)
        }
        fn free(&mut self, paddr: u64) -> Result<()> {
            self.sm.free(&self.c.blocks, paddr, 1).map_err(se)
        }
        fn new_oid(&mut self) -> Result<u64> {
            self.next_oid += 1;
            Ok(self.next_oid - 1)
        }
    }

    fn write_blocks(f: &mut std::fs::File, writes: &[BlockWrite]) {
        for w in writes {
            f.seek(SeekFrom::Start(w.paddr * BS as u64)).unwrap();
            f.write_all(&w.data).unwrap();
        }
    }

    /// Sets the container omap and the next oid in every container superblock.
    fn patch_superblocks(f: &mut std::fs::File, omap_oid: u64, next_oid: u64) {
        use std::io::Read;
        let mut b0 = vec![0u8; BS];
        f.seek(SeekFrom::Start(0)).unwrap();
        f.read_exact(&mut b0).unwrap();
        let base = le_u64(&b0, 112).unwrap();
        let blocks = le_u32(&b0, 104).unwrap() & 0x7fff_ffff;
        let mut at = vec![0u64];
        for i in 0..u64::from(blocks) {
            let mut b = vec![0u8; BS];
            f.seek(SeekFrom::Start((base + i) * BS as u64)).unwrap();
            f.read_exact(&mut b).unwrap();
            if le_u32(&b, 24).unwrap() & 0xFFFF == 1 && le_u32(&b, 32) == Some(0x4253_584E) {
                at.push(base + i);
            }
        }
        for p in at {
            let mut b = vec![0u8; BS];
            f.seek(SeekFrom::Start(p * BS as u64)).unwrap();
            f.read_exact(&mut b).unwrap();
            b[160..168].copy_from_slice(&omap_oid.to_le_bytes());
            b[88..96].copy_from_slice(&next_oid.to_le_bytes());
            object::seal(&mut b);
            f.seek(SeekFrom::Start(p * BS as u64)).unwrap();
            f.write_all(&b).unwrap();
        }
    }

    /// The file-system tree orders by object id, then record type, then (for
    /// directory records) the name hash as a number and the name; A4 writes the
    /// real comparator, this one serves the records of a mkapfs volume.
    fn fs_config_real() -> Config {
        let mut cfg = super::fs_config();
        cfg.cmp = Arc::new(|a: &[u8], b: &[u8]| {
            let h = |x: &[u8]| {
                let v = le_u64(x, 0).unwrap_or(0);
                (v & 0x0FFF_FFFF_FFFF_FFFF, v >> 60)
            };
            let t = |x: &[u8]| (le_u32(x, 8).unwrap_or(0), x.get(12..).map(<[u8]>::to_vec));
            h(a).cmp(&h(b)).then_with(|| t(a).cmp(&t(b)))
        });
        cfg
    }

    #[test]
    #[ignore = "needs s64M.img from mkapfs and WSL's apfsck (A2 measurements)"]
    fn real_mkapfs_trees_for_apfsck() {
        let dir = std::env::var("ATLAS_APFS_IMAGES").expect("ATLAS_APFS_IMAGES");
        let out = std::env::var("ATLAS_APFS_OUT").expect("ATLAS_APFS_OUT");
        let src = std::path::Path::new(&dir).join("s64M.img");
        for (name, scenario) in [
            ("a2-omap.img", 0),
            ("a2-omap-many.img", 1),
            ("a2-omap-sparse.img", 2),
            ("a2-fstree.img", 3),
            ("a2-omap-emptied.img", 4),
        ] {
            let dst = std::path::Path::new(&out).join(name);
            std::fs::copy(&src, &dst).unwrap();
            let c = Container::open(Arc::new(FileSource::open(&dst).unwrap())).unwrap();
            let m = *c.ephemeral(c.superblock.spaceman_oid).unwrap();
            let mut raw = vec![0u8; m.size as usize];
            c.blocks.read(m.paddr, &mut raw).unwrap();
            let fetch = |oid: u64| {
                let m = c.ephemeral(oid)?;
                c.blocks.block(m.paddr).ok()
            };
            let sm = SpacemanWriter::load_with(raw, &c.blocks, Some(&fetch)).unwrap();
            let mut b0 = vec![0u8; BS];
            c.blocks.read(0, &mut b0).unwrap();
            let next_oid = le_u64(&b0, 88).unwrap();
            let mut io = FileIo {
                c: Arc::clone(&c),
                sm,
                next_oid,
            };
            io.sm.begin(1);
            let mut comap = OmapWriter::open(&mut io, c.superblock.omap_oid).unwrap();
            let vol_oid = c.superblock.fs_oids[0];
            let vol_paddr = c.omap.lookup(&c.blocks, vol_oid, 1).unwrap().unwrap().paddr;
            let mut vol_block = c.blocks.block(vol_paddr).unwrap();
            let mut writes = Vec::new();
            if scenario == 3 {
                // Copy-on-write the file-system tree through the volume's own object map.
                let sb = ApfsSuperblock::parse(&vol_block, vol_paddr, 1).unwrap();
                let mut vomap = OmapWriter::open(&mut io, sb.omap_oid).unwrap();
                let mut tree = {
                    let mut ctx = Ctx {
                        io: &mut io,
                        map: Some(&mut vomap),
                    };
                    TreeWriter::open(&mut ctx, fs_config_real(), sb.root_tree_oid).unwrap()
                };
                let mut ctx = Ctx {
                    io: &mut io,
                    map: Some(&mut vomap),
                };
                let mut first = None;
                tree.scan(&mut ctx, &mut |_| Ordering::Greater, &mut |r| {
                    first = Some(r.clone());
                    Ok(false)
                })
                .unwrap();
                let r = first.unwrap();
                tree.put(&mut ctx, &r.key, r.val.as_deref(), PutMode::Replace)
                    .unwrap();
                tree.check(&mut ctx).unwrap();
                writes.extend(tree.flush(&*ctx.io).unwrap());
                writes.extend(vomap.flush(&mut io).unwrap());
                vol_block[128..136].copy_from_slice(&vomap.paddr().to_le_bytes());
                object::seal(&mut vol_block);
            }
            // The volume superblock moves to a new block (same content, or the new omap).
            let new_vol = io.alloc().unwrap();
            comap.remap(&mut io, vol_oid, new_vol, false).unwrap();
            writes.push(BlockWrite {
                paddr: new_vol,
                data: vol_block,
            });
            if scenario >= 1 {
                for i in 0..400u64 {
                    let e = Entry {
                        xid: 1,
                        flags: OMAP_VAL_DELETED,
                        size: 0,
                        paddr: 0,
                    };
                    comap.put(&mut io, 9000 + i, 1, e, PutMode::Insert).unwrap();
                }
            }
            if scenario == 4 {
                for i in 0..400u64 {
                    comap.drop_entry(&mut io, 9000 + i, 1).unwrap();
                }
            }
            if scenario == 2 {
                for i in (0..400u64).step_by(2) {
                    comap.drop_entry(&mut io, 9000 + i, 1).unwrap();
                }
            }
            comap.check(&mut io).unwrap();
            writes.extend(comap.flush(&mut io).unwrap());
            let plan = io.sm.commit(1).unwrap();
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&dst)
                .unwrap();
            write_blocks(&mut f, &writes);
            write_blocks(&mut f, &plan.writes);
            f.seek(SeekFrom::Start(m.paddr * BS as u64)).unwrap();
            f.write_all(&plan.spaceman).unwrap();
            for o in &plan.queues {
                let at = c.ephemeral(o.oid).expect("queue root is mapped").paddr;
                f.seek(SeekFrom::Start(at * BS as u64)).unwrap();
                f.write_all(&o.data).unwrap();
            }
            patch_superblocks(&mut f, comap.paddr(), io.next_oid);
            f.sync_all().unwrap();
        }
    }
}
