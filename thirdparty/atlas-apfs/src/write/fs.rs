// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A volume under change and the operations on its file-system records
//! (design `y3-apfs-write.md` §6, §7.1): create a folder or a file, remove,
//! rename and move, overwrite.
//!
//! [`VolState`] is one volume's writer state inside the open transaction: its
//! object map, its file-system tree and extent reference tree, and a working
//! copy of its superblock (the counters change here and are written at the
//! commit, `tx.rs`). [`Op`] is one operation's view: the container's
//! services plus that state. Every check that can fail runs **before** the
//! first tree change; a failure after one (an I/O error, damage) drops the
//! whole transaction (`ContainerWriter::operate`).
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::cmp::Ordering;
use std::ops::ControlFlow;
use std::sync::Arc;

use super::btree::{Config, Ctx, KeyCmp, PutMode, Rec, TreeWriter, VirtualMap};
use super::encrypted::CRYPTO_SW_ID;
use super::hash::{self, NameRules};
use super::omap::OmapWriter;
use super::recs::*;
use super::spaceman::Extent;
use super::tx::{BlockDelta, Io};
use crate::btree::Layout;
use crate::bytes::{le_u16, le_u32, le_u64};
use crate::crypt::VolumeCipher;
use crate::object::{OBJ_PHYSICAL, TYPE_FSTREE};
use crate::records::{DT_DIR, DT_REG, OBJ_ID_MASK};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::fs::{NewTimes, NodeId};
use atlas_fs_core::io::block::BlockTarget;

/// `o_subtype` of the extent reference tree's nodes.
const SUBTYPE_EXTENTREF: u16 = 0xF;

// Offsets in the volume superblock (`apfs_superblock_t`).
pub(crate) const SB_ALLOC_COUNT: usize = 88;
pub(crate) const SB_OMAP_OID: usize = 128;
pub(crate) const SB_ROOT_TREE_OID: usize = 136;
pub(crate) const SB_EXTREF_OID: usize = 144;
pub(crate) const SB_NEXT_OBJ_ID: usize = 176;
pub(crate) const SB_NUM_FILES: usize = 184;
pub(crate) const SB_NUM_DIRS: usize = 192;
pub(crate) const SB_NUM_SYMLINKS: usize = 200;
pub(crate) const SB_NUM_OTHER: usize = 208;
pub(crate) const SB_BLOCKS_ALLOCED: usize = 224;
pub(crate) const SB_BLOCKS_FREED: usize = 232;
pub(crate) const SB_LAST_MOD: usize = 256;
pub(crate) const SB_INCOMPAT: usize = 56;
pub(crate) const SB_QUOTA: usize = 80;

const INCOMPAT_CASE_INSENSITIVE: u64 = 0x1;
const INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 0x8;

/// The root folder's object id.
pub(crate) const ROOT_ID: u64 = 2;
/// The id of the private directory and the last id the file system reserves.
const FIRST_USER_ID: u64 = 16;

fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "file-system tree",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

const LOCKED: &str = "This volume is locked: unlock it to write to it";
const NO_CRYPTO_RECORD: &str =
    "This encrypted volume has no encryption record Disk Atlas knows: write it on a Mac";

/// Offset of `apfs_fs_flags` in the volume superblock.
const SB_FS_FLAGS: usize = 264;
/// `APFS_FS_UNENCRYPTED`.
const FS_UNENCRYPTED: u64 = 0x1;

/// True when the volume superblock `sb` does not say it is unencrypted.
pub(crate) fn is_encrypted(sb: &[u8]) -> bool {
    le_u64(sb, SB_FS_FLAGS).is_none_or(|flags| flags & FS_UNENCRYPTED == 0)
}

/// What writing an unlocked encrypted volume needs.
pub(crate) struct VolCrypt {
    /// The cipher the volume was unlocked with.
    pub cipher: Arc<VolumeCipher>,
    /// The protection class new files get: the one in the volume's
    /// software encryption record.
    pub class: u32,
}

