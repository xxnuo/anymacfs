// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the B-tree writer on an in-memory block store.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::{BTreeSet, HashMap};

use super::*;
use crate::object::OBJ_PHYSICAL;

pub(crate) const BS: usize = 4096;

/// An in-memory container: blocks, a bump allocator, the freed list.
pub(crate) struct MemIo {
    pub blocks: HashMap<u64, Vec<u8>>,
    pub next: u64,
    pub xid: u64,
    pub oid: u64,
    /// Blocks allocated in this transaction.
    pub fresh: BTreeSet<u64>,
    /// Blocks queued as free (committed blocks the new state stopped using).
    pub queued: Vec<u64>,
    /// Blocks freed at once (allocated in this transaction).
    pub released: Vec<u64>,
    /// Every block ever written by `apply`.
    pub written: Vec<u64>,
}

impl MemIo {
    pub fn new() -> Self {
        Self {
            blocks: HashMap::new(),
            next: 100,
            xid: 2,
            oid: 1000,
            fresh: BTreeSet::new(),
            queued: Vec::new(),
            released: Vec::new(),
            written: Vec::new(),
        }
    }

    /// Writes a flush's blocks and starts the next transaction.
    pub fn apply(&mut self, writes: Vec<BlockWrite>) {
        for w in writes {
            assert!(
                self.fresh.contains(&w.paddr),
                "wrote a committed block {}",
                w.paddr
            );
            self.written.push(w.paddr);
            self.blocks.insert(w.paddr, w.data);
        }
    }

    pub fn next_transaction(&mut self) {
        self.xid += 1;
        self.fresh.clear();
        self.queued.clear();
        self.released.clear();
    }
}

impl BlockIo for MemIo {
    fn block_size(&self) -> usize {
        BS
    }
    fn xid(&self) -> u64 {
        self.xid
    }
    fn read(&mut self, paddr: u64) -> Result<Vec<u8>> {
        self.blocks.get(&paddr).cloned().ok_or(Error::OutOfBounds {
            offset: paddr,
            len: 1,
            size: 0,
        })
    }
    fn alloc(&mut self) -> Result<u64> {
        self.next += 1;
        self.fresh.insert(self.next);
        Ok(self.next)
    }
    fn free(&mut self, paddr: u64) -> Result<()> {
        if self.fresh.remove(&paddr) {
            self.released.push(paddr);
            self.blocks.remove(&paddr);
        } else {
            self.queued.push(paddr);
        }
        Ok(())
    }
    fn new_oid(&mut self) -> Result<u64> {
        self.oid += 1;
        Ok(self.oid)
    }
}

/// A plain oid -> paddr map for the virtual-tree tests.
#[derive(Default)]
pub(crate) struct MemMap {
    pub map: HashMap<u64, u64>,
}

impl VirtualMap for MemMap {
    fn resolve(&mut self, _io: &mut dyn BlockIo, oid: u64) -> Result<(u64, u32)> {
        self.map
            .get(&oid)
            .map(|&paddr| (paddr, 0))
            .ok_or(Error::NotFound { node: oid })
    }
    fn remap(&mut self, io: &mut dyn BlockIo, oid: u64, paddr: u64, _: bool) -> Result<()> {
        if let Some(old) = self.map.insert(oid, paddr) {
            io.free(old)?;
        }
        Ok(())
    }
    fn unmap(&mut self, io: &mut dyn BlockIo, oid: u64) -> Result<()> {
        if let Some(old) = self.map.remove(&oid) {
            io.free(old)?;
        }
        Ok(())
    }
}

pub(crate) fn u64_pair_cmp() -> KeyCmp {
    Arc::new(|a: &[u8], b: &[u8]| {
        let k = |x: &[u8]| (le_u64(x, 0).unwrap_or(0), le_u64(x, 8).unwrap_or(0));
        k(a).cmp(&k(b))
    })
}

pub(crate) fn omap_config() -> Config {
    Config {
        layout: Layout::Fixed { key: 16, value: 16 },
        virtual_tree: false,
        storage: OBJ_PHYSICAL,
        subtype: object::TYPE_OMAP_TREE,
        cmp: u64_pair_cmp(),
        structure: "test tree",
        cipher: None,
    }
}

pub(crate) fn key(a: u64, b: u64) -> Vec<u8> {
    let mut k = a.to_le_bytes().to_vec();
    k.extend_from_slice(&b.to_le_bytes());
    k
}

fn val(n: u64) -> Vec<u8> {
    key(n, n ^ 0x5555)
}

/// A tiny deterministic generator.
pub(crate) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn commit(io: &mut MemIo, tree: &mut TreeWriter) {
    let w = tree.flush(io).unwrap();
    io.apply(w);
    tree.end_transaction();
    io.next_transaction();
}

