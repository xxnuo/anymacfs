use std::io::IoSlice;

use bytes::{BufMut, Bytes, BytesMut};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: u16 = 0x414D; // "AM"
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 24;
pub const MAX_PAYLOAD_LEN: u32 = 16 * 1024 * 1024; // 16 MiB

// Frame header flags
pub const FLAG_RESPONSE: u32 = 1 << 0;
pub const FLAG_ERROR: u32 = 1 << 1;
pub const FLAG_READONLY: u32 = 1 << 2;
pub const FLAG_DIRECT_IO: u32 = 1 << 3;

// Control opcodes (0x01..=0x1F)
pub const OP_AUTH: u8 = 0x01;
pub const OP_PING: u8 = 0x02;
pub const OP_LIST_DISKS: u8 = 0x03;
pub const OP_UNLOCK_VOLUME: u8 = 0x04;
pub const OP_MOUNT_VOLUMES: u8 = 0x05;
pub const OP_UNMOUNT_ALL: u8 = 0x06;
pub const OP_FSCK_CHECK: u8 = 0x07;
pub const OP_SHELL_PTY: u8 = 0x08;
pub const OP_SYNC_ALL: u8 = 0x09;
pub const OP_SHELL_RESIZE: u8 = 0x0A;
pub const OP_SHELL_EXIT: u8 = 0x0B;
pub const OP_RESCAN_DISKS: u8 = 0x0C;
pub const OP_LIST_SNAPSHOTS: u8 = 0x0D;
pub const OP_MOUNT_SNAPSHOT: u8 = 0x0E;
pub const OP_SHUTDOWN: u8 = 0x0F;
pub const OP_PREPARE_SNAPSHOT: u8 = 0x10;
pub const OP_CREATE_SNAPSHOT: u8 = 0x11;
pub const OP_PROBE_DISK_SLOT: u8 = 0x12;
pub const OP_UNMOUNT_DISK: u8 = 0x13;
pub const OP_SYNC_VOLUMES: u8 = 0x14;

// Data-plane node/metadata opcodes (0x20..=0x2F)
pub const OP_LOOKUP: u8 = 0x20;
pub const OP_GETATTR: u8 = 0x21;
pub const OP_SETATTR: u8 = 0x22;
pub const OP_READLINK: u8 = 0x23;
pub const OP_SYMLINK: u8 = 0x24;
pub const OP_MKNOD: u8 = 0x25;
pub const OP_MKDIR: u8 = 0x26;
pub const OP_UNLINK: u8 = 0x27;
pub const OP_RMDIR: u8 = 0x28;
pub const OP_RENAME: u8 = 0x29;
pub const OP_LINK: u8 = 0x2A;
pub const OP_STATFS: u8 = 0x2B;
pub const OP_BATCH_UNLINK: u8 = 0x2C;

// Data-plane file I/O opcodes (0x30..=0x3F)
pub const OP_OPEN: u8 = 0x30;
pub const OP_READ: u8 = 0x31;
pub const OP_WRITE: u8 = 0x32;
pub const OP_FLUSH: u8 = 0x33;
pub const OP_RELEASE: u8 = 0x34;
pub const OP_FSYNC: u8 = 0x35;
pub const OP_FALLOCATE: u8 = 0x36;
pub const OP_COPY_FILE_RANGE: u8 = 0x37;
pub const OP_WRITE_CLOSE: u8 = 0x38;
pub const OP_BATCH_RELEASE: u8 = 0x39;
pub const OP_BATCH_WRITE_CLOSE: u8 = 0x3A;
pub const OP_BATCH_CREATE_WRITE_CLOSE: u8 = 0x3B;

// Data-plane directory opcodes (0x40..=0x47)
pub const OP_OPENDIR: u8 = 0x40;
pub const OP_READDIRPLUS: u8 = 0x41;
pub const OP_RELEASEDIR: u8 = 0x42;
pub const OP_BATCH_OPENDIR: u8 = 0x43;

