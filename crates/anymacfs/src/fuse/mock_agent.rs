//! In-memory stateful `anymacfs-agent` used by the real-mount FUSE integration tests.
//!
//! It speaks the real wire protocol on a loopback TCP socket, keeps a tiny POSIX tree in memory
//! and counts every RPC by opcode so tests can assert how many cross-VM round trips a workload
//! costs.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anymacfs_proto::control::{encode_json, AuthRequest, AuthResponse, PingResponse};
use anymacfs_proto::fs::{
    BatchCreateWriteCloseReq, BatchCreateWriteCloseResp, BatchCreateWriteCloseResult,
    BatchOpendirItem, BatchOpendirReq, BatchOpendirResp, BatchReleaseReq, BatchReleaseResp,
    BatchUnlinkReq, BatchUnlinkResp, BatchWriteCloseReq, BatchWriteCloseResp, CopyFileRangeReq,
    CopyFileRangeResp, DirEntryPlus, FallocateReq, FileKind, GetattrReq, GetxattrReq,
    GetxattrResp, LinkReq, ListxattrReq, ListxattrResp, MkdirReq, MknodReq, NodeTarget, OpenReq,
    OpenResp, OpendirResp, PathTarget, ReadReq, ReaddirPlusReq, ReaddirPlusResp, ReadlinkResp,
    ReleaseReq, ReleasedirReq, RemovexattrReq, RenameReq, SetattrReq, SetxattrReq, StatAttr,
    StatFsInfo, SymlinkReq, WriteCloseHeader, WriteCloseResp, WriteHeader, WriteResp,
    PROTO_FALLOC_KEEP_SIZE, PROTO_O_CREAT, PROTO_O_EXCL, PROTO_O_TRUNC, PROTO_RENAME_EXCHANGE,
    PROTO_RENAME_NOREPLACE, PROTO_XATTR_CREATE, PROTO_XATTR_REPLACE, SETATTR_MODE, SETATTR_MTIME,
    SETATTR_SIZE, STATELESS_EOF_DH_FLAG, WRITE_CLOSE_HAS_DATA, WRITE_CLOSE_SET_MTIME,
};
use anymacfs_proto::{read_frame, write_frame, FrameHeader, Opcode};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

pub const MOCK_TOKEN: [u8; 32] = [0x5A; 32];

/// Piggybacked initial `OP_OPENDIR` directory batch budget (`256 KiB`), matching guest agent.
const OPENDIR_INITIAL_BATCH_BYTES: usize = 256 * 1024;
/// Maximum in-guest byte copy per fallback `OP_COPY_FILE_RANGE` call (`16 MiB`).
const COPY_FILE_RANGE_FALLBACK_MAX: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
struct Node {
    ino: u64,
    mode: u32,
    data: Vec<u8>,
    mtime: i64,
    crtime_sec: i64,
    crtime_nsec: u32,
    flags: u32,
    xattrs: BTreeMap<String, Vec<u8>>,
}

impl Node {
    fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
}

#[derive(Default)]
pub struct MockFs {
    /// rel_path -> node (`""` is the volume root).
    nodes: BTreeMap<String, Node>,
    next_ino: u64,
    next_fh: u64,
    clock: i64,
    files: HashMap<u64, String>,
    dirs: HashMap<u64, Vec<(String, Node)>>,
    batch_released_handles: usize,
    batch_write_close_items: usize,
    batch_create_write_close_items: usize,
    batch_unlink_paths: usize,
    batch_opendir_batches: Vec<Vec<String>>,
    lookup_paths: Vec<String>,
}

impl MockFs {
    fn new() -> Self {
        let mut fs = Self {
            next_ino: 100,
            next_fh: 1,
            clock: 1_700_000_000,
            ..Default::default()
        };
        fs.nodes.insert(
            String::new(),
            Node {
                ino: 2,
                mode: 0o040755,
                data: Vec::new(),
                mtime: fs.clock,
                crtime_sec: fs.clock,
                crtime_nsec: 0,
                flags: 0,
                xattrs: BTreeMap::new(),
            },
        );
        fs
    }

    fn tick(&mut self) -> i64 {
        self.clock += 1;
        self.clock
    }

