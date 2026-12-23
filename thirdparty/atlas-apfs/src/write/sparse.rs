// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sparse files (design `y3-apfs-write.md` §6.6).
//!
//! Measured with `apfsck` (design "Changes during build", A5): a hole is an
//! **explicit file extent record with block address 0**, trailing holes
//! included (a gap or an implicit tail is "extents are not consecutive" or
//! "some extents are missing"); the data stream's allocated size counts the
//! holes too (it is the total length of the extents); the inode carries
//! `INODE_IS_SPARSE` and the extended field `INO_EXT_TYPE_SPARSE_BYTES` (type
//! 13, flags `XF_SYSTEM_FIELD | XF_CHILDREN_INHERIT`) with the bytes in holes,
//! and carries neither when there is no hole.
//!
//! The data reader of a file with holes yields only the bytes outside the
//! holes, in order (`NewFile::holes`); the bytes of a block that lie in a
//! hole are zeros.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::io::Read;
use std::ops::{ControlFlow, Range};

use super::btree::PutMode;
use super::files::read_full;
use super::fs::{Op, SB_NUM_FILES};
use super::recs::*;
use super::spaceman::Extent;
use crate::records::DT_REG;
use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{NewTimes, NodeId};

/// Extents a file may have (as `files.rs`).
const MAX_RECORDS: usize = 4096;
/// Bytes read and written at a time.
const CHUNK_BYTES: usize = 2 << 20;

/// The flags of the sparse bytes field (measured).
pub(crate) const SPARSE_FIELD_FLAGS: u8 = XF_SYSTEM_FIELD | 0x08;

/// A file's blocks split into holes and runs of data.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Whole-block holes (start, end) in blocks, sorted and not touching.
    pub holes: Vec<(u64, u64)>,
    /// The runs of data blocks (start, count), in order.
    pub runs: Vec<(u64, u64)>,
    /// Blocks the file spans.
    pub total: u64,
    /// Blocks that hold data.
    pub data: u64,
}

/// Splits a file of `len` bytes into hole blocks and data blocks. A block is
/// a hole only when every byte of it is inside holes; a hole that covers part
/// of a block leaves the block to be written with zeros there.
pub(crate) fn plan(len: u64, bs: u64, holes: &[Range<u64>]) -> Result<Plan> {
    // Merge touching ranges first: two holes that meet inside a block cover it together.
    let mut merged: Vec<(u64, u64)> = Vec::new();
    let mut end = 0u64;
    for h in holes {
        if h.start >= h.end {
            continue;
        }
        if h.start < end || h.end > len {
            return Err(Error::unsupported(
                "holes that are not sorted, disjoint and inside the file",
            ));
        }
        end = h.end;
        match merged.last_mut() {
            Some(last) if last.1 == h.start => last.1 = h.end,
            _ => merged.push((h.start, h.end)),
        }
    }
    let total = len.div_ceil(bs);
    let mut blocks: Vec<(u64, u64)> = Vec::new();
    for (a, b) in merged {
        let start = a.div_ceil(bs);
        let stop = if b == len { total } else { b / bs };
        if start < stop {
            blocks.push((start, stop));
        }
    }
    let mut runs = Vec::new();
    let mut at = 0u64;
    for &(s, e) in &blocks {
        if s > at {
            runs.push((at, s - at));
        }
        at = e;
    }
    if at < total {
        runs.push((at, total - at));
    }
    let data = runs.iter().map(|r| r.1).sum();
    Ok(Plan {
        holes: blocks,
        runs,
        total,
        data,
    })
}

/// The file extent records of `plan` over the physical `extents` taken for
/// its data: (logical byte offset, length in bytes, first block; 0 for a hole).
pub(crate) fn file_records(plan: &Plan, extents: &[Extent], bs: u64) -> Vec<(u64, u64, u64)> {
    let mut out = Vec::new();
    let mut ex = extents.iter().map(|e| (e.paddr, e.count));
    let mut cur = ex.next();
    let push_hole = |out: &mut Vec<(u64, u64, u64)>, s: u64, e: u64| {
        out.push((s * bs, (e - s) * bs, 0));
    };
    let mut holes = plan.holes.iter().copied().peekable();
    let mut runs = plan.runs.iter().copied().peekable();
    let mut at = 0u64;
    while at < plan.total {
        if let Some(&(hs, he)) = holes.peek()
            && hs == at
        {
            push_hole(&mut out, hs, he);
            at = he;
            holes.next();
            continue;
        }
        let Some(&(rs, rc)) = runs.peek() else { break };
        debug_assert_eq!(rs, at);
        runs.next();
        let mut left = rc;
        let mut logical = rs;
        while left > 0 {
            let Some((paddr, count)) = cur else {
                return out;
            };
            let n = left.min(count);
            // Extend the last record when the data continues in place.
            match out.last_mut() {
                Some(last)
                    if last.2 != 0
                        && last.2 + last.1 / bs == paddr
                        && last.0 + last.1 == logical * bs =>
                {
                    last.1 += n * bs;
                }
                _ => out.push((logical * bs, n * bs, paddr)),
            }
            logical += n;
            left -= n;
            cur = if n == count {
                ex.next()
            } else {
                Some((paddr + n, count - n))
            };
        }
        at = rs + rc;
    }
    out
}