fn contents(io: &mut MemIo, tree: &mut TreeWriter) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut ctx = Ctx { io, map: None };
    let mut out = Vec::new();
    tree.scan(&mut ctx, &mut |_| Ordering::Greater, &mut |r| {
        out.push((r.key.clone(), r.val.clone().unwrap_or_default()));
        Ok(true)
    })
    .unwrap();
    out
}

#[test]
fn inserts_split_and_keep_order() {
    let mut io = MemIo::new();
    let mut tree = {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        TreeWriter::create(&mut ctx, omap_config(), BTREE_PHYSICAL | 0x4).unwrap()
    };
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut want = std::collections::BTreeMap::new();
    for _ in 0..3000 {
        let k = rng.next() % 100_000;
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        let r = tree.put(&mut ctx, &key(k, 1), Some(&val(k)), PutMode::Insert);
        assert_eq!(r.is_ok(), want.insert(k, ()).is_none());
    }
    {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        tree.check(&mut ctx).unwrap();
    }
    assert_eq!(tree.key_count(), want.len() as u64);
    assert!(tree.node_count() > 20);
    let got = contents(&mut io, &mut tree);
    let keys: Vec<u64> = got.iter().map(|(k, _)| le_u64(k, 0).unwrap()).collect();
    assert_eq!(keys, want.keys().copied().collect::<Vec<_>>());
    commit(&mut io, &mut tree);
}

fn image_of(io: &MemIo) -> Vec<u8> {
    let top = io.blocks.keys().max().copied().unwrap_or(0) + 1;
    let mut image = vec![0u8; top as usize * BS];
    for (p, b) in &io.blocks {
        image[*p as usize * BS..(*p as usize + 1) * BS].copy_from_slice(b);
    }
    image
}

/// The reader's view of the tree at `root`.
fn reader_records(io: &MemIo, root: u64, layout: Layout, subtype: u16) -> Vec<(Vec<u8>, Vec<u8>)> {
    let blocks = crate::test_container::Built::blocks_over(image_of(io));
    let tree = crate::btree::Tree::open(
        &blocks,
        crate::btree::TreeSpec {
            root,
            root_oid: root,
            headers: true,
            layout,
            subtype,
            structure: "test tree",
            omap: None,
        },
    )
    .unwrap();
    let mut cursor = tree
        .seek(std::sync::Arc::clone(&blocks), &mut |_| {
            Ok(Ordering::Greater)
        })
        .unwrap();
    let mut out = Vec::new();
    while let Some((k, v)) = cursor.next().unwrap() {
        out.push((k.to_vec(), v.to_vec()));
    }
    out
}

const OMAP_LAYOUT: Layout = Layout::Fixed { key: 16, value: 16 };

#[test]
fn the_reader_reads_what_the_writer_wrote_and_old_blocks_are_never_touched() {
    let mut io = MemIo::new();
    let mut tree = {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        TreeWriter::create(&mut ctx, omap_config(), BTREE_PHYSICAL | 0x4).unwrap()
    };
    let mut rng = Rng(7);
    let mut want = std::collections::BTreeMap::new();
    for round in 0..4 {
        for _ in 0..700 {
            let k = rng.next() % 5000;
            let mut ctx = Ctx {
                io: &mut io,
                map: None,
            };
            if rng.next().is_multiple_of(3) {
                tree.remove(&mut ctx, &key(k, 1)).unwrap();
                want.remove(&k);
            } else {
                tree.put(&mut ctx, &key(k, 1), Some(&val(k + round)), PutMode::Upsert)
                    .unwrap();
                want.insert(k, val(k + round));
            }
        }
        let old_root = tree.root_id();
        let w = tree.flush(&io).unwrap();
        // `apply` asserts every block written was allocated in this transaction.
        io.apply(w);
        if round > 0 {
            assert!(io.queued.contains(&old_root) || tree.root_id() == old_root);
        }
        tree.end_transaction();
        io.next_transaction();
        {
            let mut ctx = Ctx {
                io: &mut io,
                map: None,
            };
            tree.check(&mut ctx).unwrap();
        }
        let got = reader_records(&io, tree.root_id(), OMAP_LAYOUT, 0xB);
        let exp: Vec<_> = want.iter().map(|(k, v)| (key(*k, 1), v.clone())).collect();
        assert_eq!(got, exp, "round {round}");
        // A tree reopened from disk behaves the same.
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        let mut again = TreeWriter::open(&mut ctx, omap_config(), tree.root_id()).unwrap();
        assert_eq!(again.key_count(), want.len() as u64);
        again.check(&mut ctx).unwrap();
    }
}

