// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An encrypted container the writer can write: the `mkapfs` fixture, given
//! files by the writer and then turned into a software-encrypted volume by the
//! reference's rules, as the published sample lays it out. The files made
//! before the encryption number their data units differently from their block
//! addresses, so anything that numbers them by address fails.

use std::ops::ControlFlow;
use std::sync::Arc;

use atlas_fs_core::fs::{NewTimes, NodeId};

use super::btree::PutMode;
use super::encrypted::CRYPTO_SW_ID;
use super::fs::{Op, ROOT_ID};
use super::recs::*;
use super::testkit::{BS, Sparse};
use super::tx::ContainerWriter;
use crate::btree::{Layout, Node, NodeSpec};
use crate::bytes::{le_u16, le_u64};
use crate::container::Container;
use crate::crypt::VolumeCipher;
use crate::crypt::testkit::{CRYPTO_ID_SHIFT, Secrets, VEK, write_keybags_for};
use crate::object::{self, TYPE_OMAP_TREE};

/// The volume the fixture holds.
pub(crate) const VOLUME: u64 = 1026;
const NOW: u64 = 1_700_000_000_000_000_000;
/// `j_crypto_val_t` of the software encryption record, as the sample has it.
const SOFTWARE_STATE: [u8; 24] = [
    1, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0x87, 0x01, 0x41, 0x12, 1, 0, 0, 0,
];
/// `apfs_meta_crypto`, as the sample has it.
const META_CRYPTO: [u8; 20] = [
    5, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0, 0x87, 0x01, 0x41, 0x12, 1, 0, 0, 0,
];
/// The files the volume holds before it is encrypted.
pub(crate) const SHIFTED_FILE: &str = "shifted.bin";
pub(crate) const SHIFTED_LEN: usize = 20_000;
pub(crate) const SHIFTED_XATTR: usize = 9_000;

/// The bytes of [`SHIFTED_FILE`].
pub(crate) fn shifted_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 249) as u8).collect()
}

/// The `mkapfs` fixture as an encrypted volume that `secrets` opens, with an
/// empty log.
pub(crate) fn encrypted_fixture(secrets: &Secrets) -> Arc<Sparse> {
    let t = Sparse::fixture();
    let mut w = ContainerWriter::open(t.clone()).expect("the fixture");
    let (bags, extents) = w
        .operate(VOLUME, NOW, prepare)
        .expect("preparing the volume");
    // Empty commits after it, so nothing waits in the free queue: a test that
    // counts blocks starts from a settled map.
    for force in [false, true, true] {
        w.commit(force).expect("commit");
    }
    drop(w);
    encrypt(&t, bags, &extents, secrets);
    t.clear_log();
    t
}

/// A data extent to encrypt: first block, blocks, first data unit's block.
type Data = (u64, u64, u64);

/// Makes the files, the software encryption record and room for the keybags,
/// and rewrites the records as an encrypted volume's.
fn prepare(op: &mut Op<'_>) -> atlas_fs_core::error::Result<(u64, Vec<Data>)> {
    let go = &mut |_: u64| ControlFlow::Continue(());
    let data = shifted_bytes(SHIFTED_LEN);
    let file = op.create_file(
        NodeId(ROOT_ID),
        SHIFTED_FILE,
        &mut &data[..],
        data.len() as u64,
        &NewTimes::default(),
        None,
        go,
    )?;
    let attribute = shifted_bytes(SHIFTED_XATTR);
    op.write_xattr(
        file,
        "user.shifted",
        &mut &attribute[..],
        attribute.len() as u64,
        go,
    )?;
    op.fs_put(
        &key(CRYPTO_SW_ID, T_CRYPTO_STATE),
        &SOFTWARE_STATE,
        PutMode::Insert,
    )?;
    let mut records = Vec::new();
    op.fs_scan(&[0; 8], &mut |r| {
        records.push((r.key.clone(), r.val.clone().unwrap_or_default()));
        Ok(ControlFlow::Continue(()))
    })?;
    let bs = BS as u64;
    let mut extents = Vec::new();
    for (k, mut v) in records {
        let kind = le_u64(&k, 0).unwrap_or(0) >> 60;
        if kind == u64::from(T_FILE_EXTENT) {
            let len = le_u64(&v, 0).unwrap_or(0) & 0x00FF_FFFF_FFFF_FFFF;
            let paddr = le_u64(&v, 8).unwrap_or(0);
            if paddr == 0 {
                continue;
            }
            let crypto = paddr + CRYPTO_ID_SHIFT;
            extents.push((paddr, len / bs, crypto));
            v = extent_value_tweaked(len, paddr);
            v[16..24].copy_from_slice(&crypto.to_le_bytes());
        } else if kind == u64::from(T_INODE) {
            let mut ino = Ino::parse(&v)?;
            if !ino.is_file() {
                continue;
            }
            ino.set_u32(I_PROT, 3);
            ino.set_default_crypto_id(CRYPTO_SW_ID);
            v = ino.to_bytes();
        } else if kind == u64::from(T_XATTR) && le_u16(&v, 0).unwrap_or(0) & XATTR_DATA_STREAM != 0
        {
            v[28..36].copy_from_slice(&CRYPTO_SW_ID.to_le_bytes());
        } else {
            continue;
        }
        op.fs_put(&k, &v, PutMode::Replace)?;
    }
    // The keybags belong to the container, not to the volume's counts.
    let volume = op.io.delta.take();
    let bags = op.io.take_blocks(2, 1);
    op.io.delta = volume;
    Ok((bags?[0].paddr, extents))
}

