use crate::frame::{ProtoError, MAX_PAYLOAD_LEN};

// ============================================================================
// Normalized protocol constants (OS-independent wire values)
// ============================================================================

// Setattr validity bitmask
pub const SETATTR_MODE: u32 = 1 << 0;
pub const SETATTR_UID: u32 = 1 << 1;
pub const SETATTR_GID: u32 = 1 << 2;
pub const SETATTR_SIZE: u32 = 1 << 3;
pub const SETATTR_ATIME: u32 = 1 << 4;
pub const SETATTR_MTIME: u32 = 1 << 5;
pub const SETATTR_ATIME_NOW: u32 = 1 << 6;
pub const SETATTR_MTIME_NOW: u32 = 1 << 7;
pub const SETATTR_FLAGS: u32 = 1 << 8;
pub const SETATTR_CRTIME: u32 = 1 << 9;

// Normalized rename flags
pub const PROTO_RENAME_NOREPLACE: u32 = 1 << 0;
pub const PROTO_RENAME_EXCHANGE: u32 = 1 << 1;

// Normalized xattr flags
pub const PROTO_XATTR_CREATE: u32 = 1 << 0;
pub const PROTO_XATTR_REPLACE: u32 = 1 << 1;

// Normalized fallocate modes
pub const PROTO_FALLOC_DEFAULT: u32 = 0;
pub const PROTO_FALLOC_KEEP_SIZE: u32 = 1;

// Normalized open flags
pub const PROTO_O_RDONLY: u32 = 0;
pub const PROTO_O_WRONLY: u32 = 1;
pub const PROTO_O_RDWR: u32 = 2;
pub const PROTO_O_ACCMODE: u32 = 3;
pub const PROTO_O_CREAT: u32 = 1 << 2;
pub const PROTO_O_EXCL: u32 = 1 << 3;
pub const PROTO_O_TRUNC: u32 = 1 << 4;
pub const PROTO_O_APPEND: u32 = 1 << 5;
pub const PROTO_O_NONBLOCK: u32 = 1 << 6;
pub const PROTO_O_SYNC: u32 = 1 << 7;
pub const PROTO_O_NOFOLLOW: u32 = 1 << 8;
pub const PROTO_O_DIRECTORY: u32 = 1 << 9;
pub const PROTO_O_DIRECT: u32 = 1 << 10;

// Stateless EOF directory handle flag (bit 62, disjoint from guest DIR_HANDLE_FLAG bit 63)
pub const STATELESS_EOF_DH_FLAG: u64 = 0x4000_0000_0000_0000;

// Fused write+close (`OP_WRITE_CLOSE`) flags
pub const WRITE_CLOSE_HAS_DATA: u32 = 1 << 0;
pub const WRITE_CLOSE_SET_MTIME: u32 = 1 << 1;
pub const WRITE_CLOSE_FSYNC: u32 = 1 << 2;
pub const WRITE_CLOSE_DATASYNC: u32 = 1 << 3;

// Maximum handles in a single `OP_BATCH_RELEASE` frame
pub const BATCH_RELEASE_MAX_HANDLES: usize = 256;

// Maximum items in a single `OP_BATCH_WRITE_CLOSE` frame
pub const BATCH_WRITE_CLOSE_MAX_ITEMS: usize = 64;

// Maximum directories in a single `OP_BATCH_OPENDIR` frame
pub const BATCH_OPENDIR_MAX_DIRS: usize = 32;

// Maximum paths in a single `OP_BATCH_UNLINK` frame
pub const BATCH_UNLINK_MAX_PATHS: usize = 64;

// Maximum items in a single `OP_BATCH_CREATE_WRITE_CLOSE` frame
pub const BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS: usize = 64;

// ============================================================================
// Binary cursor helpers
// ============================================================================

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    #[inline]
    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.remaining() < n {
            return Err(ProtoError::MalformedPayload("unexpected EOF in fs payload"));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    #[inline]
    fn get_u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.read_exact(1)?[0])
    }

    #[inline]
    fn get_u16(&mut self) -> Result<u16, ProtoError> {
        let s = self.read_exact(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    #[inline]
    fn get_u32(&mut self) -> Result<u32, ProtoError> {
        let s = self.read_exact(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    #[inline]
    fn get_i32(&mut self) -> Result<i32, ProtoError> {
        let s = self.read_exact(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    #[inline]
    fn get_u64(&mut self) -> Result<u64, ProtoError> {
        let s = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    #[inline]
    fn get_i64(&mut self) -> Result<i64, ProtoError> {
        let s = self.read_exact(8)?;
        Ok(i64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    #[inline]
    fn get_str16(&mut self) -> Result<String, ProtoError> {
        let len = self.get_u16()? as usize;
        let bytes = self.read_exact(len)?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_owned())
            .map_err(|_| ProtoError::InvalidUtf8)
    }

    #[inline]
    fn get_bytes32(&mut self) -> Result<Vec<u8>, ProtoError> {
        let len = self.get_u32()? as usize;
        let bytes = self.read_exact(len)?;
        Ok(bytes.to_vec())
    }
}

#[inline]
fn put_str16(out: &mut Vec<u8>, s: &str) -> Result<(), ProtoError> {
    let bytes = s.as_bytes();
    let len = u16::try_from(bytes.len())
        .map_err(|_| ProtoError::MalformedPayload("string length exceeds u16::MAX"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

#[inline]
fn put_bytes32(out: &mut Vec<u8>, b: &[u8]) -> Result<(), ProtoError> {
    let len = u32::try_from(b.len())
        .map_err(|_| ProtoError::MalformedPayload("byte slice exceeds u32::MAX"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(b);
    Ok(())
}

// ============================================================================
// Core Addressing & Attribute Types
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathTarget {
    pub vol_id: u32,
    pub rel_path: String,
}

impl PathTarget {
    pub fn new(vol_id: u32, rel_path: impl Into<String>) -> Self {
        Self {
            vol_id,
            rel_path: rel_path.into(),
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(out, &self.rel_path)
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(6 + self.rel_path.len());
        self.encode_into(&mut out)?;
        Ok(out)
    }

    fn decode_from(c: &mut Cursor<'_>) -> Result<Self, ProtoError> {
        let vol_id = c.get_u32()?;
        let rel_path = c.get_str16()?;
        Ok(Self { vol_id, rel_path })
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Self::decode_from(&mut c)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandleTarget {
    pub vol_id: u32,
    pub fh: u64,
}

impl HandleTarget {
    pub const ENCODED_LEN: usize = 12;

    pub const fn new(vol_id: u32, fh: u64) -> Self {
        Self { vol_id, fh }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        out.extend_from_slice(&self.fh.to_le_bytes());
    }

    fn decode_from(c: &mut Cursor<'_>) -> Result<Self, ProtoError> {
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeTarget {
    Path(PathTarget),
    Handle(HandleTarget),
}

impl NodeTarget {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        match self {
            Self::Path(p) => {
                out.push(0);
                p.encode_into(out)?;
            }
            Self::Handle(h) => {
                out.push(1);
                h.encode_into(out);
            }
        }
        Ok(())
    }

    fn decode_from(c: &mut Cursor<'_>) -> Result<Self, ProtoError> {
        match c.get_u8()? {
            0 => Ok(Self::Path(PathTarget::decode_from(c)?)),
            1 => Ok(Self::Handle(HandleTarget::decode_from(c)?)),
            _ => Err(ProtoError::MalformedPayload("invalid NodeTarget tag")),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Regular = 1,
    Directory = 2,
    Symlink = 3,
    BlockDevice = 4,
    CharDevice = 5,
    Fifo = 6,
    Socket = 7,
}

impl FileKind {
    pub const fn from_mode(mode: u32) -> Option<Self> {
        match mode & 0o170000 {
            0o100000 => Some(Self::Regular),
            0o040000 => Some(Self::Directory),
            0o120000 => Some(Self::Symlink),
            0o060000 => Some(Self::BlockDevice),
            0o020000 => Some(Self::CharDevice),
            0o010000 => Some(Self::Fifo),
            0o140000 => Some(Self::Socket),
            _ => None,
        }
    }

    pub const fn to_mode_type(self) -> u32 {
        match self {
            Self::Regular => 0o100000,
            Self::Directory => 0o040000,
            Self::Symlink => 0o120000,
            Self::BlockDevice => 0o060000,
            Self::CharDevice => 0o020000,
            Self::Fifo => 0o010000,
            Self::Socket => 0o140000,
        }
    }

    /// Returns Linux `d_type` constant (`DT_REG`, `DT_DIR`, etc.).
    pub const fn to_dirent_type(self) -> u32 {
        match self {
            Self::Fifo => 1,
            Self::CharDevice => 2,
            Self::Directory => 4,
            Self::BlockDevice => 6,
            Self::Regular => 8,
            Self::Symlink => 10,
            Self::Socket => 12,
        }
    }
}

impl TryFrom<u8> for FileKind {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Regular),
            2 => Ok(Self::Directory),
            3 => Ok(Self::Symlink),
            4 => Ok(Self::BlockDevice),
            5 => Ok(Self::CharDevice),
            6 => Ok(Self::Fifo),
            7 => Ok(Self::Socket),
            other => Err(ProtoError::InvalidFileKind(other)),
        }
    }
}

/// Compact fixed-size (100-byte) POSIX/APFS file attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatAttr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    pub crtime_sec: i64,
    pub crtime_nsec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}

impl StatAttr {
    pub const ENCODED_LEN: usize = 100;

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.reserve(Self::ENCODED_LEN);
        out.extend_from_slice(&self.ino.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.blocks.to_le_bytes());
        out.extend_from_slice(&self.atime_sec.to_le_bytes());
        out.extend_from_slice(&self.atime_nsec.to_le_bytes());
        out.extend_from_slice(&self.mtime_sec.to_le_bytes());
        out.extend_from_slice(&self.mtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.ctime_sec.to_le_bytes());
        out.extend_from_slice(&self.ctime_nsec.to_le_bytes());
        out.extend_from_slice(&self.crtime_sec.to_le_bytes());
        out.extend_from_slice(&self.crtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.nlink.to_le_bytes());
        out.extend_from_slice(&self.uid.to_le_bytes());
        out.extend_from_slice(&self.gid.to_le_bytes());
        out.extend_from_slice(&self.rdev.to_le_bytes());
        out.extend_from_slice(&self.blksize.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
    }

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = Vec::with_capacity(Self::ENCODED_LEN);
        self.encode_into(&mut out);
        out.try_into().expect("StatAttr length is fixed 100 bytes")
    }

    fn decode_from(c: &mut Cursor<'_>) -> Result<Self, ProtoError> {
        if c.remaining() < Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload("StatAttr shorter than 100 bytes"));
        }
        Ok(Self {
            ino: c.get_u64()?,
            size: c.get_u64()?,
            blocks: c.get_u64()?,
            atime_sec: c.get_i64()?,
            atime_nsec: c.get_u32()?,
            mtime_sec: c.get_i64()?,
            mtime_nsec: c.get_u32()?,
            ctime_sec: c.get_i64()?,
            ctime_nsec: c.get_u32()?,
            crtime_sec: c.get_i64()?,
            crtime_nsec: c.get_u32()?,
            mode: c.get_u32()?,
            nlink: c.get_u32()?,
            uid: c.get_u32()?,
            gid: c.get_u32()?,
            rdev: c.get_u32()?,
            blksize: c.get_u32()?,
            flags: c.get_u32()?,
        })
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Self::decode_from(&mut c)
    }
}

/// Compact fixed-size (56-byte) filesystem statistics (`OP_STATFS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatFsInfo {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub frsize: u32,
    pub namelen: u32,
    pub flags: u32,
}

impl StatFsInfo {
    pub const ENCODED_LEN: usize = 56;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..8].copy_from_slice(&self.blocks.to_le_bytes());
        out[8..16].copy_from_slice(&self.bfree.to_le_bytes());
        out[16..24].copy_from_slice(&self.bavail.to_le_bytes());
        out[24..32].copy_from_slice(&self.files.to_le_bytes());
        out[32..40].copy_from_slice(&self.ffree.to_le_bytes());
        out[40..44].copy_from_slice(&self.bsize.to_le_bytes());
        out[44..48].copy_from_slice(&self.frsize.to_le_bytes());
        out[48..52].copy_from_slice(&self.namelen.to_le_bytes());
        out[52..56].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        if c.remaining() < Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload("StatFsInfo shorter than 56 bytes"));
        }
        Ok(Self {
            blocks: c.get_u64()?,
            bfree: c.get_u64()?,
            bavail: c.get_u64()?,
            files: c.get_u64()?,
            ffree: c.get_u64()?,
            bsize: c.get_u32()?,
            frsize: c.get_u32()?,
            namelen: c.get_u32()?,
            flags: c.get_u32()?,
        })
    }
}

// ============================================================================
// Node & Metadata Opcodes (0x20..=0x2C)
// ============================================================================

pub type LookupReq = PathTarget;
pub type LookupResp = StatAttr;
pub type GetattrResp = StatAttr;
pub type SetattrResp = StatAttr;
pub type SymlinkResp = StatAttr;
pub type MknodResp = StatAttr;
pub type MkdirResp = StatAttr;
pub type LinkResp = StatAttr;
pub type StatfsResp = StatFsInfo;
pub type UnlinkReq = PathTarget;
pub type RmdirReq = PathTarget;
pub type ReadlinkReq = PathTarget;
pub type OpendirReq = PathTarget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetattrReq {
    pub target: NodeTarget,
}

impl GetattrReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(16);
        self.target.encode_into(&mut out)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            target: NodeTarget::decode_from(&mut c)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetattrReq {
    pub target: NodeTarget,
    pub valid: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub crtime_sec: i64,
    pub crtime_nsec: u32,
    pub flags: u32,
}

impl SetattrReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(80);
        self.target.encode_into(&mut out)?;
        out.extend_from_slice(&self.valid.to_le_bytes());
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.uid.to_le_bytes());
        out.extend_from_slice(&self.gid.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.atime_sec.to_le_bytes());
        out.extend_from_slice(&self.atime_nsec.to_le_bytes());
        out.extend_from_slice(&self.mtime_sec.to_le_bytes());
        out.extend_from_slice(&self.mtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.crtime_sec.to_le_bytes());
        out.extend_from_slice(&self.crtime_nsec.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        let target = NodeTarget::decode_from(&mut c)?;
        Ok(Self {
            target,
            valid: c.get_u32()?,
            mode: c.get_u32()?,
            uid: c.get_u32()?,
            gid: c.get_u32()?,
            size: c.get_u64()?,
            atime_sec: c.get_i64()?,
            atime_nsec: c.get_u32()?,
            mtime_sec: c.get_i64()?,
            mtime_nsec: c.get_u32()?,
            crtime_sec: c.get_i64()?,
            crtime_nsec: c.get_u32()?,
            flags: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadlinkResp {
    pub target: String,
}

impl ReadlinkResp {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(2 + self.target.len());
        put_str16(&mut out, &self.target)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            target: c.get_str16()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymlinkReq {
    pub vol_id: u32,
    pub link_path: String,
    pub target: String,
}

impl SymlinkReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(8 + self.link_path.len() + self.target.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.link_path)?;
        put_str16(&mut out, &self.target)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            link_path: c.get_str16()?,
            target: c.get_str16()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MknodReq {
    pub vol_id: u32,
    pub rel_path: String,
    pub mode: u32,
    pub rdev: u32,
    pub umask: u32,
}

impl MknodReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(18 + self.rel_path.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.rdev.to_le_bytes());
        out.extend_from_slice(&self.umask.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            mode: c.get_u32()?,
            rdev: c.get_u32()?,
            umask: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkdirReq {
    pub vol_id: u32,
    pub rel_path: String,
    pub mode: u32,
    pub umask: u32,
}

impl MkdirReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(14 + self.rel_path.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.umask.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            mode: c.get_u32()?,
            umask: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameReq {
    pub vol_id: u32,
    pub old_path: String,
    pub new_path: String,
    /// Normalized protocol flags (`PROTO_RENAME_NOREPLACE`, `PROTO_RENAME_EXCHANGE`).
    pub flags: u32,
}

impl RenameReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(12 + self.old_path.len() + self.new_path.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.old_path)?;
        put_str16(&mut out, &self.new_path)?;
        out.extend_from_slice(&self.flags.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            old_path: c.get_str16()?,
            new_path: c.get_str16()?,
            flags: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkReq {
    pub vol_id: u32,
    pub existing_path: String,
    pub new_path: String,
}

impl LinkReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(8 + self.existing_path.len() + self.new_path.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.existing_path)?;
        put_str16(&mut out, &self.new_path)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            existing_path: c.get_str16()?,
            new_path: c.get_str16()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatfsReq {
    pub vol_id: u32,
}

impl StatfsReq {
    pub const ENCODED_LEN: usize = 4;

    pub fn encode(&self) -> [u8; 4] {
        self.vol_id.to_le_bytes()
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchUnlinkReq {
    pub vol_id: u32,
    pub rel_paths: Vec<String>,
}

impl BatchUnlinkReq {
    pub const MAX_PATHS: usize = BATCH_UNLINK_MAX_PATHS;

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.rel_paths.len() > Self::MAX_PATHS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_UNLINK path count exceeds 64",
            ));
        }
        let mut total: usize = 6;
        for path in &self.rel_paths {
            let entry_len = 2usize
                .checked_add(path.len())
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            total = total
                .checked_add(entry_len)
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            if total > MAX_PAYLOAD_LEN as usize {
                return Err(ProtoError::PayloadTooLarge(
                    u32::try_from(total).unwrap_or(u32::MAX),
                ));
            }
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        out.extend_from_slice(&(self.rel_paths.len() as u16).to_le_bytes());
        for path in &self.rel_paths {
            put_str16(&mut out, path)?;
        }
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(src.len()).unwrap_or(u32::MAX),
            ));
        }
        let mut c = Cursor::new(src);
        let vol_id = c.get_u32()?;
        let count = c.get_u16()? as usize;
        if count > Self::MAX_PATHS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_UNLINK path count exceeds 64",
            ));
        }
        if c.remaining() < count * 2 {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_UNLINK payload shorter than path count",
            ));
        }
        let mut rel_paths = Vec::with_capacity(count);
        for _ in 0..count {
            rel_paths.push(c.get_str16()?);
        }
        Ok(Self { vol_id, rel_paths })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchUnlinkResp {
    pub unlinked: u16,
    pub first_errno: i32,
}

impl BatchUnlinkResp {
    pub const ENCODED_LEN: usize = 6;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..2].copy_from_slice(&self.unlinked.to_le_bytes());
        out[2..6].copy_from_slice(&self.first_errno.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload(
                "BatchUnlinkResp shorter than 6 bytes",
            ));
        }
        let mut c = Cursor::new(src);
        Ok(Self {
            unlinked: c.get_u16()?,
            first_errno: c.get_i32()?,
        })
    }
}

// ============================================================================
// File I/O Opcodes (0x30..=0x3B)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenReq {
    pub vol_id: u32,
    pub rel_path: String,
    /// Normalized protocol open flags (`PROTO_O_*`).
    pub flags: u32,
    pub mode: u32,
}

impl OpenReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(14 + self.rel_path.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.mode.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            flags: c.get_u32()?,
            mode: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenResp {
    pub fh: u64,
    pub open_flags: u32,
    pub attr: StatAttr,
}

impl OpenResp {
    pub const ENCODED_LEN: usize = 12 + StatAttr::ENCODED_LEN;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = Vec::with_capacity(Self::ENCODED_LEN);
        out.extend_from_slice(&self.fh.to_le_bytes());
        out.extend_from_slice(&self.open_flags.to_le_bytes());
        self.attr.encode_into(&mut out);
        out.try_into().expect("OpenResp length is fixed 112 bytes")
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            fh: c.get_u64()?,
            open_flags: c.get_u32()?,
            attr: StatAttr::decode_from(&mut c)?,
        })
    }
}

