// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Snapshots kept (design §7.3): what the writer must not free.
#![allow(clippy::print_stdout, clippy::single_range_in_vec_init)]

use super::*;
use crate::write::fs::ROOT_ID;
use crate::write::fs::tests::{checked, mkdir, pattern, put, read_all, reader_fs};
use crate::write::testkit::Sparse;
use crate::write::tx::ContainerWriter;
use atlas_fs_core::fs::NodeId;

const NOW: u64 = 1_700_000_000_000_000_000;

/// A volume with a folder and two files, then a snapshot of that state.
fn with_snapshot() -> (Arc<Sparse>, ContainerWriter, Vec<NodeId>, u64) {
    let t = Sparse::fixture();
    let mut w = ContainerWriter::open(t.clone()).unwrap();
    let root = NodeId(ROOT_ID);
    let d = mkdir(&mut w, root, "d").unwrap();
    let a = put(&mut w, root, "a", &pattern(150_000, 3)).unwrap();
    let b = put(&mut w, d, "b", &pattern(20_000, 4)).unwrap();
    w.commit(false).unwrap();
    let xid = w
        .operate(1026, NOW, |op| op.take_snapshot("snap1"))
        .unwrap();
    w.commit(false).unwrap();
    (t, w, vec![d, a, b], xid)
}

#[test]
fn a_snapshot_is_listed_and_reads_back() {
    let (t, _w, ids, xid) = with_snapshot();
    let fs = reader_fs(&t);
    let snaps = fs.snapshots().unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].name, "snap1");
    assert_eq!(snaps[0].id, xid);
    let s = fs.open_snapshot(xid).unwrap();
    assert_eq!(read_all(&s, ids[1]), pattern(150_000, 3));
    assert_eq!(read_all(&fs, ids[1]), pattern(150_000, 3));
}

#[test]
#[ignore = "needs apfsck in WSL"]
fn real_a_snapshot_passes_apfsck() {
    let (t, _w, _ids, _xid) = with_snapshot();
    let out = t.apfsck_in_wsl("a6-snapshot.img");
    assert_eq!(out, "", "apfsck on a synthesized snapshot");
}

