// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Encoders and editors for the file-system tree's records (design
//! `y3-apfs-write.md` §6) and the tree's real key order.
//!
//! An inode is kept as its bytes (the 92-byte fixed part and its extended
//! fields), edited in place, so a field this writer does not know survives
//! (design §3: unknown fields are kept, never dropped).

use std::cmp::Ordering;
use std::sync::Arc;

use super::btree::KeyCmp;
use super::hash::{self, NameRules};
use crate::bytes::{le_u16, le_u32, le_u64};
use crate::records::{INODE_FIXED_LEN, OBJ_ID_MASK};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

// Record types (`APFS_TYPE_*`).
pub(crate) const T_INODE: u8 = 3;
pub(crate) const T_XATTR: u8 = 4;
pub(crate) const T_SIBLING_LINK: u8 = 5;
pub(crate) const T_DSTREAM_ID: u8 = 6;
pub(crate) const T_CRYPTO_STATE: u8 = 7;
pub(crate) const T_FILE_EXTENT: u8 = 8;
pub(crate) const T_DIR_REC: u8 = 9;
pub(crate) const T_SIBLING_MAP: u8 = 12;

// Directory entry types (`DT_*`) beyond the folder and file the reader names.
pub(crate) const DT_LNK: u16 = 10;

// Extended attribute record flags (`XATTR_*`).
pub(crate) const XATTR_DATA_STREAM: u16 = 0x1;
pub(crate) const XATTR_DATA_EMBEDDED: u16 = 0x2;
pub(crate) const XATTR_FILE_SYSTEM_OWNED: u16 = 0x4;
/// The most bytes macOS keeps inside the xattr record (`XATTR_MAX_EMBEDDED_SIZE`).
pub(crate) const XATTR_MAX_EMBEDDED: usize = 3804;

// Offsets in an inode value (`j_inode_val_t`).
pub(crate) const I_PARENT: usize = 0;
pub(crate) const I_PRIVATE: usize = 8;
pub(crate) const I_CREATE: usize = 16;
pub(crate) const I_MOD: usize = 24;
pub(crate) const I_CHANGE: usize = 32;
pub(crate) const I_ACCESS: usize = 40;
pub(crate) const I_FLAGS: usize = 48;
pub(crate) const I_NCHILD: usize = 56;
pub(crate) const I_PROT: usize = 60;
pub(crate) const I_BSD: usize = 68;
pub(crate) const I_OWNER: usize = 72;
pub(crate) const I_GROUP: usize = 76;
pub(crate) const I_MODE: usize = 80;
pub(crate) const I_UNCOMP: usize = 84;

pub(crate) const S_IFMT: u16 = 0o170_000;
pub(crate) const S_IFDIR: u16 = 0o040_000;
pub(crate) const S_IFREG: u16 = 0o100_000;
pub(crate) const S_IFLNK: u16 = 0o120_000;

// Extended field types of an inode (`INO_EXT_TYPE_*`).
pub(crate) const X_NAME: u8 = 4;
pub(crate) const X_DSTREAM: u8 = 8;
pub(crate) const X_DIR_STATS: u8 = 10;
pub(crate) const X_SPARSE_BYTES: u8 = 13;

/// The directory record's extended field that names a hard link (`DREC_EXT_TYPE_SIBLING_ID`).
pub(crate) const DREC_X_SIBLING_ID: u8 = 1;

// Extended field flags.
pub(crate) const XF_DO_NOT_COPY: u8 = 0x02;
pub(crate) const XF_SYSTEM_FIELD: u8 = 0x20;
pub(crate) const XF_USER_FIELD: u8 = 0x10;

/// The folder keeps directory statistics (a record of its own; not written here).
pub(crate) const INODE_MAINTAIN_DIR_STATS: u64 = 0x2;
pub(crate) const INODE_WAS_CLONED: u64 = 0x10;
pub(crate) const INODE_IS_SPARSE: u64 = 0x200;
pub(crate) const INODE_WAS_EVER_CLONED: u64 = 0x400;
pub(crate) const INODE_HAS_FINDER_INFO: u64 = 0x100;
pub(crate) const INODE_HAS_RSRC_FORK: u64 = 0x4000;
pub(crate) const INODE_NO_RSRC_FORK: u64 = 0x8000;

fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "file-system tree",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// A key's header: the object id and the type.
pub(crate) fn key(id: u64, kind: u8) -> Vec<u8> {
    (id & OBJ_ID_MASK | (u64::from(kind) << 60))
        .to_le_bytes()
        .to_vec()
}