/// Fixed 20-byte `OP_READ` request. Response payload is the raw read byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadReq {
    pub vol_id: u32,
    pub fh: u64,
    pub offset: u64,
    pub size: u32,
}

impl ReadReq {
    pub const ENCODED_LEN: usize = 24;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12..20].copy_from_slice(&self.offset.to_le_bytes());
        out[20..24].copy_from_slice(&self.size.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            offset: c.get_u64()?,
            size: c.get_u32()?,
        })
    }
}

/// Fixed 24-byte prefix inside `OP_WRITE` payload, immediately followed by raw write bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteHeader {
    pub vol_id: u32,
    pub fh: u64,
    pub offset: u64,
    pub write_flags: u32,
}

impl WriteHeader {
    pub const ENCODED_LEN: usize = 24;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12..20].copy_from_slice(&self.offset.to_le_bytes());
        out[20..24].copy_from_slice(&self.write_flags.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload(
                "OP_WRITE header shorter than 24 bytes",
            ));
        }
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            offset: c.get_u64()?,
            write_flags: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteResp {
    pub written: u32,
}

impl WriteResp {
    pub const ENCODED_LEN: usize = 4;

    pub fn encode(&self) -> [u8; 4] {
        self.written.to_le_bytes()
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            written: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlushReq {
    pub vol_id: u32,
    pub fh: u64,
    pub lock_owner: u64,
}

impl FlushReq {
    pub const ENCODED_LEN: usize = 20;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12..20].copy_from_slice(&self.lock_owner.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            lock_owner: c.get_u64()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseReq {
    pub vol_id: u32,
    pub fh: u64,
    pub flags: u32,
}

impl ReleaseReq {
    pub const ENCODED_LEN: usize = 16;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            flags: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsyncReq {
    pub vol_id: u32,
    pub fh: u64,
    pub datasync: bool,
}

impl FsyncReq {
    pub const ENCODED_LEN: usize = 13;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12] = u8::from(self.datasync);
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            datasync: c.get_u8()? != 0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FallocateReq {
    pub vol_id: u32,
    pub fh: u64,
    pub mode: u32,
    pub offset: u64,
    pub len: u64,
}

impl FallocateReq {
    pub const ENCODED_LEN: usize = 32;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12..16].copy_from_slice(&self.mode.to_le_bytes());
        out[16..24].copy_from_slice(&self.offset.to_le_bytes());
        out[24..32].copy_from_slice(&self.len.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            mode: c.get_u32()?,
            offset: c.get_u64()?,
            len: c.get_u64()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyFileRangeReq {
    pub src_vol_id: u32,
    pub src_fh: u64,
    pub src_off: u64,
    pub dst_vol_id: u32,
    pub dst_fh: u64,
    pub dst_off: u64,
    pub len: u64,
    pub flags: u64,
    pub src_rel_path: String,
    pub dst_rel_path: String,
}

impl CopyFileRangeReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out =
            Vec::with_capacity(60 + self.src_rel_path.len() + self.dst_rel_path.len());
        out.extend_from_slice(&self.src_vol_id.to_le_bytes());
        out.extend_from_slice(&self.src_fh.to_le_bytes());
        out.extend_from_slice(&self.src_off.to_le_bytes());
        out.extend_from_slice(&self.dst_vol_id.to_le_bytes());
        out.extend_from_slice(&self.dst_fh.to_le_bytes());
        out.extend_from_slice(&self.dst_off.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        put_str16(&mut out, &self.src_rel_path)?;
        put_str16(&mut out, &self.dst_rel_path)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            src_vol_id: c.get_u32()?,
            src_fh: c.get_u64()?,
            src_off: c.get_u64()?,
            dst_vol_id: c.get_u32()?,
            dst_fh: c.get_u64()?,
            dst_off: c.get_u64()?,
            len: c.get_u64()?,
            flags: c.get_u64()?,
            src_rel_path: c.get_str16()?,
            dst_rel_path: c.get_str16()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyFileRangeResp {
    pub copied: u64,
    pub cloned: bool,
    pub dst_attr: StatAttr,
}

impl CopyFileRangeResp {
    pub const ENCODED_LEN: usize = 8 + 1 + StatAttr::ENCODED_LEN;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = Vec::with_capacity(Self::ENCODED_LEN);
        out.extend_from_slice(&self.copied.to_le_bytes());
        out.push(u8::from(self.cloned));
        self.dst_attr.encode_into(&mut out);
        out.try_into()
            .expect("CopyFileRangeResp length is fixed 109 bytes")
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            copied: c.get_u64()?,
            cloned: c.get_u8()? != 0,
            dst_attr: StatAttr::decode_from(&mut c)?,
        })
    }
}

/// Fixed 36-byte prefix inside `OP_WRITE_CLOSE` payload, immediately followed by raw write bytes
/// (`&payload[WriteCloseHeader::ENCODED_LEN..]`) when `WRITE_CLOSE_HAS_DATA` is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCloseHeader {
    pub vol_id: u32,
    pub fh: u64,
    pub offset: u64,
    pub flags: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
}

impl WriteCloseHeader {
    pub const ENCODED_LEN: usize = 36;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.fh.to_le_bytes());
        out[12..20].copy_from_slice(&self.offset.to_le_bytes());
        out[20..24].copy_from_slice(&self.flags.to_le_bytes());
        out[24..32].copy_from_slice(&self.mtime_sec.to_le_bytes());
        out[32..36].copy_from_slice(&self.mtime_nsec.to_le_bytes());
        out
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.encode());
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload(
                "OP_WRITE_CLOSE header shorter than 36 bytes",
            ));
        }
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            fh: c.get_u64()?,
            offset: c.get_u64()?,
            flags: c.get_u32()?,
            mtime_sec: c.get_i64()?,
            mtime_nsec: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCloseResp {
    pub written: u32,
}

impl WriteCloseResp {
    pub const ENCODED_LEN: usize = 4;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        self.written.to_le_bytes()
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            written: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchReleaseReq {
    pub handles: Vec<HandleTarget>,
}

impl BatchReleaseReq {
    pub const MAX_HANDLES: usize = BATCH_RELEASE_MAX_HANDLES;

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.handles.len() > Self::MAX_HANDLES {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_RELEASE handle count exceeds 256",
            ));
        }
        let count = self.handles.len() as u16;
        let mut out = Vec::with_capacity(2 + self.handles.len() * HandleTarget::ENCODED_LEN);
        out.extend_from_slice(&count.to_le_bytes());
        for handle in &self.handles {
            handle.encode_into(&mut out);
        }
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        let count = c.get_u16()? as usize;
        if count > Self::MAX_HANDLES {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_RELEASE handle count exceeds 256",
            ));
        }
        let needed = count * HandleTarget::ENCODED_LEN;
        if c.remaining() < needed {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_RELEASE payload shorter than handle count",
            ));
        }
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            handles.push(HandleTarget::decode_from(&mut c)?);
        }
        Ok(Self { handles })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchReleaseResp {
    pub closed: u16,
    pub first_errno: i32,
}

impl BatchReleaseResp {
    pub const ENCODED_LEN: usize = 6;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..2].copy_from_slice(&self.closed.to_le_bytes());
        out[2..6].copy_from_slice(&self.first_errno.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() < Self::ENCODED_LEN {
            return Err(ProtoError::MalformedPayload(
                "BatchReleaseResp shorter than 6 bytes",
            ));
        }
        let mut c = Cursor::new(src);
        Ok(Self {
            closed: c.get_u16()?,
            first_errno: c.get_i32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchWriteCloseItem {
    pub header: WriteCloseHeader,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchWriteCloseReq {
    pub items: Vec<BatchWriteCloseItem>,
}

impl BatchWriteCloseReq {
    pub const MAX_ITEMS: usize = BATCH_WRITE_CLOSE_MAX_ITEMS;

    fn encode_iter<'a, I>(count: usize, items: I) -> Result<Vec<u8>, ProtoError>
    where
        I: Iterator<Item = (&'a WriteCloseHeader, &'a [u8])> + Clone,
    {
        if count > Self::MAX_ITEMS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_WRITE_CLOSE item count exceeds 64",
            ));
        }
        let mut total: usize = 2;
        for (_, data) in items.clone() {
            let item_len = (WriteCloseHeader::ENCODED_LEN + 4)
                .checked_add(data.len())
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            total = total
                .checked_add(item_len)
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            if total > MAX_PAYLOAD_LEN as usize {
                return Err(ProtoError::PayloadTooLarge(
                    u32::try_from(total).unwrap_or(u32::MAX),
                ));
            }
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(count as u16).to_le_bytes());
        for (header, data) in items {
            header.encode_into(&mut out);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
        }
        Ok(out)
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Self::encode_iter(
            self.items.len(),
            self.items.iter().map(|it| (&it.header, it.data.as_slice())),
        )
    }

    pub fn encode_slices(items: &[(WriteCloseHeader, &[u8])]) -> Result<Vec<u8>, ProtoError> {
        Self::encode_iter(items.len(), items.iter().map(|(h, d)| (h, *d)))
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(src.len()).unwrap_or(u32::MAX),
            ));
        }
        let mut c = Cursor::new(src);
        let count = c.get_u16()? as usize;
        if count > Self::MAX_ITEMS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_WRITE_CLOSE item count exceeds 64",
            ));
        }
        let min_needed = count * (WriteCloseHeader::ENCODED_LEN + 4);
        if c.remaining() < min_needed {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_WRITE_CLOSE payload shorter than item count",
            ));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let hdr_bytes = c.read_exact(WriteCloseHeader::ENCODED_LEN)?;
            let header = WriteCloseHeader::decode(hdr_bytes)?;
            let data = c.get_bytes32()?;
            items.push(BatchWriteCloseItem { header, data });
        }
        Ok(Self { items })
    }
}

