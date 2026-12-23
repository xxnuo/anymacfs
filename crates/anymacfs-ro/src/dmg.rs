// SPDX-License-Identifier: Apache-2.0

//! Read-only Apple UDIF `.dmg` wrapper backed by `atlas-dmg`.

use std::sync::Arc;

use atlas_fs_core::io::block::BlockSource;

use crate::error::{Result, RoError};

/// Return `true` when `source` carries a UDIF `.dmg` (`koly`) trailer.
pub fn is_dmg_file(source: &dyn BlockSource) -> bool {
    atlas_dmg::udif::is_udif(source)
}

/// Open a UDIF `.dmg` source as a random-access read-only `BlockSource`.
///
/// Supports raw, zero/ignore, ADC, zlib, bzip2, LZFSE, and LZMA (xz) chunks
/// with bounded internal decompression memory.
pub fn open_dmg(source: Arc<dyn BlockSource>) -> Result<Arc<dyn BlockSource>> {
    let udif = atlas_dmg::udif::UdifSource::new(source).map_err(|e| match e {
        atlas_fs_core::error::Error::Unsupported(msg) => {
            RoError::Unsupported(format!("unsupported DMG image: {msg}"))
        }
        other => RoError::from(other),
    })?;
    Ok(Arc::new(udif))
}