#[test]
fn removing_everything_leaves_an_empty_root() {
    let mut io = MemIo::new();
    let mut tree = {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        TreeWriter::create(&mut ctx, omap_config(), BTREE_PHYSICAL | 0x4).unwrap()
    };
    let mut keys: Vec<u64> = (0..1500).collect();
    for k in &keys {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        tree.put(&mut ctx, &key(*k, 1), Some(&val(*k)), PutMode::Insert)
            .unwrap();
    }
    commit(&mut io, &mut tree);
    let mut rng = Rng(99);
    for i in (1..keys.len()).rev() {
        keys.swap(i, (rng.next() % (i as u64 + 1)) as usize);
    }
    for (n, k) in keys.iter().enumerate() {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        assert!(tree.remove(&mut ctx, &key(*k, 1)).unwrap());
        assert!(!tree.remove(&mut ctx, &key(*k, 1)).unwrap());
        if n % 97 == 0 {
            tree.check(&mut ctx).unwrap();
        }
    }
    let mut ctx = Ctx {
        io: &mut io,
        map: None,
    };
    tree.check(&mut ctx).unwrap();
    assert_eq!((tree.key_count(), tree.node_count()), (0, 1));
    let w = tree.flush(&io).unwrap();
    assert_eq!(w.len(), 1);
    io.apply(w);
    let got = reader_records(&io, tree.root_id(), OMAP_LAYOUT, 0xB);
    assert!(got.is_empty());
}

