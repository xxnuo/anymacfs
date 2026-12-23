// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A locked volume and its unlock: password or personal recovery key.

use std::sync::Arc;

use atlas_luks::kdf::{self, Hash};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::blob::{Kek, Vek};
use super::cipher::VolumeCipher;
use super::keybag::{
    Keybag, TAG_PASSPHRASE_HINT, TAG_VOLUME_KEY, TAG_VOLUME_UNLOCK_RECORDS, TYPE_CONTAINER_KEYBAG,
    TYPE_VOLUME_KEYBAG,
};
use super::keywrap;
use crate::bytes::le_u64;
use crate::container::Container;
use crate::volume::{ApfsSuperblock, Volume, check_features};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::fs::{FileSystem, LockedVolume};
use atlas_fs_core::io::block::BlockSource;

/// The user UUID of a personal recovery key's unlock record
/// (`APFS_FV_PERSONAL_RECOVERY_KEY_UUID`).
pub(crate) const PERSONAL_RECOVERY_UUID: [u8; 16] = [
    0xEB, 0xC6, 0xC0, 0x64, 0x00, 0x00, 0x11, 0xAA, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC,
];
/// Unlock records no typed secret opens: institutional and iCloud recovery.
const NO_SECRET_UUIDS: [[u8; 16]; 4] = [
    uuid(0xC064_EBC6, 0x0000_11AA_AA11_0030_6543_ECAC),
    uuid(0x2FA3_1400, 0xBAFF_4DE7_AE2A_C3AA_6E1F_D340),
    uuid(0x64C0_C6EB, 0x0000_11AA_AA11_0030_6543_ECAC),
    uuid(0xEC1C_2AD9, 0xB618_4ED6_BD8D_50F3_61C2_7507),
];

const fn uuid(head: u32, tail: u128) -> [u8; 16] {
    (((head as u128) << 96) | tail).to_be_bytes()
}

/// Most PBKDF2 iterations of one record, and of one unlock over every record
/// (the caps the LUKS reader uses).
const MAX_ITERATIONS: u64 = 20_000_000;
const MAX_ITERATIONS_TOTAL: u64 = 160_000_000;
/// Longest password hint shown, in bytes.
const MAX_HINT: usize = 512;
/// `nx_flags`: the container is encrypted in software.
const NX_CRYPTO_SW: u64 = 0x4;
/// `apfs_fs_flags`: one key encrypts the whole volume.
const FS_ONEKEY: u64 = 0x8;

const ONLY_ON_ITS_MAC: &str = "this volume can only be unlocked on the Mac it came from";

fn corrupt(structure: &'static str, what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        structure,
        Location::Block(0),
        CorruptKind::Other(what),
    ))
}

/// An encrypted volume waiting for its password.
pub(crate) struct Locked {
    container: Arc<Container>,
    sb: ApfsSuperblock,
    /// The volume's slot in the container, from 1: its node cache space.
    space: u16,
    vek: Vek,
    /// The volume keybag's unlock records, by user UUID.
    keks: Vec<([u8; 16], Kek)>,
    hint: Option<String>,
}

/// The locked volume `sb` of `container`, in slot `slot`. Fails when no typed
/// secret can ever open it, or when its keybags cannot be read. Needs no key
/// derivation.
pub(crate) fn locked(
    container: &Arc<Container>,
    sb: ApfsSuperblock,
    slot: usize,
) -> Result<Arc<dyn LockedVolume>> {
    Ok(Arc::new(prepare(container, sb, slot)?))
}

/// The cipher that opens the encrypted volume in slot `slot` of the container
/// in `source`: the very one its file-system tree was read through. The writer
/// takes it from here and never derives one of its own.
pub(crate) fn cipher_of(
    source: Arc<dyn BlockSource>,
    slot: usize,
    secret: &str,
) -> Result<Arc<VolumeCipher>> {
    let container = Container::open(source)?;
    let &oid = container
        .superblock
        .fs_oids
        .get(slot)
        .ok_or_else(|| Error::unsupported("there is no such volume"))?;
    let sb = crate::read_superblock(&container, oid)?;
    let (cipher, _) = prepare(&container, sb, slot)?.open(secret)?;
    Ok(cipher)
}

/// Whether a typed secret can ever open the encrypted volume `sb`: its
/// keybags are read, no key is derived.
pub(crate) fn openable(container: &Arc<Container>, sb: ApfsSuperblock, slot: usize) -> Result<()> {
    prepare(container, sb, slot).map(|_| ())
}

