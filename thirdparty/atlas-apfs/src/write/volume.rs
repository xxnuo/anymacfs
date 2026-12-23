// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! One writable volume of a container (design `y3-apfs-write.md` §2):
//! [`VolumeWrite`] is a [`FileSystem`] and a [`FileSystemWrite`] at once.
//!
//! Operations run on the container writer inside its open transaction; a
//! read first commits what the transaction holds (so a listing never misses
//! a file just written) and then asks a reader mounted on the newest
//! checkpoint, which is mounted again whenever the checkpoint moves.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::fs::Op;
use super::recs::{I_ACCESS, I_BSD, I_CHANGE, I_CREATE, I_MOD};
use super::tx::{ContainerWriter, read_only};
use crate::crypt::VolumeCipher;
use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{
    AllocationMap, Allowed, DirStream, Extent, FileAttributes, FileSystem, FileSystemWrite,
    LinkKind, Metadata, NewFile, NewTimes, NodeId, NodeKind, Owner, ScanEntry, ScanSummary,
    SetTimes, SnapshotInfo, Stream, VolumeIdentity, VolumeInfo, VolumeState, WriteSupport,
    XattrInfo,
};
use atlas_fs_core::io::block::{BlockSource, BlockTarget};

/// BSD flags the Windows attributes map to.
const UF_IMMUTABLE: u32 = 0x2;
const UF_HIDDEN: u32 = 0x8000;

/// What a container's volumes share.
pub(crate) struct Shared {
    pub writer: Mutex<ContainerWriter>,
    pub target: Arc<dyn BlockTarget>,
    pub closed: AtomicBool,
}

impl Shared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, ContainerWriter> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct View {
    xid: u64,
    fs: Arc<dyn FileSystem>,
}

/// One volume of a writable container.
pub struct VolumeWrite {
    shared: Arc<Shared>,
    index: usize,
    oid: u64,
    view: Mutex<View>,
    /// A view that only reads (a volume the writer does not write).
    read_only: bool,
    /// Set for an unlocked encrypted volume: the view reads through it.
    cipher: Option<Arc<VolumeCipher>>,
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

/// The reader's volume number `index` on the newest checkpoint of `target`,
/// opened with `cipher` when it is an unlocked encrypted volume.
fn mount_view(
    target: &Arc<dyn BlockTarget>,
    index: usize,
    cipher: Option<&Arc<VolumeCipher>>,
) -> Result<Arc<dyn FileSystem>> {
    let source: Arc<dyn BlockSource> = target.clone();
    if let Some(cipher) = cipher {
        return Ok(Arc::new(crate::open_unlocked(
            source,
            index,
            Arc::clone(cipher),
        )?));
    }
    match crate::mount_slot(source, index)?.state {
        VolumeState::Ready(fs) => Ok(fs),
        VolumeState::Failed(e) => Err(e),
        VolumeState::Locked(_) => Err(read_only("This volume is locked: unlock it first")),
        _ => Err(Error::unsupported("this volume cannot be read")),
    }
}

impl VolumeWrite {
    pub(crate) fn open(shared: Arc<Shared>, index: usize, oid: u64) -> Result<Arc<Self>> {
        Self::open_as(shared, index, oid, false)
    }

    pub(crate) fn open_as(
        shared: Arc<Shared>,
        index: usize,
        oid: u64,
        read_only: bool,
    ) -> Result<Arc<Self>> {
        let (xid, fs, cipher) = {
            let w = shared.lock();
            let cipher = w.key(oid);
            let fs = mount_view(&shared.target, index, cipher.as_ref())?;
            (w.xid(), fs, cipher)
        };
        Ok(Arc::new(Self {
            shared,
            index,
            oid,
            view: Mutex::new(View { xid, fs }),
            read_only,
            cipher,
        }))
    }

    fn live(&self) -> Result<()> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(read_only("The disk was closed: open it again to write"));
        }
        Ok(())
    }

    /// The reader on the newest checkpoint, after committing what the open
    /// transaction holds.
    fn reader(&self) -> Result<Arc<dyn FileSystem>> {
        let xid = {
            let mut w = self.shared.lock();
            if w.is_dirty() {
                w.commit(false)?;
            }
            w.xid()
        };
        let mut v = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        if v.xid != xid {
            v.fs = mount_view(&self.shared.target, self.index, self.cipher.as_ref())?;
            v.xid = xid;
        }
        Ok(Arc::clone(&v.fs))
    }

    /// Runs `f` on this volume inside the open transaction.
    fn run<R>(&self, f: impl FnOnce(&mut Op<'_>) -> Result<R>) -> Result<R> {
        self.live()?;
        let mut w = self.shared.lock();
        w.operate(self.oid, now_ns(), f)
    }
}