/// A name's stored length: its bytes and the NUL.
fn with_nul(name: &str) -> u16 {
    u16::try_from(name.len().saturating_add(1)).unwrap_or(u16::MAX)
}

/// A file extent record's key.
pub(crate) fn extent_key(id: u64, logical: u64) -> Vec<u8> {
    let mut k = key(id, T_FILE_EXTENT);
    k.extend_from_slice(&logical.to_le_bytes());
    k
}

/// An extended attribute record's key (the name with its NUL).
pub(crate) fn xattr_key(id: u64, name: &str) -> Vec<u8> {
    let mut k = key(id, T_XATTR);
    k.extend_from_slice(&with_nul(name).to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k
}

/// A sibling link or sibling map record's key.
pub(crate) fn sibling_key(id: u64, kind: u8, sibling: u64) -> Vec<u8> {
    let mut k = key(id, kind);
    if kind == T_SIBLING_LINK {
        k.extend_from_slice(&sibling.to_le_bytes());
    }
    k
}

/// A directory record's value.
pub(crate) fn drec_value(file_id: u64, date_added: u64, dt: u16) -> Vec<u8> {
    let mut v = file_id.to_le_bytes().to_vec();
    v.extend_from_slice(&date_added.to_le_bytes());
    v.extend_from_slice(&dt.to_le_bytes());
    v
}

/// A directory record's value for one name of a hard-linked item: the plain
/// value and the sibling id extended field.
pub(crate) fn drec_value_linked(file_id: u64, date_added: u64, dt: u16, sibling: u64) -> Vec<u8> {
    let mut v = drec_value(file_id, date_added, dt);
    v.extend_from_slice(&encode_fields(&[Field {
        kind: DREC_X_SIBLING_ID,
        flags: DREC_SIBLING_FLAGS,
        data: sibling.to_le_bytes().to_vec(),
    }]));
    v
}

/// The flags the sibling id field of a directory record carries.
pub(crate) const DREC_SIBLING_FLAGS: u8 = XF_SYSTEM_FIELD;

/// The sibling id a directory record's value carries (`None` for a plain name).
pub(crate) fn drec_sibling(value: &[u8]) -> Result<Option<u64>> {
    let fields = parse_fields(value.get(18..).unwrap_or(&[]))?;
    Ok(fields
        .iter()
        .find(|f| f.kind == DREC_X_SIBLING_ID)
        .and_then(|f| le_u64(&f.data, 0)))
}

/// A sibling link record's value: the folder and the name of one hard link.
pub(crate) fn sibling_link_value(parent: u64, name: &str) -> Vec<u8> {
    let mut v = parent.to_le_bytes().to_vec();
    v.extend_from_slice(&with_nul(name).to_le_bytes());
    v.extend_from_slice(name.as_bytes());
    v.push(0);
    v
}

/// Parses a sibling link value: (parent folder, name).
pub(crate) fn parse_sibling_link(value: &[u8]) -> Result<(u64, String)> {
    let parent = le_u64(value, 0).ok_or_else(|| bad("sibling link record is too short"))?;
    let len = usize::from(le_u16(value, 8).ok_or_else(|| bad("sibling link record is too short"))?);
    let raw = value
        .get(10..)
        .and_then(|rest| rest.get(..len))
        .ok_or_else(|| bad("sibling link name runs past its record"))?;
    Ok((parent, String::from_utf8_lossy(up_to_nul(raw)).into_owned()))
}

/// `bytes` before the first NUL.
fn up_to_nul(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == 0).next().unwrap_or_default()
}

/// An extended attribute record's value with the data in the record.
pub(crate) fn xattr_value_embedded(flags: u16, data: &[u8]) -> Vec<u8> {
    let mut v = (flags | XATTR_DATA_EMBEDDED).to_le_bytes().to_vec();
    v.extend_from_slice(&u16::try_from(data.len()).unwrap_or(u16::MAX).to_le_bytes());
    v.extend_from_slice(data);
    v
}

