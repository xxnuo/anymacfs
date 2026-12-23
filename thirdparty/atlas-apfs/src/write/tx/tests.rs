// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The container writer on the `mkapfs` fixture: empty and volume-changing
//! transactions, ring wrap, crash cuts and the refusals of design §3.

use std::sync::Arc;

use super::*;
use crate::write::testkit::{BS, Event, Sparse};
use atlas_fs_core::fs::VolumeState;

fn open(t: &Arc<Sparse>) -> Result<ContainerWriter> {
    ContainerWriter::open(t.clone())
}

/// The reader's view: the xid it mounts and whether every volume opens.
fn reader(t: &Arc<Sparse>) -> Result<u64> {
    let c = Container::open(t.clone())?;
    let vols = crate::mount(t.clone())?;
    assert!(
        vols.iter()
            .all(|v| matches!(v.state, VolumeState::Ready(_))),
        "volume does not open"
    );
    Ok(c.xid())
}

fn touch(w: &mut ContainerWriter, oid: u64, stamp: u64) {
    w.edit_volume_superblock(oid, |sb| {
        sb[256..264].copy_from_slice(&stamp.to_le_bytes());
    })
    .unwrap();
}

#[test]
fn opens_the_fixture() {
    let t = Sparse::fixture();
    let w = open(&t).unwrap();
    assert_eq!(w.xid(), 1);
    assert_eq!(w.fs_oids(), vec![1026]);
    assert!(w.checkpoints().1.is_none());
    assert_eq!(w.ephemeral_entries().len(), 4);
}

#[test]
fn empty_commits_wrap_both_rings() {
    let t = Sparse::fixture();
    let mut w = open(&t).unwrap();
    let free = w.free_blocks();
    // The descriptor ring is 8 blocks at 2 per checkpoint, the data ring 160
    // at 4: 45 commits wrap both.
    for i in 2..=46u64 {
        assert_eq!(w.commit(true).unwrap(), Some(i));
        assert_eq!(reader(&t).unwrap(), i, "commit {i}");
        let re = open(&t).unwrap();
        assert_eq!(re.xid(), i);
        assert_eq!(re.free_blocks(), w.free_blocks(), "commit {i}");
    }
    assert_eq!(w.free_blocks(), free);
    w.check_omap().unwrap();
}

#[test]
fn volume_changes_commit_and_release() {
    let t = Sparse::fixture();
    let mut w = open(&t).unwrap();
    let free = w.free_blocks();
    for i in 0..12u64 {
        touch(&mut w, 1026, 1000 + i);
        let xid = w.commit(false).unwrap().unwrap();
        assert_eq!(xid, i + 2);
        assert_eq!(reader(&t).unwrap(), xid);
        let re = open(&t).unwrap();
        assert_eq!(re.free_blocks(), w.free_blocks());
        // The reader sees the change.
        let mut re = re;
        let sb = re.volume_superblock(1026).unwrap();
        assert_eq!(
            u64::from_le_bytes(sb[256..264].try_into().unwrap()),
            1000 + i
        );
    }
    // Queued blocks have been released: the container holds as many free
    // blocks as at the start, less the few the last transactions still queue.
    assert!(
        free - w.free_blocks() <= 12,
        "{} blocks in use",
        free - w.free_blocks()
    );
    w.check_omap().unwrap();
}

#[test]
fn a_commit_with_nothing_changed_writes_nothing() {
    let t = Sparse::fixture();
    let mut w = open(&t).unwrap();
    t.clear_log();
    assert_eq!(w.commit(false).unwrap(), None);
    w.begin().unwrap();
    assert_eq!(w.commit(false).unwrap(), None);
    assert!(t.log().is_empty());
}