/// The protection class of the software encryption record `value`
/// (`j_crypto_val_t`: a reference count, then the wrapped state with its major
/// version, class and wrapped-key length). `None` for a record of another
/// version, with a key of its own, or without a class.
pub(crate) fn software_class(value: &[u8]) -> Option<u32> {
    let major = le_u16(value, 4)?;
    let class = le_u32(value, 12)?;
    let key_len = le_u16(value, 22)?;
    (major == 5 && key_len == 0 && class & 0x1F != 0).then_some(class)
}

/// One volume under change.
pub(crate) struct VolState {
    pub oid: u64,
    /// The superblock as this transaction has it; written at the commit.
    pub sb: Vec<u8>,
    pub omap: OmapWriter,
    pub fs: TreeWriter,
    pub extref: TreeWriter,
    pub rules: NameRules,
    pub delta: BlockDelta,
    /// Tree changes made so far (an operation that fails after the first
    /// one cannot be undone: the transaction is dropped).
    pub mutations: u64,
    /// Set for an encrypted volume that was unlocked for writing.
    pub crypt: Option<VolCrypt>,
}

/// Offsets of `apfs_modified_by[8]` (48 bytes each: id, time, last xid).
const SB_MODIFIED_BY: usize = 320;
const MODIFIED_BY_LEN: usize = 48;
const MODIFIED_BY_COUNT: usize = 8;
/// What the newest entry's id starts with when this writer made it.
const WRITER_ID: &str = "disk-atlas";

/// Records that this writer changed the volume at `xid`: the newest entry of
/// the history is ours (updated in place when it already is, else the older
/// ones shift down and the oldest is dropped, as every APFS implementation
/// does), and the modification time moves (design §6.1).
pub(crate) fn stamp_modified(sb: &mut [u8], xid: u64, now_ns: u64) {
    let at = SB_MODIFIED_BY;
    let ours = sb.get(at..at + WRITER_ID.len()) == Some(WRITER_ID.as_bytes());
    if !ours {
        sb.copy_within(
            at..at + MODIFIED_BY_LEN * (MODIFIED_BY_COUNT - 1),
            at + MODIFIED_BY_LEN,
        );
        sb[at..at + MODIFIED_BY_LEN].fill(0);
        let id = format!("{WRITER_ID} {}", env!("CARGO_PKG_VERSION"));
        let n = id.len().min(31);
        sb[at..at + n].copy_from_slice(&id.as_bytes()[..n]);
    }
    sb[at + 32..at + 40].copy_from_slice(&now_ns.to_le_bytes());
    sb[at + 40..at + 48].copy_from_slice(&xid.to_le_bytes());
    sb[SB_LAST_MOD..SB_LAST_MOD + 8].copy_from_slice(&now_ns.to_le_bytes());
}

pub(crate) fn rules_of(sb: &[u8]) -> NameRules {
    let flags = le_u64(sb, SB_INCOMPAT).unwrap_or(0);
    NameRules {
        hashed: flags & (INCOMPAT_CASE_INSENSITIVE | INCOMPAT_NORMALIZATION_INSENSITIVE) != 0,
        case_fold: flags & INCOMPAT_CASE_INSENSITIVE != 0,
    }
}

pub(crate) fn fs_config(rules: NameRules, cipher: Option<Arc<VolumeCipher>>) -> Config {
    Config {
        layout: Layout::Variable,
        virtual_tree: true,
        storage: 0,
        subtype: TYPE_FSTREE,
        cmp: fs_comparator(rules),
        structure: "file-system tree",
        cipher,
    }
}

pub(crate) fn extref_config() -> Config {
    let cmp: KeyCmp = Arc::new(|a: &[u8], b: &[u8]| {
        (le_u64(a, 0).unwrap_or(0) & OBJ_ID_MASK).cmp(&(le_u64(b, 0).unwrap_or(0) & OBJ_ID_MASK))
    });
    Config {
        layout: Layout::Variable,
        virtual_tree: false,
        storage: OBJ_PHYSICAL,
        subtype: SUBTYPE_EXTENTREF,
        cmp,
        structure: "extent reference tree",
        cipher: None,
    }
}