#[test]
fn insert_replace_and_upsert_follow_their_modes() {
    let mut io = MemIo::new();
    let mut ctx = Ctx {
        io: &mut io,
        map: None,
    };
    let mut tree = TreeWriter::create(&mut ctx, omap_config(), BTREE_PHYSICAL | 0x4).unwrap();
    tree.put(&mut ctx, &key(1, 1), Some(&val(1)), PutMode::Insert)
        .unwrap();
    assert!(matches!(
        tree.put(&mut ctx, &key(1, 1), Some(&val(2)), PutMode::Insert),
        Err(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        tree.put(&mut ctx, &key(2, 1), Some(&val(2)), PutMode::Replace),
        Err(Error::NotFound { .. })
    ));
    assert!(
        tree.put(&mut ctx, &key(1, 1), Some(&val(3)), PutMode::Replace)
            .unwrap()
    );
    assert_eq!(tree.get(&mut ctx, &key(1, 1)).unwrap(), Some(val(3)));
    assert_eq!(tree.get(&mut ctx, &key(9, 9)).unwrap(), None);
    assert_eq!(tree.key_count(), 1);
    // A record of the wrong size is refused before anything changes.
    assert!(
        tree.put(&mut ctx, &[1, 2, 3], Some(&val(1)), PutMode::Insert)
            .is_err()
    );
    assert!(
        tree.put(&mut ctx, &key(5, 5), Some(&[1u8; 8]), PutMode::Insert)
            .is_err()
    );
    assert_eq!(tree.key_count(), 1);
    // last_le finds the neighbour below.
    tree.put(&mut ctx, &key(5, 7), Some(&val(5)), PutMode::Insert)
        .unwrap();
    assert_eq!(
        tree.last_le(&mut ctx, &key(5, 6)).unwrap().unwrap().key,
        key(1, 1)
    );
    assert_eq!(
        tree.last_le(&mut ctx, &key(5, 7)).unwrap().unwrap().key,
        key(5, 7)
    );
    assert!(tree.last_le(&mut ctx, &key(0, 0)).unwrap().is_none());
}

fn text_cmp() -> KeyCmp {
    Arc::new(|a: &[u8], b: &[u8]| a.cmp(b))
}

fn var_config(virtual_tree: bool) -> Config {
    Config {
        layout: Layout::Variable,
        virtual_tree,
        storage: if virtual_tree { 0 } else { OBJ_PHYSICAL },
        subtype: object::TYPE_FSTREE,
        cmp: text_cmp(),
        structure: "test fs tree",
        cipher: None,
    }
}

fn var_val(k: u64, len: usize) -> Vec<u8> {
    (0..len).map(|i| (k as usize * 31 + i) as u8).collect()
}

#[test]
fn variable_trees_with_big_values_split_three_ways_and_stay_valid() {
    for virtual_tree in [false, true] {
        let mut io = MemIo::new();
        let mut map = MemMap::default();
        let mut tree = {
            let mut ctx = Ctx {
                io: &mut io,
                map: virtual_tree.then_some(&mut map as &mut dyn VirtualMap),
            };
            TreeWriter::create(
                &mut ctx,
                var_config(virtual_tree),
                if virtual_tree { 0x4 } else { 0x14 },
            )
            .unwrap()
        };
        let mut rng = Rng(42);
        let mut want = std::collections::BTreeMap::new();
        for step in 0..1200u64 {
            let k = rng.next() % 600;
            let kb = format!("key-{k:05}-{}", "x".repeat((k % 40) as usize)).into_bytes();
            let mut ctx = Ctx {
                io: &mut io,
                map: virtual_tree.then_some(&mut map as &mut dyn VirtualMap),
            };
            if step % 4 == 3 {
                tree.remove(&mut ctx, &kb).unwrap();
                want.remove(&kb);
            } else {
                // Mostly small, sometimes 1.5 KB to 3.8 KB.
                let len = match rng.next() % 10 {
                    0 => 1500 + (rng.next() % 2300) as usize,
                    _ => (rng.next() % 200) as usize,
                };
                let v = var_val(k, len);
                tree.put(&mut ctx, &kb, Some(&v), PutMode::Upsert).unwrap();
                want.insert(kb, v);
            }
            if step % 150 == 0 {
                tree.check(&mut ctx).unwrap();
            }
        }
        let mut ctx = Ctx {
            io: &mut io,
            map: virtual_tree.then_some(&mut map as &mut dyn VirtualMap),
        };
        tree.check(&mut ctx).unwrap();
        assert_eq!(tree.key_count(), want.len() as u64);
        let mut got = Vec::new();
        tree.scan(&mut ctx, &mut |_| Ordering::Greater, &mut |r| {
            got.push((r.key.clone(), r.val.clone().unwrap()));
            Ok(true)
        })
        .unwrap();
        let exp: Vec<_> = want.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(got, exp);
        let w = tree.flush(&io).unwrap();
        io.apply(w);
        if virtual_tree {
            // Every node is mapped to a block, and nothing else is.
            assert_eq!(map.map.len() as u64, tree.node_count());
        } else {
            // The reader agrees.
            let got = reader_records(&io, tree.root_id(), Layout::Variable, object::TYPE_FSTREE);
            assert_eq!(got, exp);
        }
    }
}

#[test]
fn scan_starts_at_the_lower_bound_and_stops() {
    let mut io = MemIo::new();
    let mut ctx = Ctx {
        io: &mut io,
        map: None,
    };
    let mut tree = TreeWriter::create(&mut ctx, omap_config(), BTREE_PHYSICAL | 0x4).unwrap();
    for k in 0..800u64 {
        tree.put(&mut ctx, &key(k * 2, 0), Some(&val(k)), PutMode::Insert)
            .unwrap();
    }
    let mut seen = Vec::new();
    tree.scan(
        &mut ctx,
        &mut |k| (le_u64(k, 0).unwrap(), le_u64(k, 8).unwrap()).cmp(&(101, 0)),
        &mut |r| {
            seen.push(le_u64(&r.key, 0).unwrap());
            Ok(seen.len() < 5)
        },
    )
    .unwrap();
    assert_eq!(seen, vec![102, 104, 106, 108, 110]);
}

#[test]
fn damaged_nodes_are_refused_not_panicked_on() {
    let mut io = MemIo::new();
    let mut tree = {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        TreeWriter::create(&mut ctx, omap_config(), BTREE_PHYSICAL | 0x4).unwrap()
    };
    for k in 0..300u64 {
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        tree.put(&mut ctx, &key(k, 1), Some(&val(k)), PutMode::Insert)
            .unwrap();
    }
    commit(&mut io, &mut tree);
    let root = tree.root_id();
    let good = io.blocks.clone();
    let mut rng = Rng(5);
    for _ in 0..400 {
        io.blocks = good.clone();
        // Flip a bit somewhere in a random node, then reseal it or not.
        let paddrs: Vec<u64> = good.keys().copied().collect();
        let p = paddrs[(rng.next() % paddrs.len() as u64) as usize];
        let at = (rng.next() % BS as u64) as usize;
        let b = io.blocks.get_mut(&p).unwrap();
        b[at] ^= 1 << (rng.next() % 8);
        if rng.next().is_multiple_of(2) {
            object::seal(b);
        }
        let mut ctx = Ctx {
            io: &mut io,
            map: None,
        };
        if let Ok(mut t) = TreeWriter::open(&mut ctx, omap_config(), root) {
            let _ = t.check(&mut ctx);
            let _ = t.put(&mut ctx, &key(150, 1), Some(&val(1)), PutMode::Upsert);
            let _ = t.remove(&mut ctx, &key(77, 1));
            let _ = t.flush(&*ctx.io);
        }
    }
}
