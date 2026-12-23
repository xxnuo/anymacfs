// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! APFS, read-only (little-endian).
//!
//! [`mount`] opens the container in a source: the superblock of the newest
//! valid checkpoint, the container object map and a shared node cache. Each
//! volume in it is mounted as a [`Volume`], which answers the
//! [`FileSystem`](atlas_fs_core::fs::FileSystem) calls (folders, content,
//! extended attributes, snapshots, decmpfs compressed files). A volume that
//! cannot be read is reported as [`VolumeState::Failed`] beside the others.
//!
//! Damaged input is an error, never a panic: every length, offset and count
//! read from the disk is checked before use.
//!
//! A volume encrypted in software (*APFS (Encrypted)*, as Disk Utility makes
//! it on external disks) is reported as
//! [`VolumeState::Locked`](atlas_fs_core::fs::VolumeState::Locked) and opens
//! with its password or personal recovery key. Volumes whose keys a Mac's
//! Secure Enclave holds cannot be read.
//!
//! ```no_run
//! use std::path::Path;
//! use std::sync::Arc;
//!
//! use atlas_fs_core::fs::{FileSystem, VolumeState};
//! use atlas_fs_core::io::file::FileSource;
//!
//! # fn main() -> Result<(), atlas_fs_core::error::Error> {
//! let source = Arc::new(FileSource::open(Path::new("container.img"))?);
//! for volume in atlas_apfs::mount(source)? {
//!     if let VolumeState::Ready(fs) = volume.state {
//!         println!("{}: {}", volume.name, fs.info().name);
//!     }
//! }
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
// On-disk bytes are hostile. These lints make the usual ways of trusting
// them (unchecked indexing, arithmetic and casts, panicking shortcuts) fail
// the clippy gate. Unit tests and the test fixtures are exempt.
#![warn(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::unwrap_used
)]
#![cfg_attr(
    any(test, feature = "test-util"),
    allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

use std::sync::Arc;

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::fs::{ContainerVolume, VolumeRole, VolumeState};
use atlas_fs_core::io::block::BlockSource;

pub(crate) mod btree;
pub(crate) mod bytes;
pub mod check;
mod check_records;
pub(crate) mod container;
pub(crate) mod crypt;
#[cfg(test)]
mod fuzz_seeds;
pub(crate) mod object;
pub(crate) mod omap;
pub(crate) mod records;
pub(crate) mod snapshot;
pub(crate) mod spaceman;
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
#[allow(
    dead_code,
    missing_docs,
    private_interfaces,
    clippy::new_without_default
)]
pub mod test_container;
pub mod volume;
#[allow(dead_code, reason = "built ahead of its wiring (units A3 and A7)")]
pub(crate) mod write;

pub use volume::Volume;
pub use write::mount::{ApfsWrite, WriteOptions, WriteVolume, mount_writable, write_check};
pub use write::volume::VolumeWrite;

use container::Container;
use object::TYPE_FS;
use volume::ApfsSuperblock;

/// Opens the APFS container in `source` and every volume in it, in the
/// container's slot order.
///
/// Fails only when the container itself cannot be opened; a volume that
/// cannot be read is returned as [`VolumeState::Failed`] beside the others.
pub fn mount(source: Arc<dyn BlockSource>) -> Result<Vec<ContainerVolume>> {
    let container = Container::open(source)?;
    Ok(container
        .superblock
        .fs_oids
        .iter()
        .enumerate()
        .map(|(slot, &oid)| open_slot(&container, slot, oid))
        .collect())
}

/// Opens the container and only the volume in slot `index` (the writer's
/// reader asks for one volume after every checkpoint; opening all of them
/// each time costs a Mac container with six volumes six times as much).
pub(crate) fn mount_slot(source: Arc<dyn BlockSource>, index: usize) -> Result<ContainerVolume> {
    let container = Container::open(source)?;
    match container.superblock.fs_oids.get(index) {
        Some(&oid) => Ok(open_slot(&container, index, oid)),
        None => Err(Error::unsupported("there is no such volume")),
    }
}