fn prepare(container: &Arc<Container>, sb: ApfsSuperblock, slot: usize) -> Result<Locked> {
    check_features(&sb)?;
    // While a volume is being encrypted or decrypted only some of its data is
    // under the key, and reading the rest through it would give noise.
    if sb.er_state_oid != 0 {
        return Err(Error::unsupported(
            "this volume is part-way through changing its encryption",
        ));
    }
    let nx = &container.superblock;
    // Without both flags the keys are held by the Mac's Secure Enclave.
    if nx.flags & NX_CRYPTO_SW == 0 || sb.fs_flags & FS_ONEKEY == 0 {
        return Err(Error::unsupported(ONLY_ON_ITS_MAC));
    }
    let (paddr, count) = nx.keylocker;
    let outer = Keybag::read(
        &container.blocks,
        paddr,
        count,
        &nx.uuid,
        TYPE_CONTAINER_KEYBAG,
    )?;
    let vek = outer
        .find(&sb.uuid, TAG_VOLUME_KEY)
        .ok_or_else(|| corrupt("container keybag", "there is no key for the volume"))?;
    let vek = Vek::parse(&vek.data)
        .ok_or_else(|| corrupt("container keybag", "the wrapped volume key is damaged"))?;
    let location = outer
        .find(&sb.uuid, TAG_VOLUME_UNLOCK_RECORDS)
        .ok_or_else(|| corrupt("container keybag", "there is no volume keybag"))?;
    // A `prange_t`: first block and block count.
    let (Some(start), Some(blocks)) = (le_u64(&location.data, 0), le_u64(&location.data, 8)) else {
        return Err(corrupt(
            "container keybag",
            "the volume keybag location is short",
        ));
    };
    let inner = Keybag::read(
        &container.blocks,
        start,
        blocks,
        &sb.uuid,
        TYPE_VOLUME_KEYBAG,
    )?;
    let keks: Vec<_> = inner
        .entries
        .iter()
        .filter(|e| e.tag == TAG_VOLUME_UNLOCK_RECORDS && !NO_SECRET_UUIDS.contains(&e.uuid))
        .filter_map(|e| Kek::parse(&e.data).map(|kek| (e.uuid, kek)))
        .collect();
    if keks.is_empty() {
        return Err(Error::unsupported(
            "this volume has no password or recovery key that Disk Atlas can use",
        ));
    }
    let hint = inner
        .entries
        .iter()
        .find(|e| e.tag == TAG_PASSPHRASE_HINT)
        .and_then(|e| hint_text(&e.data));
    let space = u16::try_from(slot.saturating_add(1)).unwrap_or(u16::MAX);
    Ok(Locked {
        container: Arc::clone(container),
        sb,
        space,
        vek,
        keks,
        hint,
    })
}

/// A hint: UTF-8 up to the first NUL, without control characters.
fn hint_text(data: &[u8]) -> Option<String> {
    let data = data.get(..data.len().min(MAX_HINT))?;
    let data = data.split(|&b| b == 0).next()?;
    let text: String = String::from_utf8_lossy(data)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    (!text.trim().is_empty()).then_some(text)
}

/// `secret` as a personal recovery key is written, when it has that shape:
/// 24 letters and digits in groups of four joined by hyphens.
pub(crate) fn recovery_key(secret: &str) -> Option<Zeroizing<String>> {
    let mut plain = Zeroizing::new(String::with_capacity(24));
    for c in secret.chars() {
        if c.is_ascii_alphanumeric() {
            if plain.len() >= 24 {
                return None;
            }
            plain.push(c.to_ascii_uppercase());
        } else if c != '-' && !c.is_whitespace() {
            return None;
        }
    }
    if plain.len() != 24 {
        return None;
    }
    let mut out = Zeroizing::new(String::with_capacity(29));
    for (i, c) in plain.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(c);
    }
    Some(out)
}

impl Locked {
    /// The key encryption key `secret` opens in `record`, or `None`.
    fn try_record(record: &Kek, secret: &str) -> Option<Zeroizing<Vec<u8>>> {
        let rounds = u32::try_from(record.iterations).ok()?;
        let mut derived = Zeroizing::new(vec![0u8; record.password_key]);
        kdf::pbkdf2(
            Hash::Sha256,
            secret.as_bytes(),
            &record.salt,
            rounds,
            &mut derived,
        );
        let mut kek = keywrap::unwrap(&derived, &record.wrapped)?;
        // A 128-bit key stored in 256 bits has a zero second half.
        if kek.len() == 32 && kek.iter().skip(16).all(|&b| b == 0) {
            kek.truncate(16);
        }
        Some(kek)
    }

