// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The space manager's free queue trees (design `y3-apfs-write.md` §4.3,
//! §5.1): ephemeral B-trees of `(xid, paddr) -> count`, one for the main
//! device and one for the internal pool.
//!
//! They are *ephemeral* objects: every commit rewrites them whole into the
//! checkpoint data ring, so this module does not edit a tree. [`read`] walks
//! a tree into entries (validating every node as the reader does) and
//! [`build`] makes the nodes of a fresh tree from the entries: a single root
//! leaf, or a root over a row of leaves (children get ephemeral object ids
//! from the caller). A run of one block is stored as a ghost (no value), as
//! the tree's `BTREE_ALLOW_GHOSTS` flag allows (measured: `bt_flags` 0xC).
//! Adjacent runs freed by the same transaction merge, which keeps a tree
//! inside `sfq_tree_node_limit` (1 for the pool queue).
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use super::btree::{NodeShape, Rec, encode_node, node_size};
use super::spaceman::FreeEntry;
use crate::btree::{Layout, Node, NodeSpec, TreeInfo};
use crate::bytes::le_u64;
use crate::object::{self, OBJ_EPHEMERAL, TYPE_BTREE, TYPE_BTREE_NODE};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

/// `o_subtype` of a free queue tree's nodes.
pub(crate) const SUBTYPE: u16 = 0x9;
/// `bt_flags`: `BTREE_ALLOW_GHOSTS | BTREE_EPHEMERAL`.
const TREE_FLAGS: u32 = 0x4 | 0x8;
const LAYOUT: Layout = Layout::Fixed { key: 16, value: 8 };
const STRUCTURE: &str = "free queue tree";
/// Most nodes read from one tree, whatever its header says.
const MAX_NODES: u64 = 4096;

/// An ephemeral object to place in the checkpoint data ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EphObject {
    pub oid: u64,
    pub data: Vec<u8>,
}

fn bad(oid: u64, what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        STRUCTURE,
        Location::Object(oid),
        CorruptKind::Other(what),
    ))
}

/// Every entry of the tree whose root object is `root`. `fetch` gives the
/// block of an ephemeral object (from the checkpoint map); `node_limit` is
/// the queue's `sfq_tree_node_limit`.
pub(crate) fn read(
    bs: usize,
    root: u64,
    node_limit: u64,
    fetch: &dyn Fn(u64) -> Option<Vec<u8>>,
) -> Result<Vec<FreeEntry>> {
    let mut out = Vec::new();
    let mut budget = node_limit.clamp(1, MAX_NODES);
    let mut last: Option<(u64, u64)> = None;
    read_node(bs, root, true, 0, fetch, &mut budget, &mut last, &mut out)?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn read_node(
    bs: usize,
    oid: u64,
    is_root: bool,
    depth: u16,
    fetch: &dyn Fn(u64) -> Option<Vec<u8>>,
    budget: &mut u64,
    last: &mut Option<(u64, u64)>,
    out: &mut Vec<FreeEntry>,
) -> Result<()> {
    *budget = budget
        .checked_sub(1)
        .ok_or_else(|| bad(oid, "more nodes than sfq_tree_node_limit"))?;
    if depth > 4 {
        return Err(bad(oid, "tree is too deep"));
    }
    let data = fetch(oid).ok_or_else(|| bad(oid, "node is not in the checkpoint map"))?;
    if data.len() != bs {
        return Err(bad(oid, "node size"));
    }
    let header = object::verify(
        &data,
        0,
        STRUCTURE,
        &[TYPE_BTREE, TYPE_BTREE_NODE],
        Some(oid),
    )?;
    if header.type_and_flags & OBJ_EPHEMERAL == 0 || header.subtype != u32::from(SUBTYPE) {
        return Err(bad(oid, "node is not an ephemeral free queue node"));
    }
    let spec = NodeSpec {
        oid: Some(oid),
        headers: true,
        layout: LAYOUT,
        subtype: SUBTYPE,
        structure: STRUCTURE,
    };
    let node = Node::parse(data.into_boxed_slice(), 0, &spec)?;
    if is_root != (node.info.is_some()) {
        return Err(bad(oid, "root flag"));
    }
    if node.level == 0 {
        for i in 0..node.len() {
            let key = node.key(i);
            let (xid, paddr) = (
                le_u64(key, 0).ok_or_else(|| bad(oid, "key"))?,
                le_u64(key, 8).ok_or_else(|| bad(oid, "key"))?,
            );
            if last.is_some_and(|l| l >= (xid, paddr)) {
                return Err(bad(oid, "keys out of order"));
            }
            *last = Some((xid, paddr));
            let count = match node.value(i) {
                None => 1,
                Some(v) => le_u64(v, 0).ok_or_else(|| bad(oid, "value"))?,
            };
            if count == 0 || paddr.checked_add(count).is_none() {
                return Err(bad(oid, "run of blocks"));
            }
            out.push(FreeEntry { xid, paddr, count });
        }
        return Ok(());
    }
    for i in 0..node.len() {
        let child = node
            .value(i)
            .and_then(|v| le_u64(v, 0))
            .ok_or_else(|| bad(oid, "index entry"))?;
        read_node(bs, child, false, depth + 1, fetch, budget, last, out)?;
    }
    Ok(())
}

/// Sorts, and merges runs of one transaction that touch.
fn merged(entries: &[FreeEntry]) -> Vec<FreeEntry> {
    let mut v: Vec<FreeEntry> = entries.to_vec();
    v.sort_by_key(|e| (e.xid, e.paddr));
    let mut out: Vec<FreeEntry> = Vec::with_capacity(v.len());
    for e in v {
        match out.last_mut() {
            Some(l) if l.xid == e.xid && l.paddr + l.count == e.paddr => l.count += e.count,
            _ => out.push(e),
        }
    }
    out
}

/// `sfq_count`: the blocks the queue holds, not its keys (measured: `apfsck`
/// answers "wrong block count" to a count of keys).
pub(crate) fn block_count(entries: &[FreeEntry]) -> u64 {
    entries.iter().map(|e| e.count).sum()
}

/// What [`build`] says of the tree it made.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Built {
    /// The root first, then the leaves.
    pub objects: Vec<EphObject>,
    /// Keys in the tree (what `sfq_count` is set to).
    pub keys: u64,
    /// Nodes in the tree.
    pub nodes: u64,
}