#[test]
fn every_crash_cut_mounts_the_old_or_the_new_state() {
    let base = Sparse::fixture();
    // Two earlier commits so the rings hold a fallback.
    let mut w = open(&base).unwrap();
    touch(&mut w, 1026, 5);
    w.commit(false).unwrap();
    touch(&mut w, 1026, 6);
    w.commit(false).unwrap();
    let before = base.snapshot();
    base.clear_log();
    touch(&mut w, 1026, 7);
    w.commit(false).unwrap();
    let log = base.log();
    let first_sb = log
        .iter()
        .position(|e| matches!(e, Event::Write { data, .. } if ObjHeader::read(data).is_some_and(|h| h.kind() == TYPE_NX_SUPERBLOCK && h.xid == 4)))
        .unwrap();
    let writes = log
        .iter()
        .filter(|e| matches!(e, Event::Write { .. }))
        .count();
    assert!(writes > 4, "{writes} writes");
    for cut in 0..=log.len() {
        let t = Sparse::replay(&before, &log[..cut]);
        let xid = reader(&t).unwrap();
        // The superblock in the ring is what makes the transaction durable.
        assert_eq!(xid, if cut > first_sb { 4 } else { 3 }, "cut {cut}");
        // The cut disk mounts writable and takes another commit.
        let mut w2 = open(&t).unwrap();
        assert_eq!(w2.xid(), xid);
        touch(&mut w2, 1026, 9);
        w2.commit(false).unwrap();
        assert_eq!(reader(&t).unwrap(), xid + 1);
        w2.check_omap().unwrap();
    }
    let _ = BS;
}

#[test]
fn a_failed_write_poisons_the_writer_and_the_disk_stays_mountable() {
    let t = Sparse::fixture();
    let mut w = open(&t).unwrap();
    touch(&mut w, 1026, 1);
    t.fail_after(3);
    assert!(w.commit(false).is_err());
    assert!(w.begin().is_err());
    assert_eq!(reader(&t).unwrap(), 1);
}

#[test]
fn refuses_what_design_section_3_says() {
    let t = Sparse::fixture();
    let reseal = |t: &Arc<Sparse>, blocks: &[u64], at: usize, v: &[u8]| {
        for &b in blocks {
            let mut d = t.block(b);
            d[at..at + v.len()].copy_from_slice(v);
            object::seal(&mut d);
            t.set_block(b, &d);
        }
    };
    let refused = |t: &Arc<Sparse>| matches!(open(t), Err(Error::ReadOnly { .. }));
    assert!(!refused(&t));
    // Unknown read-only-compatible feature.
    let a = t.snapshot();
    reseal(&a, &[0, 2], 56, &1u64.to_le_bytes());
    assert!(refused(&a));
    // A newer checkpoint that does not verify.
    let a = t.snapshot();
    let mut d = a.block(2);
    d[16..24].copy_from_slice(&9u64.to_le_bytes());
    a.set_block(3, &d);
    assert!(refused(&a));
    // A target shorter than the container.
    let short = Sparse::new(16000);
    for b in 0..16000 {
        short.set_block(b, &t.block(b));
    }
    assert!(refused(&short));
    // The reaper has work.
    let a = t.snapshot();
    let mut d = a.block(9);
    d[68..72].copy_from_slice(&1u32.to_le_bytes());
    object::seal(&mut d);
    a.set_block(9, &d);
    assert!(refused(&a));
}

/// The outside checker (WSL `apfsck`) on what the writer made. Run with
/// `cargo test --lib write::tx::tests::real -- --ignored --test-threads=1`.
mod real {
    use super::*;
    use crate::write::testkit::apfsck;
    use std::path::PathBuf;

