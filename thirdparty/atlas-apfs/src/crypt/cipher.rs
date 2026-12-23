// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The cipher of an unlocked volume: AES-128-XTS with the VEK, in 512-byte
//! data units numbered by physical address. A file-system tree node at block
//! `p` starts at unit `p * block_size / 512`; a file extent starts at unit
//! `crypto_id * block_size / 512`, the block its data was first written to
//! (both measured on a published sample).

use atlas_luks::xts::Xts;

/// Bytes in one XTS data unit.
pub(crate) const UNIT: usize = 512;

/// The size from which a buffer is encrypted or decrypted on several threads.
const PARALLEL_FROM: usize = 512 << 10;

/// The most threads one buffer is split over.
const MAX_THREADS: usize = 4;

/// A volume's data cipher.
pub(crate) struct VolumeCipher {
    xts: Xts,
    /// 512-byte units in a block.
    per_block: u64,
    /// The node cache's address space for blocks this cipher decrypted.
    pub space: u16,
}

impl VolumeCipher {
    /// A cipher for the 32-byte `vek` of a volume with `block_size` blocks.
    pub fn new(vek: &[u8], block_size: u32, space: u16) -> Option<Self> {
        if vek.len() != 32 {
            return None;
        }
        Some(Self {
            xts: Xts::new(vek)?,
            per_block: u64::from(block_size).checked_div(512)?,
            space,
        })
    }

    /// The first data unit of block `block`. `None` past the end of the
    /// numbering.
    pub fn first_unit(&self, block: u64) -> Option<u64> {
        block.checked_mul(self.per_block)
    }

    /// Encrypts `data`, whole blocks that will lie at block `paddr` and are
    /// numbered by that address (a tree node; file data when it is first
    /// written). `false`, with `data` unchanged, past the end of the numbering.
    #[must_use]
    pub fn encrypt_at(&self, paddr: u64, data: &mut [u8]) -> bool {
        let units = u64::try_from(data.len().div_ceil(UNIT)).unwrap_or(u64::MAX);
        let Some(first) = self
            .first_unit(paddr)
            .filter(|first| first.checked_add(units).is_some())
        else {
            return false;
        };
        self.encrypt(first, data);
        true
    }

    /// Decrypts `data`, whole 512-byte units starting with unit `first`.
    pub fn decrypt(&self, first: u64, data: &mut [u8]) {
        self.each_unit(first, data, |xts, unit, sector| {
            xts.decrypt_sector(unit, sector);
        });
    }

    /// The inverse of [`Self::decrypt`].
    pub fn encrypt(&self, first: u64, data: &mut [u8]) {
        self.each_unit(first, data, |xts, unit, sector| {
            xts.encrypt_with_tweak(atlas_luks::xts::tweak_of(unit), sector);
        });
    }

    /// Runs `step` on every 512-byte unit of `data` (the first is unit
    /// `first`). A buffer of a few hundred KiB or more is split at unit
    /// boundaries over a few threads: XTS units are independent.
    fn each_unit<F>(&self, first: u64, data: &mut [u8], step: F)
    where
        F: Fn(&Xts, u64, &mut [u8]) + Sync,
    {
        let run = |first: u64, part: &mut [u8]| {
            let mut unit = first;
            for sector in part.chunks_mut(UNIT) {
                step(&self.xts, unit, sector);
                unit = unit.wrapping_add(1);
            }
        };
        let units = data.len().div_ceil(UNIT);
        let threads = if data.len() >= PARALLEL_FROM {
            std::thread::available_parallelism()
                .map_or(1, std::num::NonZero::get)
                .min(MAX_THREADS)
                .min(units)
        } else {
            1
        };
        if threads <= 1 {
            return run(first, data);
        }
        let per_thread = units.div_ceil(threads).saturating_mul(UNIT).max(UNIT);
        std::thread::scope(|scope| {
            let mut unit = first;
            for part in data.chunks_mut(per_thread) {
                let start = unit;
                unit = unit.wrapping_add((part.len().div_ceil(UNIT)) as u64);
                let run = &run;
                scope.spawn(move || run(start, part));
            }
        });
    }
}
