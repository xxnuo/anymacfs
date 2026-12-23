// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A test fixture: takes a snapshot of a volume the way the Reference
//! describes it (design `y3-apfs-write.md` §7.3), so the writer's rule "no
//! block a snapshot reaches is freed" can be tested without a Mac. The
//! writer itself never creates or deletes snapshots (design §0).
//!
//! What a snapshot does (Apple File System Reference, "Snapshot Metadata",
//! `apfs_extentref_tree_oid`, `omap_snapshot_t`):
//! - the live extent reference tree moves to the snapshot and the volume
//!   starts a new, empty one;
//! - a copy of the volume superblock is kept in a block of its own;
//! - the snapshot metadata tree gets a record per snapshot and a name record;
//! - the volume's object map gets an entry in its snapshot tree and
//!   `om_most_recent_snap`, so older mappings stay.
//!
//! It takes the whole transaction: call it right after a commit.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::cmp::Ordering;
use std::sync::Arc;

use super::btree::{BlockIo, Config, Ctx, KeyCmp, PutMode, TreeWriter};
use super::fs::{Op, SB_EXTREF_OID, SB_OMAP_OID, extref_config};
use crate::btree::Layout;
use crate::bytes::le_u64;
use crate::object::{self, OBJ_PHYSICAL, TYPE_BTREE, TYPE_FS, TYPE_SNAPMETATREE};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

/// `apfs_snap_meta_tree_type`, `apfs_snap_meta_tree_oid`, `apfs_num_snapshots`.
const SB_SNAP_META_TYPE: usize = 124;
const SB_SNAP_META_OID: usize = 152;
const SB_NUM_SNAPSHOTS: usize = 216;
/// `OBJECT_TYPE_OMAP_SNAPSHOT`.
const TYPE_OMAP_SNAPSHOT: u16 = 0x13;
const T_SNAP_METADATA: u64 = 1;
const T_SNAP_NAME: u64 = 11;

fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "snapshot",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// Header id, header type, then the rest of the key.
fn meta_cmp() -> KeyCmp {
    Arc::new(|a: &[u8], b: &[u8]| -> Ordering {
        let h = |k: &[u8]| {
            let w = le_u64(k, 0).unwrap_or(0);
            (w & crate::records::OBJ_ID_MASK, w >> 60)
        };
        h(a).cmp(&h(b)).then_with(|| a.get(8..).cmp(&b.get(8..)))
    })
}

fn meta_config() -> Config {
    Config {
        layout: Layout::Variable,
        virtual_tree: false,
        storage: OBJ_PHYSICAL,
        subtype: TYPE_SNAPMETATREE,
        cmp: meta_cmp(),
        structure: "snapshot metadata tree",
        cipher: None,
    }
}

fn omap_snap_config() -> Config {
    let cmp: KeyCmp = Arc::new(|a: &[u8], b: &[u8]| le_u64(a, 0).cmp(&le_u64(b, 0)));
    Config {
        layout: Layout::Fixed { key: 8, value: 16 },
        virtual_tree: false,
        storage: OBJ_PHYSICAL,
        subtype: TYPE_OMAP_SNAPSHOT,
        cmp,
        structure: "object map snapshot tree",
        cipher: None,
    }
}

