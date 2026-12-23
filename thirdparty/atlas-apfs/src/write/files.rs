// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Files: the extent reference tree (design `y3-apfs-write.md` §7.1), data,
//! and create, remove, rename and overwrite (§6.1).
//!
//! Order inside an operation: everything that can fail without changing a
//! tree (names, duplicates, space, the data itself written into its new
//! blocks) comes first; the record changes come last, so a failure before
//! them leaves the open transaction as it was.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::io::Read;
use std::ops::ControlFlow;

use super::btree::{Ctx, PutMode, Rec};
use super::fs::{
    Op, ROOT_ID, SB_ALLOC_COUNT, SB_NUM_DIRS, SB_NUM_FILES, SB_NUM_OTHER, SB_NUM_SYMLINKS,
};
use super::hash;
use super::recs::*;
use super::spaceman::Extent;
use super::tx::read_only;
use crate::bytes::{le_u16, le_u32, le_u64};
use crate::records::{DT_DIR, DT_REG, FEXT_LEN_MASK, OBJ_ID_MASK, UF_COMPRESSED};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, IoContext, Location, Result};
use atlas_fs_core::fs::{NewTimes, NodeId};

/// Extents a file may have (design §5.1: "too fragmented" past this).
const MAX_FILE_EXTENTS: usize = 4096;
/// Blocks kept free beside a file's data for the records and tree nodes.
const METADATA_HEADROOM: u64 = 64;
/// Bytes read and written at a time.
const CHUNK_BYTES: usize = 2 << 20;

// Test switch: free ranges without a live record (the rule this writer must not follow).
#[cfg(test)]
thread_local! {
    pub(crate) static FREE_UNCOVERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// A block is shared at most this many times (far below `i32::MAX`).
const MAX_REFCNT: i32 = 1 << 24;
/// Extent reference kinds (`APFS_KIND_*`).
const KIND_NEW: u64 = 1;
/// A change to blocks a snapshot holds (the count is a delta).
const KIND_UPDATE: u64 = 2;
/// `OWNING_OBJ_ID_INVALID` (~0): the owner of a record that only counts.
const OWNING_OBJ_ID_INVALID: u64 = u64::MAX;
/// The extent type of a physical extent record's key.
const T_EXTENT: u8 = 2;
const INODE_HAS_UNCOMPRESSED_SIZE: u64 = 0x0004_0000;
const XATTR_DATA_STREAM: u16 = 0x1;
const DECMPFS: &str = "com.apple.decmpfs";
const RESOURCE_FORK: &str = "com.apple.ResourceFork";

fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "file-system tree",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// One extent reference record, parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExtRef {
    pub start: u64,
    pub len: u64,
    pub kind: u64,
    pub owner: u64,
    pub refcnt: i32,
}

impl ExtRef {
    pub fn parse(key: &[u8], val: &[u8]) -> Result<Self> {
        let w = le_u64(val, 0).ok_or_else(|| bad("extent reference is too short"))?;
        Ok(Self {
            start: le_u64(key, 0).ok_or_else(|| bad("extent reference key"))? & OBJ_ID_MASK,
            len: w & OBJ_ID_MASK,
            kind: w >> 60,
            owner: le_u64(val, 8).ok_or_else(|| bad("extent reference is too short"))?,
            refcnt: le_u32(val, 16)
                .ok_or_else(|| bad("extent reference is too short"))?
                .cast_signed(),
        })
    }

    pub fn key(&self) -> Vec<u8> {
        key(self.start, T_EXTENT)
    }

    pub fn value(&self) -> Vec<u8> {
        let mut v = (self.len | (self.kind << 60)).to_le_bytes().to_vec();
        v.extend_from_slice(&self.owner.to_le_bytes());
        v.extend_from_slice(&self.refcnt.cast_unsigned().to_le_bytes());
        v
    }

    pub fn end(&self) -> u64 {
        self.start + self.len
    }
}

/// A file extent record, parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileExt {
    pub logical: u64,
    pub len: u64,
    pub flags: u64,
    pub paddr: u64,
}

