// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The writable mount (design `y3-apfs-write.md` §2, §3): one writer per
//! container, the container and volume refusals, and the commit controls.
//!
//! [`mount_writable`] opens the container for writing (the container-level
//! refusals are a [`Error::ReadOnly`] with the reason shown to the person).
//! Each volume it holds says whether it may be written, and why not.
//! Nothing is written until a transaction commits.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::tx::{ContainerWriter, read_only};
use super::volume::{Shared, VolumeWrite};
use crate::bytes::le_u64;
use crate::check::{CheckReport, check_with};
use crate::container::Container;
use crate::crypt;
use crate::volume::{ApfsSuperblock, check_features};
use atlas_fs_core::error::Result;
use atlas_fs_core::io::block::BlockTarget;

/// Settings of a writable mount. None yet; the type keeps the signature stable.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WriteOptions {}

/// A volume of a writable container.
#[derive(Debug, Clone)]
pub struct WriteVolume {
    /// The volume's name.
    pub name: String,
    /// Its virtual object id in the container.
    pub oid: u64,
    /// `None` when the volume may be written; else the reason, in words the
    /// app shows as is.
    pub refusal: Option<String>,
    /// The volume is encrypted and a password or recovery key makes it
    /// writable ([`ApfsWrite::unlock`]); `refusal` says it needs one.
    pub locked: bool,
}

/// An APFS container opened for writing.
pub struct ApfsWrite {
    shared: Arc<Shared>,
    volumes: Vec<WriteVolume>,
}

/// Opens the container in `target` for writing.
///
/// Fails with [`atlas_fs_core::error::Error::ReadOnly`] (and the reason) for
/// a container that must stay read-only; nothing is written either way.
pub fn mount_writable(target: Arc<dyn BlockTarget>, _options: WriteOptions) -> Result<ApfsWrite> {
    let mut w = ContainerWriter::open(Arc::clone(&target))?;
    let mut volumes = Vec::new();
    let mut reserves = false;
    // Read again for the keybags of an encrypted volume, when there is one.
    let mut container = None;
    for (slot, oid) in w.fs_oids().into_iter().enumerate() {
        let raw = w.volume_superblock(oid)?;
        reserves |= le_u64(&raw, SB_RESERVE).unwrap_or(1) != 0;
        let sb = ApfsSuperblock::parse(&raw, 0, w.xid());
        let Ok(sb) = sb else {
            volumes.push(WriteVolume {
                name: String::new(),
                oid,
                refusal: Some("This volume cannot be read".into()),
                locked: false,
            });
            continue;
        };
        let name = sb.name.clone();
        let mut refusal = volume_refusal(&sb, &raw).map(str::to_owned);
        let mut locked = false;
        if refusal.is_none() && sb.encrypted() {
            let container = match &container {
                Some(container) => container,
                None => container.insert(Container::open(target.clone())?),
            };
            match crypt::openable(container, sb, slot) {
                Ok(()) => {
                    locked = true;
                    refusal = Some(LOCKED_REFUSAL.into());
                }
                Err(e) => refusal = Some(e.to_string()),
            }
        }
        volumes.push(WriteVolume {
            name,
            oid,
            refusal,
            locked,
        });
    }
    // A volume that reserves blocks takes them out of what the others may use
    // (design §5.1); that accounting is not written, so nothing is written in
    // a container where any volume holds a reserve.
    if reserves {
        for v in volumes
            .iter_mut()
            .filter(|v| v.refusal.is_none() || v.locked)
        {
            v.refusal = Some(RESERVE_REFUSAL.into());
            v.locked = false;
        }
    }
    Ok(ApfsWrite {
        shared: Arc::new(Shared {
            writer: Mutex::new(w),
            target,
            closed: AtomicBool::new(false),
        }),
        volumes,
    })
}

