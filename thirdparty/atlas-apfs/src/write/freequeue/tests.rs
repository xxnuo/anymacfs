// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of the free queue trees.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::HashMap;

use super::*;
use crate::write::btree::tests::Rng;

const BS: usize = 4096;

fn entries(n: u64, xid: u64, gap: u64) -> Vec<FreeEntry> {
    (0..n)
        .map(|i| FreeEntry {
            xid: xid + i % 3,
            paddr: 1000 + i * (gap + 2),
            count: 1 + i % 4,
        })
        .collect()
}

fn store(b: &Built) -> HashMap<u64, Vec<u8>> {
    b.objects.iter().map(|o| (o.oid, o.data.clone())).collect()
}

fn make(es: &[FreeEntry], limit: u64) -> Result<Built> {
    let mut next = 5000;
    build(BS, 4242, 9, es, limit, &mut || {
        next += 1;
        Some(next)
    })
}

fn sorted(mut v: Vec<FreeEntry>) -> Vec<FreeEntry> {
    v.sort_by_key(|e| (e.xid, e.paddr));
    v
}

#[test]
fn trees_of_every_size_read_back() {
    for n in [0u64, 1, 2, 50, 130, 141, 142, 143, 400, 3000] {
        let es = entries(n, 7, 3);
        let b = make(&es, 100).unwrap();
        assert_eq!(b.keys, n, "n = {n}");
        assert_eq!(b.objects.len() as u64, b.nodes);
        assert_eq!(b.objects[0].oid, 4242);
        let st = store(&b);
        let got = read(BS, 4242, b.nodes, &|oid| st.get(&oid).cloned()).unwrap();
        assert_eq!(got, sorted(es), "n = {n}");
    }
}

#[test]
fn adjacent_runs_of_one_transaction_merge_and_the_node_limit_holds() {
    // 400 one-block runs in a row, all of one transaction, are one run.
    let es: Vec<FreeEntry> = (0..400)
        .map(|i| FreeEntry {
            xid: 5,
            paddr: 2000 + i,
            count: 1,
        })
        .collect();
    let b = make(&es, 1).unwrap();
    assert_eq!((b.keys, b.nodes), (1, 1));
    let st = store(&b);
    let got = read(BS, 4242, 1, &|oid| st.get(&oid).cloned()).unwrap();
    assert_eq!(
        got,
        vec![FreeEntry {
            xid: 5,
            paddr: 2000,
            count: 400
        }]
    );
    // Different transactions do not merge.
    let es: Vec<FreeEntry> = (0..400)
        .map(|i| FreeEntry {
            xid: 5 + i,
            paddr: 2000 + i,
            count: 1,
        })
        .collect();
    assert!(matches!(make(&es, 1), Err(Error::NoSpace { .. })));
    assert!(make(&es, 100).is_ok());
    // More leaves than the id source gives: refused, not wrong.
    let mut none = || None;
    assert!(build(BS, 1, 1, &es, 100, &mut none).is_err());
}

#[test]
fn hostile_trees_are_refused() {
    let es = entries(600, 7, 3);
    let b = make(&es, 100).unwrap();
    let good = store(&b);
    let mut rng = Rng(11);
    let oids: Vec<u64> = good.keys().copied().collect();
    for _ in 0..600 {
        let mut st = good.clone();
        let oid = oids[(rng.next() % oids.len() as u64) as usize];
        let blk = st.get_mut(&oid).unwrap();
        blk[(rng.next() % BS as u64) as usize] ^= 1 << (rng.next() % 8);
        if rng.next().is_multiple_of(2) {
            object::seal(blk);
        }
        // Any answer but a panic, and never an unbounded walk.
        let _ = read(BS, 4242, 100, &|o| st.get(&o).cloned());
    }
    // A node that points at itself, a missing child, a node over the limit.
    let st = good.clone();
    assert!(read(BS, 4242, 2, &|o| st.get(&o).cloned()).is_err());
    assert!(
        read(BS, 4242, 100, &|o| (o != 5001)
            .then(|| st.get(&o).cloned())
            .flatten())
        .is_err()
    );
    assert!(read(BS, 9999, 100, &|o| st.get(&o).cloned()).is_err());
}
