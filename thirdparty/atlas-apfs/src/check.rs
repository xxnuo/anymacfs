// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Our own checker (design `y3-apfs-write.md` §9.1): reads a container the
//! way a second implementation would, from the disk alone, and reports
//! everything it finds wrong.
//!
//! Covered here (unit A3): every checkpoint in the descriptor ring (maps,
//! superblock, ephemeral objects), the container and volume object maps, the
//! trees of every volume (node structure, key order, index keys, root counts),
//! and the space: the chunk bitmaps against every block the newest checkpoint
//! reaches. The file-system record checks (links, counts, hashes, extent
//! references against file extents) come with the records, in unit A4.
//!
//! The check reads; it never writes, and does not need the container to be
//! writable.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::btree::{Layout, NodeSpec, read_node_with};
use crate::bytes::{le_u32, le_u64};
use crate::container::{Blocks, Container};
use crate::crypt::VolumeCipher;
use crate::object::{self, TYPE_FS, TYPE_OMAP};
use crate::omap::{OMAP_VAL_DELETED, OMAP_VAL_ENCRYPTED, Omap};
use crate::write::checkpoint::Rings;
use crate::write::fs::is_encrypted;
use crate::write::spaceman::SpacemanWriter;
use atlas_fs_core::error::Result;
use atlas_fs_core::io::block::BlockSource;

/// Subtype of an extent reference tree's nodes.
const SUBTYPE_EXTENTREF: u16 = 0xF;
/// Subtype of the file-system tree's nodes.
const SUBTYPE_FSTREE: u16 = 0xE;
/// Subtype of a snapshot metadata tree's nodes.
const SUBTYPE_SNAPMETA: u16 = 0x10;
/// Subtype of an object map's snapshot tree.
const SUBTYPE_OMAP_SNAPSHOT: u16 = 0x13;
/// Subtype of an object map tree's nodes.
const SUBTYPE_OMAP: u16 = 0xB;
const TYPE_MASK_60: u64 = (1 << 60) - 1;

/// What the check found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// Everything wrong, one line each. Empty: clean.
    pub errors: Vec<String>,
    /// What was not looked at (the files of a locked volume), one line each.
    pub unchecked: Vec<String>,
    /// Checkpoints in the descriptor ring that verified.
    pub checkpoints: usize,
    /// Blocks the newest checkpoint reaches.
    pub blocks_reached: u64,
}

impl CheckReport {
    /// True when everything was looked at and nothing was found.
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty() && self.unchecked.is_empty()
    }
}

/// How many blocks of one kind of error are listed.
const LIST_LIMIT: usize = 8;
/// Most errors a report holds.
const ERROR_LIMIT: usize = 200;

struct Bits(Vec<u64>);

impl Bits {
    fn new(n: u64) -> Self {
        Self(vec![0; (n as usize).div_ceil(64)])
    }
    fn set(&mut self, b: u64) -> bool {
        let (w, m) = ((b / 64) as usize, 1u64 << (b % 64));
        match self.0.get_mut(w) {
            Some(x) => {
                let was = *x & m != 0;
                *x |= m;
                !was
            }
            None => false,
        }
    }
    fn get(&self, b: u64) -> bool {
        self.0
            .get((b / 64) as usize)
            .is_some_and(|x| x & (1 << (b % 64)) != 0)
    }
}

struct Check<'a> {
    blocks: &'a Blocks,
    reached: Bits,
    report: CheckReport,
    /// False while walking nodes the object map already accounted for.
    mark: bool,
    /// Set while walking the file-system tree of an unlocked volume.
    cipher: Option<Arc<VolumeCipher>>,
}

/// What a walk of one tree gathered.
#[derive(Default)]
struct Walked {
    /// Leaf records, kept for the trees whose records the check reads.
    records: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Check<'_> {
    /// Records an error; a hostile container cannot make the list grow without end.
    fn err(&mut self, what: String) {
        match self.report.errors.len().cmp(&ERROR_LIMIT) {
            Ordering::Less => self.report.errors.push(what),
            Ordering::Equal => self.report.errors.push("more errors not listed".into()),
            Ordering::Greater => {}
        }
    }