pub type BatchWriteCloseResp = BatchReleaseResp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCreateWriteCloseItem {
    pub rel_path: String,
    pub mode: u32,
    pub flags: u32,
    pub write_close_flags: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchCreateWriteCloseSlice<'a> {
    pub rel_path: &'a str,
    pub mode: u32,
    pub flags: u32,
    pub write_close_flags: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub data: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchCreateWriteCloseReq {
    pub vol_id: u32,
    pub items: Vec<BatchCreateWriteCloseItem>,
}

impl BatchCreateWriteCloseReq {
    pub const MAX_ITEMS: usize = BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS;
    // str16 len(2) + mode(4) + flags(4) + write_close_flags(4) + mtime_sec(8) + mtime_nsec(4) + data_len(4)
    const ITEM_FIXED_OVERHEAD: usize = 30;

    fn encode_iter<'a, I>(vol_id: u32, count: usize, items: I) -> Result<Vec<u8>, ProtoError>
    where
        I: Iterator<Item = BatchCreateWriteCloseSlice<'a>> + Clone,
    {
        if count > Self::MAX_ITEMS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_CREATE_WRITE_CLOSE item count exceeds 64",
            ));
        }
        let mut total: usize = 6;
        for item in items.clone() {
            if item.rel_path.len() > u16::MAX as usize {
                return Err(ProtoError::MalformedPayload(
                    "string length exceeds u16::MAX",
                ));
            }
            let item_len = Self::ITEM_FIXED_OVERHEAD
                .checked_add(item.rel_path.len())
                .and_then(|n| n.checked_add(item.data.len()))
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            total = total
                .checked_add(item_len)
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            if total > MAX_PAYLOAD_LEN as usize {
                return Err(ProtoError::PayloadTooLarge(
                    u32::try_from(total).unwrap_or(u32::MAX),
                ));
            }
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&vol_id.to_le_bytes());
        out.extend_from_slice(&(count as u16).to_le_bytes());
        for item in items {
            put_str16(&mut out, item.rel_path)?;
            out.extend_from_slice(&item.mode.to_le_bytes());
            out.extend_from_slice(&item.flags.to_le_bytes());
            out.extend_from_slice(&item.write_close_flags.to_le_bytes());
            out.extend_from_slice(&item.mtime_sec.to_le_bytes());
            out.extend_from_slice(&item.mtime_nsec.to_le_bytes());
            put_bytes32(&mut out, item.data)?;
        }
        Ok(out)
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Self::encode_iter(
            self.vol_id,
            self.items.len(),
            self.items.iter().map(|it| BatchCreateWriteCloseSlice {
                rel_path: &it.rel_path,
                mode: it.mode,
                flags: it.flags,
                write_close_flags: it.write_close_flags,
                mtime_sec: it.mtime_sec,
                mtime_nsec: it.mtime_nsec,
                data: &it.data,
            }),
        )
    }

    pub fn encode_slices(
        vol_id: u32,
        items: &[BatchCreateWriteCloseSlice<'_>],
    ) -> Result<Vec<u8>, ProtoError> {
        Self::encode_iter(vol_id, items.len(), items.iter().copied())
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(src.len()).unwrap_or(u32::MAX),
            ));
        }
        let mut c = Cursor::new(src);
        let vol_id = c.get_u32()?;
        let count = c.get_u16()? as usize;
        if count > Self::MAX_ITEMS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_CREATE_WRITE_CLOSE item count exceeds 64",
            ));
        }
        if c.remaining() < count * Self::ITEM_FIXED_OVERHEAD {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_CREATE_WRITE_CLOSE payload shorter than item count",
            ));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let rel_path = c.get_str16()?;
            let mode = c.get_u32()?;
            let flags = c.get_u32()?;
            let write_close_flags = c.get_u32()?;
            let mtime_sec = c.get_i64()?;
            let mtime_nsec = c.get_u32()?;
            let data = c.get_bytes32()?;
            items.push(BatchCreateWriteCloseItem {
                rel_path,
                mode,
                flags,
                write_close_flags,
                mtime_sec,
                mtime_nsec,
                data,
            });
        }
        Ok(Self { vol_id, items })
    }
}

/// Per-item result inside `BatchCreateWriteCloseResp`.
///
/// Wire format:
/// - `errno: i32` (LE; `0` on success, positive Linux errno on error)
/// - When `errno == 0`, followed immediately by `StatAttr` (`StatAttr::ENCODED_LEN` bytes).
/// - When `errno != 0`, 0 extra bytes (`attr = None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchCreateWriteCloseResult {
    pub errno: i32,
    pub attr: Option<StatAttr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchCreateWriteCloseResp {
    pub results: Vec<BatchCreateWriteCloseResult>,
}

impl BatchCreateWriteCloseResp {
    pub const MAX_ITEMS: usize = BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS;

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.results.len() > Self::MAX_ITEMS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_CREATE_WRITE_CLOSE response item count exceeds 64",
            ));
        }
        let mut total: usize = 2;
        for res in &self.results {
            if res.errno == 0 {
                if res.attr.is_none() {
                    return Err(ProtoError::MalformedPayload(
                        "OP_BATCH_CREATE_WRITE_CLOSE success result missing StatAttr",
                    ));
                }
                total += 4 + StatAttr::ENCODED_LEN;
            } else {
                total += 4;
            }
        }
        if total > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(total).unwrap_or(u32::MAX),
            ));
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(self.results.len() as u16).to_le_bytes());
        for res in &self.results {
            out.extend_from_slice(&res.errno.to_le_bytes());
            if res.errno == 0 {
                if let Some(attr) = &res.attr {
                    attr.encode_into(&mut out);
                }
            }
        }
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(src.len()).unwrap_or(u32::MAX),
            ));
        }
        let mut c = Cursor::new(src);
        let count = c.get_u16()? as usize;
        if count > Self::MAX_ITEMS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_CREATE_WRITE_CLOSE response item count exceeds 64",
            ));
        }
        if c.remaining() < count * 4 {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_CREATE_WRITE_CLOSE response payload shorter than item count",
            ));
        }
        let mut results = Vec::with_capacity(count);
        for _ in 0..count {
            let errno = c.get_i32()?;
            let attr = if errno == 0 {
                Some(StatAttr::decode_from(&mut c)?)
            } else {
                None
            };
            results.push(BatchCreateWriteCloseResult { errno, attr });
        }
        Ok(Self { results })
    }
}

// ============================================================================
// Directory Opcodes (0x40..=0x43)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpendirResp {
    pub dh: u64,
}

impl OpendirResp {
    pub const ENCODED_LEN: usize = 8;

    pub fn encode(&self) -> [u8; 8] {
        self.dh.to_le_bytes()
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self { dh: c.get_u64()? })
    }

    pub fn encode_with_initial(dh: u64, initial: &ReaddirPlusResp) -> Result<Vec<u8>, ProtoError> {
        let initial_bytes = initial.encode()?;
        let mut out = Vec::with_capacity(Self::ENCODED_LEN + initial_bytes.len());
        out.extend_from_slice(&dh.to_le_bytes());
        out.extend_from_slice(&initial_bytes);
        Ok(out)
    }

    pub fn decode_ext(src: &[u8]) -> Result<(u64, Option<ReaddirPlusResp>), ProtoError> {
        let dh = Self::decode(src)?.dh;
        if src.len() == Self::ENCODED_LEN {
            Ok((dh, None))
        } else {
            let initial = ReaddirPlusResp::decode(&src[Self::ENCODED_LEN..])?;
            Ok((dh, Some(initial)))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaddirPlusReq {
    pub vol_id: u32,
    pub dh: u64,
    pub offset: u64,
    pub max_bytes: u32,
}

impl ReaddirPlusReq {
    pub const ENCODED_LEN: usize = 24;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.dh.to_le_bytes());
        out[12..20].copy_from_slice(&self.offset.to_le_bytes());
        out[20..24].copy_from_slice(&self.max_bytes.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            dh: c.get_u64()?,
            offset: c.get_u64()?,
            max_bytes: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryPlus {
    pub ino: u64,
    pub off: u64,
    pub kind: FileKind,
    pub name: String,
    pub attr: StatAttr,
}

impl DirEntryPlus {
    pub const FIXED_OVERHEAD: usize = 8 + 8 + 1 + 2 + StatAttr::ENCODED_LEN; // 119 bytes

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::FIXED_OVERHEAD + self.name.len()
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        out.extend_from_slice(&self.ino.to_le_bytes());
        out.extend_from_slice(&self.off.to_le_bytes());
        out.push(self.kind as u8);
        put_str16(out, &self.name)?;
        self.attr.encode_into(out);
        Ok(())
    }

    fn decode_from(c: &mut Cursor<'_>) -> Result<Self, ProtoError> {
        let ino = c.get_u64()?;
        let off = c.get_u64()?;
        let kind = FileKind::try_from(c.get_u8()?)?;
        let name = c.get_str16()?;
        let attr = StatAttr::decode_from(c)?;
        Ok(Self {
            ino,
            off,
            kind,
            name,
            attr,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReaddirPlusResp {
    pub entries: Vec<DirEntryPlus>,
    pub eof: bool,
}

impl ReaddirPlusResp {
    pub const HEADER_OVERHEAD: usize = 5; // eof(1) + count(4)

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let estimated = Self::HEADER_OVERHEAD
            + self.entries.iter().map(|e| e.encoded_len()).sum::<usize>();
        let mut out = Vec::with_capacity(estimated);
        out.push(u8::from(self.eof));
        let count = u32::try_from(self.entries.len())
            .map_err(|_| ProtoError::MalformedPayload("readdirplus entry count exceeds u32::MAX"))?;
        out.extend_from_slice(&count.to_le_bytes());
        for entry in &self.entries {
            entry.encode_into(&mut out)?;
        }
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        let eof = c.get_u8()? != 0;
        let count = c.get_u32()? as usize;
        // Guard against bogus pre-allocation from malformed input
        if count > c.remaining() / DirEntryPlus::FIXED_OVERHEAD {
            return Err(ProtoError::MalformedPayload(
                "readdirplus count exceeds remaining payload",
            ));
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(DirEntryPlus::decode_from(&mut c)?);
        }
        Ok(Self { entries, eof })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleasedirReq {
    pub vol_id: u32,
    pub dh: u64,
}

impl ReleasedirReq {
    pub const ENCODED_LEN: usize = 12;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0..4].copy_from_slice(&self.vol_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.dh.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            dh: c.get_u64()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchOpendirReq {
    pub vol_id: u32,
    pub max_entry_bytes_per_dir: u32,
    pub rel_paths: Vec<String>,
}

impl BatchOpendirReq {
    pub const MAX_DIRS: usize = BATCH_OPENDIR_MAX_DIRS;

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.rel_paths.len() > Self::MAX_DIRS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_OPENDIR dir count exceeds 32",
            ));
        }
        let mut total: usize = 10;
        for path in &self.rel_paths {
            let entry_len = 2usize
                .checked_add(path.len())
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            total = total
                .checked_add(entry_len)
                .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
            if total > MAX_PAYLOAD_LEN as usize {
                return Err(ProtoError::PayloadTooLarge(
                    u32::try_from(total).unwrap_or(u32::MAX),
                ));
            }
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        out.extend_from_slice(&self.max_entry_bytes_per_dir.to_le_bytes());
        out.extend_from_slice(&(self.rel_paths.len() as u16).to_le_bytes());
        for path in &self.rel_paths {
            put_str16(&mut out, path)?;
        }
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(src.len()).unwrap_or(u32::MAX),
            ));
        }
        let mut c = Cursor::new(src);
        let vol_id = c.get_u32()?;
        let max_entry_bytes_per_dir = c.get_u32()?;
        let count = c.get_u16()? as usize;
        if count > Self::MAX_DIRS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_OPENDIR dir count exceeds 32",
            ));
        }
        if c.remaining() < count * 2 {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_OPENDIR payload shorter than dir count",
            ));
        }
        let mut rel_paths = Vec::with_capacity(count);
        for _ in 0..count {
            rel_paths.push(c.get_str16()?);
        }
        Ok(Self {
            vol_id,
            max_entry_bytes_per_dir,
            rel_paths,
        })
    }
}

/// Per-directory result entry inside `BatchOpendirResp`.
///
/// Semantics:
/// - `errno == 0` on success, positive Linux errno (`darwin_to_linux_errno`) on per-dir failure.
/// - When `errno != 0`, `dh = 0` and `listing` is empty.
/// - When `errno == 0`, `dh` carries `STATELESS_EOF_DH_FLAG` whenever `listing.eof == true`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchOpendirItem {
    pub rel_path: String,
    pub errno: i32,
    pub dh: u64,
    pub listing: ReaddirPlusResp,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchOpendirResp {
    pub dirs: Vec<BatchOpendirItem>,
}

impl BatchOpendirResp {
    pub const MAX_DIRS: usize = BATCH_OPENDIR_MAX_DIRS;

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.dirs.len() > Self::MAX_DIRS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_OPENDIR response dir count exceeds 32",
            ));
        }
        let mut out = Vec::with_capacity(2 + self.dirs.len() * 32);
        out.extend_from_slice(&(self.dirs.len() as u16).to_le_bytes());
        for item in &self.dirs {
            put_str16(&mut out, &item.rel_path)?;
            out.extend_from_slice(&item.errno.to_le_bytes());
            let dh = if item.errno != 0 { 0 } else { item.dh };
            out.extend_from_slice(&dh.to_le_bytes());
            if item.errno != 0 {
                let new_total = out
                    .len()
                    .checked_add(4)
                    .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
                if new_total > MAX_PAYLOAD_LEN as usize {
                    return Err(ProtoError::PayloadTooLarge(
                        u32::try_from(new_total).unwrap_or(u32::MAX),
                    ));
                }
                out.extend_from_slice(&0u32.to_le_bytes());
            } else {
                let listing_bytes = item.listing.encode()?;
                let listing_len = u32::try_from(listing_bytes.len())
                    .map_err(|_| ProtoError::PayloadTooLarge(u32::MAX))?;
                let new_total = out
                    .len()
                    .checked_add(4)
                    .and_then(|n| n.checked_add(listing_bytes.len()))
                    .ok_or(ProtoError::PayloadTooLarge(u32::MAX))?;
                if new_total > MAX_PAYLOAD_LEN as usize {
                    return Err(ProtoError::PayloadTooLarge(
                        u32::try_from(new_total).unwrap_or(u32::MAX),
                    ));
                }
                out.extend_from_slice(&listing_len.to_le_bytes());
                out.extend_from_slice(&listing_bytes);
            }
        }
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        if src.len() > MAX_PAYLOAD_LEN as usize {
            return Err(ProtoError::PayloadTooLarge(
                u32::try_from(src.len()).unwrap_or(u32::MAX),
            ));
        }
        let mut c = Cursor::new(src);
        let count = c.get_u16()? as usize;
        if count > Self::MAX_DIRS {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_OPENDIR response dir count exceeds 32",
            ));
        }
        // Minimum per item: str16 len(2) + errno(4) + dh(8) + listing_len(4) = 18 bytes
        if c.remaining() < count * 18 {
            return Err(ProtoError::MalformedPayload(
                "OP_BATCH_OPENDIR response payload shorter than dir count",
            ));
        }
        let mut dirs = Vec::with_capacity(count);
        for _ in 0..count {
            let rel_path = c.get_str16()?;
            let errno = c.get_i32()?;
            let dh = c.get_u64()?;
            let listing_len = c.get_u32()? as usize;
            let listing_bytes = c.read_exact(listing_len)?;
            let listing = if errno != 0 {
                if listing_len != 0 {
                    return Err(ProtoError::MalformedPayload(
                        "OP_BATCH_OPENDIR error item must have zero listing_len",
                    ));
                }
                ReaddirPlusResp::default()
            } else {
                ReaddirPlusResp::decode(listing_bytes)?
            };
            dirs.push(BatchOpendirItem {
                rel_path,
                errno,
                dh,
                listing,
            });
        }
        Ok(Self { dirs })
    }
}