// Data-plane xattr opcodes (0x48..=0x4F)
pub const OP_GETXATTR: u8 = 0x48;
pub const OP_LISTXATTR: u8 = 0x49;
pub const OP_SETXATTR: u8 = 0x4A;
pub const OP_REMOVEXATTR: u8 = 0x4B;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("invalid frame magic: 0x{0:04X}")]
    InvalidMagic(u16),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown opcode: 0x{0:02X}")]
    UnknownOpcode(u8),
    #[error("invalid channel role: {0}")]
    InvalidChannelRole(u8),
    #[error("invalid file kind: {0}")]
    InvalidFileKind(u8),
    #[error("payload too large: {0} bytes (max {MAX_PAYLOAD_LEN})")]
    PayloadTooLarge(u32),
    #[error("payload length mismatch: header={header}, actual={actual}")]
    LengthMismatch { header: u32, actual: usize },
    #[error("truncated or malformed payload: {0}")]
    MalformedPayload(&'static str),
    #[error("invalid utf-8 string in payload")]
    InvalidUtf8,
    #[error("json codec error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Opcode {
    Auth = OP_AUTH,
    Ping = OP_PING,
    ListDisks = OP_LIST_DISKS,
    UnlockVolume = OP_UNLOCK_VOLUME,
    MountVolumes = OP_MOUNT_VOLUMES,
    UnmountAll = OP_UNMOUNT_ALL,
    FsckCheck = OP_FSCK_CHECK,
    ShellPty = OP_SHELL_PTY,
    SyncAll = OP_SYNC_ALL,
    ShellResize = OP_SHELL_RESIZE,
    ShellExit = OP_SHELL_EXIT,
    RescanDisks = OP_RESCAN_DISKS,
    ListSnapshots = OP_LIST_SNAPSHOTS,
    MountSnapshot = OP_MOUNT_SNAPSHOT,
    Shutdown = OP_SHUTDOWN,
    PrepareSnapshot = OP_PREPARE_SNAPSHOT,
    CreateSnapshot = OP_CREATE_SNAPSHOT,
    ProbeDiskSlot = OP_PROBE_DISK_SLOT,
    UnmountDisk = OP_UNMOUNT_DISK,
    SyncVolumes = OP_SYNC_VOLUMES,

    Lookup = OP_LOOKUP,
    Getattr = OP_GETATTR,
    Setattr = OP_SETATTR,
    Readlink = OP_READLINK,
    Symlink = OP_SYMLINK,
    Mknod = OP_MKNOD,
    Mkdir = OP_MKDIR,
    Unlink = OP_UNLINK,
    Rmdir = OP_RMDIR,
    Rename = OP_RENAME,
    Link = OP_LINK,
    Statfs = OP_STATFS,
    BatchUnlink = OP_BATCH_UNLINK,

    Open = OP_OPEN,
    Read = OP_READ,
    Write = OP_WRITE,
    Flush = OP_FLUSH,
    Release = OP_RELEASE,
    Fsync = OP_FSYNC,
    Fallocate = OP_FALLOCATE,
    CopyFileRange = OP_COPY_FILE_RANGE,
    WriteClose = OP_WRITE_CLOSE,
    BatchRelease = OP_BATCH_RELEASE,
    BatchWriteClose = OP_BATCH_WRITE_CLOSE,
    BatchCreateWriteClose = OP_BATCH_CREATE_WRITE_CLOSE,

    Opendir = OP_OPENDIR,
    Readdirplus = OP_READDIRPLUS,
    Releasedir = OP_RELEASEDIR,
    BatchOpendir = OP_BATCH_OPENDIR,

    Getxattr = OP_GETXATTR,
    Listxattr = OP_LISTXATTR,
    Setxattr = OP_SETXATTR,
    Removexattr = OP_REMOVEXATTR,
}

impl Opcode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn is_control(self) -> bool {
        (self as u8) <= 0x1F
    }

    #[inline]
    pub const fn is_data(self) -> bool {
        let v = self as u8;
        v >= 0x20 && v <= 0x4F
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auth => "AUTH",
            Self::Ping => "PING",
            Self::ListDisks => "LIST_DISKS",
            Self::UnlockVolume => "UNLOCK_VOLUME",
            Self::MountVolumes => "MOUNT_VOLUMES",
            Self::UnmountAll => "UNMOUNT_ALL",
            Self::FsckCheck => "FSCK_CHECK",
            Self::ShellPty => "SHELL_PTY",
            Self::SyncAll => "SYNC_ALL",
            Self::ShellResize => "SHELL_RESIZE",
            Self::ShellExit => "SHELL_EXIT",
            Self::RescanDisks => "RESCAN_DISKS",
            Self::ListSnapshots => "LIST_SNAPSHOTS",
            Self::MountSnapshot => "MOUNT_SNAPSHOT",
            Self::Shutdown => "SHUTDOWN",
            Self::PrepareSnapshot => "PREPARE_SNAPSHOT",
            Self::CreateSnapshot => "CREATE_SNAPSHOT",
            Self::ProbeDiskSlot => "PROBE_DISK_SLOT",
            Self::UnmountDisk => "UNMOUNT_DISK",
            Self::SyncVolumes => "SYNC_VOLUMES",

            Self::Lookup => "LOOKUP",
            Self::Getattr => "GETATTR",
            Self::Setattr => "SETATTR",
            Self::Readlink => "READLINK",
            Self::Symlink => "SYMLINK",
            Self::Mknod => "MKNOD",
            Self::Mkdir => "MKDIR",
            Self::Unlink => "UNLINK",
            Self::Rmdir => "RMDIR",
            Self::Rename => "RENAME",
            Self::Link => "LINK",
            Self::Statfs => "STATFS",
            Self::BatchUnlink => "BATCH_UNLINK",

            Self::Open => "OPEN",
            Self::Read => "READ",
            Self::Write => "WRITE",
            Self::Flush => "FLUSH",
            Self::Release => "RELEASE",
            Self::Fsync => "FSYNC",
            Self::Fallocate => "FALLOCATE",
            Self::CopyFileRange => "COPY_FILE_RANGE",
            Self::WriteClose => "WRITE_CLOSE",
            Self::BatchRelease => "BATCH_RELEASE",
            Self::BatchWriteClose => "BATCH_WRITE_CLOSE",
            Self::BatchCreateWriteClose => "BATCH_CREATE_WRITE_CLOSE",

            Self::Opendir => "OPENDIR",
            Self::Readdirplus => "READDIRPLUS",
            Self::Releasedir => "RELEASEDIR",
            Self::BatchOpendir => "BATCH_OPENDIR",

            Self::Getxattr => "GETXATTR",
            Self::Listxattr => "LISTXATTR",
            Self::Setxattr => "SETXATTR",
            Self::Removexattr => "REMOVEXATTR",
        }
    }
}