    /// The cipher node `oid` of a virtual tree is read with: set when its
    /// mapping says it is encrypted. Every node of the file-system tree of an
    /// encrypted volume is.
    fn node_cipher(
        &mut self,
        what: &str,
        oid: u64,
        omap: Option<(&Omap, u64)>,
    ) -> Option<Arc<VolumeCipher>> {
        let (om, xid) = omap?;
        let flags = om.lookup(self.blocks, oid, xid).ok().flatten()?.flags;
        if flags & OMAP_VAL_ENCRYPTED != 0 {
            if self.cipher.is_none() {
                self.err(format!(
                    "{what}: node {oid} is marked encrypted on a plain volume"
                ));
            }
            self.cipher.clone()
        } else {
            if self.cipher.is_some() {
                self.err(format!("{what}: node {oid} is not marked encrypted"));
            }
            None
        }
    }

    /// Marks `[paddr, paddr + count)` reached; a block reached twice is an error.
    fn reach(&mut self, what: &str, paddr: u64, count: u64) {
        if !self.mark {
            return;
        }
        for b in paddr..paddr.saturating_add(count) {
            if b >= self.blocks.block_count {
                self.err(format!("{what}: block {b} is outside the container"));
                return;
            }
            if !self.reached.set(b) {
                self.err(format!("{what}: block {b} is reached twice"));
                if self.report.errors.len() > ERROR_LIMIT {
                    return;
                }
            }
        }
    }

    /// Walks a tree from `root` (a block address), checking each node, the
    /// key order (`cmp`), the index keys and the root's counts.
    #[allow(clippy::too_many_arguments)]
    fn tree(
        &mut self,
        what: &'static str,
        root: u64,
        root_oid: u64,
        layout: Layout,
        subtype: u16,
        omap: Option<(&Omap, u64)>,
        cmp: &dyn Fn(&[u8], &[u8]) -> Ordering,
        keep: bool,
    ) -> Walked {
        let mut walked = Walked::default();
        let spec = |oid| NodeSpec {
            oid: Some(oid),
            headers: true,
            layout,
            subtype,
            structure: what,
        };
        let root_cipher = self.node_cipher(what, root_oid, omap);
        let node = match read_node_with(self.blocks, root, &spec(root_oid), root_cipher.as_deref())
        {
            Ok(n) => n,
            Err(e) => {
                self.err(format!("{what}: root at {root}: {e}"));
                return walked;
            }
        };
        let Some(info) = node.info else {
            self.err(format!("{what}: the root at {root} has no tree info"));
            return walked;
        };
        let (mut keys, mut nodes) = (0u64, 0u64);
        let mut last: Option<Vec<u8>> = None;
        let mut stack = vec![(node, root, true)];
        // Depth first, in key order: children are pushed in reverse.
        let mut guard = info
            .node_count
            .saturating_add(self.blocks.block_count)
            .max(1);
        while let Some((n, paddr, _)) = stack.pop() {
            guard = guard.saturating_sub(1);
            if guard == 0 {
                self.err(format!("{what}: the tree does not end"));
                break;
            }
            nodes += 1;
            self.reach(what, paddr, 1);
            if n.is_leaf() {
                for i in 0..n.len() {
                    keys += 1;
                    let k = n.key(i);
                    if let Some(prev) = &last
                        && cmp(prev, k) != Ordering::Less
                    {
                        self.err(format!("{what}: keys out of order at block {paddr}, record {i}: {:02x?} then {:02x?}", &prev[..prev.len().min(16)], &k[..k.len().min(16)]));
                    }
                    last = Some(k.to_vec());
                    if keep {
                        walked
                            .records
                            .push((k.to_vec(), n.value(i).unwrap_or_default().to_vec()));
                    }
                }
                continue;
            }
            let mut kids = Vec::new();
            for i in 0..n.len() {
                let Some(id) = n.child(i) else {
                    self.err(format!(
                        "{what}: index entry {i} of block {paddr} has no child"
                    ));
                    continue;
                };
                let (child_paddr, headers_oid) = match omap {
                    None => (id, id),
                    Some((om, xid)) => match om.lookup(self.blocks, id, xid) {
                        Ok(Some(m)) => (m.paddr, id),
                        _ => {
                            self.err(format!("{what}: child {id} of block {paddr} is not mapped"));
                            continue;
                        }
                    },
                };
                let child_cipher = self.node_cipher(what, id, omap);
                match read_node_with(
                    self.blocks,
                    child_paddr,
                    &spec(headers_oid),
                    child_cipher.as_deref(),
                ) {
                    Ok(c) => {
                        if c.level + 1 != n.level || c.len() == 0 {
                            self.err(format!(
                                "{what}: node {child_paddr} has a wrong level or is empty"
                            ));
                        } else if cmp(n.key(i), c.key(0)) != Ordering::Equal {
                            self.err(format!(
                                "{what}: index key {i} of block {paddr} is not its child's first key"
                            ));
                        }
                        kids.push((c, child_paddr, false));
                    }
                    Err(e) => self.err(format!("{what}: child at {child_paddr}: {e}")),
                }
            }
            stack.extend(kids.into_iter().rev());
        }
        if keys != info.key_count || nodes != info.node_count {
            self.err(format!(
                "{what}: the root says {} keys in {} nodes, the tree has {keys} in {nodes}",
                info.key_count, info.node_count
            ));
        }
        walked
    }
}

