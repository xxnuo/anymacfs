// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Clones: sharing, removal and overwrite of either side, attributes, holes,
//! refusals.
#![allow(clippy::print_stdout, clippy::single_range_in_vec_init)]

use super::*;
use crate::write::fs::ROOT_ID;
use crate::write::fs::tests::{checked, mkdir, pattern, put, read_all, reader_fs};
use crate::write::testkit::Sparse;
use crate::write::tx::ContainerWriter;
use atlas_fs_core::fs::{FileSystem, Stream};
use std::sync::Arc;

const NOW: u64 = 1_700_000_000_000_000_000;

fn clone_of(w: &mut ContainerWriter, src: NodeId, parent: NodeId, name: &str) -> Result<NodeId> {
    w.operate(1026, NOW, |op| op.clone_file(src, parent, name))
}

fn free_blocks(w: &mut ContainerWriter) -> u64 {
    w.operate(1026, NOW, |op| Ok(op.io.free_blocks())).unwrap()
}

fn setup() -> (Arc<Sparse>, ContainerWriter, NodeId, NodeId) {
    let t = crate::write::fs::tests::fixture();
    let mut w = crate::write::fs::tests::open(&t);
    let d = mkdir(&mut w, NodeId(ROOT_ID), "d").unwrap();
    let a = put(&mut w, d, "a", &pattern(150_000, 3)).unwrap();
    w.commit(false).unwrap();
    (t, w, d, a)
}

fn phys(fs: &Arc<dyn FileSystem>, n: NodeId) -> Vec<(u64, u64)> {
    fs.extents(n, Stream::Data)
        .unwrap()
        .iter()
        .map(|e| (e.offset, e.len))
        .collect()
}

#[test]
fn a_clone_shares_the_blocks_and_reads_back() {
    let (t, mut w, d, a) = setup();
    let before = free_blocks(&mut w);
    let c = clone_of(&mut w, a, NodeId(ROOT_ID), "c").unwrap();
    // Not one data block taken (the records and tree nodes may).
    assert!(before - free_blocks(&mut w) < 8);
    w.commit(false).unwrap();
    checked(&t);
    let fs = reader_fs(&t);
    assert_eq!(read_all(&fs, c), pattern(150_000, 3));
    assert_eq!(read_all(&fs, a), pattern(150_000, 3));
    assert_eq!(phys(&fs, a), phys(&fs, c));
    assert_ne!(a, c);
    assert_eq!(fs.lookup(NodeId(ROOT_ID), "c").unwrap(), Some(c));
    assert_eq!(fs.lookup(d, "a").unwrap(), Some(a));
}

#[test]
fn removing_the_source_then_the_clone_frees_the_blocks_once() {
    for source_first in [true, false] {
        let (t, mut w, _d, a) = setup();
        let base = free_blocks(&mut w);
        let c = clone_of(&mut w, a, NodeId(ROOT_ID), "c").unwrap();
        w.commit(false).unwrap();
        let (first, second) = if source_first { (a, c) } else { (c, a) };
        w.operate(1026, NOW, |op| op.remove(first)).unwrap();
        w.commit(false).unwrap();
        checked(&t);
        let fs = reader_fs(&t);
        assert_eq!(read_all(&fs, second), pattern(150_000, 3));
        // Nothing is freed while one name still uses the data.
        assert!(free_blocks(&mut w) < base + 20, "no data block is freed");
        w.operate(1026, NOW, |op| op.remove(second)).unwrap();
        w.commit(false).unwrap();
        // The queue releases after two more transactions.
        for _ in 0..3 {
            w.commit(true).unwrap();
        }
        checked(&t);
        assert!(
            free_blocks(&mut w) > base + 30,
            "the data's blocks are free again"
        );
    }
}