impl From<Opcode> for u8 {
    #[inline]
    fn from(op: Opcode) -> Self {
        op as u8
    }
}

impl TryFrom<u8> for Opcode {
    type Error = ProtoError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            OP_AUTH => Ok(Self::Auth),
            OP_PING => Ok(Self::Ping),
            OP_LIST_DISKS => Ok(Self::ListDisks),
            OP_UNLOCK_VOLUME => Ok(Self::UnlockVolume),
            OP_MOUNT_VOLUMES => Ok(Self::MountVolumes),
            OP_UNMOUNT_ALL => Ok(Self::UnmountAll),
            OP_FSCK_CHECK => Ok(Self::FsckCheck),
            OP_SHELL_PTY => Ok(Self::ShellPty),
            OP_SYNC_ALL => Ok(Self::SyncAll),
            OP_SHELL_RESIZE => Ok(Self::ShellResize),
            OP_SHELL_EXIT => Ok(Self::ShellExit),
            OP_RESCAN_DISKS => Ok(Self::RescanDisks),
            OP_LIST_SNAPSHOTS => Ok(Self::ListSnapshots),
            OP_MOUNT_SNAPSHOT => Ok(Self::MountSnapshot),
            OP_SHUTDOWN => Ok(Self::Shutdown),
            OP_PREPARE_SNAPSHOT => Ok(Self::PrepareSnapshot),
            OP_CREATE_SNAPSHOT => Ok(Self::CreateSnapshot),
            OP_PROBE_DISK_SLOT => Ok(Self::ProbeDiskSlot),
            OP_UNMOUNT_DISK => Ok(Self::UnmountDisk),
            OP_SYNC_VOLUMES => Ok(Self::SyncVolumes),

            OP_LOOKUP => Ok(Self::Lookup),
            OP_GETATTR => Ok(Self::Getattr),
            OP_SETATTR => Ok(Self::Setattr),
            OP_READLINK => Ok(Self::Readlink),
            OP_SYMLINK => Ok(Self::Symlink),
            OP_MKNOD => Ok(Self::Mknod),
            OP_MKDIR => Ok(Self::Mkdir),
            OP_UNLINK => Ok(Self::Unlink),
            OP_RMDIR => Ok(Self::Rmdir),
            OP_RENAME => Ok(Self::Rename),
            OP_LINK => Ok(Self::Link),
            OP_STATFS => Ok(Self::Statfs),
            OP_BATCH_UNLINK => Ok(Self::BatchUnlink),

            OP_OPEN => Ok(Self::Open),
            OP_READ => Ok(Self::Read),
            OP_WRITE => Ok(Self::Write),
            OP_FLUSH => Ok(Self::Flush),
            OP_RELEASE => Ok(Self::Release),
            OP_FSYNC => Ok(Self::Fsync),
            OP_FALLOCATE => Ok(Self::Fallocate),
            OP_COPY_FILE_RANGE => Ok(Self::CopyFileRange),
            OP_WRITE_CLOSE => Ok(Self::WriteClose),
            OP_BATCH_RELEASE => Ok(Self::BatchRelease),
            OP_BATCH_WRITE_CLOSE => Ok(Self::BatchWriteClose),
            OP_BATCH_CREATE_WRITE_CLOSE => Ok(Self::BatchCreateWriteClose),

            OP_OPENDIR => Ok(Self::Opendir),
            OP_READDIRPLUS => Ok(Self::Readdirplus),
            OP_RELEASEDIR => Ok(Self::Releasedir),
            OP_BATCH_OPENDIR => Ok(Self::BatchOpendir),

            OP_GETXATTR => Ok(Self::Getxattr),
            OP_LISTXATTR => Ok(Self::Listxattr),
            OP_SETXATTR => Ok(Self::Setxattr),
            OP_REMOVEXATTR => Ok(Self::Removexattr),

            other => Err(ProtoError::UnknownOpcode(other)),
        }
    }
}