// ============================================================================
// Extended Attribute (xattr) Opcodes (0x48..=0x4B)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetxattrReq {
    pub vol_id: u32,
    pub rel_path: String,
    pub name: String,
    pub max_size: u32,
}

impl GetxattrReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(12 + self.rel_path.len() + self.name.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        put_str16(&mut out, &self.name)?;
        out.extend_from_slice(&self.max_size.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            name: c.get_str16()?,
            max_size: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListxattrReq {
    pub vol_id: u32,
    pub rel_path: String,
    pub max_size: u32,
}

impl ListxattrReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(10 + self.rel_path.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        out.extend_from_slice(&self.max_size.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            max_size: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct XattrDataResp {
    pub total_size: u32,
    pub data: Vec<u8>,
}

impl XattrDataResp {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(8 + self.data.len());
        out.extend_from_slice(&self.total_size.to_le_bytes());
        put_bytes32(&mut out, &self.data)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        let total_size = c.get_u32()?;
        let data = c.get_bytes32()?;
        Ok(Self { total_size, data })
    }
}

pub type GetxattrResp = XattrDataResp;
pub type ListxattrResp = XattrDataResp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetxattrReq {
    pub vol_id: u32,
    pub rel_path: String,
    pub name: String,
    pub value: Vec<u8>,
    /// Normalized protocol flags (`PROTO_XATTR_CREATE`, `PROTO_XATTR_REPLACE`).
    pub flags: u32,
}

impl SetxattrReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(16 + self.rel_path.len() + self.name.len() + self.value.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        put_str16(&mut out, &self.name)?;
        put_bytes32(&mut out, &self.value)?;
        out.extend_from_slice(&self.flags.to_le_bytes());
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            name: c.get_str16()?,
            value: c.get_bytes32()?,
            flags: c.get_u32()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovexattrReq {
    pub vol_id: u32,
    pub rel_path: String,
    pub name: String,
}

impl RemovexattrReq {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(8 + self.rel_path.len() + self.name.len());
        out.extend_from_slice(&self.vol_id.to_le_bytes());
        put_str16(&mut out, &self.rel_path)?;
        put_str16(&mut out, &self.name)?;
        Ok(out)
    }

    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let mut c = Cursor::new(src);
        Ok(Self {
            vol_id: c.get_u32()?,
            rel_path: c.get_str16()?,
            name: c.get_str16()?,
        })
    }
}

// ============================================================================
// Cross-OS Darwin <-> Linux Translators (errno & flags)
// ============================================================================

/// Translates a macOS (Darwin/XNU) positive `errno` to the equivalent Linux x86_64 `errno`.
#[inline]
pub const fn darwin_to_linux_errno(darwin_err: i32) -> i32 {
    match darwin_err {
        0 => 0,
        // 1..=10 match on Darwin & Linux
        1..=10 => darwin_err,
        // Darwin EDEADLK (11) -> Linux EDEADLK (35)
        11 => 35,
        // 12..=34 match on Darwin & Linux
        12..=34 => darwin_err,
        // Darwin EAGAIN / EWOULDBLOCK (35) -> Linux EAGAIN (11)
        35 => 11,
        // Socket / network errnos
        36 => 115, // EINPROGRESS
        37 => 114, // EALREADY
        38 => 88,  // ENOTSOCK
        39 => 89,  // EDESTADDRREQ
        40 => 90,  // EMSGSIZE
        41 => 91,  // EPROTOTYPE
        42 => 92,  // ENOPROTOOPT
        43 => 93,  // EPROTONOSUPPORT
        44 => 94,  // ESOCKTNOSUPPORT
        // Darwin ENOTSUP / POSIX EOPNOTSUPP (45) -> Linux EOPNOTSUPP (95)
        45 => 95,
        46 => 96,  // EPFNOSUPPORT
        47 => 97,  // EAFNOSUPPORT
        48 => 98,  // EADDRINUSE
        49 => 99,  // EADDRNOTAVAIL
        50 => 100, // ENETDOWN
        51 => 101, // ENETUNREACH
        52 => 102, // ENETRESET
        53 => 103, // ECONNABORTED
        54 => 104, // ECONNRESET
        55 => 105, // ENOBUFS
        56 => 106, // EISCONN
        57 => 107, // ENOTCONN
        58 => 108, // ESHUTDOWN
        59 => 109, // ETOOMANYREFS
        60 => 110, // ETIMEDOUT
        61 => 111, // ECONNREFUSED
        62 => 40,  // ELOOP
        63 => 36,  // ENAMETOOLONG
        64 => 112, // EHOSTDOWN
        65 => 113, // EHOSTUNREACH
        66 => 39,  // ENOTEMPTY
        67 => 11,  // EPROCLIM -> EAGAIN
        68 => 87,  // EUSERS
        69 => 122, // EDQUOT
        70 => 116, // ESTALE
        71 => 66,  // EREMOTE
        72..=76 => 95, // EBADRPC/ERPCMISMATCH/EPROGUNAVAIL/EPROGMISMATCH/EPROCUNAVAIL -> EOPNOTSUPP
        77 => 37,  // ENOLCK
        78 => 38,  // ENOSYS
        79 => 22,  // EFTYPE -> EINVAL
        80 => 1,   // EAUTH -> EPERM
        81 => 1,   // ENEEDAUTH -> EPERM
        82 => 5,   // EPWROFF -> EIO
        83 => 5,   // EDEVERR -> EIO
        84 => 75,  // EOVERFLOW
        85..=88 => 5, // EBADEXEC/EBADARCH/ESHLIBVERS/EBADMACHO -> EIO
        89 => 125, // ECANCELED
        90 => 43,  // EIDRM
        91 => 42,  // ENOMSG
        92 => 84,  // EILSEQ
        93 => 61,  // ENOATTR -> Linux ENODATA (61)
        94 => 74,  // EBADMSG
        95 => 72,  // EMULTIHOP
        96 => 61,  // ENODATA
        97 => 67,  // ENOLINK
        98 => 63,  // ENOSR
        99 => 60,  // ENOSTR
        100 => 71, // EPROTO
        101 => 62, // ETIME
        102 => 95, // Darwin BSD EOPNOTSUPP (102) -> Linux EOPNOTSUPP (95)
        103 => 95, // ENOPOLICY -> EOPNOTSUPP
        104 => 131, // ENOTRECOVERABLE
        105 => 130, // EOWNERDEAD
        106 => 11, // EQFULL -> EAGAIN
        _ => 5,    // Fallback EIO
    }
}

// Linux x86_64 open(2) bit constants
const LINUX_O_ACCMODE: i32 = 0o3;
const LINUX_O_WRONLY: i32 = 0o1;
const LINUX_O_RDWR: i32 = 0o2;
const LINUX_O_CREAT: i32 = 0o100;
const LINUX_O_EXCL: i32 = 0o200;
const LINUX_O_TRUNC: i32 = 0o1000;
const LINUX_O_APPEND: i32 = 0o2000;
const LINUX_O_NONBLOCK: i32 = 0o4000;
const LINUX_O_DSYNC: i32 = 0o10000;
const LINUX_O_DIRECT: i32 = 0o40000;
const LINUX_O_DIRECTORY: i32 = 0o200000;
const LINUX_O_NOFOLLOW: i32 = 0o400000;
const LINUX_O_SYNC: i32 = 0o4010000;

// Darwin open(2) bit constants (verified from Darwin sys/fcntl.h)
const DARWIN_O_RDONLY: i32 = 0x0000;
const DARWIN_O_WRONLY: i32 = 0x0001;
const DARWIN_O_RDWR: i32 = 0x0002;
const DARWIN_O_NONBLOCK: i32 = 0x0004;
const DARWIN_O_APPEND: i32 = 0x0008;
const DARWIN_O_SYNC: i32 = 0x0080;
const DARWIN_O_NOFOLLOW: i32 = 0x0100;
const DARWIN_O_CREAT: i32 = 0x0200;
const DARWIN_O_TRUNC: i32 = 0x0400;
const DARWIN_O_EXCL: i32 = 0x0800;
const DARWIN_O_DIRECTORY: i32 = 0x0010_0000;

/// Converts Linux x86_64 `open(2)` flags into normalized protocol flags (`PROTO_O_*`).
#[inline]
pub const fn linux_to_proto_open_flags(linux_flags: i32) -> u32 {
    let mut out = match linux_flags & LINUX_O_ACCMODE {
        LINUX_O_WRONLY => PROTO_O_WRONLY,
        LINUX_O_RDWR => PROTO_O_RDWR,
        _ => PROTO_O_RDONLY,
    };
    if (linux_flags & LINUX_O_CREAT) != 0 {
        out |= PROTO_O_CREAT;
    }
    if (linux_flags & LINUX_O_EXCL) != 0 {
        out |= PROTO_O_EXCL;
    }
    if (linux_flags & LINUX_O_TRUNC) != 0 {
        out |= PROTO_O_TRUNC;
    }
    if (linux_flags & LINUX_O_APPEND) != 0 {
        out |= PROTO_O_APPEND;
    }
    if (linux_flags & LINUX_O_NONBLOCK) != 0 {
        out |= PROTO_O_NONBLOCK;
    }
    if (linux_flags & (LINUX_O_SYNC | LINUX_O_DSYNC)) != 0 {
        out |= PROTO_O_SYNC;
    }
    if (linux_flags & LINUX_O_NOFOLLOW) != 0 {
        out |= PROTO_O_NOFOLLOW;
    }
    if (linux_flags & LINUX_O_DIRECTORY) != 0 {
        out |= PROTO_O_DIRECTORY;
    }
    if (linux_flags & LINUX_O_DIRECT) != 0 {
        out |= PROTO_O_DIRECT;
    }
    out
}

/// Converts normalized `PROTO_O_*` open flags to Darwin `libc::open` flags.
///
/// When `writeback_safe` is `true` (required for FUSE `WritebackCache` + explicit-offset `pwrite`):
/// - `O_WRONLY` is upgraded to `O_RDWR` so kernel page-cache RMW reads succeed.
/// - `O_APPEND` is stripped so XNU `libc::pwrite` writes at the explicit offset rather than forcing EOF.
#[inline]
pub const fn proto_to_darwin_open_flags(proto_flags: u32, writeback_safe: bool) -> i32 {
    let acc = proto_flags & PROTO_O_ACCMODE;
    let mut out = match acc {
        PROTO_O_WRONLY => {
            if writeback_safe {
                DARWIN_O_RDWR
            } else {
                DARWIN_O_WRONLY
            }
        }
        PROTO_O_RDWR => DARWIN_O_RDWR,
        _ => DARWIN_O_RDONLY,
    };

    if (proto_flags & PROTO_O_CREAT) != 0 {
        out |= DARWIN_O_CREAT;
    }
    if (proto_flags & PROTO_O_EXCL) != 0 {
        out |= DARWIN_O_EXCL;
    }
    if (proto_flags & PROTO_O_TRUNC) != 0 {
        out |= DARWIN_O_TRUNC;
    }
    if !writeback_safe && (proto_flags & PROTO_O_APPEND) != 0 {
        out |= DARWIN_O_APPEND;
    }
    if (proto_flags & PROTO_O_NONBLOCK) != 0 {
        out |= DARWIN_O_NONBLOCK;
    }
    if (proto_flags & PROTO_O_SYNC) != 0 {
        out |= DARWIN_O_SYNC;
    }
    if (proto_flags & PROTO_O_NOFOLLOW) != 0 {
        out |= DARWIN_O_NOFOLLOW;
    }
    if (proto_flags & PROTO_O_DIRECTORY) != 0 {
        out |= DARWIN_O_DIRECTORY;
    }
    out
}

/// Convenience helper converting Linux `open(2)` flags directly to Darwin `open(2)` flags.
#[inline]
pub const fn linux_to_darwin_open_flags(linux_flags: i32, writeback_safe: bool) -> i32 {
    proto_to_darwin_open_flags(linux_to_proto_open_flags(linux_flags), writeback_safe)
}

// Linux renameat2 flags
const LINUX_RENAME_NOREPLACE: u32 = 1 << 0;
const LINUX_RENAME_EXCHANGE: u32 = 1 << 1;

// Darwin renamex_np flags
const DARWIN_RENAME_SWAP: u32 = 0x0000_0002;
const DARWIN_RENAME_EXCL: u32 = 0x0000_0004;

/// Converts Linux `renameat2` flags to normalized protocol flags (`PROTO_RENAME_*`).
/// Rejects unsupported flags with `Err(22)` (`EINVAL`).
#[inline]
pub const fn linux_to_proto_rename_flags(linux_flags: u32) -> Result<u32, i32> {
    let known = LINUX_RENAME_NOREPLACE | LINUX_RENAME_EXCHANGE;
    if (linux_flags & !known) != 0 {
        return Err(22); // EINVAL
    }
    let mut out = 0;
    if (linux_flags & LINUX_RENAME_NOREPLACE) != 0 {
        out |= PROTO_RENAME_NOREPLACE;
    }
    if (linux_flags & LINUX_RENAME_EXCHANGE) != 0 {
        out |= PROTO_RENAME_EXCHANGE;
    }
    Ok(out)
}

/// Converts normalized `PROTO_RENAME_*` flags to Darwin `renamex_np` flags.
/// Rejects unsupported flags with `Err(22)` (`EINVAL`).
#[inline]
pub const fn proto_to_darwin_rename_flags(proto_flags: u32) -> Result<u32, i32> {
    let known = PROTO_RENAME_NOREPLACE | PROTO_RENAME_EXCHANGE;
    if (proto_flags & !known) != 0 {
        return Err(22); // EINVAL
    }
    let mut out = 0;
    if (proto_flags & PROTO_RENAME_NOREPLACE) != 0 {
        out |= DARWIN_RENAME_EXCL;
    }
    if (proto_flags & PROTO_RENAME_EXCHANGE) != 0 {
        out |= DARWIN_RENAME_SWAP;
    }
    Ok(out)
}

#[inline]
pub const fn linux_to_darwin_rename_flags(linux_flags: u32) -> Result<u32, i32> {
    match linux_to_proto_rename_flags(linux_flags) {
        Ok(p) => proto_to_darwin_rename_flags(p),
        Err(e) => Err(e),
    }
}

// Linux setxattr flags
const LINUX_XATTR_CREATE: i32 = 0x1;
const LINUX_XATTR_REPLACE: i32 = 0x2;

// Darwin setxattr/getxattr/listxattr/removexattr options
const DARWIN_XATTR_NOFOLLOW: i32 = 0x0001;
const DARWIN_XATTR_CREATE: i32 = 0x0002;
const DARWIN_XATTR_REPLACE: i32 = 0x0004;

/// Converts Linux `setxattr` flags to normalized `PROTO_XATTR_*` flags.
#[inline]
pub const fn linux_to_proto_xattr_flags(linux_flags: i32) -> Result<u32, i32> {
    let known = LINUX_XATTR_CREATE | LINUX_XATTR_REPLACE;
    if (linux_flags & !known) != 0 {
        return Err(22); // EINVAL
    }
    let mut out = 0;
    if (linux_flags & LINUX_XATTR_CREATE) != 0 {
        out |= PROTO_XATTR_CREATE;
    }
    if (linux_flags & LINUX_XATTR_REPLACE) != 0 {
        out |= PROTO_XATTR_REPLACE;
    }
    Ok(out)
}

/// Converts normalized `PROTO_XATTR_*` flags to Darwin `setxattr` options.
#[inline]
pub const fn proto_to_darwin_xattr_flags(proto_flags: u32, nofollow: bool) -> Result<i32, i32> {
    let known = PROTO_XATTR_CREATE | PROTO_XATTR_REPLACE;
    if (proto_flags & !known) != 0 {
        return Err(22); // EINVAL
    }
    let mut out = if nofollow { DARWIN_XATTR_NOFOLLOW } else { 0 };
    if (proto_flags & PROTO_XATTR_CREATE) != 0 {
        out |= DARWIN_XATTR_CREATE;
    }
    if (proto_flags & PROTO_XATTR_REPLACE) != 0 {
        out |= DARWIN_XATTR_REPLACE;
    }
    Ok(out)
}

#[inline]
pub const fn linux_to_darwin_xattr_flags(linux_flags: i32, nofollow: bool) -> Result<i32, i32> {
    match linux_to_proto_xattr_flags(linux_flags) {
        Ok(p) => proto_to_darwin_xattr_flags(p, nofollow),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_attr() -> StatAttr {
        StatAttr {
            ino: 0x1234_5678_9ABC_DEF0,
            size: 1_048_576,
            blocks: 2048,
            atime_sec: 1_700_000_001,
            atime_nsec: 123_456_789,
            mtime_sec: 1_700_000_002,
            mtime_nsec: 234_567_890,
            ctime_sec: 1_700_000_003,
            ctime_nsec: 345_678_901,
            crtime_sec: 1_700_000_000,
            crtime_nsec: 456_789_012,
            mode: 0o100644,
            nlink: 2,
            uid: 501,
            gid: 20,
            rdev: 0,
            blksize: 4096,
            flags: 0x0002,
        }
    }

    #[test]
    fn stat_attr_and_statfs_roundtrip() {
        let attr = sample_attr();
        let bytes = attr.encode();
        assert_eq!(bytes.len(), StatAttr::ENCODED_LEN);
        assert_eq!(StatAttr::decode(&bytes).unwrap(), attr);

        let sf = StatFsInfo {
            blocks: 100_000,
            bfree: 50_000,
            bavail: 49_000,
            files: 10_000,
            ffree: 9_000,
            bsize: 4096,
            frsize: 4096,
            namelen: 255,
            flags: 0,
        };
        let sf_bytes = sf.encode();
        assert_eq!(StatFsInfo::decode(&sf_bytes).unwrap(), sf);
    }

    #[test]
    fn fs_payloads_roundtrip() {
        let pt = PathTarget::new(1, "dir/file.txt");
        assert_eq!(PathTarget::decode(&pt.encode().unwrap()).unwrap(), pt);

        let ga_path = GetattrReq {
            target: NodeTarget::Path(pt.clone()),
        };
        assert_eq!(GetattrReq::decode(&ga_path.encode().unwrap()).unwrap(), ga_path);

        let ga_fh = GetattrReq {
            target: NodeTarget::Handle(HandleTarget::new(2, 999)),
        };
        assert_eq!(GetattrReq::decode(&ga_fh.encode().unwrap()).unwrap(), ga_fh);

        let sa = SetattrReq {
            target: NodeTarget::Handle(HandleTarget::new(1, 77)),
            valid: SETATTR_MODE | SETATTR_SIZE | SETATTR_MTIME,
            mode: 0o755,
            uid: 1000,
            gid: 1000,
            size: 8192,
            atime_sec: 10,
            atime_nsec: 20,
            mtime_sec: 30,
            mtime_nsec: 40,
            crtime_sec: 5,
            crtime_nsec: 6,
            flags: 0,
        };
        assert_eq!(SetattrReq::decode(&sa.encode().unwrap()).unwrap(), sa);

        let sym = SymlinkReq {
            vol_id: 1,
            link_path: "a/link".into(),
            target: "../target".into(),
        };
        assert_eq!(SymlinkReq::decode(&sym.encode().unwrap()).unwrap(), sym);

        let ren = RenameReq {
            vol_id: 1,
            old_path: "a".into(),
            new_path: "b".into(),
            flags: PROTO_RENAME_NOREPLACE,
        };
        assert_eq!(RenameReq::decode(&ren.encode().unwrap()).unwrap(), ren);

        let open_req = OpenReq {
            vol_id: 3,
            rel_path: "test.bin".into(),
            flags: PROTO_O_RDWR | PROTO_O_CREAT,
            mode: 0o644,
        };
        assert_eq!(OpenReq::decode(&open_req.encode().unwrap()).unwrap(), open_req);

        let open_resp = OpenResp {
            fh: 12345,
            open_flags: PROTO_O_RDWR,
            attr: sample_attr(),
        };
        assert_eq!(OpenResp::decode(&open_resp.encode()).unwrap(), open_resp);

        let rd = ReadReq {
            vol_id: 1,
            fh: 88,
            offset: 65536,
            size: 1_048_576,
        };
        assert_eq!(ReadReq::decode(&rd.encode()).unwrap(), rd);

        let wr = WriteHeader {
            vol_id: 1,
            fh: 88,
            offset: 4096,
            write_flags: 1,
        };
        assert_eq!(WriteHeader::decode(&wr.encode()).unwrap(), wr);

        let falloc = FallocateReq {
            vol_id: 1,
            fh: 88,
            mode: PROTO_FALLOC_KEEP_SIZE,
            offset: 0,
            len: 4096,
        };
        assert_eq!(FallocateReq::decode(&falloc.encode()).unwrap(), falloc);

        let rdp = ReaddirPlusResp {
            eof: true,
            entries: vec![
                DirEntryPlus {
                    ino: 2,
                    off: 1,
                    kind: FileKind::Directory,
                    name: "sub".into(),
                    attr: sample_attr(),
                },
                DirEntryPlus {
                    ino: 3,
                    off: 2,
                    kind: FileKind::Regular,
                    name: "hello.txt".into(),
                    attr: sample_attr(),
                },
            ],
        };
        assert_eq!(ReaddirPlusResp::decode(&rdp.encode().unwrap()).unwrap(), rdp);

        let sx = SetxattrReq {
            vol_id: 1,
            rel_path: "hello.txt".into(),
            name: "user.tag".into(),
            value: b"apfs-value".to_vec(),
            flags: PROTO_XATTR_CREATE,
        };
        assert_eq!(SetxattrReq::decode(&sx.encode().unwrap()).unwrap(), sx);

        let gx = GetxattrReq {
            vol_id: 1,
            rel_path: "hello.txt".into(),
            name: "user.tag".into(),
            max_size: 256,
        };
        assert_eq!(GetxattrReq::decode(&gx.encode().unwrap()).unwrap(), gx);

        let lx = ListxattrReq {
            vol_id: 1,
            rel_path: "hello.txt".into(),
            max_size: 1024,
        };
        assert_eq!(ListxattrReq::decode(&lx.encode().unwrap()).unwrap(), lx);

        let xd = XattrDataResp {
            total_size: 10,
            data: b"user.tag\0\0".to_vec(),
        };
        assert_eq!(XattrDataResp::decode(&xd.encode().unwrap()).unwrap(), xd);

        let rx = RemovexattrReq {
            vol_id: 1,
            rel_path: "hello.txt".into(),
            name: "user.tag".into(),
        };
        assert_eq!(RemovexattrReq::decode(&rx.encode().unwrap()).unwrap(), rx);

        let mknod = MknodReq {
            vol_id: 2,
            rel_path: "pipe0".into(),
            mode: 0o010644,
            rdev: 0,
            umask: 0o022,
        };
        assert_eq!(MknodReq::decode(&mknod.encode().unwrap()).unwrap(), mknod);

        let mkdir = MkdirReq {
            vol_id: 2,
            rel_path: "subdir".into(),
            mode: 0o755,
            umask: 0o022,
        };
        assert_eq!(MkdirReq::decode(&mkdir.encode().unwrap()).unwrap(), mkdir);

        let link = LinkReq {
            vol_id: 2,
            existing_path: "a".into(),
            new_path: "b".into(),
        };
        assert_eq!(LinkReq::decode(&link.encode().unwrap()).unwrap(), link);

        let flush = FlushReq {
            vol_id: 1,
            fh: 10,
            lock_owner: 99,
        };
        assert_eq!(FlushReq::decode(&flush.encode()).unwrap(), flush);

        let rel = ReleaseReq {
            vol_id: 1,
            fh: 10,
            flags: 0,
        };
        assert_eq!(ReleaseReq::decode(&rel.encode()).unwrap(), rel);

        let fsync = FsyncReq {
            vol_id: 1,
            fh: 10,
            datasync: true,
        };
        assert_eq!(FsyncReq::decode(&fsync.encode()).unwrap(), fsync);

        let odr = OpendirResp { dh: 555 };
        assert_eq!(OpendirResp::decode(&odr.encode()).unwrap(), odr);
        assert_eq!(OpendirResp::decode_ext(&odr.encode()).unwrap(), (555, None));

        let odr_ext_bytes = OpendirResp::encode_with_initial(777, &rdp).unwrap();
        // Legacy decoder stays wire-compatible with extended OpendirResp payloads
        assert_eq!(OpendirResp::decode(&odr_ext_bytes).unwrap(), OpendirResp { dh: 777 });
        assert_eq!(
            OpendirResp::decode_ext(&odr_ext_bytes).unwrap(),
            (777, Some(rdp.clone()))
        );
        assert!(matches!(
            OpendirResp::decode_ext(&[0u8; 7]),
            Err(ProtoError::MalformedPayload(_))
        ));

        let cfr_req = CopyFileRangeReq {
            src_vol_id: 1,
            src_fh: 100,
            src_off: 4096,
            dst_vol_id: 1,
            dst_fh: 200,
            dst_off: 8192,
            len: 65536,
            flags: 0,
            src_rel_path: "src/a.bin".into(),
            dst_rel_path: "dst/b.bin".into(),
        };
        assert_eq!(
            CopyFileRangeReq::decode(&cfr_req.encode().unwrap()).unwrap(),
            cfr_req
        );

        let cfr_resp = CopyFileRangeResp {
            copied: 65536,
            cloned: true,
            dst_attr: sample_attr(),
        };
        let cfr_resp_bytes = cfr_resp.encode();
        assert_eq!(cfr_resp_bytes.len(), CopyFileRangeResp::ENCODED_LEN);
        assert_eq!(CopyFileRangeResp::decode(&cfr_resp_bytes).unwrap(), cfr_resp);
        assert!(matches!(
            CopyFileRangeResp::decode(&cfr_resp_bytes[..CopyFileRangeResp::ENCODED_LEN - 1]),
            Err(ProtoError::MalformedPayload(_))
        ));

        let rdpr = ReaddirPlusReq {
            vol_id: 1,
            dh: 555,
            offset: 12,
            max_bytes: 65536,
        };
        assert_eq!(ReaddirPlusReq::decode(&rdpr.encode()).unwrap(), rdpr);

        let rdr = ReleasedirReq { vol_id: 1, dh: 555 };
        assert_eq!(ReleasedirReq::decode(&rdr.encode()).unwrap(), rdr);
    }

    #[test]
    fn darwin_to_linux_errno_mappings() {
        assert_eq!(darwin_to_linux_errno(0), 0);
        assert_eq!(darwin_to_linux_errno(2), 2);   // ENOENT
        assert_eq!(darwin_to_linux_errno(13), 13); // EACCES
        assert_eq!(darwin_to_linux_errno(17), 17); // EEXIST
        assert_eq!(darwin_to_linux_errno(28), 28); // ENOSPC
        assert_eq!(darwin_to_linux_errno(30), 30); // EROFS
        assert_eq!(darwin_to_linux_errno(11), 35); // EDEADLK
        assert_eq!(darwin_to_linux_errno(35), 11); // EAGAIN
        assert_eq!(darwin_to_linux_errno(45), 95); // ENOTSUP / EOPNOTSUPP
        assert_eq!(darwin_to_linux_errno(102), 95); // BSD EOPNOTSUPP
        assert_eq!(darwin_to_linux_errno(62), 40); // ELOOP
        assert_eq!(darwin_to_linux_errno(63), 36); // ENAMETOOLONG
        assert_eq!(darwin_to_linux_errno(66), 39); // ENOTEMPTY
        assert_eq!(darwin_to_linux_errno(69), 122); // EDQUOT
        assert_eq!(darwin_to_linux_errno(70), 116); // ESTALE
        assert_eq!(darwin_to_linux_errno(77), 37); // ENOLCK
        assert_eq!(darwin_to_linux_errno(78), 38); // ENOSYS
        assert_eq!(darwin_to_linux_errno(84), 75); // EOVERFLOW
        assert_eq!(darwin_to_linux_errno(89), 125); // ECANCELED
        assert_eq!(darwin_to_linux_errno(92), 84); // EILSEQ
        assert_eq!(darwin_to_linux_errno(93), 61); // ENOATTR -> ENODATA
        assert_eq!(darwin_to_linux_errno(96), 61); // ENODATA
    }

    #[test]
    fn open_rename_xattr_flag_translations() {
        // O_WRONLY | O_CREAT | O_APPEND on Linux -> writeback-safe Darwin: O_RDWR | O_CREAT (no O_APPEND)
        let linux_flags = LINUX_O_WRONLY | LINUX_O_CREAT | LINUX_O_APPEND | LINUX_O_TRUNC;
        let darwin_wb = linux_to_darwin_open_flags(linux_flags, true);
        assert_eq!(darwin_wb & 0x3, DARWIN_O_RDWR);
        assert_ne!(darwin_wb & DARWIN_O_CREAT, 0);
        assert_ne!(darwin_wb & DARWIN_O_TRUNC, 0);
        assert_eq!(darwin_wb & DARWIN_O_APPEND, 0);

        // Non-writeback mode preserves O_WRONLY and O_APPEND
        let darwin_raw = linux_to_darwin_open_flags(linux_flags, false);
        assert_eq!(darwin_raw & 0x3, DARWIN_O_WRONLY);
        assert_ne!(darwin_raw & DARWIN_O_APPEND, 0);

        // Rename flags
        assert_eq!(
            linux_to_darwin_rename_flags(LINUX_RENAME_NOREPLACE),
            Ok(DARWIN_RENAME_EXCL)
        );
        assert_eq!(
            linux_to_darwin_rename_flags(LINUX_RENAME_EXCHANGE),
            Ok(DARWIN_RENAME_SWAP)
        );
        assert_eq!(linux_to_darwin_rename_flags(1 << 10), Err(22));

        // Xattr flags
        assert_eq!(
            linux_to_darwin_xattr_flags(LINUX_XATTR_CREATE, true),
            Ok(DARWIN_XATTR_CREATE | DARWIN_XATTR_NOFOLLOW)
        );
        assert_eq!(
            linux_to_darwin_xattr_flags(LINUX_XATTR_REPLACE, false),
            Ok(DARWIN_XATTR_REPLACE)
        );
        assert_eq!(linux_to_darwin_xattr_flags(0x80, true), Err(22));
    }

    #[test]
    fn adversarial_invalid_utf8_and_oom_count_fs_payloads() {
        // Invalid UTF-8 in PathTarget
        let mut bad_utf8 = Vec::new();
        bad_utf8.extend_from_slice(&1u32.to_le_bytes()); // vol_id
        bad_utf8.extend_from_slice(&4u16.to_le_bytes()); // len = 4
        bad_utf8.extend_from_slice(&[0xF0, 0x28, 0x8C, 0xBC]); // invalid UTF-8
        assert!(matches!(
            PathTarget::decode(&bad_utf8),
            Err(ProtoError::InvalidUtf8)
        ));

        // Bogus ReaddirPlusResp entry count = u32::MAX must NOT OOM
        let mut bogus_rdp = Vec::new();
        bogus_rdp.push(1); // eof = true
        bogus_rdp.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            ReaddirPlusResp::decode(&bogus_rdp),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Bogus XattrDataResp data len = u32::MAX on short buffer must NOT OOM
        let mut bogus_xattr = Vec::new();
        bogus_xattr.extend_from_slice(&100u32.to_le_bytes());
        bogus_xattr.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            XattrDataResp::decode(&bogus_xattr),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Invalid NodeTarget tag & FileKind
        assert!(matches!(
            GetattrReq::decode(&[99]),
            Err(ProtoError::MalformedPayload(_))
        ));
        assert!(matches!(
            FileKind::try_from(0),
            Err(ProtoError::InvalidFileKind(0))
        ));
    }

    #[test]
    fn round4_write_close_batch_release_and_stateless_eof_dh() {
        // STATELESS_EOF_DH_FLAG is bit 62, disjoint from guest DIR_HANDLE_FLAG (bit 63)
        assert_eq!(STATELESS_EOF_DH_FLAG, 1u64 << 62);
        assert_eq!(STATELESS_EOF_DH_FLAG & 0x8000_0000_0000_0000, 0);

        // WriteClose flags are distinct bits 0..=3
        assert_eq!(WRITE_CLOSE_HAS_DATA, 1 << 0);
        assert_eq!(WRITE_CLOSE_SET_MTIME, 1 << 1);
        assert_eq!(WRITE_CLOSE_FSYNC, 1 << 2);
        assert_eq!(WRITE_CLOSE_DATASYNC, 1 << 3);

        // WriteCloseHeader encode / encode_into / decode + trailing data slice
        let wc_hdr = WriteCloseHeader {
            vol_id: 7,
            fh: 0x1122_3344_5566_7788,
            offset: 65536,
            flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_SET_MTIME | WRITE_CLOSE_DATASYNC,
            mtime_sec: -12345,
            mtime_nsec: 987_654_321,
        };
        let wc_bytes = wc_hdr.encode();
        assert_eq!(wc_bytes.len(), WriteCloseHeader::ENCODED_LEN);
        assert_eq!(WriteCloseHeader::decode(&wc_bytes).unwrap(), wc_hdr);

        let mut wc_payload = Vec::new();
        wc_hdr.encode_into(&mut wc_payload);
        wc_payload.extend_from_slice(b"hello-world");
        assert_eq!(WriteCloseHeader::decode(&wc_payload).unwrap(), wc_hdr);
        assert_eq!(&wc_payload[WriteCloseHeader::ENCODED_LEN..], b"hello-world");

        assert!(matches!(
            WriteCloseHeader::decode(&wc_bytes[..WriteCloseHeader::ENCODED_LEN - 1]),
            Err(ProtoError::MalformedPayload(_))
        ));

        // WriteCloseResp roundtrip + truncation check
        let wc_resp = WriteCloseResp { written: 4096 };
        let wc_resp_bytes = wc_resp.encode();
        assert_eq!(wc_resp_bytes.len(), WriteCloseResp::ENCODED_LEN);
        assert_eq!(WriteCloseResp::decode(&wc_resp_bytes).unwrap(), wc_resp);
        assert!(matches!(
            WriteCloseResp::decode(&wc_resp_bytes[..3]),
            Err(ProtoError::MalformedPayload(_))
        ));

        // BatchReleaseReq empty, normal, max (256), over-max (257), and truncated
        let br_empty = BatchReleaseReq { handles: vec![] };
        let br_empty_bytes = br_empty.encode().unwrap();
        assert_eq!(br_empty_bytes.len(), 2);
        assert_eq!(BatchReleaseReq::decode(&br_empty_bytes).unwrap(), br_empty);

        let br_req = BatchReleaseReq {
            handles: vec![
                HandleTarget::new(1, 10),
                HandleTarget::new(2, 20),
                HandleTarget::new(3, 30),
            ],
        };
        let br_bytes = br_req.encode().unwrap();
        assert_eq!(br_bytes.len(), 2 + 3 * HandleTarget::ENCODED_LEN);
        assert_eq!(BatchReleaseReq::decode(&br_bytes).unwrap(), br_req);

        let br_max = BatchReleaseReq {
            handles: (0..BATCH_RELEASE_MAX_HANDLES as u64)
                .map(|i| HandleTarget::new(1, i + 1))
                .collect(),
        };
        let br_max_bytes = br_max.encode().unwrap();
        assert_eq!(
            br_max_bytes.len(),
            2 + BATCH_RELEASE_MAX_HANDLES * HandleTarget::ENCODED_LEN
        );
        assert_eq!(BatchReleaseReq::decode(&br_max_bytes).unwrap(), br_max);

        let br_over = BatchReleaseReq {
            handles: (0..=BATCH_RELEASE_MAX_HANDLES as u64)
                .map(|i| HandleTarget::new(1, i + 1))
                .collect(),
        };
        assert!(matches!(
            br_over.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Wire count = 257 rejected on decode
        let mut bad_count = Vec::new();
        bad_count.extend_from_slice(&257u16.to_le_bytes());
        assert!(matches!(
            BatchReleaseReq::decode(&bad_count),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Wire count = 2 with only 1 handle worth of bytes rejected on decode
        let mut trunc_br = Vec::new();
        trunc_br.extend_from_slice(&2u16.to_le_bytes());
        HandleTarget::new(1, 42).encode_into(&mut trunc_br);
        assert!(matches!(
            BatchReleaseReq::decode(&trunc_br),
            Err(ProtoError::MalformedPayload(_))
        ));

        // BatchReleaseResp roundtrip + negative errno + truncation check
        let br_resp = BatchReleaseResp {
            closed: 3,
            first_errno: -5,
        };
        let br_resp_bytes = br_resp.encode();
        assert_eq!(br_resp_bytes.len(), BatchReleaseResp::ENCODED_LEN);
        assert_eq!(BatchReleaseResp::decode(&br_resp_bytes).unwrap(), br_resp);
        assert!(matches!(
            BatchReleaseResp::decode(&br_resp_bytes[..BatchReleaseResp::ENCODED_LEN - 1]),
            Err(ProtoError::MalformedPayload(_))
        ));
    }

    #[test]
    fn round5_batch_write_close_roundtrip_and_boundaries() {
        assert_eq!(BATCH_WRITE_CLOSE_MAX_ITEMS, 64);

        // Empty batch
        let empty = BatchWriteCloseReq { items: vec![] };
        let empty_bytes = empty.encode().unwrap();
        assert_eq!(empty_bytes.len(), 2);
        assert_eq!(BatchWriteCloseReq::encode_slices(&[]).unwrap(), empty_bytes);
        assert_eq!(BatchWriteCloseReq::decode(&empty_bytes).unwrap(), empty);

        // Multi-item batch (with and without data, negative mtime, various flags)
        let h1 = WriteCloseHeader {
            vol_id: 1,
            fh: 101,
            offset: 0,
            flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_SET_MTIME,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 123_456_789,
        };
        let h2 = WriteCloseHeader {
            vol_id: 2,
            fh: 202,
            offset: 4096,
            flags: WRITE_CLOSE_FSYNC,
            mtime_sec: -42,
            mtime_nsec: 0,
        };
        let h3 = WriteCloseHeader {
            vol_id: 3,
            fh: 303,
            offset: 8192,
            flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_DATASYNC,
            mtime_sec: 0,
            mtime_nsec: 999_999_999,
        };

        let req = BatchWriteCloseReq {
            items: vec![
                BatchWriteCloseItem {
                    header: h1,
                    data: b"alpha-payload".to_vec(),
                },
                BatchWriteCloseItem {
                    header: h2,
                    data: Vec::new(),
                },
                BatchWriteCloseItem {
                    header: h3,
                    data: vec![0xAB; 512],
                },
            ],
        };
        let encoded = req.encode().unwrap();
        let encoded_slices = BatchWriteCloseReq::encode_slices(&[
            (h1, b"alpha-payload"),
            (h2, &[]),
            (h3, &[0xAB; 512]),
        ])
        .unwrap();
        assert_eq!(encoded, encoded_slices);
        assert_eq!(
            encoded.len(),
            2 + 3 * (WriteCloseHeader::ENCODED_LEN + 4) + 13 + 0 + 512
        );
        assert_eq!(BatchWriteCloseReq::decode(&encoded).unwrap(), req);

        // Exact max boundary (64 items)
        let max_req = BatchWriteCloseReq {
            items: (0..BATCH_WRITE_CLOSE_MAX_ITEMS as u64)
                .map(|i| BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id: 1,
                        fh: i + 1,
                        offset: i * 4096,
                        flags: WRITE_CLOSE_HAS_DATA,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: vec![i as u8; 4],
                })
                .collect(),
        };
        let max_bytes = max_req.encode().unwrap();
        assert_eq!(BatchWriteCloseReq::decode(&max_bytes).unwrap(), max_req);

        // Over-max (65 items) rejected on encode, encode_slices, and decode
        let over_req = BatchWriteCloseReq {
            items: (0..=BATCH_WRITE_CLOSE_MAX_ITEMS as u64)
                .map(|i| BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id: 1,
                        fh: i + 1,
                        offset: 0,
                        flags: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: Vec::new(),
                })
                .collect(),
        };
        assert!(matches!(
            over_req.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));
        let over_slices: Vec<(WriteCloseHeader, &[u8])> = over_req
            .items
            .iter()
            .map(|it| (it.header, it.data.as_slice()))
            .collect();
        assert!(matches!(
            BatchWriteCloseReq::encode_slices(&over_slices),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_count_wire = Vec::new();
        bad_count_wire.extend_from_slice(&((BATCH_WRITE_CLOSE_MAX_ITEMS + 1) as u16).to_le_bytes());
        assert!(matches!(
            BatchWriteCloseReq::decode(&bad_count_wire),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Total payload > MAX_PAYLOAD_LEN rejected on encode, encode_slices, and decode
        let huge_data = vec![0u8; MAX_PAYLOAD_LEN as usize];
        let huge_req = BatchWriteCloseReq {
            items: vec![BatchWriteCloseItem {
                header: h1,
                data: huge_data,
            }],
        };
        assert!(matches!(
            huge_req.encode(),
            Err(ProtoError::PayloadTooLarge(_))
        ));
        assert!(matches!(
            BatchWriteCloseReq::encode_slices(&[(h1, huge_req.items[0].data.as_slice())]),
            Err(ProtoError::PayloadTooLarge(_))
        ));
        let oversized_wire = vec![0u8; MAX_PAYLOAD_LEN as usize + 1];
        assert!(matches!(
            BatchWriteCloseReq::decode(&oversized_wire),
            Err(ProtoError::PayloadTooLarge(_))
        ));

        // Malformed / truncated inputs and bogus data_len = u32::MAX (no OOM)
        assert!(matches!(
            BatchWriteCloseReq::decode(&[]),
            Err(ProtoError::MalformedPayload(_))
        ));
        assert!(matches!(
            BatchWriteCloseReq::decode(&[1]),
            Err(ProtoError::MalformedPayload(_))
        ));
        // Claims 1 item, truncated header
        let mut trunc_hdr = vec![1, 0];
        trunc_hdr.extend_from_slice(&[0u8; WriteCloseHeader::ENCODED_LEN - 1]);
        assert!(matches!(
            BatchWriteCloseReq::decode(&trunc_hdr),
            Err(ProtoError::MalformedPayload(_))
        ));
        // Claims 1 item with data_len = 100 but only 3 data bytes
        let mut trunc_data = Vec::new();
        trunc_data.extend_from_slice(&1u16.to_le_bytes());
        h1.encode_into(&mut trunc_data);
        trunc_data.extend_from_slice(&100u32.to_le_bytes());
        trunc_data.extend_from_slice(b"abc");
        assert!(matches!(
            BatchWriteCloseReq::decode(&trunc_data),
            Err(ProtoError::MalformedPayload(_))
        ));
        // Bogus data_len = u32::MAX must fail without OOM
        let mut bogus_len = Vec::new();
        bogus_len.extend_from_slice(&1u16.to_le_bytes());
        h1.encode_into(&mut bogus_len);
        bogus_len.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            BatchWriteCloseReq::decode(&bogus_len),
            Err(ProtoError::MalformedPayload(_))
        ));

        // BatchWriteCloseResp is BatchReleaseResp
        let resp: BatchWriteCloseResp = BatchWriteCloseResp {
            closed: 3,
            first_errno: 0,
        };
        let resp_bytes = resp.encode();
        assert_eq!(resp_bytes.len(), BatchWriteCloseResp::ENCODED_LEN);
        assert_eq!(BatchWriteCloseResp::decode(&resp_bytes).unwrap(), resp);
    }

    #[test]
    fn round5_batch_opendir_roundtrip_and_boundaries() {
        assert_eq!(BATCH_OPENDIR_MAX_DIRS, 32);

        // BatchOpendirReq: empty, normal, max (32), over-max (33), malformed
        let req_empty = BatchOpendirReq {
            vol_id: 7,
            max_entry_bytes_per_dir: 65536,
            rel_paths: vec![],
        };
        let req_empty_bytes = req_empty.encode().unwrap();
        assert_eq!(req_empty_bytes.len(), 10);
        assert_eq!(BatchOpendirReq::decode(&req_empty_bytes).unwrap(), req_empty);

        let req = BatchOpendirReq {
            vol_id: 3,
            max_entry_bytes_per_dir: 131_072,
            rel_paths: vec!["".into(), "src".into(), "src/nested/dir".into()],
        };
        let req_bytes = req.encode().unwrap();
        assert_eq!(BatchOpendirReq::decode(&req_bytes).unwrap(), req);

        let req_max = BatchOpendirReq {
            vol_id: 1,
            max_entry_bytes_per_dir: 4096,
            rel_paths: (0..BATCH_OPENDIR_MAX_DIRS)
                .map(|i| format!("dir_{i}"))
                .collect(),
        };
        assert_eq!(
            BatchOpendirReq::decode(&req_max.encode().unwrap()).unwrap(),
            req_max
        );

        let req_over = BatchOpendirReq {
            vol_id: 1,
            max_entry_bytes_per_dir: 4096,
            rel_paths: (0..=BATCH_OPENDIR_MAX_DIRS)
                .map(|i| format!("dir_{i}"))
                .collect(),
        };
        assert!(matches!(
            req_over.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Wire count = 33 rejected on decode
        let mut bad_req_count = Vec::new();
        bad_req_count.extend_from_slice(&1u32.to_le_bytes());
        bad_req_count.extend_from_slice(&4096u32.to_le_bytes());
        bad_req_count.extend_from_slice(&((BATCH_OPENDIR_MAX_DIRS + 1) as u16).to_le_bytes());
        assert!(matches!(
            BatchOpendirReq::decode(&bad_req_count),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Truncated BatchOpendirReq and invalid UTF-8
        assert!(matches!(
            BatchOpendirReq::decode(&req_empty_bytes[..9]),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_req_utf8 = Vec::new();
        bad_req_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_req_utf8.extend_from_slice(&4096u32.to_le_bytes());
        bad_req_utf8.extend_from_slice(&1u16.to_le_bytes());
        bad_req_utf8.extend_from_slice(&2u16.to_le_bytes());
        bad_req_utf8.extend_from_slice(&[0xFF, 0xFE]);
        assert!(matches!(
            BatchOpendirReq::decode(&bad_req_utf8),
            Err(ProtoError::InvalidUtf8)
        ));

        // BatchOpendirResp: empty, mixed success + error, max (32)
        let resp_empty = BatchOpendirResp { dirs: vec![] };
        let resp_empty_bytes = resp_empty.encode().unwrap();
        assert_eq!(resp_empty_bytes.len(), 2);
        assert_eq!(
            BatchOpendirResp::decode(&resp_empty_bytes).unwrap(),
            resp_empty
        );

        let rdp_eof = ReaddirPlusResp {
            eof: true,
            entries: vec![DirEntryPlus {
                ino: 10,
                off: 1,
                kind: FileKind::Regular,
                name: "a.txt".into(),
                attr: sample_attr(),
            }],
        };
        let rdp_partial = ReaddirPlusResp {
            eof: false,
            entries: vec![DirEntryPlus {
                ino: 20,
                off: 1,
                kind: FileKind::Directory,
                name: "sub".into(),
                attr: sample_attr(),
            }],
        };
        let resp_mixed = BatchOpendirResp {
            dirs: vec![
                BatchOpendirItem {
                    rel_path: "ok_eof".into(),
                    errno: 0,
                    dh: STATELESS_EOF_DH_FLAG | 1,
                    listing: rdp_eof.clone(),
                },
                BatchOpendirItem {
                    rel_path: "missing".into(),
                    errno: darwin_to_linux_errno(2), // ENOENT
                    dh: 0,
                    listing: ReaddirPlusResp::default(),
                },
                BatchOpendirItem {
                    rel_path: "ok_partial".into(),
                    errno: 0,
                    dh: 42,
                    listing: rdp_partial,
                },
            ],
        };
        let resp_mixed_bytes = resp_mixed.encode().unwrap();
        let resp_decoded = BatchOpendirResp::decode(&resp_mixed_bytes).unwrap();
        assert_eq!(resp_decoded, resp_mixed);
        assert_ne!(resp_decoded.dirs[0].dh & STATELESS_EOF_DH_FLAG, 0);
        assert_eq!(resp_decoded.dirs[1].errno, 2);
        assert_eq!(resp_decoded.dirs[1].dh, 0);
        assert!(resp_decoded.dirs[1].listing.entries.is_empty());

        // Error item always encodes dh = 0 and listing_len = 0 on wire
        let resp_err_only = BatchOpendirResp {
            dirs: vec![BatchOpendirItem {
                rel_path: "err".into(),
                errno: 13, // EACCES
                dh: 999,   // must be zeroed on wire when errno != 0
                listing: rdp_eof,
            }],
        };
        let err_only_bytes = resp_err_only.encode().unwrap();
        // count(2) + str16("err")(5) + errno(4) + dh(8) + listing_len(4) = 23
        assert_eq!(err_only_bytes.len(), 23);
        let decoded_err_only = BatchOpendirResp::decode(&err_only_bytes).unwrap();
        assert_eq!(decoded_err_only.dirs[0].errno, 13);
        assert_eq!(decoded_err_only.dirs[0].dh, 0);
        assert!(decoded_err_only.dirs[0].listing.entries.is_empty());
        assert!(!decoded_err_only.dirs[0].listing.eof);

        // Max boundary (32 dirs)
        let resp_max = BatchOpendirResp {
            dirs: (0..BATCH_OPENDIR_MAX_DIRS)
                .map(|i| BatchOpendirItem {
                    rel_path: format!("d{i}"),
                    errno: 0,
                    dh: STATELESS_EOF_DH_FLAG | (i as u64 + 1),
                    listing: ReaddirPlusResp {
                        entries: vec![],
                        eof: true,
                    },
                })
                .collect(),
        };
        assert_eq!(
            BatchOpendirResp::decode(&resp_max.encode().unwrap()).unwrap(),
            resp_max
        );

        // Over-max (33 dirs) rejected on encode and decode
        let resp_over = BatchOpendirResp {
            dirs: (0..=BATCH_OPENDIR_MAX_DIRS)
                .map(|i| BatchOpendirItem {
                    rel_path: format!("d{i}"),
                    errno: 2,
                    dh: 0,
                    listing: ReaddirPlusResp::default(),
                })
                .collect(),
        };
        assert!(matches!(
            resp_over.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_resp_count = Vec::new();
        bad_resp_count.extend_from_slice(&((BATCH_OPENDIR_MAX_DIRS + 1) as u16).to_le_bytes());
        assert!(matches!(
            BatchOpendirResp::decode(&bad_resp_count),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Malformed: error item with non-zero listing_len rejected
        let mut bad_err_listing = Vec::new();
        bad_err_listing.extend_from_slice(&1u16.to_le_bytes());
        put_str16(&mut bad_err_listing, "bad").unwrap();
        bad_err_listing.extend_from_slice(&2i32.to_le_bytes()); // ENOENT
        bad_err_listing.extend_from_slice(&0u64.to_le_bytes());
        bad_err_listing.extend_from_slice(&5u32.to_le_bytes()); // non-zero listing_len
        bad_err_listing.extend_from_slice(&[1, 0, 0, 0, 0]);
        assert!(matches!(
            BatchOpendirResp::decode(&bad_err_listing),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Malformed: success item with listing_len == 0 rejected
        let mut bad_ok_listing = Vec::new();
        bad_ok_listing.extend_from_slice(&1u16.to_le_bytes());
        put_str16(&mut bad_ok_listing, "ok").unwrap();
        bad_ok_listing.extend_from_slice(&0i32.to_le_bytes());
        bad_ok_listing.extend_from_slice(&1u64.to_le_bytes());
        bad_ok_listing.extend_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            BatchOpendirResp::decode(&bad_ok_listing),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Malformed: bogus listing_len = u32::MAX rejected without OOM
        let mut bogus_listing_len = Vec::new();
        bogus_listing_len.extend_from_slice(&1u16.to_le_bytes());
        put_str16(&mut bogus_listing_len, "ok").unwrap();
        bogus_listing_len.extend_from_slice(&0i32.to_le_bytes());
        bogus_listing_len.extend_from_slice(&1u64.to_le_bytes());
        bogus_listing_len.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            BatchOpendirResp::decode(&bogus_listing_len),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Malformed: oversized BatchOpendirResp (> MAX_PAYLOAD_LEN) rejected on encode and decode
        let big_name = "a".repeat(60_000);
        let big_entries: Vec<DirEntryPlus> = (0..280u64)
            .map(|i| DirEntryPlus {
                ino: i + 1,
                off: i + 1,
                kind: FileKind::Regular,
                name: big_name.clone(),
                attr: StatAttr::default(),
            })
            .collect();
        let oversized_resp = BatchOpendirResp {
            dirs: vec![BatchOpendirItem {
                rel_path: "huge".into(),
                errno: 0,
                dh: 1,
                listing: ReaddirPlusResp {
                    entries: big_entries,
                    eof: false,
                },
            }],
        };
        assert!(matches!(
            oversized_resp.encode(),
            Err(ProtoError::PayloadTooLarge(_))
        ));
        let oversized = vec![0u8; MAX_PAYLOAD_LEN as usize + 1];
        assert!(matches!(
            BatchOpendirResp::decode(&oversized),
            Err(ProtoError::PayloadTooLarge(_))
        ));
    }

    #[test]
    fn round6_batch_unlink_roundtrip_and_boundaries() {
        assert_eq!(BATCH_UNLINK_MAX_PATHS, 64);

        // Empty batch
        let empty = BatchUnlinkReq {
            vol_id: 9,
            rel_paths: vec![],
        };
        let empty_bytes = empty.encode().unwrap();
        assert_eq!(empty_bytes.len(), 6);
        assert_eq!(BatchUnlinkReq::decode(&empty_bytes).unwrap(), empty);

        // Normal multi-path batch
        let req = BatchUnlinkReq {
            vol_id: 42,
            rel_paths: vec![
                "a.txt".into(),
                "dir/sub/b.bin".into(),
                "unicode_\u{4e2d}\u{6587}.log".into(),
            ],
        };
        let encoded = req.encode().unwrap();
        let expected_len = 6 + req.rel_paths.iter().map(|p| 2 + p.len()).sum::<usize>();
        assert_eq!(encoded.len(), expected_len);
        assert_eq!(BatchUnlinkReq::decode(&encoded).unwrap(), req);

        // Exact max boundary (64 paths)
        let req_max = BatchUnlinkReq {
            vol_id: 1,
            rel_paths: (0..BATCH_UNLINK_MAX_PATHS)
                .map(|i| format!("file_{i:02}.tmp"))
                .collect(),
        };
        let max_bytes = req_max.encode().unwrap();
        assert_eq!(BatchUnlinkReq::decode(&max_bytes).unwrap(), req_max);

        // Over-max (65 paths) rejected on encode and decode
        let req_over = BatchUnlinkReq {
            vol_id: 1,
            rel_paths: (0..=BATCH_UNLINK_MAX_PATHS)
                .map(|i| format!("f{i}"))
                .collect(),
        };
        assert!(matches!(
            req_over.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_count = Vec::new();
        bad_count.extend_from_slice(&1u32.to_le_bytes());
        bad_count.extend_from_slice(&((BATCH_UNLINK_MAX_PATHS + 1) as u16).to_le_bytes());
        assert!(matches!(
            BatchUnlinkReq::decode(&bad_count),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Oversized wire payload (> MAX_PAYLOAD_LEN) rejected on decode
        let oversized = vec![0u8; MAX_PAYLOAD_LEN as usize + 1];
        assert!(matches!(
            BatchUnlinkReq::decode(&oversized),
            Err(ProtoError::PayloadTooLarge(_))
        ));

        // Path exceeding u16::MAX rejected on encode
        let too_long_path = BatchUnlinkReq {
            vol_id: 1,
            rel_paths: vec!["x".repeat(u16::MAX as usize + 1)],
        };
        assert!(matches!(
            too_long_path.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Truncated header, truncated path count, truncated string, invalid UTF-8
        assert!(matches!(
            BatchUnlinkReq::decode(&empty_bytes[..5]),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut short_paths = Vec::new();
        short_paths.extend_from_slice(&1u32.to_le_bytes());
        short_paths.extend_from_slice(&2u16.to_le_bytes());
        put_str16(&mut short_paths, "only_one").unwrap();
        assert!(matches!(
            BatchUnlinkReq::decode(&short_paths),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_utf8 = Vec::new();
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&1u16.to_le_bytes());
        bad_utf8.extend_from_slice(&2u16.to_le_bytes());
        bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
        assert!(matches!(
            BatchUnlinkReq::decode(&bad_utf8),
            Err(ProtoError::InvalidUtf8)
        ));

        // BatchUnlinkResp roundtrip (success and error) + truncation check
        let resp_ok = BatchUnlinkResp {
            unlinked: 12,
            first_errno: 0,
        };
        let resp_ok_bytes = resp_ok.encode();
        assert_eq!(resp_ok_bytes.len(), BatchUnlinkResp::ENCODED_LEN);
        assert_eq!(BatchUnlinkResp::decode(&resp_ok_bytes).unwrap(), resp_ok);

        let resp_err = BatchUnlinkResp {
            unlinked: 5,
            first_errno: 2, // ENOENT
        };
        let resp_err_bytes = resp_err.encode();
        assert_eq!(BatchUnlinkResp::decode(&resp_err_bytes).unwrap(), resp_err);

        assert!(matches!(
            BatchUnlinkResp::decode(&resp_ok_bytes[..BatchUnlinkResp::ENCODED_LEN - 1]),
            Err(ProtoError::MalformedPayload(_))
        ));
    }

    #[test]
    fn round6_batch_create_write_close_roundtrip_and_boundaries() {
        assert_eq!(BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS, 64);

        // Empty request
        let empty = BatchCreateWriteCloseReq {
            vol_id: 5,
            items: vec![],
        };
        let empty_bytes = empty.encode().unwrap();
        assert_eq!(empty_bytes.len(), 6);
        assert_eq!(
            BatchCreateWriteCloseReq::encode_slices(5, &[]).unwrap(),
            empty_bytes
        );
        assert_eq!(
            BatchCreateWriteCloseReq::decode(&empty_bytes).unwrap(),
            empty
        );

        // Multi-item request: encode vs encode_slices byte-for-byte equality + decode roundtrip
        let req = BatchCreateWriteCloseReq {
            vol_id: 7,
            items: vec![
                BatchCreateWriteCloseItem {
                    rel_path: "dir/a.txt".into(),
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT | PROTO_O_TRUNC,
                    write_close_flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_SET_MTIME,
                    mtime_sec: 1_700_000_000,
                    mtime_nsec: 123_456_789,
                    data: b"hello-batch-create".to_vec(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "dir/empty".into(),
                    mode: 0o600,
                    flags: PROTO_O_RDWR | PROTO_O_CREAT | PROTO_O_EXCL,
                    write_close_flags: WRITE_CLOSE_FSYNC,
                    mtime_sec: -42,
                    mtime_nsec: 0,
                    data: Vec::new(),
                },
                BatchCreateWriteCloseItem {
                    rel_path: "bin/blob.dat".into(),
                    mode: 0o755,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    write_close_flags: WRITE_CLOSE_HAS_DATA | WRITE_CLOSE_DATASYNC,
                    mtime_sec: 0,
                    mtime_nsec: 999_999_999,
                    data: vec![0xCD; 256],
                },
            ],
        };
        let encoded = req.encode().unwrap();
        let slices: Vec<BatchCreateWriteCloseSlice<'_>> = req
            .items
            .iter()
            .map(|it| BatchCreateWriteCloseSlice {
                rel_path: &it.rel_path,
                mode: it.mode,
                flags: it.flags,
                write_close_flags: it.write_close_flags,
                mtime_sec: it.mtime_sec,
                mtime_nsec: it.mtime_nsec,
                data: &it.data,
            })
            .collect();
        let encoded_slices = BatchCreateWriteCloseReq::encode_slices(req.vol_id, &slices).unwrap();
        assert_eq!(encoded, encoded_slices);
        let expected_len = 6
            + req
                .items
                .iter()
                .map(|it| 30 + it.rel_path.len() + it.data.len())
                .sum::<usize>();
        assert_eq!(encoded.len(), expected_len);
        assert_eq!(BatchCreateWriteCloseReq::decode(&encoded).unwrap(), req);

        // Exact max boundary (64 items)
        let req_max = BatchCreateWriteCloseReq {
            vol_id: 2,
            items: (0..BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS)
                .map(|i| BatchCreateWriteCloseItem {
                    rel_path: format!("f_{i:02}"),
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    write_close_flags: WRITE_CLOSE_HAS_DATA,
                    mtime_sec: i as i64,
                    mtime_nsec: i as u32,
                    data: vec![i as u8; 8],
                })
                .collect(),
        };
        assert_eq!(
            BatchCreateWriteCloseReq::decode(&req_max.encode().unwrap()).unwrap(),
            req_max
        );

        // Over-max (65 items) rejected on encode, encode_slices, and decode
        let req_over = BatchCreateWriteCloseReq {
            vol_id: 2,
            items: (0..=BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS)
                .map(|i| BatchCreateWriteCloseItem {
                    rel_path: format!("f_{i}"),
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    write_close_flags: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: Vec::new(),
                })
                .collect(),
        };
        assert!(matches!(
            req_over.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));
        let over_slices: Vec<BatchCreateWriteCloseSlice<'_>> = req_over
            .items
            .iter()
            .map(|it| BatchCreateWriteCloseSlice {
                rel_path: &it.rel_path,
                mode: it.mode,
                flags: it.flags,
                write_close_flags: it.write_close_flags,
                mtime_sec: it.mtime_sec,
                mtime_nsec: it.mtime_nsec,
                data: &it.data,
            })
            .collect();
        assert!(matches!(
            BatchCreateWriteCloseReq::encode_slices(2, &over_slices),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_req_count = Vec::new();
        bad_req_count.extend_from_slice(&2u32.to_le_bytes());
        bad_req_count.extend_from_slice(&((BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS + 1) as u16).to_le_bytes());
        assert!(matches!(
            BatchCreateWriteCloseReq::decode(&bad_req_count),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Total payload > MAX_PAYLOAD_LEN rejected on encode, encode_slices, and decode
        let huge_data = vec![0u8; MAX_PAYLOAD_LEN as usize];
        let huge_req = BatchCreateWriteCloseReq {
            vol_id: 1,
            items: vec![BatchCreateWriteCloseItem {
                rel_path: "huge".into(),
                mode: 0o644,
                flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                write_close_flags: WRITE_CLOSE_HAS_DATA,
                mtime_sec: 0,
                mtime_nsec: 0,
                data: huge_data,
            }],
        };
        assert!(matches!(
            huge_req.encode(),
            Err(ProtoError::PayloadTooLarge(_))
        ));
        assert!(matches!(
            BatchCreateWriteCloseReq::encode_slices(
                1,
                &[BatchCreateWriteCloseSlice {
                    rel_path: "huge",
                    mode: 0o644,
                    flags: PROTO_O_WRONLY | PROTO_O_CREAT,
                    write_close_flags: WRITE_CLOSE_HAS_DATA,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: huge_req.items[0].data.as_slice(),
                }]
            ),
            Err(ProtoError::PayloadTooLarge(_))
        ));
        let oversized_wire = vec![0u8; MAX_PAYLOAD_LEN as usize + 1];
        assert!(matches!(
            BatchCreateWriteCloseReq::decode(&oversized_wire),
            Err(ProtoError::PayloadTooLarge(_))
        ));

        // Path exceeding u16::MAX rejected on encode_slices
        let too_long_str = "a".repeat(u16::MAX as usize + 1);
        assert!(matches!(
            BatchCreateWriteCloseReq::encode_slices(
                1,
                &[BatchCreateWriteCloseSlice {
                    rel_path: &too_long_str,
                    mode: 0o644,
                    flags: 0,
                    write_close_flags: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: &[],
                }]
            ),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Malformed / truncated requests and bogus data_len = u32::MAX (no OOM)
        assert!(matches!(
            BatchCreateWriteCloseReq::decode(&empty_bytes[..5]),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bogus_data_len = Vec::new();
        bogus_data_len.extend_from_slice(&1u32.to_le_bytes());
        bogus_data_len.extend_from_slice(&1u16.to_le_bytes());
        put_str16(&mut bogus_data_len, "a").unwrap();
        bogus_data_len.extend_from_slice(&0o644u32.to_le_bytes());
        bogus_data_len.extend_from_slice(&0u32.to_le_bytes());
        bogus_data_len.extend_from_slice(&0u32.to_le_bytes());
        bogus_data_len.extend_from_slice(&0i64.to_le_bytes());
        bogus_data_len.extend_from_slice(&0u32.to_le_bytes());
        bogus_data_len.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            BatchCreateWriteCloseReq::decode(&bogus_data_len),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Invalid UTF-8 path in request
        let mut bad_utf8_req = Vec::new();
        bad_utf8_req.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8_req.extend_from_slice(&1u16.to_le_bytes());
        bad_utf8_req.extend_from_slice(&2u16.to_le_bytes());
        bad_utf8_req.extend_from_slice(&[0xFF, 0xFE]);
        bad_utf8_req.extend_from_slice(&[0u8; 28]);
        assert!(matches!(
            BatchCreateWriteCloseReq::decode(&bad_utf8_req),
            Err(ProtoError::InvalidUtf8)
        ));

        // BatchCreateWriteCloseResp: empty, mixed success + error, max (64)
        let resp_empty = BatchCreateWriteCloseResp { results: vec![] };
        let resp_empty_bytes = resp_empty.encode().unwrap();
        assert_eq!(resp_empty_bytes.len(), 2);
        assert_eq!(
            BatchCreateWriteCloseResp::decode(&resp_empty_bytes).unwrap(),
            resp_empty
        );

        let attr1 = sample_attr();
        let mut attr2 = sample_attr();
        attr2.ino = 999;
        attr2.size = 0;

        let resp_mixed = BatchCreateWriteCloseResp {
            results: vec![
                BatchCreateWriteCloseResult {
                    errno: 0,
                    attr: Some(attr1),
                },
                BatchCreateWriteCloseResult {
                    errno: 17, // EEXIST
                    attr: None,
                },
                BatchCreateWriteCloseResult {
                    errno: 0,
                    attr: Some(attr2),
                },
            ],
        };
        let resp_mixed_bytes = resp_mixed.encode().unwrap();
        assert_eq!(
            resp_mixed_bytes.len(),
            2 + (4 + StatAttr::ENCODED_LEN) + 4 + (4 + StatAttr::ENCODED_LEN)
        );
        assert_eq!(
            BatchCreateWriteCloseResp::decode(&resp_mixed_bytes).unwrap(),
            resp_mixed
        );

        // Error item with Some(attr) still encodes 0 extra bytes and decodes as attr = None
        let resp_err_with_attr = BatchCreateWriteCloseResp {
            results: vec![BatchCreateWriteCloseResult {
                errno: 13, // EACCES
                attr: Some(attr1),
            }],
        };
        let err_with_attr_bytes = resp_err_with_attr.encode().unwrap();
        assert_eq!(err_with_attr_bytes.len(), 2 + 4);
        let decoded_err = BatchCreateWriteCloseResp::decode(&err_with_attr_bytes).unwrap();
        assert_eq!(decoded_err.results[0].errno, 13);
        assert_eq!(decoded_err.results[0].attr, None);

        // Success item missing StatAttr rejected on encode
        let resp_missing_attr = BatchCreateWriteCloseResp {
            results: vec![BatchCreateWriteCloseResult {
                errno: 0,
                attr: None,
            }],
        };
        assert!(matches!(
            resp_missing_attr.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Max boundary (64 results)
        let resp_max = BatchCreateWriteCloseResp {
            results: (0..BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS)
                .map(|i| {
                    if i % 2 == 0 {
                        BatchCreateWriteCloseResult {
                            errno: 0,
                            attr: Some(attr1),
                        }
                    } else {
                        BatchCreateWriteCloseResult {
                            errno: 2,
                            attr: None,
                        }
                    }
                })
                .collect(),
        };
        assert_eq!(
            BatchCreateWriteCloseResp::decode(&resp_max.encode().unwrap()).unwrap(),
            resp_max
        );

        // Over-max (65 results) rejected on encode and decode
        let resp_over = BatchCreateWriteCloseResp {
            results: (0..=BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS)
                .map(|_| BatchCreateWriteCloseResult {
                    errno: 2,
                    attr: None,
                })
                .collect(),
        };
        assert!(matches!(
            resp_over.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));
        let mut bad_resp_count = Vec::new();
        bad_resp_count
            .extend_from_slice(&((BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS + 1) as u16).to_le_bytes());
        assert!(matches!(
            BatchCreateWriteCloseResp::decode(&bad_resp_count),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Truncated StatAttr on success result rejected on decode
        let mut trunc_attr = Vec::new();
        trunc_attr.extend_from_slice(&1u16.to_le_bytes());
        trunc_attr.extend_from_slice(&0i32.to_le_bytes());
        trunc_attr.extend_from_slice(&[0u8; StatAttr::ENCODED_LEN - 1]);
        assert!(matches!(
            BatchCreateWriteCloseResp::decode(&trunc_attr),
            Err(ProtoError::MalformedPayload(_))
        ));

        // Oversized response rejected on decode
        assert!(matches!(
            BatchCreateWriteCloseResp::decode(&oversized_wire),
            Err(ProtoError::PayloadTooLarge(_))
        ));
    }

    #[test]
    fn file_kind_mode_and_dirent_mappings() {
        let cases = [
            (FileKind::Regular, 1u8, 0o100000u32, 8u32),
            (FileKind::Directory, 2, 0o040000, 4),
            (FileKind::Symlink, 3, 0o120000, 10),
            (FileKind::BlockDevice, 4, 0o060000, 6),
            (FileKind::CharDevice, 5, 0o020000, 2),
            (FileKind::Fifo, 6, 0o010000, 1),
            (FileKind::Socket, 7, 0o140000, 12),
        ];
        for (kind, raw, mode_type, dirent_type) in cases {
            assert_eq!(FileKind::try_from(raw).unwrap(), kind);
            assert_eq!(kind.to_mode_type(), mode_type);
            assert_eq!(FileKind::from_mode(mode_type | 0o755), Some(kind));
            assert_eq!(kind.to_dirent_type(), dirent_type);
        }

        // Unknown file type bits return None
        for unknown_mode in [0u32, 0o000644, 0o030000, 0o050000, 0o170000] {
            assert_eq!(FileKind::from_mode(unknown_mode), None);
        }
        assert!(matches!(
            FileKind::try_from(8),
            Err(ProtoError::InvalidFileKind(8))
        ));
    }

    #[test]
    fn statfs_req_write_resp_and_readlink_resp_roundtrips() {
        let sf_req = StatfsReq { vol_id: 0xDEAD_BEEF };
        let sf_bytes = sf_req.encode();
        assert_eq!(sf_bytes.len(), StatfsReq::ENCODED_LEN);
        assert_eq!(StatfsReq::decode(&sf_bytes).unwrap(), sf_req);
        assert!(matches!(
            StatfsReq::decode(&sf_bytes[..3]),
            Err(ProtoError::MalformedPayload(_))
        ));

        let wr_resp = WriteResp { written: 131_072 };
        let wr_bytes = wr_resp.encode();
        assert_eq!(wr_bytes.len(), WriteResp::ENCODED_LEN);
        assert_eq!(WriteResp::decode(&wr_bytes).unwrap(), wr_resp);
        assert!(matches!(
            WriteResp::decode(&wr_bytes[..3]),
            Err(ProtoError::MalformedPayload(_))
        ));

        for target in ["", "../dir/file.txt", "unicode_\u{65e5}\u{672c}\u{8a9e}"] {
            let rl = ReadlinkResp {
                target: target.to_string(),
            };
            let bytes = rl.encode().unwrap();
            assert_eq!(ReadlinkResp::decode(&bytes).unwrap(), rl);
        }
        // Truncated ReadlinkResp and invalid UTF-8
        assert!(matches!(
            ReadlinkResp::decode(&[0x05, 0x00, b'a', b'b']),
            Err(ProtoError::MalformedPayload(_))
        ));
        assert!(matches!(
            ReadlinkResp::decode(&[0x02, 0x00, 0xFF, 0xFE]),
            Err(ProtoError::InvalidUtf8)
        ));
        let too_long_rl = ReadlinkResp {
            target: "x".repeat(u16::MAX as usize + 1),
        };
        assert!(matches!(
            too_long_rl.encode(),
            Err(ProtoError::MalformedPayload(_))
        ));
    }

    #[test]
    fn open_flag_translations_auxiliary_bits() {
        assert_eq!(linux_to_proto_open_flags(0), PROTO_O_RDONLY);
        assert_eq!(linux_to_proto_open_flags(LINUX_O_RDWR), PROTO_O_RDWR);

        let all_aux = LINUX_O_NONBLOCK
            | LINUX_O_SYNC
            | LINUX_O_NOFOLLOW
            | LINUX_O_DIRECTORY
            | LINUX_O_DIRECT
            | LINUX_O_EXCL;
        let proto = linux_to_proto_open_flags(all_aux);
        assert_ne!(proto & PROTO_O_NONBLOCK, 0);
        assert_ne!(proto & PROTO_O_SYNC, 0);
        assert_ne!(proto & PROTO_O_NOFOLLOW, 0);
        assert_ne!(proto & PROTO_O_DIRECTORY, 0);
        assert_ne!(proto & PROTO_O_DIRECT, 0);
        assert_ne!(proto & PROTO_O_EXCL, 0);

        // O_DSYNC alone also maps to PROTO_O_SYNC -> DARWIN_O_SYNC
        let dsync_proto = linux_to_proto_open_flags(LINUX_O_DSYNC);
        assert_eq!(dsync_proto, PROTO_O_SYNC);
        assert_eq!(proto_to_darwin_open_flags(dsync_proto, true), DARWIN_O_SYNC);
        assert_eq!(linux_to_darwin_open_flags(LINUX_O_DSYNC, false), DARWIN_O_SYNC);

        // Individual Darwin translations
        assert_eq!(
            linux_to_darwin_open_flags(LINUX_O_NONBLOCK, true),
            DARWIN_O_NONBLOCK
        );
        assert_eq!(linux_to_darwin_open_flags(LINUX_O_SYNC, true), DARWIN_O_SYNC);
        assert_eq!(
            linux_to_darwin_open_flags(LINUX_O_NOFOLLOW, true),
            DARWIN_O_NOFOLLOW
        );
        assert_eq!(
            linux_to_darwin_open_flags(LINUX_O_DIRECTORY, true),
            DARWIN_O_DIRECTORY
        );
        assert_eq!(linux_to_darwin_open_flags(LINUX_O_EXCL, true), DARWIN_O_EXCL);
        // O_DIRECT has no Darwin open(2) bit (handled via F_NOCACHE); must not set unknown bits
        assert_eq!(
            linux_to_darwin_open_flags(LINUX_O_DIRECT, true),
            DARWIN_O_RDONLY
        );
        // Combined auxiliary flags
        let darwin_all = proto_to_darwin_open_flags(proto, false);
        assert_eq!(
            darwin_all,
            DARWIN_O_NONBLOCK
                | DARWIN_O_SYNC
                | DARWIN_O_NOFOLLOW
                | DARWIN_O_DIRECTORY
                | DARWIN_O_EXCL
        );
    }

    #[test]
    fn darwin_to_linux_errno_unknown_and_negative_fallback() {
        for val in [-1, -2, -35, i32::MIN, 107, 200, 999, i32::MAX] {
            assert_eq!(
                darwin_to_linux_errno(val),
                5,
                "expected EIO (5) fallback for darwin_err={val}"
            );
        }
    }
}
