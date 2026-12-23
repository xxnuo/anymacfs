// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sparse files: the plan, the records, and files with holes through the
//! public path and on `apfsck`.

#![allow(clippy::single_range_in_vec_init, clippy::useless_vec)]

use super::*;
use atlas_fs_core::fs::{FileSystem, NewFile, Stream};

const BS: u64 = 4096;
const NOW: u64 = 1_700_000_000_000_000_000;

fn go() -> impl FnMut(u64) -> ControlFlow<()> {
    |_| ControlFlow::Continue(())
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add((i >> 12) as u8)
                .wrapping_add(seed)
                | 1
        })
        .collect()
}

/// `full` with the holes zeroed, and the bytes outside them (what the data
/// reader of a file with holes yields).
fn with_holes(len: usize, holes: &[Range<u64>], seed: u8) -> (Vec<u8>, Vec<u8>) {
    let mut full = pattern(len, seed);
    let mut stripped = Vec::new();
    let mut at = 0usize;
    for h in holes {
        stripped.extend_from_slice(&full[at..h.start as usize]);
        full[h.start as usize..h.end as usize].fill(0);
        at = h.end as usize;
    }
    stripped.extend_from_slice(&full[at..]);
    (full, stripped)
}

#[test]
fn the_plan_keeps_only_whole_blocks_as_holes() {
    let p = |len: u64, holes: &[Range<u64>]| plan(len, BS, holes).unwrap();
    // No holes: one run.
    assert_eq!(
        p(3 * BS, &[]),
        Plan {
            holes: vec![],
            runs: vec![(0, 3)],
            total: 3,
            data: 3
        }
    );
    // A hole of one whole block in the middle.
    assert_eq!(
        p(3 * BS, &[BS..2 * BS]),
        Plan {
            holes: vec![(1, 2)],
            runs: vec![(0, 1), (2, 1)],
            total: 3,
            data: 2
        }
    );
    // A hole that is not block aligned keeps both edge blocks as data.
    assert_eq!(
        p(4 * BS, &[100..3 * BS + 50]),
        Plan {
            holes: vec![(1, 3)],
            runs: vec![(0, 1), (3, 1)],
            total: 4,
            data: 2
        }
    );
    // A hole inside one block is no hole block.
    assert_eq!(p(2 * BS, &[10..20]).holes, vec![]);
    // The last block is short: a hole that reaches the end covers it.
    assert_eq!(
        p(2 * BS + 5, &[BS..2 * BS + 5]),
        Plan {
            holes: vec![(1, 3)],
            runs: vec![(0, 1)],
            total: 3,
            data: 1
        }
    );
    // ... a hole that stops short of the end does not.
    assert_eq!(p(2 * BS + 5, &[BS..2 * BS]).holes, vec![(1, 2)]);
    assert_eq!(p(2 * BS + 5, &[BS..2 * BS + 4]).holes, vec![(1, 2)]);
    // Two holes that meet in a block cover it together.
    assert_eq!(
        p(3 * BS, &[0..BS + 100, BS + 100..2 * BS]).holes,
        vec![(0, 2)]
    );
    // Everything a hole.
    assert_eq!(
        p(5 * BS, &[0..5 * BS]),
        Plan {
            holes: vec![(0, 5)],
            runs: vec![],
            total: 5,
            data: 0
        }
    );
    // Empty file, empty ranges.
    assert_eq!(p(0, &[]).total, 0);
    assert_eq!(p(BS, &[5..5]).holes, vec![]);
}

#[test]
fn hostile_hole_lists_are_refused() {
    for holes in [
        vec![10..5000],         // past the end of a 4096-byte file
        vec![0..100, 50..200],  // overlap
        vec![200..300, 0..100], // not sorted
        vec![0..u64::MAX],      // absurd
    ] {
        assert!(plan(BS, BS, &holes).is_err(), "{holes:?}");
    }
}