    fn dir() -> PathBuf {
        let d = PathBuf::from(r"X:\disk-atlas-testing\y3-a");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn check(t: &Arc<Sparse>, name: &str) {
        let p = dir().join(format!("a3-{name}.img"));
        t.dump(&p).unwrap();
        let out = apfsck(&p);
        assert!(out.trim().is_empty(), "apfsck on {name}: {out}");
    }

    #[test]
    #[ignore = "needs WSL's apfsck (A3 measurements)"]
    fn apfsck_accepts_empty_and_volume_transactions() {
        let t = Sparse::fixture();
        check(&t, "base");
        let mut w = open(&t).unwrap();
        w.commit(true).unwrap();
        check(&t, "empty-1");
        for i in 0..5u64 {
            w.commit(true).unwrap();
            check(&t, &format!("empty-{}", i + 2));
        }
        for i in 0..14u64 {
            touch(&mut w, 1026, 77 + i);
            w.commit(false).unwrap();
            check(&t, &format!("vol-{}", i + 1));
        }
        for _ in 0..45 {
            w.commit(true).unwrap();
        }
        check(&t, "long");
    }
}

#[test]
#[ignore = "measurement: does apfsck care that block 0 is stale (A3)"]
#[allow(clippy::print_stderr)]
fn measure_stale_block_zero() {
    use crate::write::testkit::apfsck;
    let t = Sparse::fixture();
    let b0 = t.block(0);
    let mut w = open(&t).unwrap();
    touch(&mut w, 1026, 5);
    w.commit(false).unwrap();
    t.set_block(0, &b0);
    let p = std::path::PathBuf::from(r"X:\disk-atlas-testing\y3-a\a3-stale0.img");
    t.dump(&p).unwrap();
    eprintln!(
        "apfsck with block 0 at xid 1, newest 2: [{}]",
        apfsck(&p).trim()
    );
    eprintln!("reader xid: {:?}", reader(&t));
}

mod real_cuts {
    use super::*;
    use crate::write::testkit::apfsck;

    /// Every crash cut of a volume transaction, and of an empty one, passes `apfsck`.
    #[test]
    #[ignore = "needs WSL's apfsck (A3 measurements)"]
    fn apfsck_accepts_every_crash_cut() {
        for (name, volume) in [("cutvol", true), ("cutempty", false)] {
            let base = Sparse::fixture();
            let mut w = open(&base).unwrap();
            for i in 0..5u64 {
                touch(&mut w, 1026, 5 + i);
                w.commit(false).unwrap();
            }
            let before = base.snapshot();
            base.clear_log();
            if volume {
                touch(&mut w, 1026, 99);
            }
            w.commit(true).unwrap();
            let log = base.log();
            for cut in 0..=log.len() {
                let t = Sparse::replay(&before, &log[..cut]);
                let p = std::path::PathBuf::from(format!(
                    r"X:\disk-atlas-testing\y3-a\a3-{name}-{cut}.img"
                ));
                t.dump(&p).unwrap();
                let out = apfsck(&p);
                assert!(out.trim().is_empty(), "apfsck on {name} cut {cut}: {out}");
            }
        }
    }
}

mod checker {
    use super::*;

    fn report(t: &Arc<Sparse>) -> crate::check::CheckReport {
        crate::check::check(t.clone()).unwrap()
    }

    #[test]
    fn the_fixture_and_every_commit_pass_our_checker() {
        let t = Sparse::fixture();
        let r = report(&t);
        assert!(r.is_clean(), "{:?}", r.errors);
        assert_eq!(r.checkpoints, 1);
        let mut w = open(&t).unwrap();
        for i in 0..14u64 {
            touch(&mut w, 1026, 40 + i);
            w.commit(false).unwrap();
            let r = report(&t);
            assert!(r.is_clean(), "commit {i}: {:?}", r.errors);
        }
        for i in 0..6 {
            w.commit(true).unwrap();
            let r = report(&t);
            assert!(r.is_clean(), "empty {i}: {:?}", r.errors);
        }
    }

    #[test]
    fn every_crash_cut_passes_our_checker() {
        let base = Sparse::fixture();
        let mut w = open(&base).unwrap();
        for i in 0..4u64 {
            touch(&mut w, 1026, i);
            w.commit(false).unwrap();
        }
        let before = base.snapshot();
        base.clear_log();
        touch(&mut w, 1026, 99);
        w.commit(false).unwrap();
        let log = base.log();
        for cut in 0..=log.len() {
            let t = Sparse::replay(&before, &log[..cut]);
            let r = report(&t);
            assert!(r.is_clean(), "cut {cut}: {:?}", r.errors);
        }
    }