impl Op<'_> {
    fn bs(&self) -> u64 {
        u64::from(self.io.blocks.block_size)
    }

    // ---- the extent reference tree --------------------------------------

    fn extref_last_le(&mut self, paddr: u64) -> Result<Option<ExtRef>> {
        let v = &mut *self.vol;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: None,
        };
        match v.extref.last_le(&mut ctx, &key(paddr, T_EXTENT))? {
            Some(Rec { key, val }) => Ok(Some(ExtRef::parse(&key, &val.unwrap_or_default())?)),
            None => Ok(None),
        }
    }

    fn extref_next_start(&mut self, after: u64) -> Result<Option<u64>> {
        let v = &mut *self.vol;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: None,
        };
        let from = key(after, T_EXTENT);
        let cmp = |k: &[u8]| {
            (le_u64(k, 0).unwrap_or(0) & OBJ_ID_MASK)
                .cmp(&(le_u64(&from, 0).unwrap_or(0) & OBJ_ID_MASK))
        };
        let mut found = None;
        v.extref.scan(&mut ctx, &mut |k| cmp(k), &mut |r| {
            found = le_u64(&r.key, 0).map(|w| w & OBJ_ID_MASK);
            Ok(false)
        })?;
        Ok(found)
    }

    fn extref_remove(&mut self, start: u64) -> Result<()> {
        let v = &mut *self.vol;
        v.mutations += 1;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: None,
        };
        v.extref.remove(&mut ctx, &key(start, T_EXTENT)).map(|_| ())
    }

    /// Records a new run of blocks, owned by `owner`, with one reference.
    pub(crate) fn extref_add(&mut self, paddr: u64, blocks: u64, owner: u64) -> Result<()> {
        let r = ExtRef {
            start: paddr,
            len: blocks,
            kind: KIND_NEW,
            owner,
            refcnt: 1,
        };
        self.extref_put(&r.key(), &r.value(), PutMode::Insert)
    }

    /// One reference to `[paddr, paddr + blocks)` goes away (design §7.1).
    /// See [`Self::extref_adjust`].
    pub(crate) fn extref_release(&mut self, paddr: u64, blocks: u64) -> Result<()> {
        self.extref_adjust(paddr, blocks, -1)
    }

    /// One more reference to `[paddr, paddr + blocks)` (a clone shares the
    /// blocks). See [`Self::extref_adjust`].
    pub(crate) fn extref_retain(&mut self, paddr: u64, blocks: u64) -> Result<()> {
        self.extref_adjust(paddr, blocks, 1)
    }

    /// A range with no live reference record is a snapshot's only on a volume
    /// that has snapshots; on any other it is damage, and nothing is made up.
    fn need_snapshot(&self) -> Result<()> {
        if self.vol.omap.newest_snapshot() == 0 {
            return Err(bad("a data extent without a reference record"));
        }
        Ok(())
    }

    /// Checks, before any change, that sharing `[paddr, paddr + blocks)` once
    /// more stays inside what the records can count.
    pub(crate) fn extref_check_share(&mut self, paddr: u64, blocks: u64) -> Result<()> {
        let end = paddr
            .checked_add(blocks)
            .filter(|&e| e <= self.io.blocks.block_count)
            .ok_or_else(|| bad("extent range"))?;
        let mut at = paddr;
        while at < end {
            match self.extref_last_le(at)?.filter(|r| r.end() > at) {
                Some(r) => {
                    if r.refcnt == 0 || r.len == 0 || (r.kind == KIND_NEW && r.refcnt < 0) {
                        return Err(bad("extent reference count"));
                    }
                    if r.refcnt >= MAX_REFCNT {
                        return Err(Error::unsupported("sharing a block this many times"));
                    }
                    at = r.end();
                }
                // No live record: a snapshot holds the range (see `extref_adjust`).
                None => {
                    self.need_snapshot()?;
                    at = self.extref_next_start(at)?.map_or(end, |n| n.min(end));
                }
            }
        }
        Ok(())
    }

    /// Changes the reference count of `[paddr, paddr + blocks)` by `delta`
    /// (+1 or -1), splitting records where only part is covered.
    ///
    /// - A range with a record of kind NEW (born after the newest snapshot, or
    ///   on a volume without snapshots): its count changes; at 0 the range is
    ///   removed and its blocks are given back.
    /// - A range with **no** record belongs to a snapshot (its references are
    ///   in the snapshot's own tree). The change is recorded as a record of
    ///   kind UPDATE with the owner `OWNING_OBJ_ID_INVALID` and the *delta* as
    ///   its count (measured with `apfsck`, design "Changes during build",
    ///   A6: without it a removed or replaced file is "bad reference count").
    ///   Nothing is freed: the snapshot still reaches the blocks.
    /// - A range with an UPDATE record: its delta moves; at 0 the record goes.
    fn extref_adjust(&mut self, paddr: u64, blocks: u64, delta: i32) -> Result<()> {
        let end = paddr
            .checked_add(blocks)
            .filter(|&e| e <= self.io.blocks.block_count)
            .ok_or_else(|| bad("extent range"))?;
        let mut at = paddr;
        while at < end {
            let Some(rec) = self.extref_last_le(at)?.filter(|r| r.end() > at) else {
                self.need_snapshot()?;
                let next = self.extref_next_start(at)?.map_or(end, |n| n.min(end));
                #[cfg(test)]
                if FREE_UNCOVERED.with(std::cell::Cell::get) && delta < 0 {
                    // The wrong rule, for the tests that prove the checkers notice it.
                    self.io.give_blocks(at, next - at)?;
                    at = next;
                    continue;
                }
                let r = ExtRef {
                    start: at,
                    len: next - at,
                    kind: KIND_UPDATE,
                    owner: OWNING_OBJ_ID_INVALID,
                    refcnt: delta,
                };
                self.extref_put(&r.key(), &r.value(), PutMode::Insert)?;
                at = next;
                continue;
            };
            if rec.refcnt == 0 || rec.len == 0 || (rec.kind == KIND_NEW && rec.refcnt < 0) {
                return Err(bad("extent reference count"));
            }
            if delta > 0 && rec.refcnt >= MAX_REFCNT {
                return Err(Error::unsupported("sharing a block this many times"));
            }
            let cut_end = rec.end().min(end);
            self.extref_remove(rec.start)?;
            let piece = |start: u64, end: u64, refcnt: i32| ExtRef {
                start,
                len: end - start,
                refcnt,
                ..rec
            };
            let mut pieces = Vec::with_capacity(3);
            if rec.start < at {
                pieces.push(piece(rec.start, at, rec.refcnt));
            }
            let now = rec.refcnt + delta;
            if now != 0 {
                pieces.push(piece(at, cut_end, now));
            } else if rec.kind == KIND_NEW {
                self.io.give_blocks(at, cut_end - at)?;
            }
            if cut_end < rec.end() {
                pieces.push(piece(cut_end, rec.end(), rec.refcnt));
            }
            for p in pieces {
                self.extref_put(&p.key(), &p.value(), PutMode::Insert)?;
            }
            at = cut_end;
        }
        Ok(())
    }

    // ---- records of a stream ---------------------------------------------

    /// The file extent records of the stream `id`.
    pub(crate) fn file_extents(&mut self, id: u64) -> Result<Vec<FileExt>> {
        let mut out = Vec::new();
        let from = extent_key(id, 0);
        let head = from[..8].to_vec();
        self.fs_scan(&from, &mut |r| {
            if r.key.get(..8) != Some(&head[..]) {
                return Ok(ControlFlow::Break(()));
            }
            let v = r.val.as_deref().unwrap_or_default();
            let w = le_u64(v, 0).ok_or_else(|| bad("file extent is too short"))?;
            out.push(FileExt {
                logical: le_u64(&r.key, 8).ok_or_else(|| bad("file extent key"))?,
                len: w & FEXT_LEN_MASK,
                flags: w >> 56,
                paddr: le_u64(v, 8).ok_or_else(|| bad("file extent is too short"))?,
            });
            if out.len() > 4_000_000 {
                return Err(bad("a stream with too many extents"));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }

    /// Every record of `id` of one type: (key, value).
    pub(crate) fn records_of(&mut self, id: u64, kind: u8) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let from = key(id, kind);
        self.fs_scan(&from, &mut |r| {
            if r.key.get(..8) != Some(&from[..]) {
                return Ok(ControlFlow::Break(()));
            }
            out.push((r.key.clone(), r.val.clone().unwrap_or_default()));
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }

    /// Releases every extent of the stream `id`: its file extent records go,
    /// its blocks through the extent reference tree, and its stream record.
    pub(crate) fn release_stream(&mut self, id: u64) -> Result<()> {
        for e in self.file_extents(id)? {
            self.fs_remove(&extent_key(id, e.logical))?;
            if e.paddr != 0 {
                self.extref_release(e.paddr, e.len / self.bs())?;
            }
        }
        self.drop_stream_ref(id)
    }

    /// One reference to the stream record of `id` goes away.
    fn drop_stream_ref(&mut self, id: u64) -> Result<()> {
        let k = key(id, T_DSTREAM_ID);
        if let Some(v) = self.fs_get(&k)? {
            let n = le_u32(&v, 0).unwrap_or(1);
            if n > 1 {
                self.fs_put(&k, &(n - 1).to_le_bytes(), PutMode::Replace)?;
            } else {
                self.fs_remove(&k)?;
            }
        }
        Ok(())
    }

    /// The key of the directory record that names `id` in `parent`. The
    /// inode's own name is the hint; a folder without it is scanned.
    fn drec_key_of(&mut self, parent: u64, id: u64, hint: Option<&str>) -> Result<Option<Vec<u8>>> {
        let rules = self.vol.rules;
        let head = (parent | (u64::from(T_DIR_REC) << 60)).to_le_bytes();
        let mut passes: Vec<(Vec<u8>, Option<u32>)> = Vec::new();
        if let Some(name) = hint {
            let h = hash::len_and_hash(name, rules.case_fold) >> 10;
            let mut from = head.to_vec();
            from.extend_from_slice(&(h << 10).to_le_bytes());
            passes.push((from, Some(h)));
        }
        passes.push((head.to_vec(), None));
        for (from, same_hash) in passes {
            let mut found = None;
            self.fs_scan(&from, &mut |r| {
                if r.key.get(..8) != Some(&head[..]) {
                    return Ok(ControlFlow::Break(()));
                }
                if let Some(h) = same_hash
                    && le_u32(&r.key, 8).unwrap_or(0) >> 10 != h
                {
                    return Ok(ControlFlow::Break(()));
                }
                let v = r.val.as_deref().unwrap_or_default();
                if le_u64(v, 0) == Some(id) {
                    found = Some(r.key.clone());
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(()))
            })?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    // ---- data ---------------------------------------------------------------

    /// Checks that `blocks` of data and the records fit: free space, the
    /// volume's quota, and that no volume holds a reserve (not written yet).
    pub(crate) fn check_room(&mut self, blocks: u64) -> Result<()> {
        let need = blocks.saturating_add(METADATA_HEADROOM);
        let free = self.io.free_blocks();
        if free < need {
            return Err(Error::NoSpace {
                needed: need,
                free,
                what: "volume full",
            });
        }
        let quota = self.sb_get(super::fs::SB_QUOTA);
        if quota != 0 && self.sb_get(SB_ALLOC_COUNT).saturating_add(need) > quota {
            return Err(Error::NoSpace {
                needed: need,
                free: quota.saturating_sub(self.sb_get(SB_ALLOC_COUNT)),
                what: "volume quota",
            });
        }
        Ok(())
    }

    /// Reads `len` bytes of `data` into the blocks of `extents` (the file's
    /// whole length, taken up front).
    fn write_stream(
        &mut self,
        extents: &[Extent],
        data: &mut dyn Read,
        len: u64,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let bs = self.bs();
        let chunk_blocks = (CHUNK_BYTES as u64 / bs).max(1);
        let mut buf = vec![0u8; (chunk_blocks * bs) as usize];
        let mut left = len;
        let mut done = 0u64;
        for e in extents {
            let mut b = 0;
            while b < e.count {
                let n = chunk_blocks.min(e.count - b);
                let span = (n * bs) as usize;
                let want = left.min(span as u64) as usize;
                let mut got = 0;
                while got < want {
                    match data.read(&mut buf[got..want]) {
                        Ok(0) => {
                            return Err(Error::io(
                                IoContext::Read {
                                    offset: done + got as u64,
                                    len: want as u64,
                                },
                                std::io::ErrorKind::UnexpectedEof.into(),
                            ));
                        }
                        Ok(k) => got += k,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            return Err(Error::io(
                                IoContext::Read {
                                    offset: done + got as u64,
                                    len: want as u64,
                                },
                                e,
                            ));
                        }
                    }
                }
                buf[want..span].fill(0);
                self.write_blocks(e.paddr + b, &mut buf[..span])?;
                left -= want as u64;
                done += want as u64;
                if progress(done).is_break() {
                    return Err(Error::Cancelled);
                }
                b += n;
            }
        }
        Ok(())
    }

    /// Takes the blocks for `len` bytes and fills them from `data`. On any
    /// failure the blocks go straight back.
    pub(crate) fn new_data(
        &mut self,
        len: u64,
        data: &mut dyn Read,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<Vec<Extent>> {
        let blocks = len.div_ceil(self.bs());
        if blocks == 0 {
            return Ok(Vec::new());
        }
        self.check_room(blocks)?;
        let extents = self.io.take_blocks(blocks, MAX_FILE_EXTENTS)?;
        if let Err(e) = self.write_stream(&extents, data, len, progress) {
            for x in &extents {
                // Nothing points at them yet: they go straight back.
                let _ = self.io.give_blocks(x.paddr, x.count);
            }
            return Err(e);
        }
        Ok(extents)
    }

    /// The records of a new or replaced data stream of `id`: file extents,
    /// extent references and the stream record.
    pub(crate) fn put_stream(&mut self, id: u64, extents: &[Extent], with_ref: bool) -> Result<()> {
        let bs = self.bs();
        let mut logical = 0u64;
        for e in extents {
            let value = self.extent_value(e.count * bs, e.paddr);
            self.fs_put(&extent_key(id, logical), &value, PutMode::Insert)?;
            self.extref_add(e.paddr, e.count, id)?;
            logical += e.count * bs;
        }
        if with_ref && !extents.is_empty() {
            self.fs_put(&key(id, T_DSTREAM_ID), &1u32.to_le_bytes(), PutMode::Insert)?;
        }
        Ok(())
    }

    // ---- the operations -------------------------------------------------------

    /// A new file with `len` bytes read from `data` (design §6.1).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_file(
        &mut self,
        parent: NodeId,
        name: &str,
        data: &mut dyn Read,
        len: u64,
        times: &NewTimes,
        owner: Option<(u32, u32, u16)>,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        self.check_new_name(parent.0, name)?;
        let mut pino = self.need_inode(parent.0)?;
        if !pino.is_dir() {
            return Err(Error::NotADirectory { node: parent.0 });
        }
        let extents = self.new_data(len, data, progress)?;
        let id = self.new_id()?;
        let blocks: u64 = extents.iter().map(|e| e.count).sum();
        let (uid, gid, mode) = owner.unwrap_or((pino.u32_at(I_OWNER), pino.u32_at(I_GROUP), 0o644));
        let ino = self.new_file_inode(&NewInode {
            parent: parent.0,
            id,
            name,
            mode: S_IFREG | (mode & 0o7777),
            owner: uid,
            group: gid,
            times: self.times_for(times),
            internal_flags: 0,
            nlink: 1,
            dstream: (len > 0).then_some((len, blocks * self.bs())),
        });
        self.put_inode(id, &ino, PutMode::Insert)?;
        self.put_stream(id, &extents, true)?;
        self.add_drec(parent.0, name, id, DT_REG)?;
        self.touch_parent(parent.0, &mut pino, 1)?;
        self.sb_add(SB_NUM_FILES, 1);
        Ok(NodeId(id))
    }

    /// Removes a file or an empty folder (design §6.1).
    pub(crate) fn remove(&mut self, node: NodeId) -> Result<()> {
        let id = node.0;
        if id < 16 {
            return Err(read_only("The volume's own folders cannot be removed"));
        }
        let ino = self.need_inode(id)?;
        if ino.nchildren() > 1 && !ino.is_dir() {
            return Err(Error::unsupported("removing an item with several names"));
        }
        if ino.is_dir() && (ino.nchildren() != 0 || self.has_children(id)?) {
            return Err(Error::NotEmpty);
        }
        let parent = ino.parent();
        self.check_no_dir_stats(parent)?;
        let mut pino = self.need_inode(parent)?;
        let dkey = self
            .drec_key_of(parent, id, ino.name().as_deref())?
            .ok_or_else(|| bad("an item without a directory record"))?;
        // Everything that is read comes before the first change.
        let xattrs = self.records_of(id, T_XATTR)?;
        let mut streams = Vec::new();
        for (_, v) in &xattrs {
            if le_u16(v, 0).unwrap_or(0) & XATTR_DATA_STREAM != 0 {
                streams.push(le_u64(v, 4).ok_or_else(|| bad("xattr stream record"))?);
            }
        }
        let own = ino.private_id();
        // An item with one name may still carry the sibling records of it.
        let sibs = if ino.is_dir() {
            Vec::new()
        } else {
            self.siblings(id)?
        };
        if sibs.len() > 1 {
            return Err(bad("an item with sibling links and one name"));
        }
        // Changes.
        self.fs_remove(&dkey)?;
        self.drop_siblings(id, &sibs)?;
        self.touch_parent(parent, &mut pino, -1)?;
        if ino.is_file() || ino.mode() & S_IFMT == S_IFLNK {
            self.release_stream(own)?;
        }
        for sid in streams {
            self.release_stream(sid)?;
        }
        for (k, _) in xattrs {
            self.fs_remove(&k)?;
        }
        self.fs_remove(&key(id, T_INODE))?;
        let counter = match ino.mode() & S_IFMT {
            S_IFDIR => SB_NUM_DIRS,
            S_IFREG => SB_NUM_FILES,
            S_IFLNK => SB_NUM_SYMLINKS,
            _ => SB_NUM_OTHER,
        };
        self.sb_add(counter, -1);
        Ok(())
    }

    /// Renames and moves in one call (design §6.1).
    pub(crate) fn rename(
        &mut self,
        node: NodeId,
        new_parent: NodeId,
        new_name: &str,
    ) -> Result<()> {
        let id = node.0;
        if id < 16 {
            return Err(read_only("The volume's own folders cannot be renamed"));
        }
        if let Some(why) = hash::name_problem(new_name, self.vol.rules) {
            return Err(Error::InvalidName { reason: why.into() });
        }
        let mut ino = self.need_inode(id)?;
        if ino.nchildren() > 1 && !ino.is_dir() {
            return Err(Error::unsupported("renaming an item with several names"));
        }
        let mut np = self.need_inode(new_parent.0)?;
        if !np.is_dir() {
            return Err(Error::NotADirectory { node: new_parent.0 });
        }
        let old_parent = ino.parent();
        self.check_no_dir_stats(old_parent)?;
        self.check_no_dir_stats(new_parent.0)?;
        if ino.is_dir() {
            // A folder cannot move into itself: walk up from the target.
            let mut at = new_parent.0;
            for _ in 0..4096 {
                if at == id {
                    return Err(Error::InvalidName {
                        reason: "A folder cannot be moved into itself".into(),
                    });
                }
                if at <= ROOT_ID {
                    break;
                }
                at = self.need_inode(at)?.parent();
            }
        }
        match self.lookup(new_parent.0, new_name)? {
            Some((other, _)) if other != id => {
                return Err(Error::AlreadyExists {
                    name: new_name.to_owned(),
                });
            }
            _ => {}
        }
        let old_key = self
            .drec_key_of(old_parent, id, ino.name().as_deref())?
            .ok_or_else(|| bad("an item without a directory record"))?;
        let old_val = match self.fs_get(&old_key)? {
            Some(v) => v,
            None => return Err(bad("a directory record vanished")),
        };
        let dt = le_u16(&old_val, 16).unwrap_or(0);
        // An item with one name may carry the sibling records of it: they follow the name.
        let sibling = drec_sibling(&old_val)?;
        let dt = if dt == 0 {
            if ino.is_dir() { DT_DIR } else { DT_REG }
        } else {
            dt
        };
        // Changes: the old record goes, the new one comes, the inode follows.
        self.fs_remove(&old_key)?;
        match sibling {
            Some(sid) => {
                let k = hash::drec_key(new_parent.0, new_name, self.vol.rules);
                self.fs_put(
                    &k,
                    &drec_value_linked(id, self.now, dt, sid),
                    PutMode::Insert,
                )?;
                self.fs_put(
                    &sibling_key(id, T_SIBLING_LINK, sid),
                    &sibling_link_value(new_parent.0, new_name),
                    PutMode::Replace,
                )?;
            }
            None => self.add_drec(new_parent.0, new_name, id, dt)?,
        }
        ino.set_u64(I_PARENT, new_parent.0);
        ino.set_name(new_name);
        ino.set_u64(I_CHANGE, self.now);
        self.put_inode(id, &ino, PutMode::Replace)?;
        if old_parent == new_parent.0 {
            np.set_u64(I_MOD, self.now);
            np.set_u64(I_CHANGE, self.now);
            self.put_inode(new_parent.0, &np, PutMode::Replace)?;
        } else {
            let mut op = self.need_inode(old_parent)?;
            self.touch_parent(old_parent, &mut op, -1)?;
            let mut np = self.need_inode(new_parent.0)?;
            self.touch_parent(new_parent.0, &mut np, 1)?;
        }
        Ok(())
    }

    /// Replaces the data of a file (design §6.1): new blocks first, then the
    /// swap, then the old blocks are released.
    pub(crate) fn overwrite(
        &mut self,
        node: NodeId,
        data: &mut dyn Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let id = node.0;
        let mut ino = self.need_inode(id)?;
        if ino.is_dir() {
            return Err(Error::IsADirectory { node: id });
        }
        if !ino.is_file() {
            return Err(Error::unsupported("overwriting this kind of item"));
        }
        self.check_no_dir_stats(ino.parent())?;
        let extents = self.new_data(len, data, progress)?;
        let own = ino.private_id();
        let blocks: u64 = extents.iter().map(|e| e.count).sum();
        // A compressed file loses its compression data (design §6.1).
        let compressed = ino.u32_at(I_BSD) & UF_COMPRESSED != 0;
        let mut dropped = Vec::new();
        if compressed {
            for (k, v) in self.records_of(id, T_XATTR)? {
                let name = xattr_name_of(&k);
                if name == DECMPFS || name == RESOURCE_FORK {
                    if le_u16(&v, 0).unwrap_or(0) & XATTR_DATA_STREAM != 0 {
                        dropped.push((k, Some(le_u64(&v, 4).ok_or_else(|| bad("xattr stream"))?)));
                    } else {
                        dropped.push((k, None));
                    }
                }
            }
        }
        // Changes.
        self.release_stream(own)?;
        for (k, stream) in dropped {
            if let Some(sid) = stream {
                self.release_stream(sid)?;
            }
            self.fs_remove(&k)?;
        }
        self.put_stream(own, &extents, true)?;
        if len > 0 {
            self.set_data_stream(&mut ino, len, blocks * self.bs());
        } else {
            ino.fields.retain(|f| f.kind != X_DSTREAM);
        }
        // New data has no holes: the sparse marks of the old data go.
        ino.set_u64(I_FLAGS, ino.u64_at(I_FLAGS) & !INODE_IS_SPARSE);
        ino.fields.retain(|f| f.kind != X_SPARSE_BYTES);
        if compressed {
            ino.set_u32(I_BSD, ino.u32_at(I_BSD) & !UF_COMPRESSED);
            ino.set_u64(I_FLAGS, ino.u64_at(I_FLAGS) & !INODE_HAS_UNCOMPRESSED_SIZE);
            ino.set_u64(I_UNCOMP, 0);
        }
        let modified = times
            .modified
            .map_or(self.now, |t| u64::try_from(t.unix_nanos()).unwrap_or(0));
        ino.set_u64(I_MOD, modified);
        ino.set_u64(I_CHANGE, self.now);
        self.put_inode(id, &ino, PutMode::Replace)?;
        Ok(())
    }
}

/// Reads exactly `buf.len()` bytes from `data`; `base` is how many bytes of
/// the whole transfer came before (for the error's offset).
pub(crate) fn read_full(data: &mut dyn Read, buf: &mut [u8], base: u64) -> Result<()> {
    let mut got = 0;
    while got < buf.len() {
        match data.read(&mut buf[got..]) {
            Ok(0) => {
                return Err(Error::io(
                    IoContext::Read {
                        offset: base + got as u64,
                        len: buf.len() as u64,
                    },
                    std::io::ErrorKind::UnexpectedEof.into(),
                ));
            }
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(Error::io(
                    IoContext::Read {
                        offset: base + got as u64,
                        len: buf.len() as u64,
                    },
                    e,
                ));
            }
        }
    }
    Ok(())
}

/// An xattr key's name without the NUL.
pub(crate) fn xattr_name_of(k: &[u8]) -> String {
    let len = usize::from(le_u16(k, 8).unwrap_or(0));
    let name = k.get(10..10 + len).unwrap_or(&[]);
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end]).into_owned()
}