/// The volume in slot `index` of the container in `source`, opened with the
/// `cipher` it was unlocked with (the writer's reader after a checkpoint).
pub(crate) fn open_unlocked(
    source: Arc<dyn BlockSource>,
    index: usize,
    cipher: Arc<crypt::VolumeCipher>,
) -> Result<Volume> {
    let container = Container::open(source)?;
    let &oid = container
        .superblock
        .fs_oids
        .get(index)
        .ok_or_else(|| Error::unsupported("there is no such volume"))?;
    let sb = read_superblock(&container, oid)?;
    let xid = container.xid();
    Volume::open_encrypted(Arc::clone(&container), sb, xid, cipher)
}

/// The volume superblock named by the virtual oid `oid`, as of the
/// container's checkpoint.
fn read_superblock(container: &Container, oid: u64) -> Result<ApfsSuperblock> {
    let mapping = container
        .omap
        .lookup(&container.blocks, oid, container.xid())?
        .ok_or_else(|| {
            Error::Corrupt(Corruption::new(
                "container object map",
                Location::Object(oid),
                CorruptKind::Other("volume is not in the container's object map"),
            ))
        })?;
    let block = container.blocks.block(mapping.paddr)?;
    let header = object::verify(
        &block,
        mapping.paddr,
        "volume superblock",
        &[TYPE_FS],
        Some(oid),
    )?;
    ApfsSuperblock::parse(&block, mapping.paddr, header.xid)
}

fn open_slot(container: &Arc<Container>, slot: usize, oid: u64) -> ContainerVolume {
    let sb = match read_superblock(container, oid) {
        Ok(sb) => sb,
        Err(e) => return ContainerVolume::new("", None, VolumeState::Failed(e)),
    };
    let name = sb.name.clone();
    let role = role_of(sb.role);
    let state = if sb.encrypted() {
        match crypt::locked(container, sb, slot) {
            Ok(locked) => VolumeState::Locked(locked),
            Err(e) => VolumeState::Failed(e),
        }
    } else {
        match Volume::open(Arc::clone(container), sb, container.xid()) {
            Ok(volume) => VolumeState::Ready(Arc::new(volume)),
            Err(e) => VolumeState::Failed(e),
        }
    };
    ContainerVolume::new(name, role, state)
}

/// The sidebar role of `apfs_role` (§7): user and data are both Data; a
/// role without a variant is `None`.
fn role_of(role: u16) -> Option<VolumeRole> {
    match role {
        0x1 => Some(VolumeRole::System),
        0x2 | 0x40 => Some(VolumeRole::Data),
        0x4 => Some(VolumeRole::Recovery),
        0x8 => Some(VolumeRole::Vm),
        0x10 => Some(VolumeRole::Preboot),
        _ => None,
    }
}

/// Fixtures for the tests of crates built on this one (feature `test-util`).
#[cfg(feature = "test-util")]
#[doc(hidden)]
pub mod testing {
    use std::sync::Arc;

    use atlas_fs_core::io::block::BlockTarget;

    /// A fresh `mkapfs` container (64 MiB, one case-sensitive volume called `T`) in memory.
    #[must_use]
    pub fn fixture_target() -> Arc<dyn BlockTarget> {
        crate::write::testkit::Sparse::fixture()
    }
}

/// Entry points for the fuzz targets in `fuzz/`. Not an API: they exist so
/// the targets can reach parsers that are private to the engine.
#[doc(hidden)]
pub mod fuzzing {
    use std::sync::Arc;

    use super::btree::{Layout, Node, NodeSpec};
    use super::container::Container;
    use atlas_fs_core::io::block::MemSource;