impl VolState {
    /// Opens the volume whose superblock is `sb`. An encrypted one needs the
    /// `cipher` it was unlocked with: without it nothing of it is read as a
    /// tree, let alone written.
    pub(crate) fn load(
        io: &mut Io<'_>,
        oid: u64,
        sb: Vec<u8>,
        cipher: Option<Arc<VolumeCipher>>,
    ) -> Result<Self> {
        let cipher = match (is_encrypted(&sb), cipher) {
            (false, _) => None,
            (true, Some(cipher)) => Some(cipher),
            (true, None) => return Err(super::tx::read_only(LOCKED)),
        };
        let rules = rules_of(&sb);
        let omap_paddr = le_u64(&sb, SB_OMAP_OID).unwrap_or(0);
        let mut omap = OmapWriter::open(io, omap_paddr)?;
        let fs = {
            let mut ctx = Ctx {
                io,
                map: Some(&mut omap as &mut dyn VirtualMap),
            };
            TreeWriter::open(
                &mut ctx,
                fs_config(rules, cipher.clone()),
                le_u64(&sb, SB_ROOT_TREE_OID).unwrap_or(0),
            )?
        };
        let extref_root = le_u64(&sb, SB_EXTREF_OID).unwrap_or(0);
        if extref_root == 0 {
            return Err(Error::unsupported(
                "a volume without an extent reference tree",
            ));
        }
        let extref = {
            let mut ctx = Ctx { io, map: None };
            TreeWriter::open(&mut ctx, extref_config(), extref_root)?
        };
        let crypt = match cipher {
            Some(cipher) => {
                let mut ctx = Ctx {
                    io,
                    map: Some(&mut omap as &mut dyn VirtualMap),
                };
                let mut fs = fs;
                let record = fs.get(&mut ctx, &key(CRYPTO_SW_ID, T_CRYPTO_STATE))?;
                let class = record
                    .as_deref()
                    .and_then(software_class)
                    .ok_or_else(|| super::tx::read_only(NO_CRYPTO_RECORD))?;
                return Ok(Self {
                    oid,
                    sb,
                    omap,
                    fs,
                    extref,
                    rules,
                    delta: BlockDelta::default(),
                    mutations: 0,
                    crypt: Some(VolCrypt { cipher, class }),
                });
            }
            None => None,
        };
        Ok(Self {
            oid,
            sb,
            omap,
            fs,
            extref,
            rules,
            delta: BlockDelta::default(),
            mutations: 0,
            crypt,
        })
    }

    pub(crate) fn end_transaction(&mut self) {
        self.omap.end_transaction();
        self.fs.end_transaction();
        self.extref.end_transaction();
        self.delta = BlockDelta::default();
        self.mutations = 0;
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.mutations > 0
    }
}

/// One operation's view of the container and a volume.
pub(crate) struct Op<'a> {
    pub io: Io<'a>,
    pub vol: &'a mut VolState,
    pub target: &'a dyn BlockTarget,
    /// The time the operation takes as now, nanoseconds since 1970.
    pub now: u64,
}