/// 24-byte fixed little-endian RPC frame header.
///
/// Wire layout:
/// - `[0..2]`: `magic` (`0x414D` LE)
/// - `[2]`: `version` (`1`)
/// - `[3]`: `opcode` (`Opcode`)
/// - `[4..8]`: `flags` (`u32` LE)
/// - `[8..16]`: `request_id` (`u64` LE)
/// - `[16..20]`: `payload_len` (`u32` LE, <= `MAX_PAYLOAD_LEN`)
/// - `[20..24]`: `status_or_aux` (`i32` LE)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub magic: u16,
    pub version: u8,
    pub opcode: Opcode,
    pub flags: u32,
    pub request_id: u64,
    pub payload_len: u32,
    pub status_or_aux: i32,
}

impl FrameHeader {
    #[inline]
    pub const fn new(
        opcode: Opcode,
        flags: u32,
        request_id: u64,
        payload_len: u32,
        status_or_aux: i32,
    ) -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            opcode,
            flags,
            request_id,
            payload_len,
            status_or_aux,
        }
    }

    #[inline]
    pub const fn request(opcode: Opcode, request_id: u64, payload_len: u32, aux: i32) -> Self {
        Self::new(opcode, 0, request_id, payload_len, aux)
    }

    #[inline]
    pub const fn response(opcode: Opcode, request_id: u64, payload_len: u32, status: i32) -> Self {
        Self::new(opcode, FLAG_RESPONSE, request_id, payload_len, status)
    }

    #[inline]
    pub const fn error(opcode: Opcode, request_id: u64, errno: i32) -> Self {
        Self::new(
            opcode,
            FLAG_RESPONSE | FLAG_ERROR,
            request_id,
            0,
            errno,
        )
    }

    #[inline]
    pub const fn is_response(&self) -> bool {
        (self.flags & FLAG_RESPONSE) != 0
    }

    #[inline]
    pub const fn is_error(&self) -> bool {
        (self.flags & FLAG_ERROR) != 0
    }

    #[inline]
    pub const fn is_readonly(&self) -> bool {
        (self.flags & FLAG_READONLY) != 0
    }

    #[inline]
    pub const fn is_direct_io(&self) -> bool {
        (self.flags & FLAG_DIRECT_IO) != 0
    }

    #[inline]
    pub fn encode(&self, dst: &mut [u8; HEADER_LEN]) {
        dst[0..2].copy_from_slice(&self.magic.to_le_bytes());
        dst[2] = self.version;
        dst[3] = self.opcode.as_u8();
        dst[4..8].copy_from_slice(&self.flags.to_le_bytes());
        dst[8..16].copy_from_slice(&self.request_id.to_le_bytes());
        dst[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        dst[20..24].copy_from_slice(&self.status_or_aux.to_le_bytes());
    }

    #[inline]
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut buf = [0u8; HEADER_LEN];
        self.encode(&mut buf);
        buf
    }

    #[inline]
    pub fn encode_into(&self, dst: &mut BytesMut) {
        dst.reserve(HEADER_LEN);
        dst.put_u16_le(self.magic);
        dst.put_u8(self.version);
        dst.put_u8(self.opcode.as_u8());
        dst.put_u32_le(self.flags);
        dst.put_u64_le(self.request_id);
        dst.put_u32_le(self.payload_len);
        dst.put_i32_le(self.status_or_aux);
    }

    #[inline]
    pub fn decode(src: &[u8; HEADER_LEN]) -> Result<Self, ProtoError> {
        let magic = u16::from_le_bytes([src[0], src[1]]);
        if magic != MAGIC {
            return Err(ProtoError::InvalidMagic(magic));
        }
        let version = src[2];
        if version != VERSION {
            return Err(ProtoError::UnsupportedVersion(version));
        }
        let opcode = Opcode::try_from(src[3])?;
        let flags = u32::from_le_bytes([src[4], src[5], src[6], src[7]]);
        let request_id = u64::from_le_bytes([
            src[8], src[9], src[10], src[11], src[12], src[13], src[14], src[15],
        ]);
        let payload_len = u32::from_le_bytes([src[16], src[17], src[18], src[19]]);
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(ProtoError::PayloadTooLarge(payload_len));
        }
        let status_or_aux = i32::from_le_bytes([src[20], src[21], src[22], src[23]]);

        Ok(Self {
            magic,
            version,
            opcode,
            flags,
            request_id,
            payload_len,
            status_or_aux,
        })
    }

    #[inline]
    pub fn decode_slice(src: &[u8]) -> Result<Self, ProtoError> {
        let arr: &[u8; HEADER_LEN] = src
            .get(..HEADER_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::MalformedPayload("frame header shorter than 24 bytes"))?;
        Self::decode(arr)
    }
}

/// Reads and validates a 24-byte frame header from an async reader.
pub async fn read_frame_header<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<FrameHeader, ProtoError> {
    let mut hdr = [0u8; HEADER_LEN];
    reader.read_exact(&mut hdr).await?;
    FrameHeader::decode(&hdr)
}

