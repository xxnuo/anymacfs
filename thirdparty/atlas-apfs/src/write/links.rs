// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Hard links (design `y3-apfs-write.md` §6.3).
//!
//! An item with more than one name keeps, for **every** name, a *sibling
//! link* record (the item's id and a sibling id; the value is the folder and
//! the name), a *sibling map* record (the sibling id; the value is the item's
//! id), and a *sibling id* extended field on the directory record. The
//! inode's link count (`nchildren`) counts the names, and its parent and name
//! are those of the **primary** name, the one with the lowest sibling id.
//! Measured with `apfsck` (design "Changes during build", A5): it wants all
//! three records for every name ("orphaned or missing sibling link", "no
//! sibling map for link"), an exact link count, the primary's folder and name
//! in the inode, and it accepts both an item with one name and no sibling
//! records and one with one name left and its sibling records.
//!
//! The first `link` of a plain item creates the sibling records of the name
//! it already had; removing a name down to one name makes the item plain
//! again.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::ops::ControlFlow;

use super::btree::PutMode;
use super::fs::Op;
use super::hash;
use super::recs::*;
use crate::bytes::{le_u16, le_u32, le_u64};
use crate::records::{self, DT_DIR};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::fs::NodeId;

/// The most names one item may have.
const MAX_LINKS: i32 = 1_000_000;

fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "file-system tree",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// One name of a hard-linked item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sibling {
    pub id: u64,
    pub parent: u64,
    pub name: String,
}

/// The directory record `value` with the sibling id `s` (date added, type
/// and any other field kept).
fn linked_like(value: &[u8], s: u64) -> Result<Vec<u8>> {
    let mut fields = parse_fields(value.get(18..).unwrap_or(&[]))?;
    fields.retain(|f| f.kind != DREC_X_SIBLING_ID);
    fields.push(Field {
        kind: DREC_X_SIBLING_ID,
        flags: DREC_SIBLING_FLAGS,
        data: s.to_le_bytes().to_vec(),
    });
    fields.sort_by_key(|f| f.kind);
    let mut v = value
        .get(..18)
        .ok_or_else(|| bad("directory record"))?
        .to_vec();
    v.extend_from_slice(&encode_fields(&fields));
    Ok(v)
}

/// The directory record `value` without its sibling id.
pub(crate) fn plain_like(value: &[u8]) -> Result<Vec<u8>> {
    let mut fields = parse_fields(value.get(18..).unwrap_or(&[]))?;
    fields.retain(|f| f.kind != DREC_X_SIBLING_ID);
    let mut v = value
        .get(..18)
        .ok_or_else(|| bad("directory record"))?
        .to_vec();
    v.extend_from_slice(&encode_fields(&fields));
    Ok(v)
}