/// An extended attribute record's value that points at a data stream `sid`.
pub(crate) fn xattr_value_stream(
    flags: u16,
    sid: u64,
    size: u64,
    alloc: u64,
    crypto_id: u64,
) -> Vec<u8> {
    let mut v = (flags | XATTR_DATA_STREAM).to_le_bytes().to_vec();
    v.extend_from_slice(&48u16.to_le_bytes());
    v.extend_from_slice(&sid.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v.extend_from_slice(&alloc.to_le_bytes());
    v.extend_from_slice(&crypto_id.to_le_bytes());
    // bytes written, bytes read
    v.extend_from_slice(&[0u8; 16]);
    v
}

/// A file extent record's value.
pub(crate) fn extent_value(len: u64, paddr: u64) -> Vec<u8> {
    let mut v = len.to_le_bytes().to_vec();
    v.extend_from_slice(&paddr.to_le_bytes());
    v.extend_from_slice(&0u64.to_le_bytes());
    v
}

/// `j_file_extent_val_t.flags` (the top byte of the length word): `crypto_id`
/// is the extent's data-unit number, not the id of an encryption record.
pub(crate) const FEXT_CRYPTO_ID_IS_TWEAK: u64 = 0x01;

/// A file extent record's value on an encrypted volume, for data first written
/// at `paddr`: the units are numbered by that block (measured on a Mac-made
/// sample; a hole has block 0).
pub(crate) fn extent_value_tweaked(len: u64, paddr: u64) -> Vec<u8> {
    let mut v = (len | (FEXT_CRYPTO_ID_IS_TWEAK << 56))
        .to_le_bytes()
        .to_vec();
    v.extend_from_slice(&paddr.to_le_bytes());
    v.extend_from_slice(&paddr.to_le_bytes());
    v
}

/// One extended field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Field {
    pub kind: u8,
    pub flags: u8,
    pub data: Vec<u8>,
}

/// The extended fields of a blob, strictly: a blob that does not add up is
/// damage (the writer will not rewrite an inode it cannot read whole).
pub(crate) fn parse_fields(blob: &[u8]) -> Result<Vec<Field>> {
    if blob.is_empty() {
        return Ok(Vec::new());
    }
    let short = || bad("extended field table is cut short");
    let count = usize::from(le_u16(blob, 0).ok_or_else(|| bad("extended fields are cut short"))?);
    // The table: a four-byte head, then four bytes for each field; the data follows.
    let table = count
        .checked_mul(4)
        .and_then(|t| t.checked_add(4))
        .ok_or_else(short)?;
    let entries = blob.get(4..table).ok_or_else(short)?;
    let mut rest = blob.get(table..).ok_or_else(short)?;
    let mut out = Vec::with_capacity(count);
    for &[kind, flags, lo, hi] in entries.as_chunks::<4>().0 {
        let size = usize::from(u16::from_le_bytes([lo, hi]));
        let data = rest
            .get(..size)
            .ok_or_else(|| bad("extended field runs past the record"))?;
        out.push(Field {
            kind,
            flags,
            data: data.to_vec(),
        });
        // The last field's padding may be missing.
        rest = rest.get(size.next_multiple_of(8)..).unwrap_or_default();
    }
    Ok(out)
}

/// The blob for `fields` (empty for none).
pub(crate) fn encode_fields(fields: &[Field]) -> Vec<u8> {
    if fields.is_empty() {
        return Vec::new();
    }
    // The fields of one inode: far below 64 KiB (an inode fits a tree node).
    let u16_of = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    let used = fields.iter().fold(0usize, |sum, f| {
        sum.saturating_add(f.data.len().next_multiple_of(8))
    });
    let mut out = u16_of(fields.len()).to_le_bytes().to_vec();
    out.extend_from_slice(&u16_of(used).to_le_bytes());
    for f in fields {
        out.push(f.kind);
        out.push(f.flags);
        out.extend_from_slice(&u16_of(f.data.len()).to_le_bytes());
    }
    for f in fields {
        out.extend_from_slice(&f.data);
        let pad = f
            .data
            .len()
            .next_multiple_of(8)
            .saturating_sub(f.data.len());
        out.resize(out.len().saturating_add(pad), 0);
    }
    out
}

/// An inode record's value, editable.
#[derive(Debug, Clone)]
pub(crate) struct Ino {
    pub fixed: [u8; INODE_FIXED_LEN],
    pub fields: Vec<Field>,
}

impl Ino {
    pub fn parse(value: &[u8]) -> Result<Self> {
        let fixed: [u8; INODE_FIXED_LEN] = value
            .get(..INODE_FIXED_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| bad("inode record is too short"))?;
        let fields = parse_fields(value.get(INODE_FIXED_LEN..).unwrap_or(&[]))?;
        Ok(Self { fixed, fields })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = self.fixed.to_vec();
        v.extend_from_slice(&encode_fields(&self.fields));
        v
    }