    fn attr(&self, n: &Node) -> StatAttr {
        let nlink = if n.is_dir() {
            2
        } else {
            self.nodes
                .values()
                .filter(|v| v.ino == n.ino)
                .count()
                .max(1) as u32
        };
        StatAttr {
            ino: n.ino,
            size: if n.is_dir() { 64 } else { n.data.len() as u64 },
            blocks: (n.data.len() as u64).div_ceil(512),
            mtime_sec: n.mtime,
            ctime_sec: n.mtime,
            atime_sec: n.mtime,
            crtime_sec: n.crtime_sec,
            crtime_nsec: n.crtime_nsec,
            mode: n.mode,
            nlink,
            uid: 501,
            gid: 20,
            blksize: 4096,
            flags: n.flags,
            ..Default::default()
        }
    }

    fn parent_of(path: &str) -> &str {
        path.rfind('/').map(|i| &path[..i]).unwrap_or("")
    }

    fn name_of(path: &str) -> &str {
        path.rfind('/').map(|i| &path[i + 1..]).unwrap_or(path)
    }

    fn check_parent(&self, path: &str) -> Result<(), i32> {
        match self.nodes.get(Self::parent_of(path)) {
            Some(p) if p.is_dir() => Ok(()),
            Some(_) => Err(libc::ENOTDIR),
            None => Err(libc::ENOENT),
        }
    }

    fn create(&mut self, path: &str, mode: u32, exclusive: bool) -> Result<StatAttr, i32> {
        self.check_parent(path)?;
        if let Some(n) = self.nodes.get(path) {
            if exclusive || n.is_dir() {
                return Err(libc::EEXIST);
            }
            return Ok(self.attr(n));
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        let mtime = self.tick();
        let node = Node {
            ino,
            mode,
            data: Vec::new(),
            mtime,
            crtime_sec: mtime,
            crtime_nsec: 0,
            flags: 0,
            xattrs: BTreeMap::new(),
        };
        let attr = self.attr(&node);
        self.nodes.insert(path.to_string(), node);
        Ok(attr)
    }

    fn children(&self, dir: &str) -> Vec<(String, Node)> {
        self.nodes
            .iter()
            .filter(|(p, _)| !p.is_empty() && Self::parent_of(p) == dir && p.as_str() != dir)
            .map(|(p, n)| (Self::name_of(p).to_string(), n.clone()))
            .collect()
    }

    fn pack_readdirplus_batch(
        &self,
        snap: &[(String, Node)],
        start_idx: usize,
        max_bytes: usize,
    ) -> ReaddirPlusResp {
        let mut entries = Vec::new();
        let mut used = ReaddirPlusResp::HEADER_OVERHEAD;
        let mut idx = start_idx;
        while idx < snap.len() {
            let (name, n) = &snap[idx];
            let kind = FileKind::from_mode(n.mode).unwrap_or(FileKind::Regular);
            let e = DirEntryPlus {
                ino: n.ino,
                off: idx as u64 + 1,
                kind,
                name: name.clone(),
                attr: self.attr(n),
            };
            if used + e.encoded_len() > max_bytes && !entries.is_empty() {
                break;
            }
            used += e.encoded_len();
            entries.push(e);
            idx += 1;
        }
        let eof = idx >= snap.len();
        ReaddirPlusResp { eof, entries }
    }
}

pub struct MockAgent {
    pub addr: SocketAddr,
    pub token: [u8; 32],
    pub fs: Arc<Mutex<MockFs>>,
    counts: Arc<Mutex<HashMap<u8, usize>>>,
    /// Artificial per-RPC latency (microseconds) to emulate the cross-VM round trip.
    pub delay_us: Arc<AtomicU64>,
}

impl MockAgent {
    pub fn count(&self, op: Opcode) -> usize {
        self.counts.lock().unwrap().get(&op.as_u8()).copied().unwrap_or(0)
    }

