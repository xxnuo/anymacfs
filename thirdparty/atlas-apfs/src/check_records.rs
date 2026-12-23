// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The checker's file-system record checks (design `y3-apfs-write.md` §9.1):
//! directory records and the inodes they name, link and child counts, name
//! hashes, data stream sizes against their extents, extent references
//! against the file extents that use them, and the volume's counters.
//!
//! A pure function over the records of one volume: the caller walks the
//! trees, this judges what they hold.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing
)]

use std::collections::{BTreeMap, HashMap};

use crate::bytes::{le_u16, le_u32, le_u64};
use crate::records::{OBJ_ID_MASK, drec_name, name_text};
use crate::write::encrypted::CRYPTO_SW_ID;
use crate::write::files::ExtRef;
use crate::write::fs::{is_encrypted, software_class};
use crate::write::hash;
use crate::write::recs::{
    FEXT_CRYPTO_ID_IS_TWEAK, I_BSD, I_FLAGS, INODE_HAS_FINDER_INFO, INODE_HAS_RSRC_FORK,
    INODE_IS_SPARSE, INODE_NO_RSRC_FORK, Ino, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, T_CRYPTO_STATE,
    T_DIR_REC, T_DSTREAM_ID, T_FILE_EXTENT, T_INODE, T_SIBLING_LINK, T_SIBLING_MAP, T_XATTR,
    X_DSTREAM, X_SPARSE_BYTES, XATTR_DATA_EMBEDDED, XATTR_FILE_SYSTEM_OWNED, drec_sibling,
    parse_sibling_link,
};
use crate::write::xattr::{FINDER_INFO, RESOURCE_FORK, SYMLINK_XATTR};

/// Offsets in the volume superblock.
const SB_INCOMPAT: usize = 56;
const SB_NUM_FILES: usize = 184;
const SB_NUM_DIRS: usize = 192;
const SB_NUM_SYMLINKS: usize = 200;
const SB_NUM_OTHER: usize = 208;
const ROOT_ID: u64 = 2;
/// Ids below this belong to the file system itself (the root, the private folder).
const FIRST_USER_ID: u64 = 16;
const XATTR_DATA_STREAM: u16 = 0x1;

/// What the records say about one stream's extents.
#[derive(Default)]
struct Stream {
    /// Bytes of the extents that hold data.
    mapped: u64,
    /// Bytes of all the extents, holes included.
    total: u64,
    /// Bytes of the holes (extents with block address 0).
    holes: u64,
    /// End of the last extent, in bytes.
    end: u64,
}

/// Checks the records of one volume; each problem is pushed onto `errors`.
/// `fs` are the file-system tree's leaf records in key order, `extrefs` the
/// extent reference tree's. `snapshots`: the volume has snapshots, whose
/// blocks the live tree does not account for (the extent counts are then
/// not judged).
/// What the records of an encrypted volume must say, from a volume macOS made:
/// the software encryption record, every extent's data units numbered by the
/// extent itself, and every data stream naming that record.
fn check_encryption(fs: &[(Vec<u8>, Vec<u8>)], errors: &mut Vec<String>) {
    let mut err = |s: String| {
        if errors.len() < 200 {
            errors.push(s);
        }
    };
    let mut record = false;
    for (k, v) in fs {
        let w = le_u64(k, 0).unwrap_or(0);
        let (id, ty) = (w & OBJ_ID_MASK, w >> 60);
        if ty == u64::from(T_CRYPTO_STATE) && id == CRYPTO_SW_ID {
            record = software_class(v).is_some();
        } else if ty == u64::from(T_FILE_EXTENT) {
            if le_u64(v, 0).is_none_or(|word| (word >> 56) & FEXT_CRYPTO_ID_IS_TWEAK == 0) {
                err(format!(
                    "stream {id}: an extent that does not say its crypto id numbers its data"
                ));
            }
        } else if ty == u64::from(T_INODE) {
            let stream = Ino::parse(v)
                .ok()
                .and_then(|i| i.field(X_DSTREAM).and_then(|f| le_u64(&f.data, 16)));
            if stream.is_some_and(|crypto| crypto != CRYPTO_SW_ID) {
                err(format!(
                    "inode {id}: its data stream does not name the encryption record"
                ));
            }
        } else if ty == u64::from(T_XATTR)
            && le_u16(v, 0).unwrap_or(0) & XATTR_DATA_STREAM != 0
            && le_u64(v, 28) != Some(CRYPTO_SW_ID)
        {
            err(format!(
                "inode {id}: an attribute stream does not name the encryption record"
            ));
        }
    }
    if !record {
        err("the encrypted volume has no software encryption record".into());
    }
}