#[test]
fn overwriting_either_side_leaves_the_other_alone() {
    for clone_side in [true, false] {
        let (t, mut w, _d, a) = setup();
        let c = clone_of(&mut w, a, NodeId(ROOT_ID), "c").unwrap();
        w.commit(false).unwrap();
        let target = if clone_side { c } else { a };
        let other = if clone_side { a } else { c };
        let new = pattern(40_000, 9);
        w.operate(1026, NOW, |op| {
            op.overwrite(
                target,
                &mut &new[..],
                new.len() as u64,
                &NewTimes::default(),
                &mut |_| ControlFlow::Continue(()),
            )
        })
        .unwrap();
        w.commit(false).unwrap();
        checked(&t);
        let fs = reader_fs(&t);
        assert_eq!(read_all(&fs, target), new);
        assert_eq!(read_all(&fs, other), pattern(150_000, 3));
    }
}

#[test]
fn a_chain_of_clones_and_a_partial_release_keep_every_count() {
    let (t, mut w, _d, a) = setup();
    let root = NodeId(ROOT_ID);
    let mut all = vec![a];
    for i in 0..6 {
        let c = clone_of(&mut w, *all.last().unwrap(), root, &format!("c{i}")).unwrap();
        all.push(c);
    }
    w.commit(false).unwrap();
    checked(&t);
    // Remove every other one.
    for n in all.iter().step_by(2) {
        w.operate(1026, NOW, |op| op.remove(*n)).unwrap();
    }
    w.commit(false).unwrap();
    checked(&t);
    let fs = reader_fs(&t);
    for n in all.iter().skip(1).step_by(2) {
        assert_eq!(read_all(&fs, *n), pattern(150_000, 3));
    }
}

#[test]
fn attributes_streams_holes_and_empty_files_are_cloned() {
    let (t, mut w, _d, a) = setup();
    let root = NodeId(ROOT_ID);
    let big = pattern(30_000, 5);
    w.operate(1026, NOW, |op| {
        op.write_xattr(a, "user.small", &mut &b"small"[..], 5, &mut |_| {
            ControlFlow::Continue(())
        })?;
        op.write_xattr(a, "user.big", &mut &big[..], big.len() as u64, &mut |_| {
            ControlFlow::Continue(())
        })
    })
    .unwrap();
    let e = put(&mut w, root, "empty", b"").unwrap();
    let bs = 4096u64;
    let holes = vec![bs..2 * bs, 5 * bs..7 * bs];
    let data: Vec<u8> = pattern((8 * bs) as usize, 7)
        .chunks(bs as usize)
        .enumerate()
        .filter(|(i, _)| ![1usize, 5, 6].contains(i))
        .flat_map(|(_, c)| c.to_vec())
        .collect();
    let sp = w
        .operate(1026, NOW, |op| {
            op.create_file_holes(
                root,
                "sparse",
                &mut &data[..],
                8 * bs,
                &holes,
                &NewTimes::default(),
                None,
                &mut |_| ControlFlow::Continue(()),
            )
        })
        .unwrap();
    w.commit(false).unwrap();
    let ca = clone_of(&mut w, a, root, "ca").unwrap();
    let ce = clone_of(&mut w, e, root, "ce").unwrap();
    let cs = clone_of(&mut w, sp, root, "cs").unwrap();
    w.commit(false).unwrap();
    checked(&t);
    let fs = reader_fs(&t);
    assert_eq!(read_all(&fs, ca), read_all(&fs, a));
    assert_eq!(read_all(&fs, cs), read_all(&fs, sp));
    assert!(read_all(&fs, ce).is_empty());
    assert_eq!(
        fs.read_xattr(ca, "user.big", 1 << 20).unwrap().unwrap(),
        big
    );
    assert_eq!(
        fs.read_xattr(ca, "user.small", 100).unwrap().unwrap(),
        b"small"
    );
    // Removing the original's stream attribute leaves the clone's.
    w.operate(1026, NOW, |op| op.remove_xattr(a, "user.big"))
        .unwrap();
    w.operate(1026, NOW, |op| op.remove(sp)).unwrap();
    w.commit(false).unwrap();
    checked(&t);
    let fs = reader_fs(&t);
    assert_eq!(
        fs.read_xattr(ca, "user.big", 1 << 20).unwrap().unwrap(),
        big
    );
    assert_eq!(read_all(&fs, cs).len() as u64, 8 * bs);
}