#[test]
fn records_follow_the_plan_over_the_extents_taken() {
    let ex = |a: u64, c: u64| Extent { paddr: a, count: c };
    // Data, hole, data over one extent: the extent is split around the hole.
    let p = plan(5 * BS, BS, &[2 * BS..3 * BS]).unwrap();
    assert_eq!(
        file_records(&p, &[ex(100, 4)], BS),
        vec![(0, 2 * BS, 100), (2 * BS, BS, 0), (3 * BS, 2 * BS, 102)]
    );
    // Two extents: a run continues across them.
    assert_eq!(
        file_records(&p, &[ex(100, 1), ex(500, 3)], BS),
        vec![
            (0, BS, 100),
            (BS, BS, 500),
            (2 * BS, BS, 0),
            (3 * BS, 2 * BS, 501)
        ]
    );
    // ... and stays one record when the extents are adjacent.
    assert_eq!(
        file_records(&p, &[ex(100, 2), ex(102, 2)], BS),
        vec![(0, 2 * BS, 100), (2 * BS, BS, 0), (3 * BS, 2 * BS, 102)]
    );
    // Leading and trailing holes are records too.
    let p = plan(4 * BS, BS, &[0..BS, 3 * BS..4 * BS]).unwrap();
    assert_eq!(
        file_records(&p, &[ex(9, 2)], BS),
        vec![(0, BS, 0), (BS, 2 * BS, 9), (3 * BS, BS, 0)]
    );
    // Only holes: no extents taken.
    let p = plan(2 * BS, BS, &[0..2 * BS]).unwrap();
    assert_eq!(file_records(&p, &[], BS), vec![(0, 2 * BS, 0)]);
}

fn sparse_file(
    wr: &dyn atlas_fs_core::fs::FileSystemWrite,
    parent: NodeId,
    name: &str,
    len: usize,
    holes: &[Range<u64>],
    seed: u8,
) -> (NodeId, Vec<u8>) {
    let (full, stripped) = with_holes(len, holes, seed);
    let spec = NewFile {
        len: len as u64,
        times: NewTimes::default(),
        attributes: None,
        holes: holes.to_vec(),
        compress: None,
        ..NewFile::default()
    };
    let id = wr
        .create_file_with(parent, name, &mut &stripped[..], &spec, &mut go())
        .unwrap();
    (id, full)
}

fn bytes(fs: &dyn FileSystem, node: NodeId) -> Vec<u8> {
    let src = fs.open(node, Stream::Data).unwrap();
    let mut buf = vec![0u8; src.len() as usize];
    src.read_at(0, &mut buf).unwrap();
    buf
}

/// The layouts of the tests: (length, holes).
fn layouts() -> Vec<(usize, Vec<Range<u64>>)> {
    let b = BS;
    vec![
        (10 * 4096, vec![(2 * b)..(5 * b)]),
        (10 * 4096, vec![0..(2 * b)]),
        (10 * 4096, vec![(8 * b)..(10 * b)]),
        (10 * 4096 + 77, vec![(8 * b)..(10 * b + 77)]),
        (10 * 4096 + 77, vec![(8 * b + 5)..(10 * b + 77)]),
        (10 * 4096, vec![100..(3 * b + 50), (6 * b)..(7 * b)]),
        (6 * 4096, vec![0..(6 * b)]),
        (3 * 4096 + 9, vec![0..(3 * b + 9)]),
        (3 * 4096, vec![10..20]),
        (100 * 4096, vec![b..(99 * b)]),
        (4 * 4096, vec![]),
    ]
}

