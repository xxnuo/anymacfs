// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Encrypted test containers: a container from the
//! [builder](crate::test_container) turned into an encrypted one by the
//! reference's rules, as the published sample lays it out. The first volume
//! gets one key; its file-system tree nodes and file data are encrypted, its
//! object map values flagged, and both keybags written into the container's
//! last two free blocks (build with at least two). Test-only: no key here is
//! random.

use std::sync::Arc;

use super::blob::encode;
use super::cipher::VolumeCipher;
use super::keybag::{
    TAG_PASSPHRASE_HINT, TAG_VOLUME_KEY, TAG_VOLUME_UNLOCK_RECORDS, TYPE_CONTAINER_KEYBAG,
    TYPE_VOLUME_KEYBAG, keybag_key,
};
use super::keywrap;
use super::unlock::PERSONAL_RECOVERY_UUID;
use crate::btree::{Layout, Node, NodeSpec};
use crate::object::{self, ObjHeader, TYPE_BTREE, TYPE_BTREE_NODE, TYPE_FSTREE, TYPE_OMAP_TREE};
use crate::records::{FileExtent, T_FILE_EXTENT, key_header};
use crate::test_container::{BS, BuiltContainer, NX_UUID, header};
use atlas_luks::kdf::{Hash, pbkdf2};

/// The volume key: two different AES-128 keys.
pub const VEK: [u8; 32] = *b"volume-data-key!volume-twkey-key";
/// The key encryption key.
const KEK: [u8; 32] = [0x5C; 32];
/// An extent's `crypto_id` is its block plus this, so a reader that numbers
/// data units by address fails.
pub const CRYPTO_ID_SHIFT: u64 = 0x5000;
/// A user's UUID in the volume keybag.
const USER: [u8; 16] = [0x22; 16];

/// What opens the volume.
#[derive(Debug, Clone)]
pub struct Secrets {
    pub password: String,
    /// A personal recovery key as the user types it.
    pub recovery: Option<String>,
    pub hint: Option<String>,
    /// PBKDF2 iterations (small in tests).
    pub iterations: u32,
}

impl Default for Secrets {
    fn default() -> Self {
        Self {
            password: "correct horse".to_owned(),
            recovery: Some("ABCD-EFGH-JKLM-NPQR-STUV-WXYZ".to_owned()),
            hint: Some("the usual one".to_owned()),
            iterations: 1000,
        }
    }
}

/// `built` with its first volume encrypted.
#[must_use]
pub fn encrypt(built: &BuiltContainer, secrets: &Secrets) -> Vec<u8> {
    let mut image = built.image.clone();
    let blocks = image.len() / BS;
    let bags = (blocks - 2) as u64;
    assert!(
        image[bags as usize * BS..].iter().all(|&b| b == 0),
        "two free blocks are needed for the keybags"
    );
    let volume = built.volume_paddrs[0] as usize * BS;
    let uuid: [u8; 16] = image[volume + 240..volume + 256].try_into().expect("uuid");
    let cipher = Arc::new(VolumeCipher::new(&VEK, BS as u32, 1).expect("key"));

    let mut tree_blocks = Vec::new();
    for paddr in 0..blocks {
        let block = &image[paddr * BS..(paddr + 1) * BS];
        let Some(header) = ObjHeader::read(block) else {
            continue;
        };
        let node = matches!(header.kind(), TYPE_BTREE | TYPE_BTREE_NODE);
        if node && header.subtype == u32::from(TYPE_FSTREE) {
            tree_blocks.push((paddr, header.oid));
        }
    }
    // File data first, while the tree is still readable.
    for &(paddr, oid) in &tree_blocks {
        let spec = NodeSpec {
            oid: Some(oid),
            headers: true,
            layout: Layout::Variable,
            subtype: TYPE_FSTREE,
            structure: "file-system tree",
        };
        let data = image[paddr * BS..(paddr + 1) * BS].to_vec();
        let node = Node::parse(data.clone().into_boxed_slice(), paddr as u64, &spec)
            .expect("a built node");
        if !node.is_leaf() {
            continue;
        }
        let mut patched = data.clone();
        for i in 0..node.len() {
            let key = node.key(i);
            if key_header(key).map(|h| h.1) != Some(T_FILE_EXTENT) {
                continue;
            }
            let value = node.value(i).expect("an extent value");
            let extent = FileExtent::parse(key, value).expect("an extent");
            if extent.paddr == 0 {
                continue;
            }
            let crypto = extent.paddr + CRYPTO_ID_SHIFT;
            for k in 0..extent.len / BS as u64 {
                let at = (extent.paddr + k) as usize * BS;
                cipher.encrypt((crypto + k) * (BS as u64 / 512), &mut image[at..at + BS]);
            }
            let at = data
                .windows(value.len())
                .position(|w| w == value)
                .expect("the value in its node");
            patched[at + 16..at + 24].copy_from_slice(&crypto.to_le_bytes());
        }
        object::seal(&mut patched);
        image[paddr * BS..(paddr + 1) * BS].copy_from_slice(&patched);
    }
    for &(paddr, _) in &tree_blocks {
        let at = paddr * BS;
        cipher.encrypt(paddr as u64 * (BS as u64 / 512), &mut image[at..at + BS]);
    }

    // The object map values of the tree's nodes say they are encrypted.
    for paddr in 0..blocks {
        let block = &mut image[paddr * BS..(paddr + 1) * BS];
        let omap_node = ObjHeader::read(block).is_some_and(|h| {
            matches!(h.kind(), TYPE_BTREE | TYPE_BTREE_NODE)
                && h.subtype == u32::from(TYPE_OMAP_TREE)
        });
        if !omap_node {
            continue;
        }
        let mut changed = false;
        for &(node, _) in &tree_blocks {
            let value = crate::test_container::omap_value(0, node as u64);
            while let Some(at) = block.windows(16).position(|w| w == value) {
                block[at] |= 0x4;
                changed = true;
            }
        }
        if changed {
            object::seal(block);
        }
    }

    write_keybags(&mut image[bags as usize * BS..], bags, &uuid, secrets);

    // The superblocks.
    image[volume + 264..volume + 272].copy_from_slice(&0x8u64.to_le_bytes());
    object::seal(&mut image[volume..volume + BS]);
    for paddr in 0..blocks {
        let block = &mut image[paddr * BS..(paddr + 1) * BS];
        if &block[32..36] != b"NXSB" {
            continue;
        }
        block[1264..1272].copy_from_slice(&0x4u64.to_le_bytes());
        block[1296..1304].copy_from_slice(&(bags + 1).to_le_bytes());
        block[1304..1312].copy_from_slice(&1u64.to_le_bytes());
        object::seal(block);
    }
    image
}