impl FileSystem for VolumeWrite {
    fn info(&self) -> VolumeInfo {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fs
            .info()
    }
    fn root(&self) -> NodeId {
        NodeId(super::fs::ROOT_ID)
    }
    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        self.reader()?.metadata(node)
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
        self.reader()?.lookup(dir, name)
    }
    fn read_dir(&self, dir: NodeId) -> Result<Box<dyn DirStream>> {
        self.reader()?.read_dir(dir)
    }
    fn extents(&self, node: NodeId, stream: Stream) -> Result<Vec<Extent>> {
        self.reader()?.extents(node, stream)
    }
    fn allocation_map(&self, buckets: usize) -> Result<AllocationMap> {
        self.reader()?.allocation_map(buckets)
    }
    fn open(&self, node: NodeId, stream: Stream) -> Result<Arc<dyn BlockSource>> {
        self.reader()?.open(node, stream)
    }
    fn xattrs(&self, node: NodeId) -> Result<Vec<XattrInfo>> {
        self.reader()?.xattrs(node)
    }
    fn read_xattr(&self, node: NodeId, name: &str, max: usize) -> Result<Option<Vec<u8>>> {
        self.reader()?.read_xattr(node, name, max)
    }
    fn security(&self, node: NodeId) -> Result<Option<Arc<[u8]>>> {
        self.reader()?.security(node)
    }
    fn snapshots(&self) -> Result<Vec<SnapshotInfo>> {
        self.reader()?.snapshots()
    }
    fn open_snapshot(&self, id: u64) -> Result<Arc<dyn FileSystem>> {
        self.reader()?.open_snapshot(id)
    }
    fn scan(&self, visit: &mut dyn FnMut(ScanEntry<'_>) -> ControlFlow<()>) -> Result<ScanSummary> {
        self.reader()?.scan(visit)
    }
    fn identity(&self) -> Option<VolumeIdentity> {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fs
            .identity()
    }
    fn writer(&self) -> Option<&dyn FileSystemWrite> {
        (!self.read_only).then_some(self as &dyn FileSystemWrite)
    }
}

fn owner_tuple(owner: Owner) -> (u32, u32, u16) {
    (owner.user, owner.group, owner.mode)
}

impl FileSystemWrite for VolumeWrite {
    /// Runs `f`, then commits: everything `f` saw succeed is on the disk when this
    /// returns (design section 2: the transfer queue's idle is a batch's end).
    fn batch(&self, f: &mut dyn FnMut(&dyn FileSystemWrite) -> Result<()>) -> Result<()> {
        let done = f(self);
        let committed = if self.shared.closed.load(Ordering::Acquire) {
            Ok(())
        } else {
            self.shared.lock().commit(false).map(|_| ())
        };
        done.and(committed)
    }

    fn write_support(&self, node: NodeId) -> WriteSupport {
        if let Err(e) = self.live() {
            return WriteSupport::none(e.to_string());
        }
        let kind = match self.reader().and_then(|r| r.metadata(node)) {
            Ok(m) => m.kind,
            Err(e) => return WriteSupport::none(e.to_string()),
        };
        let root = node == self.root();
        let dir = kind == NodeKind::Directory;
        let no = |why: &'static str| Allowed::No(why.into());
        let mut s = WriteSupport::all();
        if !dir {
            s.create = no("Not a folder");
        }
        if dir || kind != NodeKind::File {
            s.overwrite = no("Only the contents of a file can be replaced");
        }
        if root {
            s.rename = no("The top folder of a volume cannot be renamed");
            s.remove = no("The top folder of a volume cannot be removed");
        }
        s.streams = Allowed::Yes;
        s.links = if dir {
            no("A folder cannot have more than one name")
        } else {
            Allowed::Yes
        };
        s.clone = if kind == NodeKind::File {
            Allowed::Yes
        } else {
            no("Only a file can be cloned")
        };
        s.security = no("APFS keeps an owner and a mode, not permissions lists");
        s
    }

    fn create_dir(&self, parent: NodeId, name: &str, times: &NewTimes) -> Result<NodeId> {
        self.run(|op| op.create_dir(parent, name, None, times))
    }

    fn create_dir_as(
        &self,
        parent: NodeId,
        name: &str,
        times: &NewTimes,
        owner: Owner,
    ) -> Result<NodeId> {
        self.run(|op| op.create_dir(parent, name, Some(owner_tuple(owner)), times))
    }