impl Op<'_> {
    pub(crate) fn fs_get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let v = &mut *self.vol;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: Some(&mut v.omap as &mut dyn VirtualMap),
        };
        v.fs.get(&mut ctx, key)
    }

    pub(crate) fn fs_put(&mut self, key: &[u8], val: &[u8], mode: PutMode) -> Result<()> {
        let v = &mut *self.vol;
        v.mutations += 1;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: Some(&mut v.omap as &mut dyn VirtualMap),
        };
        v.fs.put(&mut ctx, key, Some(val), mode).map(|_| ())
    }

    pub(crate) fn fs_remove(&mut self, key: &[u8]) -> Result<bool> {
        let v = &mut *self.vol;
        v.mutations += 1;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: Some(&mut v.omap as &mut dyn VirtualMap),
        };
        v.fs.remove(&mut ctx, key)
    }

    /// Calls `f` with every record from the first not less than `from` (a
    /// key) while `f` says to continue.
    pub(crate) fn fs_scan(
        &mut self,
        from: &[u8],
        f: &mut dyn FnMut(&Rec) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let v = &mut *self.vol;
        let cmp = v.fs_cmp_fn();
        let mut ctx = Ctx {
            io: &mut self.io,
            map: Some(&mut v.omap as &mut dyn VirtualMap),
        };
        let mut seek = |k: &[u8]| cmp(k, from);
        v.fs.scan(&mut ctx, &mut seek, &mut |r| Ok(f(r)?.is_continue()))
    }

    pub(crate) fn extref_put(&mut self, key: &[u8], val: &[u8], mode: PutMode) -> Result<()> {
        let v = &mut *self.vol;
        v.mutations += 1;
        let mut ctx = Ctx {
            io: &mut self.io,
            map: None,
        };
        v.extref.put(&mut ctx, key, Some(val), mode).map(|_| ())
    }

    // ---- records -------------------------------------------------------

    pub(crate) fn inode(&mut self, id: u64) -> Result<Option<Ino>> {
        match self.fs_get(&key(id, T_INODE))? {
            Some(v) => Ok(Some(Ino::parse(&v)?)),
            None => Ok(None),
        }
    }

    pub(crate) fn need_inode(&mut self, id: u64) -> Result<Ino> {
        self.inode(id)?.ok_or(Error::NotFound { node: id })
    }

    pub(crate) fn put_inode(&mut self, id: u64, ino: &Ino, mode: PutMode) -> Result<()> {
        self.fs_put(&key(id, T_INODE), &ino.to_bytes(), mode)
    }

    /// The directory record of `name` in `parent`: (inode id, `DT_*`).
    /// Names that fold to the same text are one name (design §5.4).
    pub(crate) fn lookup(&mut self, parent: u64, name: &str) -> Result<Option<(u64, u16)>> {
        let rules = self.vol.rules;
        let from = hash::drec_key(parent, name, rules);
        // Records with the same hash are adjacent (the hash is the high part
        // of the word the keys order by).
        let want_hash = hash::len_and_hash(name, rules.case_fold) >> 10;
        let mut found = None;
        let head = (parent | (u64::from(T_DIR_REC) << 60)).to_le_bytes();
        let mut start = head.to_vec();
        start.extend_from_slice(&(want_hash << 10).to_le_bytes());
        let _ = from;
        self.fs_scan(&start, &mut |r| {
            if r.key.get(..8) != Some(&head[..]) {
                return Ok(ControlFlow::Break(()));
            }
            let word = le_u32(&r.key, 8).unwrap_or(0);
            if rules.hashed && word >> 10 != want_hash {
                return Ok(ControlFlow::Break(()));
            }
            let stored = crate::records::drec_name(&r.key, rules.hashed)
                .map(crate::records::name_text)
                .unwrap_or_default();
            if hash::same_name(&stored, name, rules) {
                let v = r.val.as_deref().unwrap_or_default();
                let rec =
                    crate::records::DirRec::parse(v).ok_or_else(|| bad("directory record"))?;
                found = Some((rec.file_id, rec.kind));
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(found)
    }

    /// True when the folder has any directory record.
    pub(crate) fn has_children(&mut self, dir: u64) -> Result<bool> {
        let head = (dir | (u64::from(T_DIR_REC) << 60)).to_le_bytes();
        let mut any = false;
        self.fs_scan(&head, &mut |r| {
            any = r.key.get(..8) == Some(&head[..]);
            Ok(ControlFlow::Break(()))
        })?;
        Ok(any)
    }

    // ---- counters ------------------------------------------------------

    pub(crate) fn sb_add(&mut self, at: usize, by: i64) {
        let cur = le_u64(&self.vol.sb, at).unwrap_or(0);
        let new = cur.saturating_add_signed(by);
        self.vol.sb[at..at + 8].copy_from_slice(&new.to_le_bytes());
    }

    pub(crate) fn sb_get(&self, at: usize) -> u64 {
        le_u64(&self.vol.sb, at).unwrap_or(0)
    }

    /// The next file-system object id.
    pub(crate) fn new_id(&mut self) -> Result<u64> {
        let id = self.sb_get(SB_NEXT_OBJ_ID);
        if !(FIRST_USER_ID..(1 << 59)).contains(&id) {
            return Err(bad("object ids are used up"));
        }
        self.sb_add(SB_NEXT_OBJ_ID, 1);
        Ok(id)
    }

    pub(crate) fn times_for(&self, t: &NewTimes) -> [u64; 4] {
        let ns = |t: Option<atlas_fs_core::fs::Timestamp>| {
            t.map_or(self.now, |t| u64::try_from(t.unix_nanos()).unwrap_or(0))
        };
        let created = ns(t.created);
        let modified = ns(t.modified);
        [created, modified, self.now, self.now]
    }

    // ---- operations ----------------------------------------------------

    /// A new empty folder (design §6.1).
    pub(crate) fn create_dir(
        &mut self,
        parent: NodeId,
        name: &str,
        owner: Option<(u32, u32, u16)>,
        times: &NewTimes,
    ) -> Result<NodeId> {
        self.check_new_name(parent.0, name)?;
        let mut pino = self.need_inode(parent.0)?;
        if !pino.is_dir() {
            return Err(Error::NotADirectory { node: parent.0 });
        }
        let id = self.new_id()?;
        let (uid, gid, mode) = owner.unwrap_or((pino.u32_at(I_OWNER), pino.u32_at(I_GROUP), 0o755));
        let ino = NewInode {
            parent: parent.0,
            id,
            name,
            mode: S_IFDIR | (mode & 0o7777),
            owner: uid,
            group: gid,
            times: self.times_for(times),
            internal_flags: 0,
            nlink: 0,
            dstream: None,
        }
        .build();
        self.put_inode(id, &ino, PutMode::Insert)?;
        self.add_drec(parent.0, name, id, DT_DIR)?;
        self.touch_parent(parent.0, &mut pino, 1)?;
        self.sb_add(SB_NUM_DIRS, 1);
        Ok(NodeId(id))
    }

    /// Refuses a change in or below a folder that keeps directory statistics
    /// (`INODE_MAINTAIN_DIR_STATS`): their record (children, total size, a
    /// chained key, a generation) is not written by this writer, and macOS
    /// keeps it exact up the tree. `apfsck` is silent on a stale one (it
    /// checks the flag, not the numbers), so the writer says no instead of
    /// leaving numbers that are wrong. Walks from `folder` to the root.
    pub(crate) fn check_no_dir_stats(&mut self, folder: u64) -> Result<()> {
        let mut at = folder;
        for _ in 0..4096 {
            if at < FIRST_USER_ID && at != ROOT_ID {
                return Ok(());
            }
            let ino = self.need_inode(at)?;
            if ino.u64_at(I_FLAGS) & INODE_MAINTAIN_DIR_STATS != 0 {
                return Err(super::tx::read_only(
                    "This folder keeps statistics that Disk Atlas does not update yet: change it on a Mac",
                ));
            }
            if at == ROOT_ID {
                return Ok(());
            }
            at = ino.parent();
        }
        Err(bad("folders nested without end"))
    }

    /// Fails before any change when `name` cannot be created in `parent`.
    pub(crate) fn check_new_name(&mut self, parent: u64, name: &str) -> Result<()> {
        self.check_no_dir_stats(parent)?;
        if let Some(why) = hash::name_problem(name, self.vol.rules) {
            return Err(Error::InvalidName { reason: why.into() });
        }
        if !self.vol.rules.hashed {
            return Err(super::tx::read_only(
                "This volume tells names apart by case and normalisation, which Disk Atlas does not write yet",
            ));
        }
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::AlreadyExists {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    pub(crate) fn add_drec(&mut self, parent: u64, name: &str, id: u64, dt: u16) -> Result<()> {
        let k = hash::drec_key(parent, name, self.vol.rules);
        let v = drec_value(id, self.now, dt);
        self.fs_put(&k, &v, PutMode::Insert)
    }

    /// The parent's child count changes by `by` and its times move.
    pub(crate) fn touch_parent(&mut self, id: u64, ino: &mut Ino, by: i32) -> Result<()> {
        ino.set_nchildren(ino.nchildren().saturating_add(by));
        ino.set_u64(I_MOD, self.now);
        ino.set_u64(I_CHANGE, self.now);
        self.put_inode(id, ino, PutMode::Replace)
    }
}

impl VolState {
    pub(crate) fn fs_cmp_fn(&self) -> KeyCmp {
        fs_comparator(self.rules)
    }
}

#[allow(dead_code)]
fn unused(_: Ordering, _: Extent, _: u16) {
    let _ = DT_REG;
}

#[cfg(test)]
pub(crate) mod tests;