    /// Parses `data` as a B-tree node of each layout and reads every entry
    /// of the ones that parse. Errors are fine; a panic is the bug.
    pub fn btree_node(data: &[u8]) {
        for layout in [Layout::Variable, Layout::Fixed { key: 16, value: 16 }] {
            let spec = NodeSpec {
                oid: None,
                headers: true,
                layout,
                subtype: 0,
                structure: "fuzzed node",
            };
            if let Ok(node) = Node::parse(data.to_vec().into_boxed_slice(), 0, &spec) {
                for i in 0..node.len() {
                    let _ = (node.key(i).len(), node.value(i).map(<[u8]>::len));
                }
            }
        }
    }

    /// Mounts the `mkapfs` fixture for writing with `data` laid over its populated blocks,
    /// runs the script on volume 0, closes, checks, mounts it again and reads everything
    /// back. When the top bit of the length is set the fixture is the encrypted one: the volume
    /// is unlocked first and read back through a fresh unlock. `data` is two bytes of script
    /// length (15 bits), the script (three bytes a step: an
    /// operation and two operands), then patches (four bytes each: a position in the
    /// fixture's populated blocks as three bytes, and a value). Errors are fine; a panic or
    /// a hang is the bug.
    #[cfg(feature = "test-util")]
    pub fn write_sequence(data: &[u8]) {
        use super::write::testkit::Sparse;
        use atlas_fs_core::fs::{FileAttributes, FileSystem, NewTimes, NodeId};
        use atlas_fs_core::io::block::BlockSource;
        use std::ops::ControlFlow;

        const MAX_STEPS: usize = 120;
        let Some((head, rest)) = data.split_at_checked(2) else {
            return;
        };
        let length = u16::from_le_bytes([head[0], head[1]]);
        let encrypted = length & 0x8000 != 0;
        let n = usize::from(length & 0x7fff);
        let Some((script, patches)) = rest.split_at_checked(n.min(rest.len())) else {
            return;
        };
        let secrets = crate::crypt::testkit::Secrets::default();
        let target = if encrypted {
            crate::write::encrypted_testkit::encrypted_fixture(&secrets)
        } else {
            Sparse::fixture()
        };
        let populated = target.populated();
        for p in patches.as_chunks::<4>().0.iter().take(64) {
            let pos = usize::from(p[0]) | usize::from(p[1]) << 8 | usize::from(p[2]) << 16;
            if let Some(&(paddr, _)) = populated.get(pos / 4096 % populated.len().max(1)) {
                let mut block = target.block(paddr);
                if let Some(b) = block.get_mut(pos % 4096) {
                    *b = p[3];
                    target.set_block(paddr, &block);
                }
            }
        }
        let Ok(w) = super::mount_writable(target.clone(), super::WriteOptions::default()) else {
            return;
        };
        let Ok(vol) = (if encrypted {
            w.unlock(0, &secrets.password)
        } else {
            w.volume(0)
        }) else {
            return;
        };
        let Some(wr) = vol.writer() else {
            return;
        };
        let times = NewTimes::default();
        let mut ids: Vec<NodeId> = vec![vol.root()];
        for step in script.as_chunks::<3>().0.iter().take(MAX_STEPS) {
            let (op, a, b) = (step[0] % 9, usize::from(step[1]), step[2]);
            let pick = |i: usize| ids.get(i % ids.len()).copied().unwrap_or(NodeId(2));
            let bytes = vec![b; usize::from(b) * 37 % 9000];
            let len = bytes.len() as u64;
            match op {
                0 => {
                    if let Ok(id) = wr.create_file(
                        pick(a),
                        &format!("f{b}"),
                        &mut &bytes[..],
                        len,
                        &times,
                        &mut |_| ControlFlow::Continue(()),
                    ) {
                        ids.push(id);
                    }
                }
                1 => {
                    if let Ok(id) = wr.create_dir(pick(a), &format!("d{b}"), &times) {
                        ids.push(id);
                    }
                }
                2 => {
                    let victim = pick(a);
                    if wr.remove(victim).is_ok() {
                        ids.retain(|x| *x != victim);
                    }
                }
                3 => {
                    let _ = wr.rename(pick(a), pick(usize::from(b)), &format!("r{b}"));
                }
                4 => {
                    let _ = wr.overwrite(pick(a), &mut &bytes[..], len, &times, &mut |_| {
                        ControlFlow::Continue(())
                    });
                }
                5 => {
                    let _ = wr.set_attributes(pick(a), FileAttributes(u32::from(b)));
                }
                6 => {
                    if let Ok(id) = wr.clone_file(pick(a), pick(usize::from(b)), &format!("c{b}")) {
                        ids.push(id);
                    }
                }
                7 => {
                    let _ = wr.write_xattr(
                        pick(a),
                        &format!("user.x{}", b % 5),
                        &mut &bytes[..],
                        len,
                        &mut |_| ControlFlow::Continue(()),
                    );
                }
                _ => {
                    // Commits in between, and a copy that is cancelled.
                    if b % 2 == 0 {
                        let _ = w.commit();
                    } else {
                        let _ = wr.create_file(
                            pick(a),
                            &format!("x{b}"),
                            &mut &bytes[..],
                            len,
                            &times,
                            &mut |_| ControlFlow::Break(()),
                        );
                    }
                }
            }
        }
        let _ = w.close();
        let snapshot = target.snapshot();
        if encrypted {
            if let Ok(w) = super::mount_writable(snapshot, super::WriteOptions::default())
                && let Ok(v) = w.unlock(0, &secrets.password)
            {
                let _ = w.check();
                read_volume(v);
            }
            return;
        }
        let _ = super::check::check(snapshot.clone() as std::sync::Arc<dyn BlockSource>);
        read_everything(snapshot);
    }