    /// The key encryption key that `secret` opens.
    fn kek(&self, secret: &str) -> Result<Zeroizing<Vec<u8>>> {
        let recovery = recovery_key(secret);
        // The same key without its hyphens: which form the password key is made
        // from is not documented, so both are tried on the recovery record.
        let plain = recovery
            .as_ref()
            .map(|text| Zeroizing::new(text.replace('-', "")));
        // The records to try, with the text to try on each: a recovery key
        // goes to the recovery record first.
        let mut attempts: Vec<(&Kek, &str)> = Vec::new();
        for text in recovery.iter().chain(plain.iter()) {
            attempts.extend(
                self.keks
                    .iter()
                    .filter(|(who, _)| *who == PERSONAL_RECOVERY_UUID)
                    .map(|(_, kek)| (kek, text.as_str())),
            );
        }
        attempts.extend(
            self.keks
                .iter()
                .filter(|(who, _)| *who != PERSONAL_RECOVERY_UUID)
                .map(|(_, kek)| (kek, secret)),
        );
        let mut left = MAX_ITERATIONS_TOTAL;
        let mut skipped = false;
        for (record, text) in attempts {
            let cost = record.iterations;
            if cost == 0 || cost > MAX_ITERATIONS || cost > left {
                skipped = true;
                continue;
            }
            left = left.saturating_sub(cost);
            if let Some(kek) = Self::try_record(record, text) {
                return Ok(kek);
            }
        }
        if skipped {
            return Err(Error::unsupported(
                "this volume asks for more key-derivation work than Disk Atlas will do",
            ));
        }
        Err(Error::WrongPassword)
    }

    /// The volume keys `kek` gives: one, or the two readings of a key
    /// converted from CoreStorage (the published notes disagree on which half
    /// of the digest extends it; the tree's checksum decides).
    fn volume_keys(&self, kek: &[u8]) -> Result<Vec<Zeroizing<Vec<u8>>>> {
        let wrapped = &self.vek.wrapped;
        let len = wrapped.len().saturating_sub(8);
        let key = kek
            .get(..len.min(kek.len()))
            .and_then(|kek| keywrap::unwrap(kek, wrapped))
            .ok_or_else(|| {
                corrupt(
                    "container keybag",
                    "the volume key does not open with the volume's key",
                )
            })?;
        if key.len() == 32 {
            return Ok(vec![key]);
        }
        let digest = Sha256::new()
            .chain_update(key.as_slice())
            .chain_update(self.sb.uuid)
            .finalize();
        let digest = Zeroizing::new(<[u8; 32]>::from(digest));
        let (head, tail) = digest.split_at(16);
        Ok([head, tail]
            .into_iter()
            .map(|half| {
                let mut full = Zeroizing::new(Vec::with_capacity(32));
                full.extend_from_slice(&key);
                full.extend_from_slice(half);
                full
            })
            .collect())
    }
}

impl LockedVolume for Locked {
    fn hint(&self) -> Option<String> {
        self.hint.clone()
    }

    fn unlock(&self, password: &str) -> Result<Arc<dyn FileSystem>> {
        let (_, volume) = self.open(password)?;
        Ok(Arc::new(volume))
    }
}

impl Locked {
    /// The volume opened with `password`, and the cipher it opened with.
    fn open(&self, password: &str) -> Result<(Arc<VolumeCipher>, Volume)> {
        let kek = self.kek(password)?;
        let mut failure = None;
        for vek in self.volume_keys(&kek)? {
            let cipher = VolumeCipher::new(&vek, self.container.blocks.block_size, self.space)
                .ok_or_else(|| corrupt("container keybag", "the volume key has a wrong length"))?;
            let cipher = Arc::new(cipher);
            match Volume::open_encrypted(
                Arc::clone(&self.container),
                self.sb.clone(),
                self.container.xid(),
                Arc::clone(&cipher),
            ) {
                Ok(volume) => return Ok((cipher, volume)),
                Err(e) => failure = Some(e),
            }
        }
        Err(failure.unwrap_or(Error::WrongPassword))
    }
}