#[test]
fn files_with_holes_read_back_and_the_checker_is_clean() {
    let t = crate::write::fs::tests::fixture();
    let w = crate::write::fs::tests::mount_unlocked(&t);
    let v = w.volume(0).unwrap();
    let wr = v.writer().unwrap();
    let mut made = Vec::new();
    for (i, (len, holes)) in layouts().into_iter().enumerate() {
        let (id, full) = sparse_file(wr, v.root(), &format!("s{i}"), len, &holes, i as u8);
        assert_eq!(bytes(&*v, id), full, "layout {i}: {len} {holes:?}");
        made.push((id, full));
    }
    w.commit().unwrap();
    let r = w.check().unwrap();
    assert!(r.is_clean(), "{:?}", r.errors);
    // A new mount reads the same bytes.
    drop(w);
    let w2 = crate::write::fs::tests::mount_unlocked(&t);
    let v2 = w2.volume(0).unwrap();
    for (id, full) in &made {
        assert_eq!(&bytes(&*v2, *id), full);
    }
    let big = made.iter().position(|m| m.1.len() == 100 * 4096).unwrap();
    assert_eq!(v2.metadata(made[big].0).unwrap().size, Some(100 * 4096));
}

#[test]
fn a_hole_costs_no_blocks_and_removing_the_file_gives_the_data_back() {
    let t = crate::write::fs::tests::fixture();
    let mut w = crate::write::fs::tests::open(&t);
    let free0 = w.free_blocks();
    let len = 1000 * BS as usize;
    let holes = [BS..999 * BS];
    let (full, stripped) = with_holes(len, &holes, 3);
    let id = w
        .operate(1026, NOW, |op| {
            op.create_file_holes(
                NodeId(2),
                "sparse",
                &mut &stripped[..],
                len as u64,
                &holes,
                &NewTimes::default(),
                None,
                &mut go(),
            )
        })
        .unwrap();
    w.commit(false).unwrap();
    // Two blocks of data (and a few for the records), not a thousand.
    let used = free0 - w.free_blocks();
    assert!((2..40).contains(&used), "{used} blocks used");
    let r = crate::write::fs::tests::report(&t);
    assert!(r.is_clean(), "{:?}", r.errors);
    let v = crate::write::fs::tests::reader_fs(&t);
    assert_eq!(bytes(&*v, id), full);
    w.operate(1026, NOW, |op| op.remove(id)).unwrap();
    w.commit(false).unwrap();
    w.commit(true).unwrap();
    w.commit(true).unwrap();
    assert_eq!(w.free_blocks(), free0);
    let r = crate::write::fs::tests::report(&t);
    assert!(r.is_clean(), "{:?}", r.errors);
}

#[test]
fn a_failed_or_cancelled_create_leaves_nothing_behind() {
    let t = crate::write::fs::tests::fixture();
    let mut w = crate::write::fs::tests::open(&t);
    let len = 20 * BS as usize;
    let holes = [3 * BS..9 * BS];
    let (_, stripped) = with_holes(len, &holes, 1);
    let free0 = w.free_blocks();
    let mut attempt =
        |data: &[u8], holes: &[Range<u64>], progress: &mut dyn FnMut(u64) -> ControlFlow<()>| {
            w.operate(1026, NOW, |op| {
                op.create_file_holes(
                    NodeId(2),
                    "x",
                    &mut &data[..],
                    len as u64,
                    holes,
                    &NewTimes::default(),
                    None,
                    progress,
                )
            })
        };
    // The reader runs dry (the caller passed fewer bytes than the holes leave).
    let e = attempt(&stripped[..stripped.len() - 1], &holes, &mut go());
    assert!(matches!(e, Err(Error::Io { .. })), "{e:?}");
    // The caller passed the whole file, holes included: the file is then too
    // short at the end, which is the same failure.
    let e = attempt(&pattern(len, 1)[..stripped.len() - 5], &holes, &mut go());
    assert!(e.is_err());
    // Holes that are not inside the file.
    let e = attempt(&stripped, &[0..len as u64 + 1], &mut go());
    assert!(matches!(e, Err(Error::Unsupported(_))), "{e:?}");
    // Cancelled.
    let e = attempt(&stripped, &holes, &mut |_| ControlFlow::Break(()));
    assert!(matches!(e, Err(Error::Cancelled)), "{e:?}");
    // A name that exists.
    w.commit(false).unwrap();
    assert_eq!(w.free_blocks(), free0);
    let r = crate::write::fs::tests::report(&t);
    assert!(r.is_clean(), "{:?}", r.errors);
}