/// What the writer would say about the container in `source` and each of its
/// volumes, by reading only (the app's question before "Enable writing").
///
/// Runs the same refusals as [`mount_writable`] over a target that fails every
/// write, so nothing can reach the disk. A container refusal is the
/// [`atlas_fs_core::error::Error::ReadOnly`]; otherwise each volume says
/// whether it may be written, in the order [`ApfsWrite::volumes`] uses.
pub fn write_check(
    source: Arc<dyn atlas_fs_core::io::block::BlockSource>,
) -> Result<Vec<WriteVolume>> {
    let w = mount_writable(Arc::new(NoWrite(source)), WriteOptions::default())?;
    Ok(w.volumes().to_vec())
}

/// A source that refuses every write.
struct NoWrite(Arc<dyn atlas_fs_core::io::block::BlockSource>);

impl atlas_fs_core::io::block::BlockSource for NoWrite {
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn sector_size(&self) -> u32 {
        self.0.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read_at(offset, buf)
    }
    fn read_bulk(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read_bulk(offset, buf)
    }
}

impl BlockTarget for NoWrite {
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> Result<()> {
        Err(read_only("Checking only: nothing is written"))
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// `apfs_fs_reserve_block_count` in the volume superblock.
const SB_RESERVE: usize = 72;
const RESERVE_REFUSAL: &str = "A volume of this disk reserves space for itself: write it on a Mac";
const LOCKED_REFUSAL: &str =
    "This volume is encrypted: Disk Atlas needs its password to write to it";

/// Why a volume may not be written, from its superblock (design §3).
fn volume_refusal(sb: &ApfsSuperblock, raw: &[u8]) -> Option<&'static str> {
    // `apfs_incompatible_features` the writer knows how to keep correct.
    const NOT_WRITTEN: u64 = 0x4 | 0x10 | 0x100;
    if sb.incompatible & 0x20 != 0 {
        return Some("This is a Mac system volume: read-only");
    }
    if sb.role != 0 {
        return Some(if sb.role == 0x180 {
            "Time Machine backups are read-only"
        } else {
            "This is a Mac system volume: read-only"
        });
    }
    if sb.incompatible & NOT_WRITTEN != 0 {
        return Some("This volume uses a feature Disk Atlas does not write");
    }
    if check_features(sb).is_err() {
        return Some("This volume uses a newer feature than Disk Atlas knows");
    }
    // `apfs_readonly_compatible_features`: the reader ignores them, a writer may not.
    if le_u64(raw, 48).unwrap_or(1) != 0 {
        return Some("This volume uses a newer feature than Disk Atlas knows");
    }
    None
}

impl ApfsWrite {
    /// The volumes of the container, with whether each may be written.
    pub fn volumes(&self) -> &[WriteVolume] {
        &self.volumes
    }

    /// The transaction id of the newest checkpoint on the disk.
    pub fn xid(&self) -> u64 {
        self.lock().xid()
    }

    /// Commits the open transaction, if it has changes. Returns the new
    /// checkpoint's xid.
    pub fn commit(&self) -> Result<Option<u64>> {
        self.lock().commit(false)
    }

    /// Commits when the transaction has been open for a second or holds 64
    /// MiB of changes (design §2); the caller polls this while it works.
    pub fn commit_if_due(&self) -> Result<Option<u64>> {
        let mut w = self.lock();
        if w.commit_due() {
            w.commit(false)
        } else {
            Ok(None)
        }
    }

    /// Commits and ends the mount: the volumes taken from it refuse further writes.
    pub fn close(self) -> Result<()> {
        self.finish()
    }

    /// [`Self::close`] for a writer that is shared (the app keeps one per
    /// container behind an `Arc`): the volumes taken from it refuse further
    /// writes, and the open transaction is committed.
    pub fn finish(&self) -> Result<()> {
        self.shared.closed.store(true, Ordering::Release);
        self.lock().commit(false).map(|_| ())
    }