/// Reads a complete frame (header + payload) into a newly allocated `Bytes`.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(FrameHeader, Bytes), ProtoError> {
    let header = read_frame_header(reader).await?;
    let len = header.payload_len as usize;
    if len == 0 {
        return Ok((header, Bytes::new()));
    }
    let mut buf = Vec::new();
    read_payload_into(reader, &mut buf, len).await?;
    Ok((header, Bytes::from(buf)))
}

/// Reads exactly `len` bytes into `buf` (cleared first) without zero-filling the destination:
/// bytes are received directly into spare capacity. Never reads past `len` bytes.
pub async fn read_payload_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    len: usize,
) -> std::io::Result<()> {
    buf.clear();
    if len == 0 {
        return Ok(());
    }
    buf.reserve(len);
    while buf.len() < len {
        let remaining = len - buf.len();
        let mut limited = (&mut *buf).limit(remaining);
        let n = reader.read_buf(&mut limited).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading frame payload",
            ));
        }
    }
    Ok(())
}

/// Reads and discards exactly `len` payload bytes using a small stack scratch buffer.
pub async fn discard_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    mut len: usize,
) -> std::io::Result<()> {
    let mut scratch = [0u8; 8192];
    while len > 0 {
        let take = len.min(scratch.len());
        reader.read_exact(&mut scratch[..take]).await?;
        len -= take;
    }
    Ok(())
}

/// Reads a complete frame into a caller-provided reusable buffer (zero extra heap allocations
/// when `buf` already has sufficient capacity, and no zero-fill of the payload region).
pub async fn read_frame_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<FrameHeader, ProtoError> {
    let header = read_frame_header(reader).await?;
    read_payload_into(reader, buf, header.payload_len as usize).await?;
    Ok(header)
}

/// Writes a frame header followed by a single payload slice using vectored I/O (zero payload copy).
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &FrameHeader,
    payload: &[u8],
) -> Result<(), ProtoError> {
    if header.payload_len > MAX_PAYLOAD_LEN {
        return Err(ProtoError::PayloadTooLarge(header.payload_len));
    }
    if payload.len() != header.payload_len as usize {
        return Err(ProtoError::LengthMismatch {
            header: header.payload_len,
            actual: payload.len(),
        });
    }

    let hdr_bytes = header.to_bytes();
    if payload.is_empty() {
        writer.write_all(&hdr_bytes).await?;
        return Ok(());
    }

    let mut slices = [&hdr_bytes[..], payload];
    write_all_vectored(writer, &mut slices).await?;
    Ok(())
}

/// Writes a frame header followed by multiple payload slices using vectored I/O without
/// concatenating or copying the payload buffers.
pub async fn write_frame_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &FrameHeader,
    payload_slices: &[&[u8]],
) -> Result<(), ProtoError> {
    if header.payload_len > MAX_PAYLOAD_LEN {
        return Err(ProtoError::PayloadTooLarge(header.payload_len));
    }
    let total: usize = payload_slices.iter().map(|s| s.len()).sum();
    if total != header.payload_len as usize {
        return Err(ProtoError::LengthMismatch {
            header: header.payload_len,
            actual: total,
        });
    }

    let hdr_bytes = header.to_bytes();
    if total == 0 {
        writer.write_all(&hdr_bytes).await?;
        return Ok(());
    }

    let mut all_slices: Vec<&[u8]> = Vec::with_capacity(1 + payload_slices.len());
    all_slices.push(&hdr_bytes);
    all_slices.extend_from_slice(payload_slices);
    write_all_vectored(writer, &mut all_slices).await?;
    Ok(())
}