fn pair(k: &[u8]) -> (u64, u64) {
    (le_u64(k, 0).unwrap_or(0), le_u64(k, 8).unwrap_or(0))
}

/// Checks the container in `source`. The files of an encrypted volume are not
/// checked, which the report says.
pub fn check(source: Arc<dyn BlockSource>) -> Result<CheckReport> {
    check_with(source, &BTreeMap::new())
}

/// [`check`] with the ciphers of unlocked volumes, by volume oid.
pub(crate) fn check_with(
    source: Arc<dyn BlockSource>,
    keys: &BTreeMap<u64, Arc<VolumeCipher>>,
) -> Result<CheckReport> {
    let container = Container::open(source.clone())?;
    let blocks = Arc::clone(&container.blocks);
    let mut c = Check {
        blocks: &blocks,
        reached: Bits::new(blocks.block_count),
        report: CheckReport::default(),
        mark: true,
        cipher: None,
    };
    let raw0 = blocks.block(0)?;
    let rings = Rings::of(&raw0, blocks.block_count)?;
    let scan = rings.scan(&blocks, &container.superblock.uuid)?;
    let mut newest = None;
    for &(xid, paddr) in &scan.valid {
        match rings.read_checkpoint(&blocks, paddr) {
            Ok(cp) => {
                c.report.checkpoints += 1;
                for m in &cp.maps {
                    match read_obj(&blocks, m.paddr, m.size) {
                        Ok(d) => {
                            let h = object::ObjHeader::read(&d);
                            if h.is_none_or(|h| h.oid != m.oid || h.xid > xid) {
                                c.err(format!(
                                    "checkpoint {xid}: ephemeral object {} has a wrong header",
                                    m.oid
                                ));
                            }
                        }
                        Err(e) => {
                            c.err(format!("checkpoint {xid}: ephemeral object {}: {e}", m.oid))
                        }
                    }
                }
                if xid == container.xid() {
                    newest = Some(cp);
                }
            }
            // Older checkpoints are overwritten as the ring turns: only the newest two must verify.
            Err(e) if xid.saturating_add(1) >= container.xid() => {
                c.err(format!("checkpoint {xid} at block {paddr}: {e}"));
            }
            Err(_) => {}
        }
    }
    let Some(newest) = newest else {
        c.err("the newest checkpoint is not in the descriptor ring".into());
        return Ok(c.report);
    };
    // Fixed places.
    c.reach("block 0", 0, 1);
    c.reach(
        "descriptor ring",
        rings.desc_base,
        u64::from(rings.desc_blocks),
    );
    c.reach("data ring", rings.data_base, u64::from(rings.data_blocks));
    let nx = &container.superblock;
    let (key_runs, keys_read) = crate::crypt::key_ranges(&blocks, nx.keylocker, &nx.uuid);
    for (start, count) in key_runs {
        c.reach("keybag", start, count);
    }
    if !keys_read {
        c.err("the container keybag cannot be read".into());
    }
    // The space manager and its pool.
    let sm_entry = newest
        .maps
        .iter()
        .find(|m| m.oid == container.superblock.spaceman_oid);
    let mut audit = None;
    if let Some(e) = sm_entry {
        let fetch = |oid: u64| {
            let m = newest.maps.iter().find(|m| m.oid == oid)?;
            read_obj(&blocks, m.paddr, m.size).ok()
        };
        match read_obj(&blocks, e.paddr, e.size) {
            Ok(raw) => match SpacemanWriter::load_with(raw, &blocks, Some(&fetch)) {
                Ok(mut sm) => match sm.audit(&blocks) {
                    Ok(a) => audit = Some(a),
                    Err(e) => c.err(format!("space manager: {e:?}")),
                },
                Err(e) => c.err(format!("space manager: {e:?}")),
            },
            Err(e) => c.err(format!("space manager: {e}")),
        }
    } else {
        c.err("the space manager is not in the checkpoint map".into());
    }
    if let Some(a) = &audit {
        c.reach("pool", a.pool.0, a.pool.1);
        c.reach("pool bitmaps", a.pool_bitmaps.0, a.pool_bitmaps.1);
    }
    // The container object map and what it maps.
    let omap_paddr = le_u64(&newest.sb, 160).unwrap_or(0);
    let cmap = container_omap(&mut c, omap_paddr);
    let xid = container.xid();
    let mut volumes = Vec::new();
    if let Some((om, leaves)) = &cmap {
        for (k, v) in leaves {
            let (_, kx) = pair(k);
            let flags = le_u32(v, 0).unwrap_or(0);
            if flags & OMAP_VAL_DELETED == 0 {
                c.reach("mapped object", le_u64(v, 8).unwrap_or(0), 1);
            }
            let _ = kx;
        }
        for &oid in &container.superblock.fs_oids {
            match om.lookup(&blocks, oid, xid) {
                Ok(Some(m)) => volumes.push((oid, m.paddr)),
                _ => c.err(format!("volume {oid} is not in the container object map")),
            }
        }
    }
    for (oid, paddr) in volumes {
        check_volume(&mut c, oid, paddr, xid, keys.get(&oid));
    }
    // Space: what is reached against what the bitmaps say.
    if let Some(a) = audit {
        reconcile(&mut c, &a);
    }
    c.report.blocks_reached = c.reached.0.iter().map(|w| u64::from(w.count_ones())).sum();
    Ok(c.report)
}

