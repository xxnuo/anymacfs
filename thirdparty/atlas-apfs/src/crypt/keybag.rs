// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The keybags (*APFS Reference*, `media_keybag_t` and `kb_locker_t`): read,
//! decrypted with the UUID they belong to, verified and parsed.

use atlas_luks::xts::Xts;

use crate::bytes::{array, le_u16, le_u32, le_u64, len64};
use crate::container::Blocks;
use crate::object::fletcher64;
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

/// `o_type` of the container keybag (`keys`) and of a volume keybag
/// (`recs`), as the little-endian field reads.
pub(crate) const TYPE_CONTAINER_KEYBAG: u32 = 0x6B65_7973;
pub(crate) const TYPE_VOLUME_KEYBAG: u32 = 0x7265_6373;

/// Keybag tags.
pub(crate) const TAG_VOLUME_KEY: u16 = 2;
pub(crate) const TAG_VOLUME_UNLOCK_RECORDS: u16 = 3;
pub(crate) const TAG_PASSPHRASE_HINT: u16 = 4;

/// `kl_version`.
const VERSION: u16 = 2;
/// Bytes of the object header before the locker, of the locker's own header
/// and of an entry's header.
const OBJ_LEN: usize = 32;
const LOCKER_LEN: usize = 16;
const ENTRY_LEN: usize = 24;
/// Entries start on this boundary.
const ENTRY_ALIGN: usize = 16;
/// `APFS_VOL_KEYBAG_ENTRY_MAX_SIZE`: an entry's data is shorter than this.
const MAX_ENTRY_DATA: usize = 512;
/// Most entries kept.
const MAX_ENTRIES: usize = 256;
/// Most blocks one keybag spans.
pub(crate) const MAX_KEYBAG_BLOCKS: u64 = 16;
/// The XTS data unit.
const UNIT: u64 = 512;

fn corrupt(paddr: u64, kind: CorruptKind) -> Error {
    Error::Corrupt(Corruption::new("keybag", Location::Block(paddr), kind))
}

/// One keybag entry.
pub(crate) struct Entry {
    pub uuid: [u8; 16],
    pub tag: u16,
    pub data: Vec<u8>,
}

/// A keybag's entries.
pub(crate) struct Keybag {
    pub entries: Vec<Entry>,
}

impl Keybag {
    /// Reads the keybag of `count` blocks at `paddr`, encrypted with `uuid`,
    /// whose object type is `kind`.
    pub fn read(
        blocks: &Blocks,
        paddr: u64,
        count: u64,
        uuid: &[u8; 16],
        kind: u32,
    ) -> Result<Self> {
        if paddr == 0 || count == 0 || count > MAX_KEYBAG_BLOCKS {
            return Err(corrupt(
                paddr,
                CorruptKind::OutOfRange {
                    field: "keybag block count",
                    value: count,
                    limit_name: "MAX_KEYBAG_BLOCKS",
                    limit: MAX_KEYBAG_BLOCKS,
                },
            ));
        }
        let size = u64::from(blocks.block_size);
        let len = usize::try_from(count.saturating_mul(size))
            .map_err(|_| Error::unsupported("a keybag too large for this system"))?;
        let mut data = vec![0u8; len];
        blocks.read(paddr, &mut data)?;
        decrypt(&mut data, paddr.saturating_mul(size / UNIT), uuid)?;

        let short = || {
            corrupt(
                paddr,
                CorruptKind::Truncated {
                    needed: len64(OBJ_LEN),
                    available: len64(data.len()),
                },
            )
        };
        let stored = le_u64(&data, 0).ok_or_else(short)?;
        let computed = fletcher64(&data);
        if stored != computed {
            return Err(corrupt(
                paddr,
                CorruptKind::BadSignature {
                    expected: computed,
                    found: stored,
                },
            ));
        }
        let found = le_u32(&data, 24).ok_or_else(short)?;
        if found != kind {
            return Err(corrupt(
                paddr,
                CorruptKind::InvalidValue {
                    field: "keybag object type",
                    value: u64::from(found),
                },
            ));
        }
        Self::parse(data.get(OBJ_LEN..).ok_or_else(short)?, paddr)
    }

    /// Parses a decrypted `kb_locker_t`.
    pub fn parse(locker: &[u8], paddr: u64) -> Result<Self> {
        let bad = |field, value| corrupt(paddr, CorruptKind::InvalidValue { field, value });
        let short = || {
            corrupt(
                paddr,
                CorruptKind::Truncated {
                    needed: len64(LOCKER_LEN),
                    available: len64(locker.len()),
                },
            )
        };
        let version = le_u16(locker, 0).ok_or_else(short)?;
        if version != VERSION {
            return Err(bad("keybag version", u64::from(version)));
        }
        let count = usize::from(le_u16(locker, 2).ok_or_else(short)?);
        let bytes = le_u32(locker, 4).ok_or_else(short)?;
        // `kl_nbytes` counts the locker's header and its entries.
        let used = usize::try_from(bytes)
            .ok()
            .filter(|&n| n >= LOCKER_LEN && n <= locker.len())
            .and_then(|n| locker.get(..n))
            .ok_or_else(|| bad("keybag length", u64::from(bytes)))?;
        if count > MAX_ENTRIES {
            return Err(bad("keybag entry count", len64(count)));
        }
        let mut entries = Vec::with_capacity(count);
        let mut at = LOCKER_LEN;
        for _ in 0..count {
            let overrun = || bad("keybag entry offset", len64(at));
            let uuid: [u8; 16] = array(used, at).ok_or_else(overrun)?;
            let tag = le_u16(used, at.saturating_add(16)).ok_or_else(overrun)?;
            let len = usize::from(le_u16(used, at.saturating_add(18)).ok_or_else(overrun)?);
            if len >= MAX_ENTRY_DATA {
                return Err(bad("keybag entry length", len64(len)));
            }
            let start = at.saturating_add(ENTRY_LEN);
            let data = used
                .get(start..start.saturating_add(len))
                .ok_or_else(overrun)?
                .to_vec();
            entries.push(Entry { uuid, tag, data });
            at = start
                .saturating_add(len)
                .checked_next_multiple_of(ENTRY_ALIGN)
                .ok_or_else(overrun)?;
        }
        Ok(Self { entries })
    }

    /// The first entry for `uuid` tagged `tag`.
    pub fn find(&self, uuid: &[u8; 16], tag: u16) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.tag == tag && &e.uuid == uuid)
    }
}

/// Decrypts a keybag whose first 512-byte unit is number `first` of the
/// container: AES-128-XTS keyed with the UUID twice.
pub(crate) fn decrypt(data: &mut [u8], first: u64, uuid: &[u8; 16]) -> Result<()> {
    let xts = keybag_key(uuid)?;
    let mut unit = first;
    for sector in data.chunks_mut(512) {
        xts.decrypt_sector(unit, sector);
        unit = unit.wrapping_add(1);
    }
    Ok(())
}

/// The XTS key of a keybag.
pub(crate) fn keybag_key(uuid: &[u8; 16]) -> Result<Xts> {
    let mut key = [0u8; 32];
    for (dst, src) in key.iter_mut().zip(uuid.iter().chain(uuid.iter())) {
        *dst = *src;
    }
    Xts::new(&key).ok_or_else(|| Error::unsupported("the keybag cipher could not be set up"))
}