    fn create_file(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        self.run(|op| op.create_file(parent, name, data, len, times, None, progress))
    }

    fn create_file_with(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        spec: &NewFile,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        // `compress` is ignored (design §2); holes are kept as holes (§6.6).
        let node = if spec.holes.is_empty() {
            self.create_file(parent, name, data, spec.len, &spec.times, progress)?
        } else {
            self.run(|op| {
                op.create_file_holes(
                    parent,
                    name,
                    data,
                    spec.len,
                    &spec.holes,
                    &spec.times,
                    None,
                    progress,
                )
            })?
        };
        if let Some(a) = spec.attributes {
            match self.set_attributes(node, a) {
                Ok(()) | Err(Error::Unsupported(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(node)
    }

    fn overwrite(
        &self,
        node: NodeId,
        data: &mut dyn std::io::Read,
        len: u64,
        times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        self.run(|op| op.overwrite(node, data, len, times, progress))
    }

    fn rename(&self, node: NodeId, new_parent: NodeId, new_name: &str) -> Result<()> {
        self.run(|op| op.rename(node, new_parent, new_name))
    }

    fn remove(&self, node: NodeId) -> Result<()> {
        self.run(|op| op.remove(node))
    }

    fn check_name(&self, parent: NodeId, name: &str) -> Result<()> {
        self.run(|op| op.check_new_name(parent.0, name))
    }

    fn write_xattr(
        &self,
        node: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        self.run(|op| op.write_xattr(node, name, data, len, progress))
    }

    fn remove_xattr(&self, node: NodeId, name: &str) -> Result<()> {
        self.run(|op| op.remove_xattr(node, name))
    }

    fn link(&self, node: NodeId, new_parent: NodeId, name: &str) -> Result<()> {
        self.run(|op| op.link(node, new_parent, name))
    }

    fn remove_name(&self, parent: NodeId, name: &str) -> Result<()> {
        self.run(|op| op.remove_name(parent, name))
    }

    fn clone_file(&self, node: NodeId, new_parent: NodeId, name: &str) -> Result<NodeId> {
        self.run(|op| op.clone_file(node, new_parent, name))
    }

    fn create_link(
        &self,
        parent: NodeId,
        name: &str,
        target: &str,
        kind: LinkKind,
        times: &NewTimes,
    ) -> Result<NodeId> {
        match kind {
            LinkKind::Symlink { .. } => {
                self.run(|op| op.create_symlink(parent, name, target, times))
            }
            LinkKind::Junction => Err(Error::unsupported("junctions")),
        }
    }

    fn set_times(&self, node: NodeId, times: &SetTimes) -> Result<()> {
        self.run(|op| op.set_times(node, times))
    }

    fn set_attributes(&self, node: NodeId, attributes: FileAttributes) -> Result<()> {
        self.run(|op| op.set_attributes(node, attributes))
    }

    fn close(&self) -> Result<()> {
        self.live()?;
        self.shared.lock().commit(false).map(|_| ())
    }
}

impl Op<'_> {
    /// Sets dates on a node; the change date is the time of the call unless given.
    pub(crate) fn set_times(&mut self, node: NodeId, t: &SetTimes) -> Result<()> {
        let mut ino = self.need_inode(node.0)?;
        let ns = |t: atlas_fs_core::fs::Timestamp| u64::try_from(t.unix_nanos()).unwrap_or(0);
        for (at, v) in [
            (I_CREATE, t.created),
            (I_MOD, t.modified),
            (I_ACCESS, t.accessed),
        ] {
            if let Some(v) = v {
                ino.set_u64(at, ns(v));
            }
        }
        ino.set_u64(I_CHANGE, t.changed.map_or(self.now, ns));
        self.put_inode(node.0, &ino, super::btree::PutMode::Replace)
    }

    /// Hidden and read-only map to the BSD flags `UF_HIDDEN` and `UF_IMMUTABLE`.
    pub(crate) fn set_attributes(&mut self, node: NodeId, a: FileAttributes) -> Result<()> {
        let mut ino = self.need_inode(node.0)?;
        let mut flags = ino.u32_at(I_BSD);
        for (win, bsd) in [
            (FileAttributes::HIDDEN, UF_HIDDEN),
            (FileAttributes::READ_ONLY, UF_IMMUTABLE),
        ] {
            if a.has(win) {
                flags |= bsd;
            } else {
                flags &= !bsd;
            }
        }
        ino.set_u32(I_BSD, flags);
        ino.set_u64(I_CHANGE, self.now);
        self.put_inode(node.0, &ino, super::btree::PutMode::Replace)
    }
}