/// Every file-system record and the next object id.
type Dump = (Vec<(Vec<u8>, Vec<u8>)>, u64);

fn records(w: &mut ContainerWriter) -> Dump {
    w.operate(1026, NOW, |op| {
        let mut all = Vec::new();
        op.fs_scan(&[0; 8], &mut |r| {
            all.push((r.key.clone(), r.val.clone().unwrap_or_default()));
            Ok(ControlFlow::Continue(()))
        })?;
        Ok((all, op.sb_get(crate::write::fs::SB_NEXT_OBJ_ID)))
    })
    .unwrap()
}

#[test]
fn what_cannot_be_cloned_is_refused_and_nothing_changes() {
    let (t, mut w, d, a) = setup();
    let root = NodeId(ROOT_ID);
    let link = w
        .operate(1026, NOW, |op| {
            op.create_symlink(root, "l", "a", &NewTimes::default())
        })
        .unwrap();
    w.commit(false).unwrap();
    let before = records(&mut w);
    assert!(matches!(
        clone_of(&mut w, d, root, "x"),
        Err(Error::IsADirectory { .. })
    ));
    assert!(matches!(
        clone_of(&mut w, link, root, "x"),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        clone_of(&mut w, a, root, "d"),
        Err(Error::AlreadyExists { .. })
    ));
    assert!(clone_of(&mut w, a, root, "bad/name").is_err());
    assert!(matches!(
        clone_of(&mut w, a, a, "x"),
        Err(Error::NotADirectory { .. })
    ));
    assert!(clone_of(&mut w, NodeId(9_999_999), root, "x").is_err());
    assert!(records(&mut w) == before, "a refused clone changed records");
    w.commit(false).unwrap();
    checked(&t);
}

#[test]
fn the_flags_say_who_was_cloned() {
    let (_t, mut w, _d, a) = setup();
    let c = clone_of(&mut w, a, NodeId(ROOT_ID), "c").unwrap();
    w.operate(1026, NOW, |op| {
        let s = op.need_inode(a.0)?;
        let n = op.need_inode(c.0)?;
        assert_eq!(s.u64_at(I_FLAGS) & INODE_WAS_CLONED, 0);
        assert_ne!(s.u64_at(I_FLAGS) & INODE_WAS_EVER_CLONED, 0);
        assert_ne!(n.u64_at(I_FLAGS) & INODE_WAS_CLONED, 0);
        assert_ne!(n.u64_at(I_FLAGS) & INODE_WAS_EVER_CLONED, 0);
        assert_ne!(n.private_id(), s.private_id());
        assert_eq!(n.private_id(), c.0);
        assert_eq!(n.nchildren(), 1);
        assert_eq!(n.name().as_deref(), Some("c"));
        assert_eq!(n.dstream(), s.dstream());
        assert_eq!(n.u64_at(I_MOD), s.u64_at(I_MOD));
        Ok(())
    })
    .unwrap();
}

#[test]
fn an_extent_record_outside_the_container_is_refused() {
    // Damage: the extent record points past the end of the container.
    let (_t, mut w, _d, a) = setup();
    w.operate(1026, NOW, |op| {
        let own = op.need_inode(a.0)?.private_id();
        let k = extent_key(own, 0);
        let mut v = op.fs_get(&k)?.unwrap();
        v[8..16].copy_from_slice(&0x0fff_ffff_u64.to_le_bytes());
        op.fs_put(&k, &v, PutMode::Replace)
    })
    .unwrap();
    assert!(clone_of(&mut w, a, NodeId(ROOT_ID), "c").is_err());
}