/// Encrypts the volume in place and writes its keys.
fn encrypt(t: &Arc<Sparse>, bags: u64, extents: &[Data], secrets: &Secrets) {
    let cipher = VolumeCipher::new(&VEK, BS as u32, 1).expect("key");
    let container = Container::open(t.clone()).expect("the container");
    let sb_paddr = container
        .omap
        .lookup(&container.blocks, VOLUME, container.xid())
        .expect("the object map")
        .expect("the volume")
        .paddr;
    let nx_uuid = container.superblock.uuid;
    drop(container);

    for &(paddr, count, crypto) in extents {
        for k in 0..count {
            let mut block = t.block(paddr + k);
            cipher.encrypt((crypto + k) * (BS as u64 / 512), &mut block);
            t.set_block(paddr + k, &block);
        }
    }

    let mut volume = t.block(sb_paddr);
    let uuid: [u8; 16] = volume[240..256].try_into().expect("uuid");
    let omap = le_u64(&volume, 128).expect("omap");
    // The volume's object map: every node it maps is a file-system tree node.
    let root = le_u64(&t.block(omap), 48).expect("omap tree");
    let mut nodes = vec![root];
    while let Some(paddr) = nodes.pop() {
        let mut block = t.block(paddr);
        let spec = NodeSpec {
            oid: Some(paddr),
            headers: true,
            layout: Layout::Fixed { key: 16, value: 16 },
            subtype: TYPE_OMAP_TREE,
            structure: "object map tree",
        };
        let node =
            Node::parse(block.clone().into_boxed_slice(), paddr, &spec).expect("an omap node");
        for i in 0..node.len() {
            if !node.is_leaf() {
                nodes.push(node.child(i).expect("a child"));
                continue;
            }
            let value = node.value(i).expect("a mapping").to_vec();
            let target = le_u64(&value, 8).expect("a block");
            let at = block
                .windows(16)
                .position(|w| w == value)
                .expect("the value in its node");
            block[at] |= 0x4;
            let mut tree = t.block(target);
            assert!(cipher.encrypt_at(target, &mut tree));
            t.set_block(target, &tree);
        }
        if node.is_leaf() {
            object::seal(&mut block);
            t.set_block(paddr, &block);
        }
    }

    volume[96..116].copy_from_slice(&META_CRYPTO);
    volume[264..272].copy_from_slice(&0x8u64.to_le_bytes());
    object::seal(&mut volume);
    t.set_block(sb_paddr, &volume);

    for (paddr, mut block) in t.populated() {
        if &block[32..36] != b"NXSB" {
            continue;
        }
        block[1264..1272].copy_from_slice(&0x4u64.to_le_bytes());
        block[1296..1304].copy_from_slice(&(bags + 1).to_le_bytes());
        block[1304..1312].copy_from_slice(&1u64.to_le_bytes());
        object::seal(&mut block);
        t.set_block(paddr, &block);
    }

    let mut keys = vec![0u8; 2 * BS];
    write_keybags_for(&mut keys, bags, &nx_uuid, &uuid, secrets);
    t.set_block(bags, &keys[..BS]);
    t.set_block(bags + 1, &keys[BS..]);
}