    pub fn u64_at(&self, at: usize) -> u64 {
        le_u64(&self.fixed, at).unwrap_or(0)
    }
    /// Writes the fixed part at `at` (one of the `I_*` offsets).
    fn set_bytes<const N: usize>(&mut self, at: usize, v: [u8; N]) {
        if let Some(to) = self
            .fixed
            .get_mut(at..)
            .and_then(<[u8]>::first_chunk_mut::<N>)
        {
            *to = v;
        }
    }
    pub fn set_u64(&mut self, at: usize, v: u64) {
        self.set_bytes(at, v.to_le_bytes());
    }
    pub fn u32_at(&self, at: usize) -> u32 {
        le_u32(&self.fixed, at).unwrap_or(0)
    }
    pub fn set_u32(&mut self, at: usize, v: u32) {
        self.set_bytes(at, v.to_le_bytes());
    }
    pub fn set_u16(&mut self, at: usize, v: u16) {
        self.set_bytes(at, v.to_le_bytes());
    }
    pub fn mode(&self) -> u16 {
        le_u16(&self.fixed, I_MODE).unwrap_or(0)
    }
    pub fn parent(&self) -> u64 {
        self.u64_at(I_PARENT)
    }
    pub fn private_id(&self) -> u64 {
        self.u64_at(I_PRIVATE)
    }
    pub fn is_dir(&self) -> bool {
        self.mode() & S_IFMT == S_IFDIR
    }
    pub fn is_file(&self) -> bool {
        self.mode() & S_IFMT == S_IFREG
    }
    /// `nchildren` of a folder, the link count of anything else.
    pub fn nchildren(&self) -> i32 {
        self.u32_at(I_NCHILD).cast_signed()
    }
    pub fn set_nchildren(&mut self, n: i32) {
        self.set_u32(I_NCHILD, n.cast_unsigned());
    }
    pub fn field(&self, kind: u8) -> Option<&Field> {
        self.fields.iter().find(|f| f.kind == kind)
    }
    /// Replaces the field of `kind`, or adds it in type order.
    pub fn set_field(&mut self, f: Field) {
        match self.fields.iter_mut().find(|x| x.kind == f.kind) {
            Some(x) => *x = f,
            None => {
                let at = self.fields.partition_point(|x| x.kind < f.kind);
                self.fields.insert(at, f);
            }
        }
    }
    /// (size, allocated size) of the data stream; `None` without one.
    pub fn dstream(&self) -> Option<(u64, u64)> {
        let d = &self.field(X_DSTREAM)?.data;
        Some((le_u64(d, 0)?, le_u64(d, 8)?))
    }
    /// Sets the data stream's sizes, keeping its other counters.
    pub fn set_dstream(&mut self, size: u64, alloc: u64) {
        let mut data = self
            .field(X_DSTREAM)
            .map_or_else(|| vec![0u8; 40], |f| f.data.clone());
        data.resize(40, 0);
        for (to, from) in data
            .iter_mut()
            .zip(size.to_le_bytes().into_iter().chain(alloc.to_le_bytes()))
        {
            *to = from;
        }
        self.set_field(Field {
            kind: X_DSTREAM,
            flags: XF_SYSTEM_FIELD,
            data,
        });
    }
    /// Names the encryption record new extents of the data stream use
    /// (`default_crypto_id`). Nothing without a data stream.
    pub fn set_default_crypto_id(&mut self, id: u64) {
        let data = self.fields.iter_mut().find(|f| f.kind == X_DSTREAM);
        if let Some(to) = data
            .and_then(|f| f.data.get_mut(16..))
            .and_then(<[u8]>::first_chunk_mut::<8>)
        {
            *to = id.to_le_bytes();
        }
    }
    /// The name field, without its NUL.
    pub fn name(&self) -> Option<String> {
        let d = &self.field(X_NAME)?.data;
        Some(String::from_utf8_lossy(up_to_nul(d)).into_owned())
    }
    pub fn set_name(&mut self, name: &str) {
        let mut data = name.as_bytes().to_vec();
        data.push(0);
        self.set_field(Field {
            kind: X_NAME,
            flags: XF_DO_NOT_COPY,
            data,
        });
    }
}

/// Everything a new inode starts with.
pub(crate) struct NewInode<'a> {
    pub parent: u64,
    pub id: u64,
    pub name: &'a str,
    pub mode: u16,
    pub owner: u32,
    pub group: u32,
    pub times: [u64; 4],
    pub internal_flags: u64,
    pub nlink: i32,
    pub dstream: Option<(u64, u64)>,
}