/// Writes the volume keybag and then the container keybag of the volume
/// `uuid` into the first two blocks of `at`, which will lie at block `bags` of
/// the container whose UUID is [`NX_UUID`] unless [`write_keybags_for`] says
/// another.
pub(crate) fn write_keybags(at: &mut [u8], bags: u64, uuid: &[u8; 16], secrets: &Secrets) {
    write_keybags_for(at, bags, &NX_UUID, uuid, secrets);
}

/// [`write_keybags`] for the container `container`.
pub(crate) fn write_keybags_for(
    at: &mut [u8],
    bags: u64,
    container: &[u8; 16],
    uuid: &[u8; 16],
    secrets: &Secrets,
) {
    let (volume_bag, container_bag) = at.split_at_mut(BS);
    let wrapped = |key: &[u8]| keywrap::wrap(key, &KEK).expect("wrap");
    let record = |who: &[u8; 16], secret: &str, salt: u8| {
        let salt = [salt; 16];
        let mut derived = [0u8; 32];
        pbkdf2(
            Hash::Sha256,
            secret.as_bytes(),
            &salt,
            secrets.iterations,
            &mut derived,
        );
        (
            *who,
            TAG_VOLUME_UNLOCK_RECORDS,
            encode::kek(who, &wrapped(&derived), secrets.iterations, &salt),
        )
    };
    let mut entries = vec![record(&USER, &secrets.password, 1)];
    if let Some(recovery) = &secrets.recovery {
        entries.push(record(&PERSONAL_RECOVERY_UUID, recovery, 2));
    }
    if let Some(hint) = &secrets.hint {
        let mut data = hint.as_bytes().to_vec();
        data.push(0);
        entries.push((USER, TAG_PASSPHRASE_HINT, data));
    }
    volume_bag.copy_from_slice(&keybag_block(bags, uuid, TYPE_VOLUME_KEYBAG, &entries));

    let vek = keywrap::wrap(&KEK, &VEK).expect("wrap");
    let mut location = bags.to_le_bytes().to_vec();
    location.extend_from_slice(&1u64.to_le_bytes());
    let outer = [
        (*uuid, TAG_VOLUME_UNLOCK_RECORDS, location),
        (*uuid, TAG_VOLUME_KEY, encode::vek(uuid, &vek)),
    ];
    container_bag[..BS].copy_from_slice(&keybag_block(
        bags + 1,
        container,
        TYPE_CONTAINER_KEYBAG,
        &outer,
    ));
}

/// Writes the keybag of `entries` into block `paddr`, encrypted with `uuid`.
pub(crate) fn write_keybag(
    image: &mut [u8],
    paddr: u64,
    uuid: &[u8; 16],
    kind: u32,
    entries: &[([u8; 16], u16, Vec<u8>)],
) {
    let at = paddr as usize * BS;
    image[at..at + BS].copy_from_slice(&keybag_block(paddr, uuid, kind, entries));
}

/// The block at `paddr` holding the keybag of `entries`, encrypted with `uuid`.
fn keybag_block(
    paddr: u64,
    uuid: &[u8; 16],
    kind: u32,
    entries: &[([u8; 16], u16, Vec<u8>)],
) -> Vec<u8> {
    let mut block = vec![0u8; BS];
    header(&mut block, 0, 1, kind, 0);
    let locker = locker(entries);
    block[32..32 + locker.len()].copy_from_slice(&locker);
    object::seal(&mut block);
    let xts = keybag_key(uuid).expect("key");
    for (i, sector) in block.chunks_mut(512).enumerate() {
        let unit = paddr * (BS as u64 / 512) + i as u64;
        xts.encrypt_with_tweak(atlas_luks::xts::tweak_of(unit), sector);
    }
    block
}

/// A `kb_locker_t` of `entries`.
pub(crate) fn locker(entries: &[([u8; 16], u16, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0u8; 16];
    out[0..2].copy_from_slice(&2u16.to_le_bytes());
    out[2..4].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    for (uuid, tag, data) in entries {
        out.extend_from_slice(uuid);
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(16), 0);
    }
    let len = out.len() as u32;
    out[4..8].copy_from_slice(&len.to_le_bytes());
    out
}