    #[test]
    fn it_finds_what_is_wrong() {
        let t = Sparse::fixture();
        // A block marked used that nothing reaches, in chunk 0's bitmap.
        let a = t.snapshot();
        let bm = (0..300)
            .find(|&b| {
                let d = a.block(b);
                d[..176].contains(&0xFF)
                    && crate::object::fletcher64(&d) != le_u64(&d, 0).unwrap_or(0)
            })
            .unwrap();
        let mut d = a.block(bm);
        d[100] |= 1;
        a.set_block(bm, &d);
        let r = report(&a);
        assert!(!r.is_clean(), "{:?}", r.errors);
        // The container object map's node with its checksum broken.
        let a = t.snapshot();
        let omap = le_u64(&a.block(2), 160).unwrap();
        let tree = le_u64(&a.block(omap), 48).unwrap();
        let mut d = a.block(tree);
        d[100] ^= 0xFF;
        a.set_block(tree, &d);
        assert!(crate::check::check(a.clone()).map_or(true, |r| !r.is_clean()));
    }
}

mod real_big {
    use super::*;
    use atlas_fs_core::io::file::FileTarget;

    /// 1 GiB, 20 GiB (several chunk-info blocks) and case-insensitive `mkapfs`
    /// images copied sparse in WSL (`~/a1/a3-*.img`), written through the
    /// writer over the WSL share and checked by `apfsck` and our checker.
    #[test]
    #[ignore = "needs ~/a1/a3-{1G,big,cs}.img in WSL (A3 measurements)"]
    fn apfsck_accepts_big_containers() {
        for name in ["a3-cs", "a3-1G", "a3-big", "a3-huge", "a3-h8"] {
            let path = format!("//wsl.localhost/kali-linux/home/julian/a1/{name}.img");
            let target: Arc<dyn BlockTarget> =
                Arc::new(FileTarget::open(std::path::Path::new(&path)).unwrap());
            let mut w =
                ContainerWriter::open(target.clone()).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let cabs_before = w.sm.cab_addrs();
            if name == "a3-h8" {
                assert!(!cabs_before.is_empty(), "the 8 TiB image has no CABs");
            }
            let oid = w.fs_oids()[0];
            for i in 0..8u64 {
                touch(&mut w, oid, 500 + i);
                w.commit(false).unwrap();
            }
            for _ in 0..5 {
                w.commit(true).unwrap();
            }
            let r = crate::check::check(target.clone()).unwrap();
            assert!(r.is_clean(), "{name}: {:?}", r.errors);
            if name == "a3-h8" {
                // The CABs themselves were rewritten (new homes), not just kept.
                assert_ne!(w.sm.cab_addrs(), cabs_before, "no CAB was rewritten");
            }
            drop(w);
            drop(target);
            let out = std::process::Command::new("wsl")
                .args([
                    "-d",
                    "kali-linux",
                    "--",
                    "apfsck",
                    &format!("/home/julian/a1/{name}.img"),
                ])
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(text.trim().is_empty(), "apfsck on {name}: {text}");
        }
    }
}

/// A fixture whose only checkpoint wraps both rings: map block at descriptor
/// index 7 and superblock at index 0, objects at data indexes 158, 159, 0, 1.
fn wrapped_fixture() -> Arc<Sparse> {
    let t = Sparse::fixture();
    let map = t.block(1);
    let mut sb = t.block(2);
    let moves = [(9u64, 167u64), (10, 168), (11, 9), (12, 10)];
    let objs: Vec<_> = moves.iter().map(|&(from, _)| t.block(from)).collect();
    for ((_, to), data) in moves.iter().zip(&objs) {
        t.set_block(*to, data);
    }
    for b in [11, 12] {
        t.set_block(b, &vec![0u8; BS]);
    }
    // Objects 0 and 1 were at 9 and 10, now overwritten by objects 2 and 3.
    t.set_block(9, &objs[2]);
    t.set_block(10, &objs[3]);
    let mut m = map;
    m[8..16].copy_from_slice(&8u64.to_le_bytes());
    for (i, &(_, to)) in moves.iter().enumerate() {
        let at = 40 + i * 40 + 32;
        m[at..at + 8].copy_from_slice(&to.to_le_bytes());
    }
    object::seal(&mut m);
    t.set_block(8, &m);
    let put =
        |sb: &mut Vec<u8>, at: usize, v: u32| sb[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(&mut sb, 136, 7);
    put(&mut sb, 140, 2);
    put(&mut sb, 128, 1);
    put(&mut sb, 144, 158);
    put(&mut sb, 148, 4);
    put(&mut sb, 132, 2);
    object::seal(&mut sb);
    t.set_block(1, &sb);
    t.set_block(0, &sb);
    t.set_block(2, &vec![0u8; BS]);
    t
}

#[test]
fn a_checkpoint_that_wraps_both_rings_is_read_and_replaced() {
    let t = wrapped_fixture();
    assert_eq!(reader(&t).unwrap(), 1);
    let w = open(&t).unwrap();
    let (cp, _) = w.checkpoints();
    assert_eq!((cp.desc.index, cp.desc.len), (7, 2));
    assert_eq!((cp.data.index, cp.data.len), (158, 4));
    let mut w = w;
    touch(&mut w, 1026, 5);
    assert_eq!(w.commit(false).unwrap(), Some(2));
    assert_eq!(reader(&t).unwrap(), 2);
    for _ in 0..6 {
        w.commit(true).unwrap();
        assert!(crate::check::check(t.clone()).unwrap().is_clean());
    }
    assert_eq!(reader(&t).unwrap(), 8);
}

#[test]
#[ignore = "needs WSL's apfsck (A3 measurements)"]
fn apfsck_on_a_wrapped_checkpoint() {
    use crate::write::testkit::apfsck;
    let t = wrapped_fixture();
    let p = std::path::PathBuf::from(r"X:\disk-atlas-testing\y3-a\a3-wrapped-0.img");
    t.dump(&p).unwrap();
    let out = apfsck(&p);
    assert!(out.trim().is_empty(), "apfsck on the wrapped base: {out}");
    let mut w = open(&t).unwrap();
    touch(&mut w, 1026, 5);
    w.commit(false).unwrap();
    let p = std::path::PathBuf::from(r"X:\disk-atlas-testing\y3-a\a3-wrapped-1.img");
    t.dump(&p).unwrap();
    let out = apfsck(&p);
    assert!(
        out.trim().is_empty(),
        "apfsck after a commit over it: {out}"
    );
}

/// A fixture whose checkpoint's data run ends two blocks short of the ring's
/// end (indexes 154 to 157 of 160), so the next run of four does not fit
/// before the end and starts over at index 0 with a gap behind the newest.
fn tail_gap_fixture() -> Arc<Sparse> {
    let t = Sparse::fixture();
    let mut sb = t.block(2);
    let mut m = t.block(1);
    let moves = [(9u64, 163u64), (10, 164), (11, 165), (12, 166)];
    let objs: Vec<_> = moves.iter().map(|&(from, _)| t.block(from)).collect();
    for &(from, _) in &moves {
        t.set_block(from, &vec![0u8; BS]);
    }
    for ((_, to), data) in moves.iter().zip(&objs) {
        t.set_block(*to, data);
    }
    for (i, &(_, to)) in moves.iter().enumerate() {
        let at = 40 + i * 40 + 32;
        m[at..at + 8].copy_from_slice(&to.to_le_bytes());
    }
    object::seal(&mut m);
    t.set_block(1, &m);
    sb[144..148].copy_from_slice(&154u32.to_le_bytes());
    sb[132..136].copy_from_slice(&158u32.to_le_bytes());
    object::seal(&mut sb);
    t.set_block(2, &sb);
    t.set_block(0, &sb);
    t
}

#[test]
fn a_run_that_does_not_fit_before_the_rings_end_starts_over_at_zero() {
    let t = tail_gap_fixture();
    let mut w = open(&t).unwrap();
    let (cp, _) = w.checkpoints();
    assert_eq!((cp.data.index, cp.data.len), (154, 4));
    touch(&mut w, 1026, 5);
    assert_eq!(w.commit(false).unwrap(), Some(2));
    let (cp, _) = w.checkpoints();
    assert_eq!((cp.data.index, cp.data.len), (0, 4), "jumped over the gap");
    assert!(crate::check::check(t.clone()).unwrap().is_clean());
    for _ in 0..6 {
        w.commit(true).unwrap();
        assert!(crate::check::check(t.clone()).unwrap().is_clean());
    }
    assert_eq!(reader(&t).unwrap(), 8);
}

#[test]
#[ignore = "needs WSL's apfsck (A4)"]
fn apfsck_on_a_checkpoint_that_jumps_over_a_gap_at_the_rings_end() {
    use crate::write::testkit::apfsck;
    let t = tail_gap_fixture();
    let dir = std::path::PathBuf::from("X:/disk-atlas-testing/y3-a");
    let p = dir.join("a4-gap-0.img");
    t.dump(&p).unwrap();
    let out = apfsck(&p);
    assert!(out.trim().is_empty(), "apfsck on the gap base: {out}");
    let mut w = open(&t).unwrap();
    for i in 0..4u64 {
        touch(&mut w, 1026, 5 + i);
        w.commit(false).unwrap();
        let p = dir.join(format!("a4-gap-{}.img", i + 1));
        t.dump(&p).unwrap();
        let out = apfsck(&p);
        assert!(out.trim().is_empty(), "apfsck after commit {i}: {out}");
    }
}

#[test]
fn abort_drops_the_transaction_and_clears_a_poisoned_writer() {
    let t = Sparse::fixture();
    let mut w = open(&t).unwrap();
    touch(&mut w, 1026, 1);
    w.abort().unwrap();
    assert_eq!(w.commit(false).unwrap(), None);
    assert_eq!(reader(&t).unwrap(), 1);
    touch(&mut w, 1026, 2);
    t.fail_after(2);
    assert!(w.commit(false).is_err());
    assert!(w.begin().is_err());
    t.heal();
    w.abort().unwrap();
    // The failed commit wrote some blocks the old checkpoint cannot reach; the
    // disk is still the old state and takes the next transaction.
    assert_eq!(reader(&t).unwrap(), 1);
    touch(&mut w, 1026, 3);
    assert_eq!(w.commit(false).unwrap(), Some(2));
    assert!(crate::check::check(t.clone()).unwrap().is_clean());
}

#[test]
fn hostile_checkpoint_fields_are_refused_or_work_and_never_panic() {
    let base = Sparse::fixture();
    let mut w = open(&base).unwrap();
    for i in 0..3u64 {
        touch(&mut w, 1026, i);
        w.commit(false).unwrap();
    }
    drop(w);
    let w = open(&base).unwrap();
    let (cp, _) = w.checkpoints();
    let rings = w.rings;
    let sb_at = rings.desc_base + (u64::from(cp.desc.index) + u64::from(cp.desc.len) - 1);
    let map_at = rings.desc_base + u64::from(cp.desc.index);
    let sm_at = cp.maps.iter().find(|m| m.oid == 1024).unwrap().paddr;
    // (block, first byte, one past the last byte) of what gets random values.
    let targets = [
        (0u64, 32usize, 200usize),
        (sb_at, 32, 200),
        (sb_at, 1296, 1344),
        (map_at, 32, 120),
        (sm_at, 32, 420),
    ];
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let (mut opened, mut refused) = (0, 0);
    for case in 0..150 {
        let t = base.snapshot();
        let (block, lo, hi) = targets[case % targets.len()];
        let mut d = t.block(block);
        for _ in 0..=(next() % 3) {
            let at = lo + (next() as usize) % (hi - lo - 8);
            let v = match next() % 4 {
                0 => u64::MAX,
                1 => 0,
                2 => next() % 4096,
                _ => next(),
            };
            d[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        object::seal(&mut d);
        t.set_block(block, &d);
        match open(&t) {
            Ok(mut w) => {
                opened += 1;
                let _ = w.commit(true);
            }
            Err(_) => refused += 1,
        }
        let _ = crate::check::check(t.clone());
    }
    // Both outcomes happen: some fields are harmless, many are not.
    assert!(
        opened > 0 && refused > 0,
        "{opened} opened, {refused} refused"
    );
}