impl Op<'_> {
    /// Takes a snapshot named `name` at this transaction's xid and returns
    /// the xid. The volume must have no other change in this transaction.
    pub(crate) fn take_snapshot(&mut self, name: &str) -> Result<u64> {
        if self.vol.is_dirty() || name.is_empty() {
            return Err(bad("a snapshot is taken in a transaction of its own"));
        }
        let xid = self.io.xid();
        let inum = self.new_id()?;
        let bs = self.io.block_size() as u64;
        let tbs = u64::from(TYPE_BTREE) | u64::from(OBJ_PHYSICAL);

        // The extent reference tree moves to the snapshot; a new one starts.
        let frozen = self.vol.extref.root_id();
        let flags = self.vol.extref.tree_flags();
        let fresh = {
            let mut ctx = Ctx {
                io: &mut self.io,
                map: None,
            };
            TreeWriter::create(&mut ctx, extref_config(), flags)?
        };
        self.vol.extref = fresh;

        // The snapshot's copy of the volume superblock.
        let p = self.io.alloc()?;
        let mut copy = self.vol.sb.clone();
        copy[8..16].copy_from_slice(&p.to_le_bytes());
        copy[16..24].copy_from_slice(&xid.to_le_bytes());
        copy[24..28].copy_from_slice(&(u32::from(TYPE_FS) | OBJ_PHYSICAL).to_le_bytes());
        copy[28..32].copy_from_slice(&0u32.to_le_bytes());
        // The snapshot's superblock names no extent reference tree: its record does.
        copy[SB_EXTREF_OID..SB_EXTREF_OID + 8].fill(0);
        // Nor an object map: the volume's own resolves it by transaction.
        copy[SB_OMAP_OID..SB_OMAP_OID + 8].fill(0);
        // Nor snapshots of its own.
        copy[SB_SNAP_META_OID..SB_SNAP_META_OID + 8].fill(0);
        let n = le_u64(&copy, SB_NUM_SNAPSHOTS).unwrap_or(0) + 1;
        copy[SB_NUM_SNAPSHOTS..SB_NUM_SNAPSHOTS + 8].copy_from_slice(&n.to_le_bytes());
        object::seal(&mut copy);
        self.target.write_at(p * bs, &copy)?;

        // The snapshot metadata tree.
        let meta_oid = le_u64(&self.vol.sb, SB_SNAP_META_OID).unwrap_or(0);
        let mut ctx = Ctx {
            io: &mut self.io,
            map: None,
        };
        let mut meta = if meta_oid == 0 {
            TreeWriter::create(&mut ctx, meta_config(), 0x10)?
        } else {
            TreeWriter::open(&mut ctx, meta_config(), meta_oid)?
        };
        let mut text = name.as_bytes().to_vec();
        text.push(0);
        let mut v = vec![0u8; 50];
        v[0..8].copy_from_slice(&frozen.to_le_bytes());
        v[8..16].copy_from_slice(&p.to_le_bytes());
        v[16..24].copy_from_slice(&self.now.to_le_bytes());
        v[24..32].copy_from_slice(&self.now.to_le_bytes());
        // apfsck wants a nonzero number; any one is accepted (measured).
        v[32..40].copy_from_slice(&inum.to_le_bytes());
        v[40..44].copy_from_slice(&(tbs as u32).to_le_bytes());
        v[48..50].copy_from_slice(&(text.len() as u16).to_le_bytes());
        v.extend_from_slice(&text);
        let k1 = (xid | (T_SNAP_METADATA << 60)).to_le_bytes().to_vec();
        meta.put(&mut ctx, &k1, Some(&v), PutMode::Insert)?;
        let mut k2 = (crate::records::OBJ_ID_MASK | (T_SNAP_NAME << 60))
            .to_le_bytes()
            .to_vec();
        k2.extend_from_slice(&(text.len() as u16).to_le_bytes());
        k2.extend_from_slice(&text);
        meta.put(&mut ctx, &k2, Some(&xid.to_le_bytes()), PutMode::Insert)?;
        let writes = meta.flush(&*ctx.io)?;
        let meta_root = meta.root_id();

        // The object map's snapshot tree.
        let snap_oid = self.vol.omap.snapshot_tree_oid();
        let mut ctx = Ctx {
            io: &mut self.io,
            map: None,
        };
        let mut snaps = if snap_oid == 0 {
            TreeWriter::create(&mut ctx, omap_snap_config(), 0x10 | 0x1)?
        } else {
            TreeWriter::open(&mut ctx, omap_snap_config(), snap_oid)?
        };
        snaps.put(
            &mut ctx,
            &xid.to_le_bytes(),
            Some(&[0u8; 16]),
            PutMode::Insert,
        )?;
        let mut writes = writes;
        writes.extend(snaps.flush(&*ctx.io)?);
        let snaps_root = snaps.root_id();
        for w in writes {
            self.target.write_at(w.paddr * bs, &w.data)?;
        }
        self.vol.omap.record_snapshot(snaps_root, xid);

        // The live superblock.
        self.vol.sb[SB_SNAP_META_OID..SB_SNAP_META_OID + 8]
            .copy_from_slice(&meta_root.to_le_bytes());
        self.vol.sb[SB_SNAP_META_TYPE..SB_SNAP_META_TYPE + 4]
            .copy_from_slice(&(tbs as u32).to_le_bytes());
        self.vol.sb[SB_NUM_SNAPSHOTS..SB_NUM_SNAPSHOTS + 8].copy_from_slice(&n.to_le_bytes());
        // Measured with apfsck: of the four blocks this takes (the superblock
        // copy, the two trees, the new extent reference root) the volume's
        // allocation count has one fewer ("bad block count" at 0, +1 to +4;
        // silent at -1).
        self.sb_add(super::fs::SB_ALLOC_COUNT, -1);
        self.vol.mutations += 1;
        Ok(xid)
    }
}

#[cfg(test)]
mod tests;