    /// Human readable per-opcode RPC counts (sorted by opcode value).
    pub fn dump_counts(&self) -> String {
        let c = self.counts.lock().unwrap();
        let mut v: Vec<_> = c.iter().collect();
        v.sort();
        v.iter()
            .map(|(op, n)| format!("{:?}={n}", Opcode::try_from(**op).unwrap()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn reset_counts(&self) {
        self.counts.lock().unwrap().clear();
        let mut fs = self.fs.lock().unwrap();
        fs.batch_opendir_batches.clear();
        fs.batch_write_close_items = 0;
        fs.batch_create_write_close_items = 0;
        fs.batch_unlink_paths = 0;
        fs.lookup_paths.clear();
    }

    pub fn lookup_paths(&self) -> Vec<String> {
        self.fs.lock().unwrap().lookup_paths.clone()
    }

    pub fn batch_opendir_batches(&self) -> Vec<Vec<String>> {
        self.fs.lock().unwrap().batch_opendir_batches.clone()
    }

    pub fn batch_write_close_items(&self) -> usize {
        self.fs.lock().unwrap().batch_write_close_items
    }

    pub fn batch_create_write_close_items(&self) -> usize {
        self.fs.lock().unwrap().batch_create_write_close_items
    }

    pub fn batch_unlink_paths(&self) -> usize {
        self.fs.lock().unwrap().batch_unlink_paths
    }

    /// Pre-populates the tree (directories end with `/`).
    pub fn seed(&self, path: &str, data: &[u8]) {
        let mut fs = self.fs.lock().unwrap();
        let (is_dir, p) = match path.strip_suffix('/') {
            Some(p) => (true, p),
            None => (false, path),
        };
        // Parents first.
        let mut acc = String::new();
        let parts: Vec<&str> = p.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            let last = i + 1 == parts.len();
            if !fs.nodes.contains_key(&acc) {
                let ino = fs.next_ino;
                fs.next_ino += 1;
                let mtime = fs.tick();
                let dir = !last || is_dir;
                fs.nodes.insert(
                    acc.clone(),
                    Node {
                        ino,
                        mode: if dir { 0o040755 } else { 0o100644 },
                        data: if dir { Vec::new() } else { data.to_vec() },
                        mtime,
                        crtime_sec: mtime,
                        crtime_nsec: 0,
                        flags: 0,
                        xattrs: BTreeMap::new(),
                    },
                );
            }
        }
    }

    pub fn mtime_of(&self, path: &str) -> Option<i64> {
        self.fs.lock().unwrap().nodes.get(path).map(|n| n.mtime)
    }

    pub fn file_data(&self, path: &str) -> Option<Vec<u8>> {
        self.fs.lock().unwrap().nodes.get(path).map(|n| n.data.clone())
    }

    pub fn set_apple_meta(&self, path: &str, crtime_sec: i64, crtime_nsec: u32, flags: u32) {
        let mut fs = self.fs.lock().unwrap();
        if let Some(n) = fs.nodes.get_mut(path) {
            n.crtime_sec = crtime_sec;
            n.crtime_nsec = crtime_nsec;
            n.flags = flags;
        }
    }

    pub fn guest_ino_of(&self, path: &str) -> Option<u64> {
        self.fs.lock().unwrap().nodes.get(path).map(|n| n.ino)
    }

    pub fn open_file_count(&self) -> usize {
        self.fs.lock().unwrap().files.len()
    }

    pub fn open_dir_count(&self) -> usize {
        self.fs.lock().unwrap().dirs.len()
    }

    pub fn batch_released_handles(&self) -> usize {
        self.fs.lock().unwrap().batch_released_handles
    }
}

pub async fn spawn() -> MockAgent {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fs = Arc::new(Mutex::new(MockFs::new()));
    let counts: Arc<Mutex<HashMap<u8, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let delay_us = Arc::new(AtomicU64::new(0));

    let (fs_c, counts_c, delay_c) = (Arc::clone(&fs), Arc::clone(&counts), Arc::clone(&delay_us));
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let (fs, counts, delay) = (Arc::clone(&fs_c), Arc::clone(&counts_c), Arc::clone(&delay_c));
            tokio::spawn(async move {
                let (mut rd, wr) = stream.into_split();
                let wr = Arc::new(tokio::sync::Mutex::new(wr));
                while let Ok((hdr, payload)) = read_frame(&mut rd).await {
                    *counts.lock().unwrap().entry(hdr.opcode.as_u8()).or_default() += 1;
                    // State changes apply in arrival order; only the reply is delayed, so
                    // requests overlap like a pipelined agent.
                    let res = handle(&fs, hdr.opcode, &payload);
                    let d = delay.load(Ordering::Relaxed);
                    let wr = Arc::clone(&wr);
                    tokio::spawn(async move {
                        if d > 0 {
                            tokio::time::sleep(std::time::Duration::from_micros(d)).await;
                        }
                        let mut wr = wr.lock().await;
                        let _ = match res {
                            Ok(body) => {
                                let rh = FrameHeader::response(
                                    hdr.opcode,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut *wr, &rh, &body).await
                            }
                            Err(errno) => {
                                let rh = FrameHeader::error(hdr.opcode, hdr.request_id, errno);
                                write_frame(&mut *wr, &rh, &[]).await
                            }
                        };
                        let _ = wr.flush().await;
                    });
                }
            });
        }
    });

    MockAgent {
        addr,
        token: MOCK_TOKEN,
        fs,
        counts,
        delay_us,
    }
}