#[test]
fn overwriting_a_sparse_file_drops_its_sparse_marks() {
    let t = crate::write::fs::tests::fixture();
    let w = crate::write::fs::tests::mount_unlocked(&t);
    let v = w.volume(0).unwrap();
    let wr = v.writer().unwrap();
    let (id, _) = sparse_file(wr, v.root(), "s", 10 * 4096, &[BS..8 * BS], 2);
    w.commit().unwrap();
    let new = pattern(30_000, 7);
    wr.overwrite(
        id,
        &mut &new[..],
        new.len() as u64,
        &NewTimes::default(),
        &mut go(),
    )
    .unwrap();
    assert_eq!(bytes(&*v, id), new);
    w.commit().unwrap();
    let r = w.check().unwrap();
    assert!(r.is_clean(), "{:?}", r.errors);
}

#[test]
fn a_sparse_file_can_be_renamed_and_takes_attributes() {
    let t = crate::write::fs::tests::fixture();
    let w = crate::write::fs::tests::mount_unlocked(&t);
    let v = w.volume(0).unwrap();
    let wr = v.writer().unwrap();
    let (id, full) = sparse_file(wr, v.root(), "s", 10 * 4096, &[BS..8 * BS], 2);
    wr.rename(id, v.root(), "renamed").unwrap();
    wr.write_xattr(id, "user.x", &mut &b"v"[..], 1, &mut go())
        .unwrap();
    assert_eq!(bytes(&*v, id), full);
    w.commit().unwrap();
    let r = w.check().unwrap();
    assert!(r.is_clean(), "{:?}", r.errors);
}

#[test]
#[ignore = "needs apfsck in WSL"]
fn real_sparse_files() {
    let t = crate::write::fs::tests::fixture();
    let w = crate::write::fs::tests::mount_unlocked(&t);
    let v = w.volume(0).unwrap();
    let wr = v.writer().unwrap();
    for (i, (len, holes)) in layouts().into_iter().enumerate() {
        sparse_file(wr, v.root(), &format!("s{i}"), len, &holes, i as u8);
    }
    w.close().unwrap();
    assert_eq!(t.apfsck_in_wsl("a5-sparse-1.img"), "", "after the creates");
    let w2 = crate::write::fs::tests::mount_unlocked(&t);
    let v2 = w2.volume(0).unwrap();
    let wr2 = v2.writer().unwrap();
    let (id, _) = sparse_file(wr2, v2.root(), "again", 12 * 4096, &[BS..5 * BS], 9);
    let new = pattern(20_000, 1);
    let first = v2.lookup(v2.root(), "s0").unwrap().unwrap();
    wr2.overwrite(
        first,
        &mut &new[..],
        new.len() as u64,
        &NewTimes::default(),
        &mut go(),
    )
    .unwrap();
    wr2.remove(id).unwrap();
    w2.close().unwrap();
    assert_eq!(
        t.apfsck_in_wsl("a5-sparse-2.img"),
        "",
        "after overwrite and remove"
    );
}

/// The tests above, again on the encrypted volume.
#[test]
fn on_an_encrypted_volume() {
    crate::write::fs::tests::on_encrypted(&[
        files_with_holes_read_back_and_the_checker_is_clean,
        a_hole_costs_no_blocks_and_removing_the_file_gives_the_data_back,
        a_failed_or_cancelled_create_leaves_nothing_behind,
        overwriting_a_sparse_file_drops_its_sparse_marks,
        a_sparse_file_can_be_renamed_and_takes_attributes,
    ]);
}