impl Op<'_> {
    /// Reads the file's data into the blocks of `extents`: the blocks follow
    /// the data runs of `plan`; bytes inside `holes` are zeros and are not read.
    fn write_sparse(
        &mut self,
        extents: &[Extent],
        plan: &Plan,
        holes: &[Range<u64>],
        len: u64,
        data: &mut dyn Read,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let bs = u64::from(self.io.blocks.block_size);
        let chunk_blocks = (CHUNK_BYTES as u64 / bs).max(1);
        let mut buf = vec![0u8; (chunk_blocks * bs) as usize];
        let mut logical = plan.runs.iter().flat_map(|&(s, c)| s..s + c);
        let mut hole_i = 0usize;
        let mut done = 0u64;
        for e in extents {
            let mut b = 0;
            while b < e.count {
                let n = chunk_blocks.min(e.count - b);
                buf[..(n * bs) as usize].fill(0);
                for k in 0..n {
                    let lb = logical.next().ok_or_else(|| {
                        Error::unsupported("more blocks than the file's data runs")
                    })?;
                    let (start, stop) = (lb * bs, ((lb + 1) * bs).min(len));
                    let base = (k * bs) as usize;
                    let mut c = start;
                    while c < stop {
                        while hole_i < holes.len() && holes[hole_i].end <= c {
                            hole_i += 1;
                        }
                        let next = match holes.get(hole_i) {
                            Some(h) if h.start <= c => {
                                // Inside a hole: zeros, nothing to read.
                                c = h.end.min(stop);
                                continue;
                            }
                            Some(h) => h.start.min(stop),
                            None => stop,
                        };
                        let at = base + (c - start) as usize;
                        read_full(data, &mut buf[at..at + (next - c) as usize], done)?;
                        done += next - c;
                        c = next;
                    }
                }
                self.write_blocks(e.paddr + b, &mut buf[..(n * bs) as usize])?;
                if progress(done).is_break() {
                    return Err(Error::Cancelled);
                }
                b += n;
            }
        }
        Ok(())
    }

    /// A new file whose `holes` are not stored (design §6.6).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_file_holes(
        &mut self,
        parent: NodeId,
        name: &str,
        data: &mut dyn Read,
        len: u64,
        holes: &[Range<u64>],
        times: &NewTimes,
        owner: Option<(u32, u32, u16)>,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        self.check_new_name(parent.0, name)?;
        let mut pino = self.need_inode(parent.0)?;
        if !pino.is_dir() {
            return Err(Error::NotADirectory { node: parent.0 });
        }
        let bs = u64::from(self.io.blocks.block_size);
        let plan = plan(len, bs, holes)?;
        let mut extents = Vec::new();
        if plan.data > 0 {
            self.check_room(plan.data)?;
            extents = self.io.take_blocks(plan.data, MAX_RECORDS)?;
        }
        let give_back = |op: &mut Self, extents: &[Extent]| {
            for x in extents {
                // Nothing points at them yet: they go straight back.
                let _ = op.io.give_blocks(x.paddr, x.count);
            }
        };
        let records = file_records(&plan, &extents, bs);
        if records.len() > MAX_RECORDS {
            give_back(self, &extents);
            return Err(Error::unsupported(
                "a file with too many holes and fragments",
            ));
        }
        if let Err(e) = self.write_sparse(&extents, &plan, holes, len, data, progress) {
            give_back(self, &extents);
            return Err(e);
        }
        let id = self.new_id()?;
        let hole_blocks: u64 = plan.holes.iter().map(|h| h.1 - h.0).sum();
        let (uid, gid, mode) = owner.unwrap_or((pino.u32_at(I_OWNER), pino.u32_at(I_GROUP), 0o644));
        let mut ino = self.new_file_inode(&NewInode {
            parent: parent.0,
            id,
            name,
            mode: S_IFREG | (mode & 0o7777),
            owner: uid,
            group: gid,
            times: self.times_for(times),
            internal_flags: if hole_blocks > 0 { INODE_IS_SPARSE } else { 0 },
            nlink: 1,
            dstream: (len > 0).then_some((len, plan.total * bs)),
        });
        if hole_blocks > 0 {
            ino.set_field(Field {
                kind: X_SPARSE_BYTES,
                flags: SPARSE_FIELD_FLAGS,
                data: (hole_blocks * bs).to_le_bytes().to_vec(),
            });
        }
        self.put_inode(id, &ino, PutMode::Insert)?;
        for (logical, flen, paddr) in &records {
            let value = self.extent_value(*flen, *paddr);
            self.fs_put(&extent_key(id, *logical), &value, PutMode::Insert)?;
        }
        for e in &extents {
            self.extref_add(e.paddr, e.count, id)?;
        }
        if !records.is_empty() {
            self.fs_put(&key(id, T_DSTREAM_ID), &1u32.to_le_bytes(), PutMode::Insert)?;
        }
        self.add_drec(parent.0, name, id, DT_REG)?;
        self.touch_parent(parent.0, &mut pino, 1)?;
        self.sb_add(SB_NUM_FILES, 1);
        Ok(NodeId(id))
    }
}

#[cfg(test)]
mod tests;