    /// Unlocks the encrypted volume `index` with its password or personal
    /// recovery key and returns it writable; [`Self::volume`] then returns it
    /// too, until the mount ends. Nothing is written by the unlock.
    ///
    /// Fails with [`atlas_fs_core::error::Error::WrongPassword`] for a secret
    /// that opens nothing, and with the volume's refusal when it must stay
    /// read-only.
    pub fn unlock(&self, index: usize, secret: &str) -> Result<Arc<VolumeWrite>> {
        let v = self
            .volumes
            .get(index)
            .ok_or_else(|| read_only("There is no such volume"))?;
        if !v.locked {
            return Err(match &v.refusal {
                Some(r) => read_only_owned(r),
                None => atlas_fs_core::error::Error::unsupported("this volume is not encrypted"),
            });
        }
        {
            // Held across the key derivation: no commit moves the checkpoint
            // under the read.
            let mut w = self.lock();
            let cipher = crypt::cipher_of(self.target_as_source(), index, secret)?;
            w.unlock(v.oid, cipher)?;
        }
        self.volume(index)
    }

    /// The volume number `index` (see [`Self::volumes`]) as a file system
    /// that can be written. A volume the container refuses says why.
    pub fn volume(&self, index: usize) -> Result<Arc<VolumeWrite>> {
        self.require_writable(index)?;
        let oid = self
            .volumes
            .get(index)
            .map(|v| v.oid)
            .ok_or_else(|| read_only("There is no such volume"))?;
        VolumeWrite::open(Arc::clone(&self.shared), index, oid)
    }

    /// The volume number `index` for reading only, through the writer: it sees the
    /// newest checkpoint the writer made, which a read mount made earlier does not (blocks
    /// of an older checkpoint are reused after two commits). Any volume, refused or not.
    pub fn read_volume(&self, index: usize) -> Result<Arc<VolumeWrite>> {
        match self.volumes.get(index) {
            Some(v) => VolumeWrite::open_as(Arc::clone(&self.shared), index, v.oid, true),
            None => Err(atlas_fs_core::error::Error::unsupported(
                "there is no such volume",
            )),
        }
    }

    /// Runs our checker on the container as it is on the disk now. The files
    /// of a volume that is still locked are not checked, which the report says.
    pub fn check(&self) -> Result<CheckReport> {
        let keys = self.lock().keys();
        check_with(self.target_as_source(), &keys)
    }