pub(crate) fn check_records(
    sb: &[u8],
    fs: &[(Vec<u8>, Vec<u8>)],
    extrefs: &[(Vec<u8>, Vec<u8>)],
    block_size: u64,
    snapshots: bool,
    errors: &mut Vec<String>,
) {
    if is_encrypted(sb) {
        check_encryption(fs, errors);
    }
    let mut err = |s: String| {
        if errors.len() < 200 {
            errors.push(s);
        }
    };
    let flags = le_u64(sb, SB_INCOMPAT).unwrap_or(0);
    let hashed = flags & 0x9 != 0;
    let fold = flags & 0x1 != 0;

    let mut inodes: BTreeMap<u64, Ino> = BTreeMap::new();
    // (parent, file id, DT type) of every directory record.
    let mut drecs: Vec<(u64, u64, u16)> = Vec::new();
    // (folder, name, item, sibling id) of every directory record.
    let mut dnames: Vec<(u64, String, u64, Option<u64>)> = Vec::new();
    // Sibling links by item: (sibling id, folder, name); sibling maps: id -> item.
    let mut sib_links: HashMap<u64, Vec<(u64, u64, String)>> = HashMap::new();
    let mut sib_maps: HashMap<u64, u64> = HashMap::new();
    let mut streams: HashMap<u64, Stream> = HashMap::new();
    let mut stream_records: HashMap<u64, u32> = HashMap::new();
    let mut xattr_streams: Vec<(u64, u64)> = Vec::new();
    // (inode id, key, value) of every extended attribute.
    let mut xattrs: Vec<(u64, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut last_end: HashMap<u64, u64> = HashMap::new();

    for (k, v) in fs {
        let w = le_u64(k, 0).unwrap_or(0);
        let (id, ty) = (w & OBJ_ID_MASK, (w >> 60) as u8);
        match ty {
            T_INODE => match Ino::parse(v) {
                Ok(i) => {
                    inodes.insert(id, i);
                }
                Err(e) => err(format!("inode {id}: {e}")),
            },
            T_DIR_REC => {
                let name = drec_name(k, hashed).map(name_text).unwrap_or_default();
                if hashed {
                    let stored = le_u32(k, 8).unwrap_or(0);
                    if stored != hash::len_and_hash(&name, fold) {
                        err(format!(
                            "directory record {name:?} in {id}: the name hash is {:#x}, it should be {:#x}",
                            stored >> 10,
                            hash::len_and_hash(&name, fold) >> 10
                        ));
                    }
                }
                let target = le_u64(v, 0).unwrap_or(0);
                drecs.push((id, target, le_u16(v, 16).unwrap_or(0) & 0xF));
                let sibling = match drec_sibling(v) {
                    Ok(s) => s,
                    Err(e) => {
                        err(format!("directory record {name:?} in {id}: {e}"));
                        None
                    }
                };
                dnames.push((id, name, target, sibling));
            }
            T_FILE_EXTENT => {
                let logical = le_u64(k, 8).unwrap_or(0);
                let word = le_u64(v, 0).unwrap_or(0);
                let (len, paddr) = (word & 0x00FF_FFFF_FFFF_FFFF, le_u64(v, 8).unwrap_or(0));
                let s = streams.entry(id).or_default();
                if len == 0 || len % block_size != 0 {
                    err(format!(
                        "stream {id}: an extent of {len} bytes at {logical}"
                    ));
                }
                let expected = last_end.get(&id).copied().unwrap_or(0);
                if logical < expected {
                    err(format!("stream {id}: extents overlap at {logical}"));
                } else if logical > expected {
                    // A hole is a record with block address 0, never a gap (measured with apfsck).
                    err(format!(
                        "stream {id}: extents are not consecutive at {logical}"
                    ));
                }
                last_end.insert(id, logical + len);
                s.end = logical + len;
                s.total += len;
                if paddr == 0 {
                    s.holes += len;
                } else {
                    s.mapped += len;
                    runs.push((paddr, len / block_size));
                }
            }
            T_XATTR => {
                xattrs.push((id, k.clone(), v.clone()));
                if le_u16(v, 0).unwrap_or(0) & XATTR_DATA_STREAM != 0
                    && let Some(sid) = le_u64(v, 4)
                {
                    xattr_streams.push((id, sid));
                }
            }
            T_DSTREAM_ID => {
                stream_records.insert(id, le_u32(v, 0).unwrap_or(0));
            }
            T_SIBLING_LINK => match parse_sibling_link(v) {
                Ok((parent, name)) => {
                    sib_links
                        .entry(id)
                        .or_default()
                        .push((le_u64(k, 8).unwrap_or(0), parent, name))
                }
                Err(e) => err(format!("inode {id}: a sibling link: {e}")),
            },
            T_SIBLING_MAP => {
                sib_maps.insert(id, le_u64(v, 0).unwrap_or(0));
            }
            _ => {}
        }
    }

    // Directory records against inodes.
    let mut children: HashMap<u64, i64> = HashMap::new();
    let mut names: HashMap<u64, i64> = HashMap::new();
    for &(parent, target, dt) in &drecs {
        *children.entry(parent).or_default() += 1;
        *names.entry(target).or_default() += 1;
        match inodes.get(&target) {
            None => err(format!(
                "a directory record in {parent} names inode {target}, which does not exist"
            )),
            Some(i) => {
                let want = match i.mode() & S_IFMT {
                    S_IFDIR => 4,
                    S_IFREG => 8,
                    S_IFLNK => 10,
                    _ => dt,
                };
                if dt != want {
                    err(format!(
                        "inode {target}: its directory record says type {dt}, its mode says {want}"
                    ));
                }
                if i.nchildren() <= 1 && i.parent() != parent && !i.is_dir()
                    || i.is_dir() && i.parent() != parent
                {
                    err(format!(
                        "inode {target}: its parent is {}, its directory record is in {parent}",
                        i.parent()
                    ));
                }
            }
        }
        // Folder 1 is the volume's own parent of the root and the private folder: no inode.
        if parent != 1 && !inodes.contains_key(&parent) {
            err(format!(
                "a directory record is in {parent}, which does not exist"
            ));
        }
    }

    let (mut files, mut dirs, mut links, mut other) = (0u64, 0u64, 0u64, 0u64);
    for (&id, i) in &inodes {
        if id >= FIRST_USER_ID {
            match i.mode() & S_IFMT {
                S_IFDIR => dirs += 1,
                S_IFREG => files += 1,
                S_IFLNK => links += 1,
                _ => other += 1,
            }
        }
        if i.is_dir() {
            let have = children.get(&id).copied().unwrap_or(0);
            if i64::from(i.nchildren()) != have {
                err(format!(
                    "folder {id}: nchildren is {}, it holds {have}",
                    i.nchildren()
                ));
            }
        } else {
            let have = names.get(&id).copied().unwrap_or(0);
            let want = i64::from(i.nchildren().max(1));
            if id >= FIRST_USER_ID && have != want {
                err(format!(
                    "inode {id}: {have} directory records name it, nlink is {want}"
                ));
            }
        }
        if id >= FIRST_USER_ID && id != ROOT_ID && !names.contains_key(&id) && i.nchildren() <= 1 {
            err(format!("inode {id} is in no folder"));
        }
        // Data streams.
        if i.is_file() || i.mode() & S_IFMT == S_IFLNK {
            let own = streams.get(&i.private_id());
            match (i.dstream(), own) {
                (Some((size, alloc)), Some(s)) => {
                    if alloc != s.total {
                        err(format!(
                            "inode {id}: its stream says {alloc} bytes are allocated, its extents hold {}",
                            s.total
                        ));
                    }
                    let sparse_field = i.field(X_SPARSE_BYTES).and_then(|f| le_u64(&f.data, 0));
                    if (i.u64_at(I_FLAGS) & INODE_IS_SPARSE != 0) != (s.holes > 0) {
                        err(format!(
                            "inode {id}: the sparse flag does not match its extents"
                        ));
                    }
                    if sparse_field.unwrap_or(0) != s.holes {
                        err(format!(
                            "inode {id}: it says {} bytes are sparse, its extents have {} in holes",
                            sparse_field.unwrap_or(0),
                            s.holes
                        ));
                    }
                    if size > s.end {
                        err(format!(
                            "inode {id}: its size {size} is past its last extent at {}",
                            s.end
                        ));
                    }
                    if stream_records.get(&i.private_id()).copied().unwrap_or(0) == 0 {
                        err(format!("inode {id}: its data stream has no stream record"));
                    }
                }
                (Some((size, _)), None) if size > 0 => {
                    err(format!("inode {id}: a size of {size} and no extents"));
                }
                (None, Some(_)) => err(format!("inode {id}: extents and no data stream")),
                _ => {}
            }
            let _ = I_BSD;
        }
    }
    check_xattrs(&inodes, &xattrs, &streams, &stream_records, &mut err);
    check_links(&inodes, &dnames, &sib_links, &sib_maps, &mut err);
    for (at, have, what) in [
        (SB_NUM_FILES, files, "files"),
        (SB_NUM_DIRS, dirs, "folders"),
        (SB_NUM_SYMLINKS, links, "symbolic links"),
        (SB_NUM_OTHER, other, "other items"),
    ] {
        let said = le_u64(sb, at).unwrap_or(0);
        if said != have {
            err(format!(
                "the volume says it has {said} {what}, the records hold {have}"
            ));
        }
    }

    // Extent references against the extents that use them.
    for (sid_owner, sid) in xattr_streams {
        if !streams.contains_key(&sid) {
            err(format!(
                "inode {sid_owner}: a stream attribute with no extents"
            ));
        }
    }
    let cover = coverage(&runs);
    let mut recs: Vec<ExtRef> = Vec::new();
    for (k, v) in extrefs {
        match ExtRef::parse(k, v) {
            Ok(r) => recs.push(r),
            Err(e) => err(format!("extent reference: {e}")),
        }
    }
    let mut covered_by_records = 0u64;
    for r in &recs {
        if r.kind != 1 {
            // A change to blocks a snapshot holds: its count is a delta that
            // only the snapshot's own records can be compared with, which
            // `apfsck` does; here its shape.
            if !snapshots || r.kind != 2 || r.owner != u64::MAX || r.refcnt == 0 || r.len == 0 {
                err(format!(
                    "extent reference {}..{}: an update record that is not one",
                    r.start,
                    r.end()
                ));
            }
            continue;
        }
        covered_by_records += r.len;
        let mut at = r.start;
        for &(s, e, n) in cover.iter().skip_while(|c| c.1 <= r.start) {
            if s >= r.end() {
                break;
            }
            if s > at {
                err(format!(
                    "extent reference {}..{}: blocks {at}..{s} have no file extent",
                    r.start,
                    r.end()
                ));
            }
            if i64::from(n) != i64::from(r.refcnt) {
                err(format!(
                    "extent reference {}..{}: it counts {} references, {n} extents use blocks {s}..{e}",
                    r.start,
                    r.end(),
                    r.refcnt
                ));
                break;
            }
            at = e.min(r.end());
        }
        if at < r.end() {
            err(format!(
                "extent reference {}..{}: blocks {at}.. have no file extent",
                r.start,
                r.end()
            ));
        }
    }
    let used: u64 = cover.iter().map(|c| c.1 - c.0).sum();
    // With snapshots the blocks born before the newest one have no NEW record.
    if !snapshots && used != covered_by_records {
        err(format!(
            "file extents cover {used} blocks, the extent references {covered_by_records}"
        ));
    }
}

/// The disjoint block ranges the runs cover, each with how many runs cover it.
fn coverage(runs: &[(u64, u64)]) -> Vec<(u64, u64, u32)> {
    let mut ev: Vec<(u64, i32)> = Vec::with_capacity(runs.len() * 2);
    for &(s, n) in runs {
        ev.push((s, 1));
        ev.push((s + n, -1));
    }
    ev.sort_unstable();
    let mut out = Vec::new();
    let (mut depth, mut from) = (0i32, 0u64);
    let mut i = 0;
    while i < ev.len() {
        let at = ev[i].0;
        if depth > 0 && at > from {
            out.push((from, at, depth.cast_unsigned()));
        }
        while i < ev.len() && ev[i].0 == at {
            depth += ev[i].1;
            i += 1;
        }
        from = at;
    }
    out
}

/// Extended attributes and what depends on them: the record's shape, stream
/// attributes against their extents, the internal flags that mirror Finder
/// information and the resource fork, and a link's target (design §6.4).
fn check_xattrs(
    inodes: &BTreeMap<u64, Ino>,
    xattrs: &[(u64, Vec<u8>, Vec<u8>)],
    streams: &HashMap<u64, Stream>,
    stream_records: &HashMap<u64, u32>,
    err: &mut dyn FnMut(String),
) {
    let mut finder: HashMap<u64, bool> = HashMap::new();
    let mut rsrc: HashMap<u64, bool> = HashMap::new();
    let mut targets: HashMap<u64, u32> = HashMap::new();
    for (id, k, v) in xattrs {
        let len = usize::from(le_u16(k, 8).unwrap_or(0));
        let Some(raw) = k.get(10..10 + len) else {
            err(format!("inode {id}: an attribute name runs past its key"));
            continue;
        };
        if raw.last() != Some(&0) {
            err(format!("inode {id}: an attribute name lacks its NUL"));
            continue;
        }
        let name = String::from_utf8_lossy(&raw[..raw.len() - 1]).into_owned();
        let flags = le_u16(v, 0).unwrap_or(0);
        let xlen = usize::from(le_u16(v, 2).unwrap_or(0));
        let embedded = flags & XATTR_DATA_EMBEDDED != 0;
        let stream = flags & XATTR_DATA_STREAM != 0;
        if embedded == stream {
            err(format!(
                "inode {id}: attribute {name:?} is neither embedded nor a stream, or both"
            ));
            continue;
        }
        if v.len() != 4 + xlen {
            err(format!(
                "inode {id}: attribute {name:?} has a length that does not match its record"
            ));
            continue;
        }
        if stream {
            let (sid, size, alloc) = (
                le_u64(v, 4).unwrap_or(0),
                le_u64(v, 12).unwrap_or(0),
                le_u64(v, 20).unwrap_or(0),
            );
            match streams.get(&sid) {
                None => err(format!("inode {id}: attribute {name:?} has no extents")),
                Some(s) => {
                    if alloc != s.total {
                        err(format!(
                            "inode {id}: attribute {name:?} says {alloc} bytes are allocated, its extents hold {}",
                            s.total
                        ));
                    }
                    if size > s.end {
                        err(format!(
                            "inode {id}: attribute {name:?} is longer than its extents"
                        ));
                    }
                }
            }
            if stream_records.contains_key(&sid) {
                err(format!(
                    "inode {id}: the stream of attribute {name:?} has a stream record (attribute streams have none)"
                ));
            }
        }
        if name == FINDER_INFO {
            finder.insert(*id, true);
        } else if name == RESOURCE_FORK {
            rsrc.insert(*id, true);
        } else if name == SYMLINK_XATTR {
            *targets.entry(*id).or_default() += 1;
            let text = v.get(4..).unwrap_or(&[]);
            if !embedded || flags & XATTR_FILE_SYSTEM_OWNED == 0 {
                err(format!(
                    "inode {id}: the link target is not an embedded attribute of the file system"
                ));
            } else if text.last() != Some(&0) || text[..text.len() - 1].contains(&0) {
                err(format!(
                    "inode {id}: the link target is not one NUL-terminated string"
                ));
            }
        }
    }
    for (&id, i) in inodes {
        let f = i.u64_at(I_FLAGS);
        if (f & INODE_HAS_FINDER_INFO != 0) != finder.contains_key(&id) {
            err(format!(
                "inode {id}: the Finder information flag does not match its attributes"
            ));
        }
        if (f & INODE_HAS_RSRC_FORK != 0) != rsrc.contains_key(&id) {
            err(format!(
                "inode {id}: the resource fork flag does not match its attributes"
            ));
        }
        if f & INODE_HAS_RSRC_FORK != 0 && f & INODE_NO_RSRC_FORK != 0 {
            err(format!("inode {id}: both resource fork flags are set"));
        }
        let link = i.mode() & S_IFMT == S_IFLNK;
        let n = targets.get(&id).copied().unwrap_or(0);
        if link && n != 1 {
            err(format!("inode {id}: a link with {n} targets"));
        }
        if !link && n != 0 {
            err(format!(
                "inode {id}: a link target on something that is not a link"
            ));
        }
        if link && i.dstream().is_some() {
            err(format!("inode {id}: a link with a data stream"));
        }
    }
}

/// Hard links: every name of an item with more than one has a sibling link, a
/// sibling map and a sibling id on its directory record, all agreeing; the
/// inode carries the primary name, the one with the lowest sibling id
/// (design §6.3, measured with `apfsck`).
fn check_links(
    inodes: &BTreeMap<u64, Ino>,
    dnames: &[(u64, String, u64, Option<u64>)],
    sib_links: &HashMap<u64, Vec<(u64, u64, String)>>,
    sib_maps: &HashMap<u64, u64>,
    err: &mut dyn FnMut(String),
) {
    let by_name: HashMap<(u64, &str), (u64, Option<u64>)> = dnames
        .iter()
        .map(|(p, n, t, s)| ((*p, n.as_str()), (*t, *s)))
        .collect();
    let mut linked_ids: HashMap<u64, u64> = HashMap::new();
    for (&id, i) in inodes {
        if i.is_dir() || id < FIRST_USER_ID {
            continue;
        }
        let mut links = sib_links.get(&id).cloned().unwrap_or_default();
        links.sort_by_key(|l| l.0);
        let names = usize::try_from(i.nchildren().max(1)).unwrap_or(1);
        if names > 1 && links.len() != names {
            err(format!(
                "inode {id}: it has {names} names and {} sibling links",
                links.len()
            ));
        }
        if names == 1 && links.len() > 1 {
            err(format!(
                "inode {id}: one name and {} sibling links",
                links.len()
            ));
        }
        for (sid, parent, name) in &links {
            linked_ids.insert(*sid, id);
            if sib_maps.get(sid) != Some(&id) {
                err(format!(
                    "inode {id}: sibling {sid} has no sibling map for it"
                ));
            }
            match by_name.get(&(*parent, name.as_str())) {
                Some((t, s)) if *t == id && *s == Some(*sid) => {}
                _ => err(format!(
                    "inode {id}: sibling {sid} says it is {name:?} in {parent}, and no directory record there agrees"
                )),
            }
        }
        if let Some((_, parent, name)) = links.first()
            && (i.parent() != *parent || i.name().as_deref() != Some(name.as_str()))
        {
            err(format!(
                "inode {id}: its parent and name are not those of its primary name ({name:?} in {parent})"
            ));
        }
        if links.is_empty() {
            // A plain item: its directory record carries no sibling id.
            for (p, n, t, s) in dnames {
                if *t == id && s.is_some() {
                    err(format!(
                        "inode {id}: {n:?} in {p} has a sibling id and the item has no sibling links"
                    ));
                }
            }
        }
    }
    for (sid, target) in sib_maps {
        if linked_ids.get(sid) != Some(target) {
            err(format!(
                "sibling map {sid} names inode {target}, which has no sibling link for it"
            ));
        }
    }
}
