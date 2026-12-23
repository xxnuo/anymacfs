// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What changes in an operation on an encrypted volume (design
//! `y4-crypto-images.md` §2.4). Every byte of file data goes to the disk
//! through [`Op::write_blocks`], and every record that names encryption is made
//! here, so an operation cannot reach an encrypted volume with a plain one.
//!
//! The file-system tree's nodes are encrypted by the tree writer
//! (`btree.rs`). The superblocks, the object maps, the extent reference tree
//! and the snapshot metadata stay plain. What a record says, and which blocks
//! are plain, is measured on a volume macOS made (design "Changes during
//! build", C2).

use super::fs::Op;
use super::recs::{I_PROT, Ino, NewInode, extent_value, extent_value_tweaked, xattr_value_stream};
use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

/// `CRYPTO_SW_ID`: the one encryption record of a software-encrypted volume.
pub(crate) const CRYPTO_SW_ID: u64 = 4;

fn address(paddr: u64) -> Error {
    Error::Corrupt(Corruption::new(
        "file data",
        Location::Block(paddr),
        CorruptKind::Other("block address is out of range"),
    ))
}

impl Op<'_> {
    /// Writes whole blocks of new file data to `paddr`. On an encrypted volume
    /// `data` is encrypted in place first, numbered by that block.
    pub(crate) fn write_blocks(&mut self, paddr: u64, data: &mut [u8]) -> Result<()> {
        if let Some(crypt) = &self.vol.crypt
            && !crypt.cipher.encrypt_at(paddr, data)
        {
            return Err(address(paddr));
        }
        let at = paddr
            .checked_mul(u64::from(self.io.blocks.block_size))
            .ok_or_else(|| address(paddr))?;
        self.target.write_at(at, data)
    }

    /// The value of a file extent record for data just written at `paddr`
    /// (0: a hole).
    pub(crate) fn extent_value(&self, len: u64, paddr: u64) -> Vec<u8> {
        if self.vol.crypt.is_some() {
            extent_value_tweaked(len, paddr)
        } else {
            extent_value(len, paddr)
        }
    }

    /// A new regular file's inode.
    pub(crate) fn new_file_inode(&self, new: &NewInode<'_>) -> Ino {
        let mut ino = new.build();
        if let Some(crypt) = &self.vol.crypt {
            ino.set_u32(I_PROT, crypt.class);
            ino.set_default_crypto_id(CRYPTO_SW_ID);
        }
        ino
    }

    /// Sets the sizes of a file's data stream, making one if it had none.
    pub(crate) fn set_data_stream(&self, ino: &mut Ino, size: u64, alloc: u64) {
        ino.set_dstream(size, alloc);
        if self.vol.crypt.is_some() {
            ino.set_default_crypto_id(CRYPTO_SW_ID);
        }
    }

    /// The value of an attribute kept in the data stream `sid`.
    pub(crate) fn stream_xattr_value(
        &self,
        flags: u16,
        sid: u64,
        size: u64,
        alloc: u64,
    ) -> Vec<u8> {
        let crypto = if self.vol.crypt.is_some() {
            CRYPTO_SW_ID
        } else {
            0
        };
        xattr_value_stream(flags, sid, size, alloc, crypto)
    }
}

#[cfg(test)]
mod tests;