fn read_obj(blocks: &Blocks, paddr: u64, size: u32) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; size as usize];
    blocks.read(paddr, &mut buf)?;
    let kind = object::ObjHeader::read(&buf).map_or(0, |h| h.kind());
    object::verify(&buf, paddr, "ephemeral object", &[kind], None)?;
    Ok(buf)
}

/// The container's object map: its tree walked, every leaf returned.
type Leaves = Vec<(Vec<u8>, Vec<u8>)>;

fn container_omap(c: &mut Check<'_>, paddr: u64) -> Option<(Omap, Leaves)> {
    let leaves = omap_tree(c, "container object map", paddr)?;
    let om = Omap::open(c.blocks, paddr).ok()?;
    Some((om, leaves))
}

/// Walks the object map at `paddr` (its object and its tree); returns its leaves.
fn omap_tree(c: &mut Check<'_>, what: &'static str, paddr: u64) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    let phys = match c.blocks.block(paddr) {
        Ok(b) => b,
        Err(e) => {
            c.err(format!("{what}: {e}"));
            return None;
        }
    };
    if let Err(e) = object::verify(&phys, paddr, what, &[TYPE_OMAP], Some(paddr)) {
        c.err(format!("{what}: {e}"));
        return None;
    }
    c.reach(what, paddr, 1);
    let tree = le_u64(&phys, 48).unwrap_or(0);
    let w = c.tree(
        what,
        tree,
        tree,
        Layout::Fixed { key: 16, value: 16 },
        SUBTYPE_OMAP,
        None,
        &|a, b| pair(a).cmp(&pair(b)),
        true,
    );
    // The tree of snapshots: its nodes are the map's.
    let snaps = le_u64(&phys, 56).unwrap_or(0);
    if snaps != 0 {
        c.tree(
            "object map snapshot tree",
            snaps,
            snaps,
            Layout::Fixed { key: 8, value: 16 },
            SUBTYPE_OMAP_SNAPSHOT,
            None,
            &|a, b| le_u64(a, 0).cmp(&le_u64(b, 0)),
            true,
        );
    }
    Some(w.records)
}