impl Op<'_> {
    /// The sibling links of the item `id`, in sibling-id order.
    pub(crate) fn siblings(&mut self, id: u64) -> Result<Vec<Sibling>> {
        let mut out = Vec::new();
        for (k, v) in self.records_of(id, T_SIBLING_LINK)? {
            let (parent, name) = parse_sibling_link(&v)?;
            out.push(Sibling {
                id: le_u64(&k, 8).ok_or_else(|| bad("sibling link key"))?,
                parent,
                name,
            });
            if out.len() > MAX_LINKS as usize {
                return Err(bad("an item with too many names"));
            }
        }
        Ok(out)
    }

    /// The directory record of `name` in `parent` as stored: its key and value.
    pub(crate) fn lookup_rec(
        &mut self,
        parent: u64,
        name: &str,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let rules = self.vol.rules;
        let want_hash = hash::len_and_hash(name, rules.case_fold) >> 10;
        let head = (parent | (u64::from(T_DIR_REC) << 60)).to_le_bytes();
        let mut start = head.to_vec();
        start.extend_from_slice(&(want_hash << 10).to_le_bytes());
        let mut found = None;
        self.fs_scan(&start, &mut |r| {
            if r.key.get(..8) != Some(&head[..]) {
                return Ok(ControlFlow::Break(()));
            }
            if rules.hashed && le_u32(&r.key, 8).unwrap_or(0) >> 10 != want_hash {
                return Ok(ControlFlow::Break(()));
            }
            let stored = records::drec_name(&r.key, rules.hashed)
                .map(records::name_text)
                .unwrap_or_default();
            if hash::same_name(&stored, name, rules) {
                found = Some((r.key.clone(), r.val.clone().unwrap_or_default()));
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(found)
    }

    /// One more name `name` in `new_parent` for the item `node`.
    pub(crate) fn link(&mut self, node: NodeId, new_parent: NodeId, name: &str) -> Result<()> {
        let id = node.0;
        if id < 16 {
            return Err(super::tx::read_only(
                "The volume's own folders cannot be linked",
            ));
        }
        let mut ino = self.need_inode(id)?;
        if ino.is_dir() {
            return Err(Error::unsupported("a second name for a folder"));
        }
        self.check_new_name(new_parent.0, name)?;
        let mut np = self.need_inode(new_parent.0)?;
        if !np.is_dir() {
            return Err(Error::NotADirectory { node: new_parent.0 });
        }
        let names = ino.nchildren();
        if !(1..MAX_LINKS).contains(&names) {
            return Err(Error::unsupported("another name for this item"));
        }
        let sibs = self.siblings(id)?;
        if names > 1 && usize::try_from(names).ok() != Some(sibs.len())
            || names == 1 && sibs.len() > 1
        {
            return Err(bad("an item whose names and sibling links disagree"));
        }
        // The primary name and its record.
        let (primary_parent, primary_name) = match sibs.first() {
            Some(s) => (s.parent, s.name.clone()),
            None => (
                ino.parent(),
                ino.name().ok_or_else(|| bad("an item without a name"))?,
            ),
        };
        let (old_key, old_val) = self
            .lookup_rec(primary_parent, &primary_name)?
            .ok_or_else(|| bad("an item without a directory record"))?;
        if le_u64(&old_val, 0) != Some(id) {
            return Err(bad("a name that belongs to another item"));
        }
        let dt = le_u16(&old_val, 16).unwrap_or(0) & 0xF;
        if dt == DT_DIR {
            return Err(Error::unsupported("a second name for a folder"));
        }
        // Everything is read: the changes.
        if sibs.is_empty() {
            // The one name so far becomes a sibling of its own.
            let s = self.new_id()?;
            self.fs_put(&old_key, &linked_like(&old_val, s)?, PutMode::Replace)?;
            self.fs_put(
                &sibling_key(id, T_SIBLING_LINK, s),
                &sibling_link_value(primary_parent, &primary_name),
                PutMode::Insert,
            )?;
            self.fs_put(&key(s, T_SIBLING_MAP), &id.to_le_bytes(), PutMode::Insert)?;
        }
        let s = self.new_id()?;
        let k = hash::drec_key(new_parent.0, name, self.vol.rules);
        self.fs_put(&k, &drec_value_linked(id, self.now, dt, s), PutMode::Insert)?;
        self.fs_put(
            &sibling_key(id, T_SIBLING_LINK, s),
            &sibling_link_value(new_parent.0, name),
            PutMode::Insert,
        )?;
        self.fs_put(&key(s, T_SIBLING_MAP), &id.to_le_bytes(), PutMode::Insert)?;
        ino.set_nchildren(names + 1);
        ino.set_u64(I_CHANGE, self.now);
        self.put_inode(id, &ino, PutMode::Replace)?;
        // The new folder may be the item's own folder: read it again.
        np = self.need_inode(new_parent.0)?;
        self.touch_parent(new_parent.0, &mut np, 1)
    }

    /// Removes the one name `name` in `parent`; the item goes with its last name.
    pub(crate) fn remove_name(&mut self, parent: NodeId, name: &str) -> Result<()> {
        let Some((dkey, dval)) = self.lookup_rec(parent.0, name)? else {
            return Err(Error::NotFound { node: parent.0 });
        };
        let id = le_u64(&dval, 0).ok_or_else(|| bad("directory record"))?;
        self.check_no_dir_stats(parent.0)?;
        let mut ino = self.need_inode(id)?;
        let names = ino.nchildren();
        let sibs = if ino.is_dir() {
            Vec::new()
        } else {
            self.siblings(id)?
        };
        if ino.is_dir() || names <= 1 && sibs.len() <= 1 {
            // The last name: the item goes (its sibling records with it).
            return self.remove(NodeId(id));
        }
        if usize::try_from(names).ok() != Some(sibs.len()) {
            return Err(bad("an item whose names and sibling links disagree"));
        }
        let sid = drec_sibling(&dval)?.ok_or_else(|| bad("a linked name without a sibling id"))?;
        if !sibs.iter().any(|s| s.id == sid) {
            return Err(bad("a name without a sibling link"));
        }
        let rest: Vec<&Sibling> = sibs.iter().filter(|s| s.id != sid).collect();
        // The remaining name that becomes plain, with its record, read first.
        let plain = if rest.len() == 1 {
            Some(
                self.lookup_rec(rest[0].parent, &rest[0].name)?
                    .ok_or_else(|| bad("a sibling link without a directory record"))?,
            )
        } else {
            None
        };
        // Changes.
        self.fs_remove(&dkey)?;
        self.fs_remove(&sibling_key(id, T_SIBLING_LINK, sid))?;
        self.fs_remove(&key(sid, T_SIBLING_MAP))?;
        if let Some((k, v)) = plain {
            // One name left: plain again, without sibling records.
            self.fs_remove(&sibling_key(id, T_SIBLING_LINK, rest[0].id))?;
            self.fs_remove(&key(rest[0].id, T_SIBLING_MAP))?;
            self.fs_put(&k, &plain_like(&v)?, PutMode::Replace)?;
        }
        // The inode follows the primary name: the lowest sibling id left.
        ino.set_u64(I_PARENT, rest[0].parent);
        ino.set_name(&rest[0].name);
        ino.set_nchildren(names - 1);
        ino.set_u64(I_CHANGE, self.now);
        self.put_inode(id, &ino, PutMode::Replace)?;
        // The folder may be the inode's own: read its record again.
        let mut pino = self.need_inode(parent.0)?;
        self.touch_parent(parent.0, &mut pino, -1)
    }

    /// Removes the sibling records of `id` (its last name goes).
    pub(crate) fn drop_siblings(&mut self, id: u64, sibs: &[Sibling]) -> Result<()> {
        for s in sibs {
            self.fs_remove(&sibling_key(id, T_SIBLING_LINK, s.id))?;
            self.fs_remove(&key(s.id, T_SIBLING_MAP))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