/// Rule 5: a clone of a file with 4,096 file extent records, timed against
/// writing the same bytes again (a stream copy), on the in-memory 64 MiB
/// fixture. Run with `--ignored --nocapture`.
#[test]
#[ignore = "a timing: prints the numbers"]
fn timing_a_clone_against_a_copy() {
    let t = crate::write::fs::tests::fixture();
    let mut w = crate::write::fs::tests::open(&t);
    let root = NodeId(ROOT_ID);
    let bs = 4096u64;
    // 4,096 records: a data block, a hole, a data block, a hole, ...
    let blocks = 4096u64;
    let holes: Vec<std::ops::Range<u64>> = (0..blocks / 2)
        .map(|i| (2 * i + 1) * bs..(2 * i + 2) * bs)
        .collect();
    let data: Vec<u8> = pattern((blocks / 2 * bs) as usize, 1);
    let sp = w
        .operate(1026, NOW, |op| {
            op.create_file_holes(
                root,
                "frag",
                &mut &data[..],
                blocks * bs,
                &holes,
                &NewTimes::default(),
                None,
                &mut |_| ControlFlow::Continue(()),
            )
        })
        .unwrap();
    w.commit(false).unwrap();
    let t0 = std::time::Instant::now();
    let c = clone_of(&mut w, sp, root, "clone").unwrap();
    w.commit(false).unwrap();
    let clone_time = t0.elapsed();
    let t1 = std::time::Instant::now();
    let copy = w
        .operate(1026, NOW, |op| {
            op.create_file_holes(
                root,
                "copy",
                &mut &data[..],
                blocks * bs,
                &holes,
                &NewTimes::default(),
                None,
                &mut |_| ControlFlow::Continue(()),
            )
        })
        .unwrap();
    w.commit(false).unwrap();
    let copy_time = t1.elapsed();
    println!(
        "clone of 4096 extent records ({} KiB of data): {clone_time:?}; a copy of the same bytes: {copy_time:?}",
        data.len() / 1024
    );
    // A dense big file for the other end.
    let big = pattern(32 << 20, 2);
    let b = put(&mut w, root, "big", &big).unwrap();
    w.commit(false).unwrap();
    let t2 = std::time::Instant::now();
    let bc = clone_of(&mut w, b, root, "bigclone").unwrap();
    w.commit(false).unwrap();
    let big_clone = t2.elapsed();
    println!("clone of a dense 32 MiB file: {big_clone:?}");
    checked(&t);
    let fs = reader_fs(&t);
    assert_eq!(read_all(&fs, c), read_all(&fs, sp));
    assert_eq!(read_all(&fs, copy).len(), read_all(&fs, sp).len());
    assert_eq!(read_all(&fs, bc), big);
}

#[test]
fn an_extent_without_a_record_on_a_volume_without_snapshots_is_damage() {
    // The pointer lands on free blocks inside the container; there is no
    // snapshot that could hold them, so neither a clone nor a removal may
    // invent a record for them.
    let (t, mut w, _d, a) = setup();
    w.operate(1026, NOW, |op| {
        let own = op.need_inode(a.0)?.private_id();
        let k = extent_key(own, 0);
        let mut v = op.fs_get(&k)?.unwrap();
        v[8..16].copy_from_slice(&12_000u64.to_le_bytes());
        op.fs_put(&k, &v, PutMode::Replace)
    })
    .unwrap();
    assert!(clone_of(&mut w, a, NodeId(ROOT_ID), "c").is_err());
    assert!(w.operate(1026, NOW, |op| op.remove(a)).is_err());
    w.abort().unwrap();
    checked(&t);
}

/// The tests above, again on the encrypted volume.
#[test]
fn on_an_encrypted_volume() {
    crate::write::fs::tests::on_encrypted(&[
        a_clone_shares_the_blocks_and_reads_back,
        removing_the_source_then_the_clone_frees_the_blocks_once,
        overwriting_either_side_leaves_the_other_alone,
        a_chain_of_clones_and_a_partial_release_keep_every_count,
        attributes_streams_holes_and_empty_files_are_cloned,
        what_cannot_be_cloned_is_refused_and_nothing_changes,
        the_flags_say_who_was_cloned,
    ]);
}
