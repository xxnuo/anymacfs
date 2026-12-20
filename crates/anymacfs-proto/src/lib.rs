//! Shared 24-byte binary RPC frame codec, control JSON structs, and FUSE/Darwin
//! data-plane payloads for `anymacfs`.

pub mod control;
pub mod frame;
pub mod fs;

pub use frame::{
    discard_payload, read_frame, read_frame_header, read_frame_into, read_payload_into,
    write_all_vectored, write_frame, write_frame_vectored, FrameHeader, Opcode, ProtoError,
    FLAG_DIRECT_IO, FLAG_ERROR, FLAG_READONLY, FLAG_RESPONSE, HEADER_LEN, MAGIC, MAX_PAYLOAD_LEN,
    OP_BATCH_CREATE_WRITE_CLOSE, OP_BATCH_OPENDIR, OP_BATCH_RELEASE, OP_BATCH_UNLINK,
    OP_BATCH_WRITE_CLOSE, OP_PROBE_DISK_SLOT, OP_SYNC_VOLUMES, OP_UNMOUNT_DISK, OP_WRITE_CLOSE,
    VERSION,
};
pub use fs::{
    BatchCreateWriteCloseItem, BatchCreateWriteCloseReq, BatchCreateWriteCloseResp,
    BatchCreateWriteCloseResult, BatchCreateWriteCloseSlice, BatchOpendirItem, BatchOpendirReq,
    BatchOpendirResp, BatchReleaseReq, BatchReleaseResp, BatchUnlinkReq, BatchUnlinkResp,
    BatchWriteCloseItem, BatchWriteCloseReq, BatchWriteCloseResp, WriteCloseHeader, WriteCloseResp,
    BATCH_CREATE_WRITE_CLOSE_MAX_ITEMS, BATCH_OPENDIR_MAX_DIRS, BATCH_RELEASE_MAX_HANDLES,
    BATCH_UNLINK_MAX_PATHS, BATCH_WRITE_CLOSE_MAX_ITEMS, STATELESS_EOF_DH_FLAG,
    WRITE_CLOSE_DATASYNC, WRITE_CLOSE_FSYNC, WRITE_CLOSE_HAS_DATA, WRITE_CLOSE_SET_MTIME,
};