    fn target_as_source(&self) -> Arc<dyn atlas_fs_core::io::block::BlockSource> {
        self.shared.target.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ContainerWriter> {
        self.shared.lock()
    }

    /// Used by the operations (unit A4): the refusal of a volume as an error.
    pub(crate) fn require_writable(&self, index: usize) -> Result<()> {
        match self.volumes.get(index) {
            Some(v) => match &v.refusal {
                None => Ok(()),
                Some(_) if v.locked && self.lock().key(v.oid).is_some() => Ok(()),
                Some(r) => Err(read_only_owned(r)),
            },
            None => Err(read_only("There is no such volume")),
        }
    }
}

fn read_only_owned(reason: &str) -> atlas_fs_core::error::Error {
    atlas_fs_core::error::Error::ReadOnly {
        reason: reason.to_owned().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::testkit::Sparse;

    #[test]
    fn the_fixture_volume_may_be_written_and_the_commit_controls_work() {
        let t = Sparse::fixture();
        let w = mount_writable(t.clone(), WriteOptions::default()).unwrap();
        assert_eq!(w.volumes().len(), 1);
        assert_eq!(w.volumes()[0].name, "T");
        assert_eq!(w.volumes()[0].refusal, None);
        assert_eq!(w.xid(), 1);
        assert_eq!(w.commit().unwrap(), None);
        assert_eq!(w.commit_if_due().unwrap(), None);
        assert!(w.check().unwrap().is_clean());
        assert!(w.require_writable(0).is_ok());
        assert!(w.require_writable(1).is_err());
        w.close().unwrap();
    }

    #[test]
    fn write_check_names_the_volumes_and_writes_nothing() {
        let t = Sparse::fixture();
        t.clear_log();
        let found = write_check(t.clone()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].refusal, None);
        assert!(t.log().is_empty(), "the check wrote to the disk");
        // A damaged container is refused with a reason, still without a write.
        let bad = Sparse::fixture();
        bad.set_block(0, &[0xAB; 4096]);
        assert!(write_check(bad.clone()).is_err());
        assert!(bad.log().is_empty());
    }

    #[test]
    fn a_read_view_reads_and_cannot_write() {
        use atlas_fs_core::fs::FileSystem;
        let t = Sparse::fixture();
        let w = mount_writable(t.clone(), WriteOptions::default()).unwrap();
        let v = w.read_volume(0).unwrap();
        assert!(v.writer().is_none());
        assert!(v.read_dir(v.root()).is_ok());
        assert!(w.read_volume(5).is_err());
        let names: Vec<String> = crate::mount(t)
            .unwrap()
            .into_iter()
            .map(|v| v.name)
            .collect();
        let writers: Vec<String> = w.volumes().iter().map(|v| v.name.clone()).collect();
        assert_eq!(
            names, writers,
            "the reader and the writer number volumes alike"
        );
    }

    /// Two objects on one container writer (the app's write view and a sibling's read view)
    /// stay consistent: what one writes the other reads, and a batch commits at its end.
    #[test]
    fn one_writer_serves_a_write_view_and_a_read_view_and_a_batch_commits() {
        use atlas_fs_core::fs::{FileSystem, NewTimes};
        let t = Sparse::fixture();
        let w = mount_writable(t.clone(), WriteOptions::default()).unwrap();
        let writing = w.volume(0).unwrap();
        let reading = w.read_volume(0).unwrap();
        let xid_before = w.xid();
        let root = writing.root();
        writing
            .writer()
            .unwrap()
            .batch(&mut |wr| {
                wr.create_dir(root, "in a batch", &NewTimes::default())?;
                Ok(())
            })
            .unwrap();
        assert!(w.xid() > xid_before, "the batch ended with a commit");
        assert!(reading.lookup(root, "in a batch").unwrap().is_some());
        assert!(reading.writer().is_none());
        assert!(w.check().unwrap().is_clean());
        // After the container is finished, neither view writes.
        w.finish().unwrap();
        assert!(
            writing
                .writer()
                .unwrap()
                .create_dir(root, "late", &NewTimes::default())
                .is_err()
        );
    }

    fn bytes(fs: &dyn atlas_fs_core::fs::FileSystem, node: atlas_fs_core::fs::NodeId) -> Vec<u8> {
        let src = fs.open(node, atlas_fs_core::fs::Stream::Data).unwrap();
        let mut buf = vec![0u8; src.len() as usize];
        src.read_at(0, &mut buf).unwrap();
        buf
    }

    /// The six operations through the traits the app uses, read back through
    /// the same object, then checked by our checker (and `apfsck` when
    /// `ATLAS_APFS_APFSCK` is set).
    #[test]
    fn the_volume_takes_the_six_operations_through_the_traits_and_reads_them_back() {
        use atlas_fs_core::fs::{FileSystem, NewTimes};
        let t = Sparse::fixture();
        let w = mount_writable(t.clone(), WriteOptions::default()).unwrap();
        let v = w.volume(0).unwrap();
        let wr = v.writer().expect("the volume is writable");
        let root = v.root();
        let none = NewTimes::default();
        let go = &mut |_: u64| std::ops::ControlFlow::Continue(());
        let dir = wr.create_dir(root, "docs", &none).unwrap();
        let data: Vec<u8> = (0..30_000u32).map(|i| (i % 251) as u8).collect();
        let f = wr
            .create_file(dir, "a.bin", &mut &data[..], data.len() as u64, &none, go)
            .unwrap();
        // A read sees what was just written, with no commit by the caller.
        assert_eq!(v.lookup(dir, "a.bin").unwrap(), Some(f));
        assert_eq!(bytes(&*v, f), data);
        let newer: Vec<u8> = (0..9_000u32).map(|i| (i % 13) as u8).collect();
        wr.overwrite(f, &mut &newer[..], newer.len() as u64, &none, go)
            .unwrap();
        assert_eq!(bytes(&*v, f), newer);
        wr.rename(f, root, "moved.bin").unwrap();
        assert_eq!(v.lookup(dir, "a.bin").unwrap(), None);
        assert_eq!(v.lookup(root, "moved.bin").unwrap(), Some(f));
        assert!(wr.check_name(root, "moved.bin").is_err());
        assert!(wr.check_name(root, "fresh").is_ok());
        let g = wr
            .create_file(root, "gone", &mut &data[..10], 10, &none, go)
            .unwrap();
        wr.remove(g).unwrap();
        assert_eq!(v.lookup(root, "gone").unwrap(), None);
        // Things the trait offers that this unit does not build say so.
        let s = wr.write_support(f);
        assert!(matches!(s.links, atlas_fs_core::fs::Allowed::Yes));
        assert!(matches!(s.clone, atlas_fs_core::fs::Allowed::Yes));
        assert!(!matches!(
            wr.write_support(root).clone,
            atlas_fs_core::fs::Allowed::Yes
        ));
        wr.close().unwrap();
        wr.create_dir(root, "kept", &none).unwrap();
        // Ending the mount commits that too; the volume then refuses writes.
        w.close().unwrap();
        assert!(wr.create_dir(root, "late", &none).is_err());
        assert!(crate::check::check(t.clone()).unwrap().is_clean());
        // A new mount of the same bytes sees the committed state.
        let w2 = mount_writable(t.clone(), WriteOptions::default()).unwrap();
        let v2 = w2.volume(0).unwrap();
        assert_eq!(v2.lookup(root, "moved.bin").unwrap(), Some(f));
        assert!(v2.lookup(root, "kept").unwrap().is_some());
        assert!(v2.lookup(root, "late").unwrap().is_none());
        assert_eq!(bytes(&*v2, f), newer);
        if std::env::var_os("ATLAS_APFS_APFSCK").is_some() {
            assert_eq!(t.apfsck_in_wsl("a4-volume.img"), "", "apfsck");
        }
    }

    #[test]
    fn volumes_the_design_refuses_say_why() {
        let t = Sparse::fixture();
        let mut cw = ContainerWriter::open(t).unwrap();
        let raw = cw.volume_superblock(1026).unwrap();
        let refusal = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut r = raw.clone();
            edit(&mut r);
            let sb = ApfsSuperblock::parse(&r, 0, 1).unwrap();
            volume_refusal(&sb, &r)
        };
        assert_eq!(refusal(&|_| {}), None);
        // Encrypted (`APFS_FS_UNENCRYPTED` clear) is no refusal of its own:
        // the volume is locked until its password makes it writable.
        assert_eq!(
            refusal(&|r| r[264..272].copy_from_slice(&0u64.to_le_bytes())),
            None
        );
        // Sealed, a system role, the backup role, a feature not written, an unknown one.
        assert!(refusal(&|r| r[56..64].copy_from_slice(&0x20u64.to_le_bytes())).is_some());
        assert_eq!(
            refusal(&|r| r[964..966].copy_from_slice(&0x180u16.to_le_bytes())),
            Some("Time Machine backups are read-only")
        );
        assert!(refusal(&|r| r[964..966].copy_from_slice(&1u16.to_le_bytes())).is_some());
        assert!(refusal(&|r| r[56..64].copy_from_slice(&0x100u64.to_le_bytes())).is_some());
        assert!(refusal(&|r| r[56..64].copy_from_slice(&0x1000u64.to_le_bytes())).is_some());
        // A read-only-compatible feature the reader ignores.
        assert!(refusal(&|r| r[48..56].copy_from_slice(&1u64.to_le_bytes())).is_some());
    }

    #[test]
    fn a_reserve_on_any_volume_refuses_writing_in_the_container() {
        let t = Sparse::fixture();
        // The volume superblock is a virtual object: rewrite it through the writer.
        let mut cw = ContainerWriter::open(t.clone()).unwrap();
        cw.edit_volume_superblock(1026, |sb| {
            sb[SB_RESERVE..SB_RESERVE + 8].copy_from_slice(&1000u64.to_le_bytes());
        })
        .unwrap();
        cw.commit(false).unwrap();
        drop(cw);
        let w = mount_writable(t, WriteOptions::default()).unwrap();
        assert_eq!(w.volumes()[0].refusal.as_deref(), Some(RESERVE_REFUSAL));
        assert!(matches!(
            w.volume(0),
            Err(atlas_fs_core::error::Error::ReadOnly { .. })
        ));
    }
}
