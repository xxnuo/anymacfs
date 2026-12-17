//! Shared 24-byte binary RPC frame codec, control JSON structs, and FUSE/Darwin
//! data-plane payloads for `anymacfs`.

pub mod control;
pub mod frame;
pub mod fs;

pub use frame::{
    discard_payload, read_frame, read_frame_header, read_frame_into, read_payload_into, write_all_vectored,
    write_frame, write_frame_vectored, FrameHeader,
    Opcode, ProtoError, FLAG_DIRECT_IO, FLAG_ERROR, FLAG_READONLY, FLAG_RESPONSE, HEADER_LEN,
    MAGIC, MAX_PAYLOAD_LEN, VERSION,
};