impl NewInode<'_> {
    pub fn build(&self) -> Ino {
        let mut ino = Ino {
            fixed: [0; INODE_FIXED_LEN],
            fields: Vec::new(),
        };
        ino.set_u64(I_PARENT, self.parent);
        ino.set_u64(I_PRIVATE, self.id);
        for (at, t) in [I_CREATE, I_MOD, I_CHANGE, I_ACCESS]
            .into_iter()
            .zip(self.times)
        {
            ino.set_u64(at, t);
        }
        ino.set_u64(I_FLAGS, self.internal_flags);
        ino.set_nchildren(self.nlink);
        ino.set_u32(I_OWNER, self.owner);
        ino.set_u32(I_GROUP, self.group);
        ino.set_u16(I_MODE, self.mode);
        ino.set_name(self.name);
        if let Some((size, alloc)) = self.dstream {
            ino.set_dstream(size, alloc);
        }
        ino
    }
}

/// The order of the file-system tree's keys: object id, record type, then
/// what the type sorts by (design §5.3).
pub(crate) fn fs_cmp(a: &[u8], b: &[u8], hashed: bool) -> Ordering {
    let head = |k: &[u8]| {
        let w = le_u64(k, 0).unwrap_or(0);
        (w & OBJ_ID_MASK, w >> 60)
    };
    let (ha, hb) = (head(a), head(b));
    if ha != hb {
        return ha.cmp(&hb);
    }
    match u8::try_from(ha.1).unwrap_or(0) {
        T_DIR_REC => hash::cmp_drec(a, b, hashed),
        T_FILE_EXTENT | T_SIBLING_LINK => le_u64(a, 8).cmp(&le_u64(b, 8)),
        T_XATTR => xattr_name(a).cmp(xattr_name(b)),
        _ => a.get(8..).cmp(&b.get(8..)),
    }
}

fn xattr_name(k: &[u8]) -> &[u8] {
    let len = usize::from(le_u16(k, 8).unwrap_or(0));
    up_to_nul(
        k.get(10..)
            .and_then(|rest| rest.get(..len))
            .unwrap_or_default(),
    )
}

/// The comparator of a volume's file-system tree.
pub(crate) fn fs_comparator(rules: NameRules) -> KeyCmp {
    let hashed = rules.hashed;
    Arc::new(move |a: &[u8], b: &[u8]| fs_cmp(a, b, hashed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_round_trip_and_keep_unknown_ones() {
        let fields = vec![
            Field {
                kind: 4,
                flags: 2,
                data: b"abc\0".to_vec(),
            },
            Field {
                kind: 8,
                flags: 0x20,
                data: vec![7; 40],
            },
            Field {
                kind: 99,
                flags: 1,
                data: vec![1, 2, 3],
            },
        ];
        let blob = encode_fields(&fields);
        assert_eq!(parse_fields(&blob).unwrap(), fields);
        assert!(parse_fields(&blob[..blob.len() - 9]).is_err());
        assert!(parse_fields(&[200, 0, 0, 0]).is_err());
        assert!(parse_fields(&[]).unwrap().is_empty());
    }

    #[test]
    fn the_reader_parses_what_the_writer_builds() {
        let ino = NewInode {
            parent: 2,
            id: 16,
            name: "hello",
            mode: S_IFREG | 0o644,
            owner: 501,
            group: 20,
            times: [1, 2, 3, 4],
            internal_flags: 0,
            nlink: 1,
            dstream: Some((5, 4096)),
        }
        .build();
        let r = crate::records::Inode::parse(&ino.to_bytes()).unwrap();
        assert_eq!((r.parent, r.private_id, r.mode), (2, 16, S_IFREG | 0o644));
        assert_eq!(r.name.as_deref(), Some("hello"));
        assert_eq!(r.dstream.map(|d| (d.size, d.alloc_size)), Some((5, 4096)));
        assert_eq!((r.created, r.modified, r.changed, r.accessed), (1, 2, 3, 4));
    }

    #[test]
    fn keys_order_by_id_type_then_the_type_s_own_field() {
        let rules = NameRules {
            hashed: true,
            case_fold: true,
        };
        let c = |a: &[u8], b: &[u8]| fs_cmp(a, b, true);
        assert_eq!(c(&key(2, T_INODE), &key(2, T_DIR_REC)), Ordering::Less);
        assert_eq!(c(&key(3, T_INODE), &key(2, T_DIR_REC)), Ordering::Greater);
        assert_eq!(c(&extent_key(5, 0), &extent_key(5, 4096)), Ordering::Less);
        let d1 = hash::drec_key(2, "a", rules);
        let d2 = hash::drec_key(2, "b", rules);
        assert_ne!(c(&d1, &d2), Ordering::Equal);
        assert_eq!(c(&xattr_key(5, "a"), &xattr_key(5, "ab")), Ordering::Less);
    }
}