/// Writes every byte of `slices` using vectored I/O (`writev`), advancing across partial writes.
/// Handles an arbitrary number of slices by issuing windows of up to 64 `IoSlice`s.
pub async fn write_all_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    slices: &mut [&[u8]],
) -> std::io::Result<()> {
    const WINDOW: usize = 64;
    let mut idx = 0;
    while idx < slices.len() {
        if slices[idx].is_empty() {
            idx += 1;
            continue;
        }
        let mut io_bufs: [IoSlice<'_>; WINDOW] = [IoSlice::new(&[]); WINDOW];
        let mut count = 0;
        for s in &slices[idx..] {
            if count == WINDOW {
                break;
            }
            if !s.is_empty() {
                io_bufs[count] = IoSlice::new(s);
                count += 1;
            }
        }
        let n = writer.write_vectored(&io_bufs[..count]).await?;

        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole frame",
            ));
        }

        let mut remaining = n;
        while idx < slices.len() && remaining > 0 {
            let len = slices[idx].len();
            if remaining >= len {
                remaining -= len;
                idx += 1;
            } else {
                slices[idx] = &slices[idx][remaining..];
                remaining = 0;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct PartialWriter {
        inner: Vec<u8>,
        max_chunk: usize,
    }

    impl AsyncWrite for PartialWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let n = buf.len().min(self.max_chunk);
            self.inner.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let mut remaining = self.max_chunk;
            let mut written = 0;
            for b in bufs {
                if remaining == 0 {
                    break;
                }
                let take = b.len().min(remaining);
                self.inner.extend_from_slice(&b[..take]);
                written += take;
                remaining -= take;
            }
            Poll::Ready(Ok(written))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn header_roundtrip_and_layout() {
        let hdr = FrameHeader::new(
            Opcode::Write,
            FLAG_DIRECT_IO | FLAG_READONLY,
            0x0102_0304_0506_0708,
            4096,
            -12,
        );
        let bytes = hdr.to_bytes();
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(&bytes[0..2], &MAGIC.to_le_bytes());
        assert_eq!(bytes[2], VERSION);
        assert_eq!(bytes[3], OP_WRITE);

        let decoded = FrameHeader::decode(&bytes).unwrap();
        assert_eq!(decoded, hdr);
        assert!(decoded.is_direct_io());
        assert!(decoded.is_readonly());
        assert!(!decoded.is_response());
        assert!(!decoded.is_error());
    }

    #[test]
    fn header_validation_errors() {
        let valid = FrameHeader::request(Opcode::Ping, 1, 0, 0).to_bytes();

        let mut bad_magic = valid;
        bad_magic[0] = 0x00;
        assert!(matches!(
            FrameHeader::decode(&bad_magic),
            Err(ProtoError::InvalidMagic(_))
        ));

        let mut bad_ver = valid;
        bad_ver[2] = 99;
        assert!(matches!(
            FrameHeader::decode(&bad_ver),
            Err(ProtoError::UnsupportedVersion(99))
        ));

        let mut bad_op = valid;
        bad_op[3] = 0xFE;
        assert!(matches!(
            FrameHeader::decode(&bad_op),
            Err(ProtoError::UnknownOpcode(0xFE))
        ));

        let mut too_big = valid;
        too_big[16..20].copy_from_slice(&(MAX_PAYLOAD_LEN + 1).to_le_bytes());
        assert!(matches!(
            FrameHeader::decode(&too_big),
            Err(ProtoError::PayloadTooLarge(_))
        ));

        assert!(matches!(
            FrameHeader::decode_slice(&valid[..23]),
            Err(ProtoError::MalformedPayload(_))
        ));
    }

    #[test]
    fn all_opcodes_roundtrip() {
        let opcodes = [
            OP_AUTH,
            OP_PING,
            OP_LIST_DISKS,
            OP_UNLOCK_VOLUME,
            OP_MOUNT_VOLUMES,
            OP_UNMOUNT_ALL,
            OP_FSCK_CHECK,
            OP_SHELL_PTY,
            OP_SYNC_ALL,
            OP_SHELL_RESIZE,
            OP_SHELL_EXIT,
            OP_RESCAN_DISKS,
            OP_LIST_SNAPSHOTS,
            OP_MOUNT_SNAPSHOT,
            OP_SHUTDOWN,
            OP_PREPARE_SNAPSHOT,
            OP_CREATE_SNAPSHOT,
            OP_PROBE_DISK_SLOT,
            OP_UNMOUNT_DISK,
            OP_SYNC_VOLUMES,
            OP_LOOKUP,
            OP_GETATTR,
            OP_SETATTR,
            OP_READLINK,
            OP_SYMLINK,
            OP_MKNOD,
            OP_MKDIR,
            OP_UNLINK,
            OP_RMDIR,
            OP_RENAME,
            OP_LINK,
            OP_STATFS,
            OP_BATCH_UNLINK,
            OP_OPEN,
            OP_READ,
            OP_WRITE,
            OP_FLUSH,
            OP_RELEASE,
            OP_FSYNC,
            OP_FALLOCATE,
            OP_COPY_FILE_RANGE,
            OP_WRITE_CLOSE,
            OP_BATCH_RELEASE,
            OP_BATCH_WRITE_CLOSE,
            OP_BATCH_CREATE_WRITE_CLOSE,
            OP_OPENDIR,
            OP_READDIRPLUS,
            OP_RELEASEDIR,
            OP_BATCH_OPENDIR,
            OP_GETXATTR,
            OP_LISTXATTR,
            OP_SETXATTR,
            OP_REMOVEXATTR,
        ];
        for raw in opcodes {
            let op = Opcode::try_from(raw).expect("opcode should decode");
            assert_eq!(op.as_u8(), raw);
            assert!(!op.name().is_empty());
            assert_ne!(op.is_control(), op.is_data());
        }

        for raw in [
            OP_LIST_SNAPSHOTS,
            OP_MOUNT_SNAPSHOT,
            OP_PREPARE_SNAPSHOT,
            OP_CREATE_SNAPSHOT,
            OP_PROBE_DISK_SLOT,
            OP_UNMOUNT_DISK,
            OP_SYNC_VOLUMES,
        ] {
            let op = Opcode::try_from(raw).unwrap();
            assert!(op.is_control());
            assert!(!op.is_data());
        }
        assert_eq!(Opcode::try_from(OP_PROBE_DISK_SLOT).unwrap(), Opcode::ProbeDiskSlot);
        assert_eq!(Opcode::ProbeDiskSlot.as_u8(), 0x12);
        assert_eq!(Opcode::ProbeDiskSlot.name(), "PROBE_DISK_SLOT");
        assert_eq!(Opcode::try_from(OP_UNMOUNT_DISK).unwrap(), Opcode::UnmountDisk);
        assert_eq!(Opcode::UnmountDisk.as_u8(), 0x13);
        assert_eq!(Opcode::UnmountDisk.name(), "UNMOUNT_DISK");
        assert_eq!(Opcode::try_from(OP_SYNC_VOLUMES).unwrap(), Opcode::SyncVolumes);
        assert_eq!(Opcode::SyncVolumes.as_u8(), 0x14);
        assert_eq!(Opcode::SyncVolumes.name(), "SYNC_VOLUMES");
        let cfr = Opcode::try_from(OP_COPY_FILE_RANGE).unwrap();
        assert_eq!(cfr, Opcode::CopyFileRange);
        assert!(cfr.is_data());
        assert!(!cfr.is_control());

        let wc = Opcode::try_from(OP_WRITE_CLOSE).unwrap();
        assert_eq!(wc, Opcode::WriteClose);
        assert!(wc.is_data());
        assert!(!wc.is_control());

        let br = Opcode::try_from(OP_BATCH_RELEASE).unwrap();
        assert_eq!(br, Opcode::BatchRelease);
        assert!(br.is_data());
        assert!(!br.is_control());

        let bwc = Opcode::try_from(OP_BATCH_WRITE_CLOSE).unwrap();
        assert_eq!(bwc, Opcode::BatchWriteClose);
        assert_eq!(bwc.as_u8(), 0x3A);
        assert!(bwc.is_data());
        assert!(!bwc.is_control());

        let bod = Opcode::try_from(OP_BATCH_OPENDIR).unwrap();
        assert_eq!(bod, Opcode::BatchOpendir);
        assert_eq!(bod.as_u8(), 0x43);
        assert!(bod.is_data());
        assert!(!bod.is_control());

        let bu = Opcode::try_from(OP_BATCH_UNLINK).unwrap();
        assert_eq!(bu, Opcode::BatchUnlink);
        assert_eq!(bu.as_u8(), 0x2C);
        assert_eq!(bu.name(), "BATCH_UNLINK");
        assert!(bu.is_data());
        assert!(!bu.is_control());

        let bcwc = Opcode::try_from(OP_BATCH_CREATE_WRITE_CLOSE).unwrap();
        assert_eq!(bcwc, Opcode::BatchCreateWriteClose);
        assert_eq!(bcwc.as_u8(), 0x3B);
        assert_eq!(bcwc.name(), "BATCH_CREATE_WRITE_CLOSE");
        assert!(bcwc.is_data());
        assert!(!bcwc.is_control());
    }

    #[tokio::test]
    async fn async_frame_write_vectored_and_read_roundtrip() {
        let hdr = FrameHeader::response(Opcode::Read, 42, 11, 0);
        let mut writer = PartialWriter {
            inner: Vec::new(),
            max_chunk: 7,
        };
        write_frame_vectored(&mut writer, &hdr, &[b"hello", b" ", b"world"])
            .await
            .unwrap();

        let mut cursor = Cursor::new(writer.inner);
        let (decoded_hdr, payload) = read_frame(&mut cursor).await.unwrap();
        assert_eq!(decoded_hdr, hdr);
        assert_eq!(payload.as_ref(), b"hello world");

        // Test read_frame_into buffer reuse
        cursor.set_position(0);
        let mut reuse = Vec::with_capacity(64);
        let decoded_hdr2 = read_frame_into(&mut cursor, &mut reuse).await.unwrap();
        assert_eq!(decoded_hdr2, hdr);
        assert_eq!(reuse.as_slice(), b"hello world");
    }

    #[tokio::test]
    async fn write_frame_length_mismatch_rejected() {
        let hdr = FrameHeader::request(Opcode::Write, 1, 10, 0);
        let mut sink = Vec::new();
        let err = write_frame(&mut sink, &hdr, b"123").await.unwrap_err();
        assert!(matches!(err, ProtoError::LengthMismatch { header: 10, actual: 3 }));
    }

    #[tokio::test]
    async fn adversarial_truncated_oversized_and_bad_magic_frames_return_err_without_panic_or_oom() {
        // 1. Truncated header (< 24 bytes) -> UnexpectedEof
        let mut trunc_hdr = Cursor::new(vec![0x4D, 0x41, 1, OP_PING, 0, 0]);
        assert!(matches!(
            read_frame(&mut trunc_hdr).await,
            Err(ProtoError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));

        // 2. Oversized payload_len (u32::MAX) -> PayloadTooLarge BEFORE allocation
        let mut huge_hdr = FrameHeader::request(Opcode::Read, 1, 0, 0).to_bytes();
        huge_hdr[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut huge_cursor = Cursor::new(huge_hdr.to_vec());
        assert!(matches!(
            read_frame(&mut huge_cursor).await,
            Err(ProtoError::PayloadTooLarge(u32::MAX))
        ));
        let mut reuse = Vec::new();
        let mut huge_cursor2 = Cursor::new(huge_hdr.to_vec());
        assert!(matches!(
            read_frame_into(&mut huge_cursor2, &mut reuse).await,
            Err(ProtoError::PayloadTooLarge(u32::MAX))
        ));
        assert_eq!(reuse.capacity(), 0);

        // 3. Valid header claiming 1024 bytes but truncated payload -> UnexpectedEof
        let trunc_payload_hdr = FrameHeader::request(Opcode::Write, 9, 1024, 0).to_bytes();
        let mut buf = trunc_payload_hdr.to_vec();
        buf.extend_from_slice(b"short");
        let mut trunc_cursor = Cursor::new(buf);
        assert!(matches!(
            read_frame(&mut trunc_cursor).await,
            Err(ProtoError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));

        // 4. Bad magic in stream -> InvalidMagic
        let mut bad_magic = FrameHeader::request(Opcode::Ping, 1, 0, 0).to_bytes();
        bad_magic[0] = 0xDE;
        bad_magic[1] = 0xAD;
        let mut bad_cursor = Cursor::new(bad_magic.to_vec());
        assert!(matches!(
            read_frame(&mut bad_cursor).await,
            Err(ProtoError::InvalidMagic(0xADDE))
        ));
    }

    struct ZeroWriter;

    impl AsyncWrite for ZeroWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(0))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(0))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn encode_into_and_error_header_helpers() {
        let err_hdr = FrameHeader::error(Opcode::Lookup, 0xCAFE_BABE, 2);
        assert!(err_hdr.is_response());
        assert!(err_hdr.is_error());
        assert!(!err_hdr.is_readonly());
        assert!(!err_hdr.is_direct_io());
        assert_eq!(err_hdr.payload_len, 0);
        assert_eq!(err_hdr.status_or_aux, 2);

        let mut buf = BytesMut::from(&b"PRE"[..]);
        err_hdr.encode_into(&mut buf);
        assert_eq!(buf.len(), 3 + HEADER_LEN);
        assert_eq!(&buf[..3], b"PRE");
        assert_eq!(&buf[3..], &err_hdr.to_bytes());
        assert_eq!(FrameHeader::decode_slice(&buf[3..]).unwrap(), err_hdr);
    }

    #[tokio::test]
    async fn discard_payload_handles_zero_multi_chunk_and_eof() {
        // Multi-chunk (> 8192 scratch) followed by trailing sentinel bytes
        let mut data = vec![0xA5u8; 20_000];
        data.extend_from_slice(b"TAIL");
        let mut cursor = Cursor::new(data);

        // Zero-length discard does not advance
        discard_payload(&mut cursor, 0).await.unwrap();
        assert_eq!(cursor.position(), 0);

        // Discard 20_000 bytes, leaving "TAIL" untouched
        discard_payload(&mut cursor, 20_000).await.unwrap();
        let mut rest = [0u8; 4];
        cursor.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"TAIL");

        // Short stream returns UnexpectedEof
        let mut short = Cursor::new(vec![1u8, 2, 3]);
        let err = discard_payload(&mut short, 10).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn write_all_vectored_many_slices_empty_and_write_zero() {
        // >64 slices (100 non-empty slices with empty slices interspersed)
        let owned: Vec<Vec<u8>> = (0..100u8).map(|i| vec![i; (i as usize % 5) + 1]).collect();
        let mut expected = Vec::new();
        let mut slices: Vec<&[u8]> = Vec::new();
        slices.push(&[]);
        for (idx, chunk) in owned.iter().enumerate() {
            expected.extend_from_slice(chunk);
            slices.push(chunk.as_slice());
            if idx % 3 == 0 {
                slices.push(&[]);
            }
        }

        let mut writer = PartialWriter {
            inner: Vec::new(),
            max_chunk: 13,
        };
        write_all_vectored(&mut writer, &mut slices).await.unwrap();
        assert_eq!(writer.inner, expected);

        // All-empty slices should succeed without writing anything
        let mut empty_slices: Vec<&[u8]> = vec![&[], &[], &[]];
        let mut zero_writer = ZeroWriter;
        write_all_vectored(&mut zero_writer, &mut empty_slices)
            .await
            .unwrap();

        // Non-empty slice against writer returning 0 bytes -> WriteZero
        let mut non_empty: [&[u8]; 2] = [&[], b"abc"];
        let err = write_all_vectored(&mut zero_writer, &mut non_empty)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
    }
}