fn overwrite(w: &mut ContainerWriter, n: NodeId, data: &[u8]) {
    w.operate(1026, NOW, |op| {
        op.overwrite(
            n,
            &mut &data[..],
            data.len() as u64,
            &atlas_fs_core::fs::NewTimes::default(),
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
    })
    .unwrap();
}

#[test]
fn our_checker_walks_a_snapshot() {
    let (t, _w, _ids, _xid) = with_snapshot();
    checked(&t);
}

#[test]
fn nothing_a_snapshot_reaches_is_freed() {
    let (t, mut w, ids, xid) = with_snapshot();
    let root = NodeId(ROOT_ID);
    let (d, a, b) = (ids[0], ids[1], ids[2]);
    // Remove and replace what the snapshot holds, add enough to split
    // file-system tree nodes, and commit enough times for every queue to release.
    w.operate(1026, NOW, |op| op.remove(a)).unwrap();
    overwrite(&mut w, b, &pattern(9_000, 8));
    for i in 0..120 {
        put(&mut w, d, &format!("new{i:03}"), &pattern(2_000 + i, 5)).unwrap();
        if i % 20 == 19 {
            w.commit(false).unwrap();
            checked(&t);
        }
    }
    put(&mut w, root, "after", &pattern(70_000, 6)).unwrap();
    w.commit(false).unwrap();
    for _ in 0..4 {
        w.commit(true).unwrap();
    }
    checked(&t);
    // The snapshot still reads what it held, the present what it holds.
    let fs = reader_fs(&t);
    let s = fs.open_snapshot(xid).unwrap();
    assert_eq!(read_all(&s, a), pattern(150_000, 3));
    assert_eq!(read_all(&s, b), pattern(20_000, 4));
    assert!(s.lookup(root, "after").unwrap().is_none());
    assert!(fs.lookup(root, "a").unwrap().is_none());
    assert_eq!(read_all(&fs, b), pattern(9_000, 8));
}

#[test]
fn a_file_born_before_the_snapshot_is_cloned_and_removed_in_either_order() {
    for clone_first in [true, false] {
        let (t, mut w, ids, xid) = with_snapshot();
        let root = NodeId(ROOT_ID);
        let old = ids[1];
        // Its blocks have no NEW record in the live tree: the clone is an
        // UPDATE record (+1), the removals UPDATE records again.
        let c = w
            .operate(1026, NOW, |op| op.clone_file(old, root, "c"))
            .unwrap();
        let fresh = put(&mut w, root, "fresh", &pattern(60_000, 2)).unwrap();
        let fc = w
            .operate(1026, NOW, |op| op.clone_file(fresh, root, "fc"))
            .unwrap();
        w.commit(false).unwrap();
        checked(&t);
        let order = if clone_first { [c, old] } else { [old, c] };
        for n in order {
            w.operate(1026, NOW, |op| op.remove(n)).unwrap();
            w.commit(false).unwrap();
            checked(&t);
        }
        w.operate(1026, NOW, |op| op.remove(fc)).unwrap();
        w.operate(1026, NOW, |op| op.remove(fresh)).unwrap();
        for _ in 0..4 {
            w.commit(true).unwrap();
        }
        checked(&t);
        let fs = reader_fs(&t);
        assert_eq!(
            read_all(&fs.open_snapshot(xid).unwrap(), old),
            pattern(150_000, 3)
        );
    }
}

#[test]
fn a_second_snapshot_keeps_the_first() {
    let (t, mut w, ids, xid1) = with_snapshot();
    let root = NodeId(ROOT_ID);
    let fresh = put(&mut w, root, "fresh", &pattern(50_000, 2)).unwrap();
    overwrite(&mut w, ids[2], &pattern(7_000, 1));
    w.commit(false).unwrap();
    let xid2 = w
        .operate(1026, NOW, |op| op.take_snapshot("snap2"))
        .unwrap();
    w.commit(false).unwrap();
    checked(&t);
    w.operate(1026, NOW, |op| op.remove(fresh)).unwrap();
    w.operate(1026, NOW, |op| op.remove(ids[1])).unwrap();
    w.commit(false).unwrap();
    for _ in 0..4 {
        w.commit(true).unwrap();
    }
    checked(&t);
    let fs = reader_fs(&t);
    assert_eq!(fs.snapshots().unwrap().len(), 2);
    let s1 = fs.open_snapshot(xid1).unwrap();
    let s2 = fs.open_snapshot(xid2).unwrap();
    assert_eq!(read_all(&s1, ids[2]), pattern(20_000, 4));
    assert_eq!(read_all(&s2, ids[2]), pattern(7_000, 1));
    assert_eq!(read_all(&s2, fresh), pattern(50_000, 2));
    assert!(s1.lookup(root, "fresh").unwrap().is_none());
    assert_eq!(read_all(&s2, ids[1]), pattern(150_000, 3));
}

/// The scenario every outside check runs: snapshot, then remove what it
/// holds, replace, add (so file-system tree nodes split), commit until the
/// queues release, then a second snapshot and more changes.
fn scenario() -> Arc<Sparse> {
    let (t, mut w, ids, _xid) = with_snapshot();
    let root = NodeId(ROOT_ID);
    w.operate(1026, NOW, |op| op.remove(ids[1])).unwrap();
    overwrite(&mut w, ids[2], &pattern(9_000, 8));
    for i in 0..60 {
        put(
            &mut w,
            ids[0],
            &format!("new{i:03}"),
            &pattern(2_000 + i, 5),
        )
        .unwrap();
    }
    let fresh = put(&mut w, root, "fresh", &pattern(70_000, 6)).unwrap();
    w.operate(1026, NOW, |op| op.clone_file(fresh, root, "fresh-clone"))
        .unwrap();
    w.commit(false).unwrap();
    w.operate(1026, NOW, |op| op.take_snapshot("snap2"))
        .unwrap();
    w.commit(false).unwrap();
    w.operate(1026, NOW, |op| op.remove(fresh)).unwrap();
    for _ in 0..4 {
        w.commit(true).unwrap();
    }
    t
}

#[test]
fn the_scenario_is_clean() {
    checked(&scenario());
}

/// Sensitivity: with the rule turned round (free what no live record covers)
/// both checkers must notice. Our checker is run here; `apfsck` below.
#[test]
fn our_checker_notices_blocks_freed_under_a_snapshot() {
    crate::write::files::FREE_UNCOVERED.with(|f| f.set(true));
    let t = scenario();
    crate::write::files::FREE_UNCOVERED.with(|f| f.set(false));
    let r = crate::check::check(t).unwrap();
    assert!(!r.is_clean(), "the checker missed freed snapshot blocks");
}

#[test]
#[ignore = "needs apfsck in WSL"]
fn real_the_scenario_passes_apfsck_and_a_broken_one_does_not() {
    let t = scenario();
    assert_eq!(t.apfsck_in_wsl("a6-scenario.img"), "", "the scenario");
    crate::write::files::FREE_UNCOVERED.with(|f| f.set(true));
    let broken = scenario();
    crate::write::files::FREE_UNCOVERED.with(|f| f.set(false));
    let out = broken.apfsck_in_wsl("a6-scenario-broken.img");
    println!("apfsck on the broken scenario says: {out:?}");
    assert_ne!(out, "", "apfsck is blind to blocks freed under a snapshot");
}

/// The clone and removal orders of a file born before a snapshot, under `apfsck`.
#[test]
#[ignore = "needs apfsck in WSL"]
fn real_clones_of_pre_snapshot_data_pass_apfsck() {
    for clone_first in [true, false] {
        let (t, mut w, ids, _xid) = with_snapshot();
        let root = NodeId(ROOT_ID);
        let c = w
            .operate(1026, NOW, |op| op.clone_file(ids[1], root, "c"))
            .unwrap();
        w.commit(false).unwrap();
        assert_eq!(t.apfsck_in_wsl("a6-preclone-1.img"), "", "after the clone");
        let order = if clone_first {
            [c, ids[1]]
        } else {
            [ids[1], c]
        };
        for (i, n) in order.into_iter().enumerate() {
            w.operate(1026, NOW, |op| op.remove(n)).unwrap();
            w.commit(false).unwrap();
            let out = t.apfsck_in_wsl(&format!("a6-preclone-{}.img", i + 2));
            assert_eq!(out, "", "after removal {i} (clone first: {clone_first})");
        }
        for _ in 0..4 {
            w.commit(true).unwrap();
        }
        assert_eq!(t.apfsck_in_wsl("a6-preclone-9.img"), "", "after the queues");
    }
}

/// Which step makes `apfsck` say "bad reference count"? Prints each variant.
#[test]
#[ignore = "an experiment: needs apfsck in WSL"]
fn real_variants_of_the_scenario() {
    let root = NodeId(ROOT_ID);
    let run = |tag: &str, f: &dyn Fn(&mut ContainerWriter, &[NodeId])| {
        let (t, mut w, ids, _x) = with_snapshot();
        f(&mut w, &ids);
        for _ in 0..4 {
            w.commit(true).unwrap();
        }
        println!("{tag}: {:?}", t.apfsck_in_wsl(&format!("a6-var-{tag}.img")));
    };
    run("remove", &|w, ids| {
        w.operate(1026, NOW, |op| op.remove(ids[1])).unwrap();
    });
    run("overwrite", &|w, ids| {
        overwrite(w, ids[2], &pattern(9_000, 8))
    });
    run("creates", &|w, ids| {
        for i in 0..60 {
            put(w, ids[0], &format!("new{i:03}"), &pattern(2_000 + i, 5)).unwrap();
        }
    });
    run("clone-after", &|w, _| {
        let f = put(w, root, "f", &pattern(70_000, 6)).unwrap();
        w.operate(1026, NOW, |op| op.clone_file(f, root, "fc"))
            .unwrap();
        w.operate(1026, NOW, |op| op.remove(f)).unwrap();
    });
    run("snap2-after-new", &|w, _| {
        put(w, root, "f", &pattern(70_000, 6)).unwrap();
        w.commit(false).unwrap();
        w.operate(1026, NOW, |op| op.take_snapshot("snap2"))
            .unwrap();
        w.commit(false).unwrap();
    });
    run("snap2-then-remove-new", &|w, _| {
        let f = put(w, root, "f", &pattern(70_000, 6)).unwrap();
        w.commit(false).unwrap();
        w.operate(1026, NOW, |op| op.take_snapshot("snap2"))
            .unwrap();
        w.commit(false).unwrap();
        w.operate(1026, NOW, |op| op.remove(f)).unwrap();
    });
    run("clone-snap2-remove", &|w, _| {
        let f = put(w, root, "f", &pattern(70_000, 6)).unwrap();
        w.operate(1026, NOW, |op| op.clone_file(f, root, "fc"))
            .unwrap();
        w.commit(false).unwrap();
        w.operate(1026, NOW, |op| op.take_snapshot("snap2"))
            .unwrap();
        w.commit(false).unwrap();
        w.operate(1026, NOW, |op| op.remove(f)).unwrap();
    });
}
