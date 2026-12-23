// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Software-encrypted volumes (APFS Encrypted): the container and volume
//! keybags, the wrapped keys in them, the password and recovery-key unlock,
//! and the cipher a volume's file-system tree and file data are read through.
//!
//! The key chain is Apple's (*APFS Reference*, "Accessing Encrypted
//! Objects"): the password unwraps a key encryption key (KEK) of the volume
//! keybag, which unwraps the volume encryption key (VEK) of the container
//! keybag. Keybags are AES-XTS encrypted with the UUID they belong to; the
//! tree and the file data with the VEK. The layout of the wrapped keys and
//! the tweak numbering are measured on a published sample volume.
//!
//! Keys and unwrapped material live in [`zeroize::Zeroizing`] buffers, and no
//! type that holds one is `Debug`. They are not locked into memory: this
//! crate forbids `unsafe`.

pub(crate) mod blob;
mod cipher;
mod der;
mod keybag;
mod keywrap;
#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, reason = "the fuzz target uses a part"))]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;
mod unlock;

use crate::bytes::le_u64;
use crate::container::Blocks;

pub(crate) use cipher::{UNIT, VolumeCipher};
pub(crate) use unlock::{cipher_of, locked, openable};

/// The blocks that hold a container's keys, as (first block, count): the
/// container keybag at `keylocker` (`nx_keylocker`) and each volume keybag it
/// names. The writer never takes or frees them. The second value is false when
/// the container keybag could not be read (only the first range is known).
pub(crate) fn key_ranges(
    blocks: &Blocks,
    keylocker: (u64, u64),
    uuid: &[u8; 16],
) -> (Vec<(u64, u64)>, bool) {
    let (paddr, count) = keylocker;
    if paddr == 0 || count == 0 {
        return (Vec::new(), true);
    }
    let mut ranges = vec![(paddr, count)];
    let Ok(bag) = keybag::Keybag::read(blocks, paddr, count, uuid, keybag::TYPE_CONTAINER_KEYBAG)
    else {
        return (ranges, false);
    };
    for entry in &bag.entries {
        if entry.tag == keybag::TAG_VOLUME_UNLOCK_RECORDS
            && let (Some(start), Some(len)) = (le_u64(&entry.data, 0), le_u64(&entry.data, 8))
            && len != 0
        {
            ranges.push((start, len));
        }
    }
    (ranges, true)
}

/// Entry points for the keybag fuzz target.
#[doc(hidden)]
pub(crate) fn fuzz_keybag(data: &[u8]) {
    let Ok(bag) = keybag::Keybag::parse(data, 0) else {
        return;
    };
    for entry in &bag.entries {
        fuzz_blob(&entry.data);
    }
}

/// Parses `data` as a wrapped key of either kind.
#[doc(hidden)]
pub(crate) fn fuzz_blob(data: &[u8]) {
    let _ = blob::Kek::parse(data);
    let _ = blob::Vek::parse(data);
}
