// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Clones (design `y3-apfs-write.md` §7.2): an instant copy of a file that
//! shares its blocks.
//!
//! The copy is a new inode with a private id of its own, file extent records
//! of its own that point at the same blocks, and one more reference on every
//! extent reference record that covers them. Overwriting or removing either
//! file later lowers the counts and frees only blocks nobody else uses.
//!
//! Order as in `files.rs`: everything that can fail comes first (names,
//! reading the source's records, the check that the counts can take one more
//! reference), the changes last.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::ops::ControlFlow;

use super::btree::PutMode;
use super::fs::{Op, SB_NUM_FILES};
use super::recs::*;
use crate::bytes::{le_u16, le_u64};
use crate::records::{DT_REG, FEXT_LEN_MASK};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::fs::{NewTimes, NodeId};

/// Records a clone may copy: one file's extent cap, the size the timing test
/// commits (past this the caller copies the bytes instead).
const MAX_CLONE_RECORDS: usize = 4_096;

fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "file-system tree",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// A data stream as stored: its file extent records, key offset and value bytes.
type Records = Vec<(u64, Vec<u8>)>;

impl Op<'_> {
    /// The file extent records of the stream `id`, values as stored.
    fn file_extent_records(&mut self, id: u64) -> Result<Records> {
        let mut out = Vec::new();
        let from = extent_key(id, 0);
        let head = from[..8].to_vec();
        self.fs_scan(&from, &mut |r| {
            if r.key.get(..8) != Some(&head[..]) {
                return Ok(ControlFlow::Break(()));
            }
            let logical = le_u64(&r.key, 8).ok_or_else(|| bad("file extent key"))?;
            let v = r.val.clone().unwrap_or_default();
            if v.len() < 24 {
                return Err(bad("file extent is too short"));
            }
            out.push((logical, v));
            if out.len() > MAX_CLONE_RECORDS {
                return Err(Error::unsupported("cloning a file with this many extents"));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }

    /// Checks, before any change, that every extent `records` map can be shared once more.
    fn check_shareable(&mut self, records: &Records) -> Result<()> {
        let bs = u64::from(self.io.blocks.block_size);
        for (_, v) in records {
            let len = le_u64(v, 0).unwrap_or(0) & FEXT_LEN_MASK;
            let paddr = le_u64(v, 8).unwrap_or(0);
            if paddr != 0 {
                self.extref_check_share(paddr, len / bs)?;
            }
        }
        Ok(())
    }

    /// Puts the file extent records of `records` under the stream `id` and
    /// raises the references of the blocks they map.
    fn put_shared(&mut self, id: u64, records: &Records) -> Result<()> {
        let bs = u64::from(self.io.blocks.block_size);
        for (logical, v) in records {
            self.fs_put(&extent_key(id, *logical), v, PutMode::Insert)?;
            let len = le_u64(v, 0).unwrap_or(0) & FEXT_LEN_MASK;
            let paddr = le_u64(v, 8).unwrap_or(0);
            if paddr != 0 {
                self.extref_retain(paddr, len / bs)?;
            }
        }
        Ok(())
    }

    /// A new file `name` in `new_parent` that shares `node`'s data and
    /// attributes (design §7.2).
    pub(crate) fn clone_file(
        &mut self,
        node: NodeId,
        new_parent: NodeId,
        name: &str,
    ) -> Result<NodeId> {
        let src_id = node.0;
        let mut src = self.need_inode(src_id)?;
        if src.is_dir() {
            return Err(Error::IsADirectory { node: src_id });
        }
        if !src.is_file() {
            return Err(Error::unsupported("cloning this kind of item"));
        }
        self.check_new_name(new_parent.0, name)?;
        let mut pino = self.need_inode(new_parent.0)?;
        if !pino.is_dir() {
            return Err(Error::NotADirectory { node: new_parent.0 });
        }
        // Everything that is read comes before the first change.
        let own = src.private_id();
        let data = self.file_extent_records(own)?;
        let xattrs = self.records_of(src_id, T_XATTR)?;
        let mut streams: Vec<Option<(u64, Records)>> = Vec::with_capacity(xattrs.len());
        let mut total = data.len();
        for (_, v) in &xattrs {
            if le_u16(v, 0).unwrap_or(0) & XATTR_DATA_STREAM != 0 {
                let sid = le_u64(v, 4).ok_or_else(|| bad("xattr stream record"))?;
                let recs = self.file_extent_records(sid)?;
                total += recs.len();
                streams.push(Some((sid, recs)));
            } else {
                streams.push(None);
            }
        }
        if total > MAX_CLONE_RECORDS {
            return Err(Error::unsupported("cloning a file with this many extents"));
        }
        self.check_shareable(&data)?;
        for (_, recs) in streams.iter().flatten() {
            self.check_shareable(recs)?;
        }
        // The stream records the source's streams have (a Mac-written volume
        // keeps one for a stream attribute too).
        let mut stream_refs = vec![false; streams.len()];
        for (i, s) in streams.iter().enumerate() {
            if let Some((sid, _)) = s {
                stream_refs[i] = self.fs_get(&key(*sid, T_DSTREAM_ID))?.is_some();
            }
        }
        let own_ref = self.fs_get(&key(own, T_DSTREAM_ID))?.is_some();
        // Room for the records and the tree nodes they may split, before any change.
        self.check_room((total as u64).div_ceil(32))?;

        // Changes.
        let id = self.new_id()?;
        let mut ino = src.clone();
        ino.set_u64(I_PARENT, new_parent.0);
        ino.set_u64(I_PRIVATE, id);
        // A copy is made now; its content keeps the source's modification date.
        let t = self.times_for(&NewTimes::default());
        ino.set_u64(I_CREATE, t[0]);
        ino.set_u64(I_ACCESS, t[2]);
        ino.set_u64(I_CHANGE, t[3]);
        ino.set_nchildren(1);
        ino.set_u64(
            I_FLAGS,
            ino.u64_at(I_FLAGS) | INODE_WAS_CLONED | INODE_WAS_EVER_CLONED,
        );
        // Only the fields that describe the data are carried; identity fields
        // (the name, document and snapshot ids) are the new item's own.
        ino.fields
            .retain(|f| f.kind == X_DSTREAM || f.kind == X_SPARSE_BYTES);
        if let Some(f) = ino.fields.iter_mut().find(|f| f.kind == X_DSTREAM) {
            // The counters of bytes written and read start again.
            if f.data.len() >= 40 {
                f.data[24..40].fill(0);
            }
        }
        ino.set_name(name);
        self.put_inode(id, &ino, PutMode::Insert)?;
        self.put_shared(id, &data)?;
        if own_ref || !data.is_empty() {
            self.fs_put(&key(id, T_DSTREAM_ID), &1u32.to_le_bytes(), PutMode::Insert)?;
        }
        for (((k, v), stream), with_ref) in xattrs.iter().zip(streams).zip(stream_refs) {
            let mut nk = k.clone();
            nk[..8].copy_from_slice(&key(id, T_XATTR));
            let mut nv = v.clone();
            if let Some((_, recs)) = stream {
                let sid = self.new_id()?;
                nv[4..12].copy_from_slice(&sid.to_le_bytes());
                self.put_shared(sid, &recs)?;
                if with_ref {
                    self.fs_put(
                        &key(sid, T_DSTREAM_ID),
                        &1u32.to_le_bytes(),
                        PutMode::Insert,
                    )?;
                }
            }
            self.fs_put(&nk, &nv, PutMode::Insert)?;
        }
        self.add_drec(new_parent.0, name, id, DT_REG)?;
        self.touch_parent(new_parent.0, &mut pino, 1)?;
        self.sb_add(SB_NUM_FILES, 1);
        // The source knows it has been cloned.
        if src.u64_at(I_FLAGS) & INODE_WAS_EVER_CLONED == 0 {
            src.set_u64(I_FLAGS, src.u64_at(I_FLAGS) | INODE_WAS_EVER_CLONED);
            self.put_inode(src_id, &src, PutMode::Replace)?;
        }
        Ok(NodeId(id))
    }
}

#[cfg(test)]
mod tests;