fn shape(
    bs: usize,
    xid: u64,
    level: u16,
    oid: u64,
    root_info: Option<&TreeInfo>,
    kind: u16,
) -> NodeShape<'_> {
    NodeShape {
        bs,
        layout: LAYOUT,
        nonaligned: false,
        level,
        root_info,
        oid,
        xid,
        obj_type: u32::from(kind) | OBJ_EPHEMERAL,
        subtype: SUBTYPE,
        paddr: 0,
        structure: STRUCTURE,
    }
}

fn rec(e: &FreeEntry) -> Rec {
    let mut key = e.xid.to_le_bytes().to_vec();
    key.extend_from_slice(&e.paddr.to_le_bytes());
    Rec {
        key,
        val: (e.count != 1).then(|| e.count.to_le_bytes().to_vec()),
    }
}

/// The nodes of a free queue tree holding `entries`: root object id `root`,
/// written by transaction `xid`. `new_oid` gives ids for extra nodes (it
/// returns `None` when there are none to give). A tree that would need more
/// than `node_limit` nodes is `NoSpace`.
pub(crate) fn build(
    bs: usize,
    root: u64,
    xid: u64,
    entries: &[FreeEntry],
    node_limit: u64,
    new_oid: &mut dyn FnMut() -> Option<u64>,
) -> Result<Built> {
    let recs: Vec<Rec> = merged(entries).iter().map(rec).collect();
    let full = |nodes: u64| Error::NoSpace {
        needed: nodes,
        free: node_limit,
        what: "free queue full",
    };
    let info = |keys: u64, nodes: u64| TreeInfo {
        flags: TREE_FLAGS,
        node_size: bs as u32,
        key_size: 16,
        value_size: 8,
        longest_key: 16,
        longest_value: 8,
        key_count: keys,
        node_count: nodes,
    };
    let keys = recs.len() as u64;
    if node_size(LAYOUT, bs, false, true, &recs, true) <= bs {
        if node_limit < 1 {
            return Err(full(1));
        }
        let i = info(keys, 1);
        let data = encode_node(&shape(bs, xid, 0, root, Some(&i), TYPE_BTREE), &recs)?;
        return Ok(Built {
            objects: vec![EphObject { oid: root, data }],
            keys,
            nodes: 1,
        });
    }
    // Leaves filled in order, then a root index over them.
    let mut leaves: Vec<Vec<Rec>> = Vec::new();
    let mut cur: Vec<Rec> = Vec::new();
    for r in recs {
        cur.push(r);
        if node_size(LAYOUT, bs, false, true, &cur, false) > bs {
            let spill = cur.pop();
            leaves.push(std::mem::take(&mut cur));
            cur.extend(spill);
        }
    }
    if !cur.is_empty() {
        leaves.push(cur);
    }
    let nodes = leaves.len() as u64 + 1;
    if nodes > node_limit {
        return Err(full(nodes));
    }
    let i = info(keys, nodes);
    let mut objects = Vec::with_capacity(leaves.len() + 1);
    let mut index = Vec::with_capacity(leaves.len());
    let mut leaf_objects = Vec::with_capacity(leaves.len());
    for leaf in &leaves {
        let oid =
            new_oid().ok_or_else(|| Error::unsupported("a free queue of more than one node"))?;
        let data = encode_node(&shape(bs, xid, 0, oid, None, TYPE_BTREE_NODE), leaf)?;
        index.push(Rec {
            key: leaf[0].key.clone(),
            val: Some(oid.to_le_bytes().to_vec()),
        });
        leaf_objects.push(EphObject { oid, data });
    }
    if node_size(LAYOUT, bs, false, false, &index, true) > bs {
        return Err(Error::unsupported("a free queue of more than two levels"));
    }
    let data = encode_node(&shape(bs, xid, 1, root, Some(&i), TYPE_BTREE), &index)?;
    objects.push(EphObject { oid: root, data });
    objects.extend(leaf_objects);
    Ok(Built {
        objects,
        keys,
        nodes,
    })
}

#[cfg(test)]
mod tests;