/// Walks an extent reference tree and reaches the blocks its records name.
fn walk_extref(c: &mut Check<'_>, root: u64) -> Leaves {
    let w = c.tree(
        "extent reference tree",
        root,
        root,
        Layout::Variable,
        SUBTYPE_EXTENTREF,
        None,
        &|a, b| {
            (le_u64(a, 0).unwrap_or(0) & TYPE_MASK_60)
                .cmp(&(le_u64(b, 0).unwrap_or(0) & TYPE_MASK_60))
        },
        true,
    );
    for (k, v) in &w.records {
        // Only the extents born in this tree's interval (kind NEW): an UPDATE
        // record counts references to blocks an older tree reached.
        if le_u64(k, 0).unwrap_or(0) >> 60 == 2 && le_u64(v, 0).unwrap_or(0) >> 60 == 1 {
            let start = le_u64(k, 0).unwrap_or(0) & TYPE_MASK_60;
            c.reach(
                "data extent",
                start,
                le_u64(v, 0).unwrap_or(0) & TYPE_MASK_60,
            );
        }
    }
    w.records
}

fn check_volume(
    c: &mut Check<'_>,
    oid: u64,
    paddr: u64,
    xid: u64,
    key: Option<&Arc<VolumeCipher>>,
) {
    let what = "volume superblock";
    let sb = match c.blocks.block(paddr) {
        Ok(b) => b,
        Err(e) => return c.err(format!("{what} {oid}: {e}")),
    };
    if let Err(e) = object::verify(&sb, paddr, what, &[TYPE_FS], Some(oid)) {
        return c.err(format!("{what} {oid}: {e}"));
    }
    let omap_paddr = le_u64(&sb, 128).unwrap_or(0);
    let Some(leaves) = omap_tree(c, "volume object map", omap_paddr) else {
        return;
    };
    for (_, v) in &leaves {
        if le_u32(v, 0).unwrap_or(0) & OMAP_VAL_DELETED == 0 {
            c.reach("volume object", le_u64(v, 8).unwrap_or(0), 1);
        }
    }
    let Ok(om) = Omap::open(c.blocks, omap_paddr) else {
        return;
    };
    // The file-system tree (virtual): structure and the order of its keys.
    let root_oid = le_u64(&sb, 136).unwrap_or(0);
    let hashed = le_u64(&sb, 56).unwrap_or(0) & 0x9 != 0;
    let mut fs_records = None;
    let mut extref_records = Vec::new();
    let encrypted = is_encrypted(&sb);
    match om.lookup(c.blocks, root_oid, xid) {
        Ok(Some(_)) if encrypted && key.is_none() => c.report.unchecked.push(format!(
            "volume {oid} is encrypted and locked: its files were not checked"
        )),
        Ok(Some(m)) => {
            c.cipher = key.filter(|_| encrypted).cloned();
            // Its nodes are among the volume's mapped objects (reached above), so
            // the walk only checks them.
            c.mark = false;
            let w = c.tree(
                "file-system tree",
                m.paddr,
                root_oid,
                Layout::Variable,
                SUBTYPE_FSTREE,
                Some((&om, xid)),
                &|a, b| crate::write::recs::fs_cmp(a, b, hashed),
                true,
            );
            fs_records = Some(w.records);
            c.mark = true;
            c.cipher = None;
        }
        _ => c.err(format!("volume {oid}: the file-system tree is not mapped")),
    }
    let extref = le_u64(&sb, 144).unwrap_or(0);
    if extref != 0 {
        extref_records = walk_extref(c, extref);
    }
    let mut snapshots = false;
    let snap = le_u64(&sb, 152).unwrap_or(0);
    let mut listed = 0u64;
    let mut newest = 0u64;
    if snap != 0 {
        let w = c.tree(
            "snapshot metadata tree",
            snap,
            snap,
            Layout::Variable,
            SUBTYPE_SNAPMETA,
            None,
            &|a, b| {
                (le_u64(a, 0).unwrap_or(0) & TYPE_MASK_60)
                    .cmp(&(le_u64(b, 0).unwrap_or(0) & TYPE_MASK_60))
                    .then_with(|| a.get(8..).cmp(&b.get(8..)))
            },
            true,
        );
        for (k, v) in &w.records {
            // Only the snapshot records (type 1); the name records (type 11)
            // point back at them.
            if le_u64(k, 0).unwrap_or(0) >> 60 != 1 {
                continue;
            }
            snapshots = true;
            listed += 1;
            let sxid = le_u64(k, 0).unwrap_or(0) & TYPE_MASK_60;
            newest = newest.max(sxid);
            if sxid > xid {
                c.err(format!(
                    "snapshot {sxid} is newer than its checkpoint {xid}"
                ));
            }
            // Its own extent reference tree: the blocks only it reaches.
            let tree = le_u64(v, 0).unwrap_or(0);
            if tree == 0 {
                c.err(format!("snapshot {sxid} has no extent reference tree"));
            } else {
                walk_extref(c, tree);
            }
            // And its copy of the volume superblock.
            let sblock = le_u64(v, 8).unwrap_or(0);
            match c.blocks.block(sblock) {
                Ok(b) => {
                    match object::verify(&b, sblock, "snapshot superblock", &[TYPE_FS], None) {
                        Ok(h) if h.xid == sxid => c.reach("snapshot superblock", sblock, 1),
                        Ok(h) => c.err(format!(
                            "snapshot {sxid}: its superblock is from transaction {}",
                            h.xid
                        )),
                        Err(e) => c.err(format!("snapshot {sxid}: {e}")),
                    }
                }
                Err(e) => c.err(format!("snapshot {sxid}: {e}")),
            }
        }
    }
    let said = le_u64(&sb, 216).unwrap_or(0);
    if said != listed {
        c.err(format!(
            "volume {oid}: it says {said} snapshots, the metadata tree lists {listed}"
        ));
    }
    if let Ok(phys) = c.blocks.block(omap_paddr) {
        let (count, recent) = (
            u64::from(le_u32(&phys, 36).unwrap_or(0)),
            le_u64(&phys, 64).unwrap_or(0),
        );
        if count != listed || recent != newest {
            c.err(format!(
                "volume {oid}: its object map counts {count} snapshots, the newest at {recent};                  the metadata tree lists {listed}, the newest at {newest}"
            ));
        }
    }
    if let Some(fs) = fs_records {
        let mut errors = Vec::new();
        crate::check_records::check_records(
            &sb,
            &fs,
            &extref_records,
            u64::from(c.blocks.block_size),
            snapshots,
            &mut errors,
        );
        for e in errors {
            c.err(format!("volume {oid}: {e}"));
        }
    }
}