    /// Mounts `source` read-only and reads the folders and the first bytes of every file.
    #[cfg(feature = "test-util")]
    fn read_everything(source: std::sync::Arc<dyn atlas_fs_core::io::block::BlockSource>) {
        use atlas_fs_core::fs::VolumeState;
        let Ok(volumes) = super::mount(source) else {
            return;
        };
        for v in volumes {
            let VolumeState::Ready(fs) = v.state else {
                continue;
            };
            read_volume(fs);
        }
    }

    /// Reads the folders and the first bytes of every file of `fs`.
    #[cfg(feature = "test-util")]
    fn read_volume(fs: std::sync::Arc<dyn atlas_fs_core::fs::FileSystem>) {
        use atlas_fs_core::fs::{DirBatch, DirProgress, NodeKind, Stream};
        {
            let mut stack = vec![fs.root()];
            let mut seen = 0usize;
            while let Some(dir) = stack.pop() {
                seen += 1;
                if seen > 2000 {
                    break;
                }
                let Ok(mut stream) = fs.read_dir(dir) else {
                    continue;
                };
                let mut batch = DirBatch::new();
                for _ in 0..8 {
                    batch.clear();
                    let Ok(progress) = stream.next_batch(&mut batch, 256) else {
                        break;
                    };
                    for e in batch.iter() {
                        if e.kind == NodeKind::Directory {
                            stack.push(e.node);
                        } else if let Ok(src) = fs.open(e.node, Stream::Data) {
                            let mut buf = vec![0u8; src.len().min(1 << 16) as usize];
                            let _ = src.read_at(0, &mut buf);
                        }
                    }
                    if progress == DirProgress::Done {
                        break;
                    }
                }
            }
        }
    }

    /// Parses `data` as a decrypted keybag, and its entries and `data` itself
    /// as wrapped keys. Errors are fine; a panic is the bug.
    pub fn keybag(data: &[u8]) {
        super::crypt::fuzz_keybag(data);
        super::crypt::fuzz_blob(data);
    }

    /// Opens the container in `data` and resolves every volume through its
    /// object map. Errors are fine; a panic is the bug.
    pub fn container(data: &[u8]) {
        let Ok(container) = Container::open(Arc::new(MemSource::new(data))) else {
            return;
        };
        let _ = container.ephemeral(container.superblock.spaceman_oid);
        for &oid in &container.superblock.fs_oids {
            let _ = container
                .omap
                .lookup(&container.blocks, oid, container.xid());
        }
    }
}