fn handle(fs: &Mutex<MockFs>, op: Opcode, payload: &[u8]) -> Result<Vec<u8>, i32> {
    let mut fs = fs.lock().unwrap();
    match op {
        Opcode::Auth => {
            let req = AuthRequest::decode(payload).map_err(|_| libc::EINVAL)?;
            assert_eq!(req.token, MOCK_TOKEN);
            encode_json(&AuthResponse {
                accepted: true,
                role: req.role,
                message: None,
            })
            .map_err(|_| libc::EIO)
        }
        Opcode::Ping => encode_json(&PingResponse {
            cpu_cores: 2,
            ram_bytes: 1024,
            mtu: 1500,
            sysctls: Default::default(),
            agent_version: "0.1.0".into(),
            kernel_release: "23.0.0".into(),
            en0_ip: None,
        })
        .map_err(|_| libc::EIO),
        Opcode::Lookup => {
            let pt = PathTarget::decode(payload).map_err(|_| libc::EINVAL)?;
            fs.lookup_paths.push(pt.rel_path.clone());
            let n = fs.nodes.get(&pt.rel_path).ok_or(libc::ENOENT)?;
            Ok(fs.attr(n).encode().to_vec())
        }
        Opcode::Getattr => {
            let req = GetattrReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let path = match req.target {
                NodeTarget::Path(p) => p.rel_path,
                NodeTarget::Handle(h) => fs.files.get(&h.fh).cloned().ok_or(libc::EBADF)?,
            };
            let n = fs.nodes.get(&path).ok_or(libc::ENOENT)?;
            Ok(fs.attr(n).encode().to_vec())
        }
        Opcode::Setattr => {
            let req = SetattrReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let path = match req.target {
                NodeTarget::Path(p) => p.rel_path,
                NodeTarget::Handle(h) => fs.files.get(&h.fh).cloned().ok_or(libc::EBADF)?,
            };
            let mtime = fs.tick();
            let n = fs.nodes.get_mut(&path).ok_or(libc::ENOENT)?;
            if req.valid & SETATTR_SIZE != 0 {
                n.data.resize(req.size as usize, 0);
            }
            if req.valid & SETATTR_MODE != 0 {
                n.mode = (n.mode & 0o170000) | (req.mode & 0o7777);
            }
            n.mtime = if req.valid & SETATTR_MTIME != 0 {
                req.mtime_sec
            } else {
                mtime
            };
            let n = n.clone();
            Ok(fs.attr(&n).encode().to_vec())
        }
        Opcode::Mkdir => {
            let req = MkdirReq::decode(payload).map_err(|_| libc::EINVAL)?;
            fs.create(&req.rel_path, 0o040000 | (req.mode & 0o7777), true)
                .map(|a| a.encode().to_vec())
        }
        Opcode::Mknod => {
            let req = MknodReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let file_type = req.mode & 0o170000;
            let perms = (req.mode & 0o7777) & !(req.umask & 0o777);
            let eff_mode = if file_type == 0 {
                0o100000 | perms
            } else {
                file_type | perms
            };
            fs.create(&req.rel_path, eff_mode, true)
                .map(|a| a.encode().to_vec())
        }
        Opcode::Symlink => {
            let req = SymlinkReq::decode(payload).map_err(|_| libc::EINVAL)?;
            fs.create(&req.link_path, 0o120777, true)?;
            if let Some(n) = fs.nodes.get_mut(&req.link_path) {
                n.data = req.target.into_bytes();
            }
            let attr = fs.attr(fs.nodes.get(&req.link_path).unwrap());
            Ok(attr.encode().to_vec())
        }
        Opcode::Readlink => {
            let pt = PathTarget::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get(&pt.rel_path).ok_or(libc::ENOENT)?;
            if (n.mode & 0o170000) != 0o120000 {
                return Err(libc::EINVAL);
            }
            let target = String::from_utf8(n.data.clone()).map_err(|_| libc::EIO)?;
            ReadlinkResp { target }.encode().map_err(|_| libc::EIO)
        }
        Opcode::Unlink | Opcode::Rmdir => {
            let pt = PathTarget::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get(&pt.rel_path).ok_or(libc::ENOENT)?;
            if op == Opcode::Rmdir {
                if !n.is_dir() {
                    return Err(libc::ENOTDIR);
                }
                if !fs.children(&pt.rel_path).is_empty() {
                    return Err(libc::ENOTEMPTY);
                }
            } else if n.is_dir() {
                return Err(libc::EISDIR);
            }
            fs.nodes.remove(&pt.rel_path);
            Ok(Vec::new())
        }
        Opcode::BatchUnlink => {
            let req = BatchUnlinkReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let mut unlinked = 0u16;
            let mut first_errno = 0i32;
            for rel_path in &req.rel_paths {
                match fs.nodes.get(rel_path) {
                    Some(n) if n.is_dir() => {
                        if first_errno == 0 {
                            first_errno = libc::EISDIR;
                        }
                    }
                    Some(_) => {
                        fs.nodes.remove(rel_path);
                        unlinked += 1;
                    }
                    None => {
                        if first_errno == 0 {
                            first_errno = libc::ENOENT;
                        }
                    }
                }
            }
            fs.batch_unlink_paths += unlinked as usize;
            Ok(BatchUnlinkResp {
                unlinked,
                first_errno,
            }
            .encode()
            .to_vec())
        }
        Opcode::Rename => {
            let req = RenameReq::decode(payload).map_err(|_| libc::EINVAL)?;
            if !fs.nodes.contains_key(&req.old_path) {
                return Err(libc::ENOENT);
            }
            fs.check_parent(&req.new_path)?;
            if req.flags & PROTO_RENAME_EXCHANGE != 0 {
                let a = fs.nodes.get(&req.old_path).cloned().unwrap();
                let b = fs.nodes.get(&req.new_path).cloned().ok_or(libc::ENOENT)?;
                fs.nodes.insert(req.old_path, b);
                fs.nodes.insert(req.new_path, a);
                return Ok(Vec::new());
            }
            if req.flags & PROTO_RENAME_NOREPLACE != 0 && fs.nodes.contains_key(&req.new_path) {
                return Err(libc::EEXIST);
            }
            let prefix = format!("{}/", req.old_path);
            let moved: Vec<String> = fs
                .nodes
                .keys()
                .filter(|p| **p == req.old_path || p.starts_with(&prefix))
                .cloned()
                .collect();
            for p in moved {
                let n = fs.nodes.remove(&p).unwrap();
                let np = format!("{}{}", req.new_path, &p[req.old_path.len()..]);
                fs.nodes.insert(np, n);
            }
            Ok(Vec::new())
        }
        Opcode::Link => {
            let req = LinkReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get(&req.existing_path).cloned().ok_or(libc::ENOENT)?;
            fs.check_parent(&req.new_path)?;
            // Content is copied: the mock does not model shared hardlink data.
            fs.nodes.insert(req.new_path, n.clone());
            Ok(fs.attr(&n).encode().to_vec())
        }
        Opcode::Open => {
            let req = OpenReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let _created = if req.flags & PROTO_O_CREAT != 0 {
                fs.create(&req.rel_path, 0o100000 | (req.mode & 0o7777), req.flags & PROTO_O_EXCL != 0)?
            } else {
                let n = fs.nodes.get(&req.rel_path).ok_or(libc::ENOENT)?;
                fs.attr(n)
            };
            if req.flags & PROTO_O_TRUNC != 0 {
                let t = fs.tick();
                if let Some(n) = fs.nodes.get_mut(&req.rel_path) {
                    n.data.clear();
                    n.mtime = t;
                }
            }
            let attr = fs.attr(fs.nodes.get(&req.rel_path).unwrap());
            let fh = fs.next_fh;
            fs.next_fh += 1;
            fs.files.insert(fh, req.rel_path);
            Ok(OpenResp {
                fh,
                open_flags: 0,
                attr,
            }
            .encode()
            .to_vec())
        }
        Opcode::Read => {
            let req = ReadReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let path = fs.files.get(&req.fh).cloned().ok_or(libc::EBADF)?;
            let n = fs.nodes.get(&path).ok_or(libc::EBADF)?;
            let start = (req.offset as usize).min(n.data.len());
            let end = (start + req.size as usize).min(n.data.len());
            Ok(n.data[start..end].to_vec())
        }
        Opcode::Write => {
            let wh = WriteHeader::decode(payload).map_err(|_| libc::EINVAL)?;
            let data = &payload[WriteHeader::ENCODED_LEN..];
            let path = fs.files.get(&wh.fh).cloned().ok_or(libc::EBADF)?;
            let t = fs.tick();
            let n = fs.nodes.get_mut(&path).ok_or(libc::EBADF)?;
            let off = wh.offset as usize;
            if n.data.len() < off + data.len() {
                n.data.resize(off + data.len(), 0);
            }
            n.data[off..off + data.len()].copy_from_slice(data);
            n.mtime = t;
            Ok(WriteResp {
                written: data.len() as u32,
            }
            .encode()
            .to_vec())
        }
        Opcode::Flush | Opcode::Fsync => Ok(Vec::new()),
        Opcode::Fallocate => {
            let req = FallocateReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let path = fs.files.get(&req.fh).cloned().ok_or(libc::EBADF)?;
            let n = fs.nodes.get_mut(&path).ok_or(libc::EBADF)?;
            let end = req.offset.saturating_add(req.len) as usize;
            if (req.mode & PROTO_FALLOC_KEEP_SIZE) == 0 && n.data.len() < end {
                n.data.resize(end, 0);
            }
            Ok(Vec::new())
        }
        Opcode::Release => {
            let req = ReleaseReq::decode(payload).map_err(|_| libc::EINVAL)?;
            fs.files.remove(&req.fh);
            Ok(Vec::new())
        }
        Opcode::WriteClose => {
            let hdr = WriteCloseHeader::decode(payload).map_err(|_| libc::EINVAL)?;
            let data = &payload[WriteCloseHeader::ENCODED_LEN..];
            let path = fs.files.remove(&hdr.fh).ok_or(libc::EBADF)?;
            let t = fs.tick();
            let n = fs.nodes.get_mut(&path).ok_or(libc::EBADF)?;
            let written = if (hdr.flags & WRITE_CLOSE_HAS_DATA) != 0 && !data.is_empty() {
                let off = hdr.offset as usize;
                if n.data.len() < off + data.len() {
                    n.data.resize(off + data.len(), 0);
                }
                n.data[off..off + data.len()].copy_from_slice(data);
                n.mtime = t;
                data.len() as u32
            } else {
                0
            };
            if (hdr.flags & WRITE_CLOSE_SET_MTIME) != 0 {
                n.mtime = hdr.mtime_sec;
            }
            Ok(WriteCloseResp { written }.encode().to_vec())
        }
        Opcode::BatchRelease => {
            let req = BatchReleaseReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let mut closed = 0u16;
            for h in &req.handles {
                fs.files.remove(&h.fh);
                closed += 1;
            }
            fs.batch_released_handles += closed as usize;
            Ok(BatchReleaseResp {
                closed,
                first_errno: 0,
            }
            .encode()
            .to_vec())
        }
        Opcode::BatchWriteClose => {
            let req = BatchWriteCloseReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let mut closed = 0u16;
            let mut first_errno = 0i32;
            for item in &req.items {
                let hdr = &item.header;
                let data = &item.data;
                let Some(path) = fs.files.remove(&hdr.fh) else {
                    if first_errno == 0 {
                        first_errno = libc::EBADF;
                    }
                    continue;
                };
                let t = fs.tick();
                let Some(n) = fs.nodes.get_mut(&path) else {
                    if first_errno == 0 {
                        first_errno = libc::EBADF;
                    }
                    continue;
                };
                if (hdr.flags & WRITE_CLOSE_HAS_DATA) != 0 && !data.is_empty() {
                    let off = hdr.offset as usize;
                    if n.data.len() < off + data.len() {
                        n.data.resize(off + data.len(), 0);
                    }
                    n.data[off..off + data.len()].copy_from_slice(data);
                    n.mtime = t;
                }
                if (hdr.flags & WRITE_CLOSE_SET_MTIME) != 0 {
                    n.mtime = hdr.mtime_sec;
                }
                closed += 1;
            }
            fs.batch_write_close_items += closed as usize;
            Ok(BatchWriteCloseResp {
                closed,
                first_errno,
            }
            .encode()
            .to_vec())
        }
        Opcode::BatchCreateWriteClose => {
            let req = BatchCreateWriteCloseReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let mut results = Vec::with_capacity(req.items.len());
            let mut created = 0usize;
            for item in req.items {
                let exclusive = (item.flags & PROTO_O_EXCL) != 0;
                match fs.create(&item.rel_path, 0o100000 | (item.mode & 0o7777), exclusive) {
                    Ok(_) => {
                        let t = fs.tick();
                        if let Some(n) = fs.nodes.get_mut(&item.rel_path) {
                            if (item.flags & PROTO_O_TRUNC) != 0 {
                                n.data.clear();
                                n.mtime = t;
                            }
                            if (item.write_close_flags & WRITE_CLOSE_HAS_DATA) != 0
                                && !item.data.is_empty()
                            {
                                n.data = item.data;
                                n.mtime = t;
                            }
                            if (item.write_close_flags & WRITE_CLOSE_SET_MTIME) != 0 {
                                n.mtime = item.mtime_sec;
                            }
                        }
                        let attr = fs.attr(fs.nodes.get(&item.rel_path).unwrap());
                        created += 1;
                        results.push(BatchCreateWriteCloseResult {
                            errno: 0,
                            attr: Some(attr),
                        });
                    }
                    Err(e) => {
                        results.push(BatchCreateWriteCloseResult {
                            errno: e,
                            attr: None,
                        });
                    }
                }
            }
            fs.batch_create_write_close_items += created;
            BatchCreateWriteCloseResp { results }
                .encode()
                .map_err(|_| libc::EIO)
        }
        Opcode::CopyFileRange => {
            let req = CopyFileRangeReq::decode(payload).map_err(|_| libc::EINVAL)?;
            if req.src_vol_id != req.dst_vol_id {
                return Err(libc::EXDEV);
            }
            let src_path = fs
                .files
                .get(&req.src_fh)
                .cloned()
                .unwrap_or_else(|| req.src_rel_path.clone());
            let dst_path = fs
                .files
                .get(&req.dst_fh)
                .cloned()
                .unwrap_or_else(|| req.dst_rel_path.clone());
            let src_node = fs.nodes.get(&src_path).cloned().ok_or(libc::EBADF)?;
            let dst_existing = fs.nodes.get(&dst_path).cloned().ok_or(libc::EBADF)?;
            if src_node.is_dir() || dst_existing.is_dir() {
                return Err(libc::EISDIR);
            }

            let whole_file_clone = req.src_off == 0
                && req.dst_off == 0
                && !req.src_rel_path.is_empty()
                && !req.dst_rel_path.is_empty()
                && src_path != dst_path
                && dst_existing.data.is_empty()
                && !src_node.data.is_empty()
                && req.len >= src_node.data.len() as u64;

            let mtime = fs.tick();
            if whole_file_clone {
                let new_ino = fs.next_ino;
                fs.next_ino += 1;
                let copied = src_node.data.len() as u64;
                let dst_node = fs.nodes.get_mut(&dst_path).ok_or(libc::EBADF)?;
                dst_node.ino = new_ino;
                dst_node.data = src_node.data;
                dst_node.mtime = mtime;
                let dst_clone = dst_node.clone();
                let dst_attr = fs.attr(&dst_clone);
                return Ok(CopyFileRangeResp {
                    copied,
                    cloned: true,
                    dst_attr,
                }
                .encode()
                .to_vec());
            }

            let start = (req.src_off as usize).min(src_node.data.len());
            let max_copy = req.len.min(COPY_FILE_RANGE_FALLBACK_MAX) as usize;
            let end = start.saturating_add(max_copy).min(src_node.data.len());
            let chunk = src_node.data[start..end].to_vec();
            let copied = chunk.len() as u64;

            let dst_node = fs.nodes.get_mut(&dst_path).ok_or(libc::EBADF)?;
            if !chunk.is_empty() {
                let dst_off = req.dst_off as usize;
                let dst_end = dst_off.saturating_add(chunk.len());
                if dst_node.data.len() < dst_end {
                    dst_node.data.resize(dst_end, 0);
                }
                dst_node.data[dst_off..dst_end].copy_from_slice(&chunk);
                dst_node.mtime = mtime;
            }
            let dst_clone = dst_node.clone();
            let dst_attr = fs.attr(&dst_clone);
            Ok(CopyFileRangeResp {
                copied,
                cloned: false,
                dst_attr,
            }
            .encode()
            .to_vec())
        }
        Opcode::Opendir => {
            let pt = PathTarget::decode(payload).map_err(|_| libc::EINVAL)?;
            match fs.nodes.get(&pt.rel_path) {
                Some(n) if n.is_dir() => {}
                Some(_) => return Err(libc::ENOTDIR),
                None => return Err(libc::ENOENT),
            }
            let snapshot = fs.children(&pt.rel_path);
            let initial = fs.pack_readdirplus_batch(&snapshot, 0, OPENDIR_INITIAL_BATCH_BYTES);
            let raw_dh = fs.next_fh;
            fs.next_fh += 1;
            let dh = if initial.eof {
                raw_dh | STATELESS_EOF_DH_FLAG
            } else {
                fs.dirs.insert(raw_dh, snapshot);
                raw_dh
            };
            OpendirResp::encode_with_initial(dh, &initial).map_err(|_| libc::EIO)
        }
        Opcode::Readdirplus => {
            let req = ReaddirPlusReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let snap = fs.dirs.get(&req.dh).cloned().ok_or(libc::EBADF)?;
            let batch =
                fs.pack_readdirplus_batch(&snap, req.offset as usize, req.max_bytes as usize);
            batch.encode().map_err(|_| libc::EIO)
        }
        Opcode::Releasedir => {
            let req = ReleasedirReq::decode(payload).map_err(|_| libc::EINVAL)?;
            fs.dirs.remove(&req.dh);
            Ok(Vec::new())
        }
        Opcode::BatchOpendir => {
            let req = BatchOpendirReq::decode(payload).map_err(|_| libc::EINVAL)?;
            fs.batch_opendir_batches.push(req.rel_paths.clone());
            let budget = (req.max_entry_bytes_per_dir as usize).max(4096);
            let mut dirs = Vec::with_capacity(req.rel_paths.len());
            for rel_path in req.rel_paths {
                match fs.nodes.get(&rel_path) {
                    Some(n) if n.is_dir() => {
                        let snapshot = fs.children(&rel_path);
                        let listing = fs.pack_readdirplus_batch(&snapshot, 0, budget);
                        let raw_dh = fs.next_fh;
                        fs.next_fh += 1;
                        let dh = if listing.eof {
                            raw_dh | STATELESS_EOF_DH_FLAG
                        } else {
                            fs.dirs.insert(raw_dh, snapshot);
                            raw_dh
                        };
                        dirs.push(BatchOpendirItem {
                            rel_path,
                            errno: 0,
                            dh,
                            listing,
                        });
                    }
                    Some(_) => dirs.push(BatchOpendirItem {
                        rel_path,
                        errno: libc::ENOTDIR,
                        dh: 0,
                        listing: ReaddirPlusResp::default(),
                    }),
                    None => dirs.push(BatchOpendirItem {
                        rel_path,
                        errno: libc::ENOENT,
                        dh: 0,
                        listing: ReaddirPlusResp::default(),
                    }),
                }
            }
            BatchOpendirResp { dirs }.encode().map_err(|_| libc::EIO)
        }
        Opcode::Statfs => Ok(StatFsInfo {
            blocks: 1_000_000,
            bfree: 500_000,
            bavail: 500_000,
            files: 1000,
            ffree: 900,
            bsize: 4096,
            frsize: 4096,
            namelen: 255,
            flags: 0,
        }
        .encode()
        .to_vec()),
        Opcode::Getxattr => {
            let req = GetxattrReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get(&req.rel_path).ok_or(libc::ENOENT)?;
            let val = n.xattrs.get(&req.name).ok_or(libc::ENODATA)?;
            let total_size = u32::try_from(val.len()).map_err(|_| libc::E2BIG)?;
            if req.max_size == 0 {
                GetxattrResp {
                    total_size,
                    data: Vec::new(),
                }
                .encode()
                .map_err(|_| libc::EIO)
            } else if val.len() > req.max_size as usize {
                Err(libc::ERANGE)
            } else {
                GetxattrResp {
                    total_size,
                    data: val.clone(),
                }
                .encode()
                .map_err(|_| libc::EIO)
            }
        }
        Opcode::Listxattr => {
            let req = ListxattrReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get(&req.rel_path).ok_or(libc::ENOENT)?;
            let mut raw = Vec::new();
            for name in n.xattrs.keys() {
                raw.extend_from_slice(name.as_bytes());
                raw.push(0);
            }
            let total_size = u32::try_from(raw.len()).map_err(|_| libc::E2BIG)?;
            if req.max_size == 0 {
                ListxattrResp {
                    total_size,
                    data: Vec::new(),
                }
                .encode()
                .map_err(|_| libc::EIO)
            } else if raw.len() > req.max_size as usize {
                Err(libc::ERANGE)
            } else {
                ListxattrResp {
                    total_size,
                    data: raw,
                }
                .encode()
                .map_err(|_| libc::EIO)
            }
        }
        Opcode::Setxattr => {
            let req = SetxattrReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get_mut(&req.rel_path).ok_or(libc::ENOENT)?;
            let exists = n.xattrs.contains_key(&req.name);
            if (req.flags & PROTO_XATTR_CREATE) != 0 && exists {
                return Err(libc::EEXIST);
            }
            if (req.flags & PROTO_XATTR_REPLACE) != 0 && !exists {
                return Err(libc::ENODATA);
            }
            n.xattrs.insert(req.name, req.value);
            Ok(Vec::new())
        }
        Opcode::Removexattr => {
            let req = RemovexattrReq::decode(payload).map_err(|_| libc::EINVAL)?;
            let n = fs.nodes.get_mut(&req.rel_path).ok_or(libc::ENOENT)?;
            n.xattrs.remove(&req.name).ok_or(libc::ENODATA)?;
            Ok(Vec::new())
        }
        _ => Err(libc::ENOSYS),
    }
}