/// The bitmaps against the blocks reached.
fn reconcile(c: &mut Check<'_>, a: &crate::write::spaceman::Audit) {
    // Blocks queued to be freed are still marked used and still reached by a checkpoint.
    for e in &a.queued.0 {
        for b in e.paddr..e.paddr + e.count {
            c.reached.set(b);
        }
    }
    let used = Bits(a.main_used.clone());
    let (mut leaked, mut missing) = (Vec::new(), Vec::new());
    let (mut n_leaked, mut n_missing) = (0u64, 0u64);
    for b in 0..c.blocks.block_count {
        match (c.reached.get(b), used.get(b)) {
            (true, false) => {
                n_missing += 1;
                if missing.len() < LIST_LIMIT {
                    missing.push(b);
                }
            }
            (false, true) => {
                n_leaked += 1;
                if leaked.len() < LIST_LIMIT {
                    leaked.push(b);
                }
            }
            _ => {}
        }
    }
    if n_missing != 0 {
        c.err(format!(
            "{n_missing} blocks are reached but marked free, first {missing:?}"
        ));
    }
    if n_leaked != 0 {
        c.err(format!(
            "{n_leaked} blocks are marked used but nothing reaches them, first {leaked:?}"
        ));
    }
    // The pool: its bitmaps, chunk-info and address blocks, and queued pool frees.
    let mut expect: Vec<u64> = a.structure.clone();
    expect.extend(a.queued.1.iter().flat_map(|e| e.paddr..e.paddr + e.count));
    expect.sort_unstable();
    if expect.windows(2).any(|w| w[0] == w[1]) {
        c.err("a pool block is used twice".into());
    }
    if expect != a.pool_used {
        c.err(format!(
            "the pool marks {} blocks used, its structures and queued frees are {}",
            a.pool_used.len(),
            expect.len()
        ));
    }
}
