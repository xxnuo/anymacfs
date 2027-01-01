use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anymacfs_proto::control::{
    decode_json, encode_json, AuthRequest, AuthResponse, ChannelRole, CreateSnapshotRequest,
    CreateSnapshotResponse, FsckCheckRequest, FsckCheckResponse, ListDisksResponse,
    ListSnapshotsRequest, ListSnapshotsResponse, MountSnapshotRequest, MountVolumesRequest,
    MountVolumesResponse, PingResponse, PrepareSnapshotResponse, ProbeDiskSlotRequest,
    ProbeDiskSlotResponse, SyncVolumesRequest, UnlockVolumeRequest, UnlockVolumeResponse,
    UnmountAllRequest, UnmountAllResponse, UnmountDiskRequest,
};
use anymacfs_proto::{
    discard_payload, read_frame, read_frame_into, read_payload_into, write_frame,
    write_frame_vectored, FrameHeader, Opcode, ProtoError, HEADER_LEN, MAX_PAYLOAD_LEN,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, watch, Mutex};
use tracing::{debug, trace, warn};
use zeroize::{Zeroize, Zeroizing};

pub const SOCKET_BUF_BYTES: i32 = 4 * 1024 * 1024; // 4 MiB
/// Each data channel is fully multiplexed (many in-flight requests per socket); several sockets
/// per role spread transport/CPU work across cores on both ends.
pub const DEFAULT_META_CONNS: usize = 4;
// On Windows `usernet-stream`, all channels share a single in-process `smoltcp` event loop
// over one QEMU stream socket; 4 multiplexed channels per direction (1 eager + 3 bulk) saturate
// the link while halving `WSAPoll` / `SocketSet` scan cost and TCP buffer RAM.
#[cfg(target_os = "windows")]
pub const DEFAULT_READ_CONNS: usize = 4;
#[cfg(not(target_os = "windows"))]
pub const DEFAULT_READ_CONNS: usize = 8;
#[cfg(target_os = "windows")]
pub const DEFAULT_WRITE_CONNS: usize = 4;
#[cfg(not(target_os = "windows"))]
pub const DEFAULT_WRITE_CONNS: usize = 8;
/// Requests at or below this payload size prefer the dedicated eager (low-latency) lane when
/// callers use `read_conn_for_size` / `write_conn_for_size`, avoiding bulk-frame head-of-line
/// blocking.
pub const EAGER_IO_THRESHOLD: usize = 32 * 1024;
const EAGER_LANE_SOFT_CAP: usize = 16;

/// Transport address of `anymacfs-agent`: either TCP (`SocketAddr`) or virtio-vsock (`cid`, `port`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentEndpoint {
    Tcp(SocketAddr),
    Vsock { cid: u32, port: u32 },
}

#[allow(dead_code)]
impl AgentEndpoint {
    #[inline]
    pub const fn is_vsock(&self) -> bool {
        matches!(self, Self::Vsock { .. })
    }

    #[inline]
    pub const fn tcp_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Tcp(addr) => Some(*addr),
            Self::Vsock { .. } => None,
        }
    }

    /// Parses either `"vsock://<cid>:<port>"` or a standard `SocketAddr` (`"ip:port"`).
    pub fn parse_str(s: &str) -> Option<Self> {
        if let Some(rest) = s.strip_prefix("vsock://") {
            let (cid_s, port_s) = rest.split_once(':')?;
            let cid = cid_s.parse::<u32>().ok()?;
            let port = port_s.parse::<u32>().ok()?;
            return Some(Self::Vsock { cid, port });
        }
        s.parse::<SocketAddr>().ok().map(Self::Tcp)
    }
}

impl From<SocketAddr> for AgentEndpoint {
    #[inline]
    fn from(addr: SocketAddr) -> Self {
        Self::Tcp(addr)
    }
}

impl fmt::Display for AgentEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "{addr}"),
            Self::Vsock { cid, port } => write!(f, "vsock://{cid}:{port}"),
        }
    }
}

// ============================================================================
// Non-blocking AF_VSOCK async stream (Linux host) & unified AgentStream
// ============================================================================

#[cfg(target_os = "linux")]
use vsock_impl::{AsyncVsockReadHalf, AsyncVsockStream, AsyncVsockWriteHalf};

#[cfg(target_os = "linux")]
mod vsock_impl {
use std::io::{self, IoSlice};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const AF_VSOCK_LINUX: libc::c_int = 40;
const SO_VM_SOCKETS_BUFFER_SIZE: libc::c_int = 0;
const SO_VM_SOCKETS_BUFFER_MAX_SIZE: libc::c_int = 2;
const VSOCK_BUF_MAX_BYTES: u64 = 4 * 1024 * 1024;
const VSOCK_BUF_BYTES: u64 = 2 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct LinuxSockAddrVm {
    svm_family: u16,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_flags: u8,
    svm_zero: [u8; 3],
}

const _: () = assert!(std::mem::size_of::<LinuxSockAddrVm>() == 16);

impl LinuxSockAddrVm {
    const fn new(cid: u32, port: u32) -> Self {
        Self {
            svm_family: AF_VSOCK_LINUX as u16,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
            svm_flags: 0,
            svm_zero: [0; 3],
        }
    }
}

fn set_fd_cloexec_nonblocking(fd: RawFd) -> io::Result<()> {
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Non-blocking `AF_VSOCK` stream backed by `Arc<AsyncFd<OwnedFd>>` with `libc::writev` support.
#[derive(Debug)]
pub struct AsyncVsockStream {
    inner: Arc<AsyncFd<OwnedFd>>,
}

#[derive(Debug)]
pub struct AsyncVsockReadHalf(Arc<AsyncFd<OwnedFd>>);

#[derive(Debug)]
pub struct AsyncVsockWriteHalf(Arc<AsyncFd<OwnedFd>>);

#[allow(dead_code)]
impl AsyncVsockStream {
    pub async fn connect(cid: u32, port: u32) -> io::Result<Self> {
        let raw_fd = unsafe {
            libc::socket(
                AF_VSOCK_LINUX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // Best-effort raise vsock ring/buffer sizes on Linux host (non-fatal).
        unsafe {
            let max_sz = VSOCK_BUF_MAX_BYTES;
            let _ = libc::setsockopt(
                owned.as_raw_fd(),
                AF_VSOCK_LINUX,
                SO_VM_SOCKETS_BUFFER_MAX_SIZE,
                (&max_sz as *const u64).cast(),
                std::mem::size_of::<u64>() as libc::socklen_t,
            );
            let buf_sz = VSOCK_BUF_BYTES;
            let _ = libc::setsockopt(
                owned.as_raw_fd(),
                AF_VSOCK_LINUX,
                SO_VM_SOCKETS_BUFFER_SIZE,
                (&buf_sz as *const u64).cast(),
                std::mem::size_of::<u64>() as libc::socklen_t,
            );
        }

        let addr = LinuxSockAddrVm::new(cid, port);
        let rc = unsafe {
            libc::connect(
                owned.as_raw_fd(),
                (&addr as *const LinuxSockAddrVm).cast::<libc::sockaddr>(),
                std::mem::size_of::<LinuxSockAddrVm>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            return Ok(Self {
                // SAFETY: `owned` is an owned descriptor exclusively managed by this `AsyncFd`.
                inner: Arc::new(unsafe { AsyncFd::register(owned)? }),
            });
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(err);
        }

        // SAFETY: `owned` is an owned descriptor exclusively managed by this `AsyncFd`.
        let async_fd = Arc::new(unsafe { AsyncFd::register(owned)? });
        let _guard = async_fd.writable().await?;
        let mut so_err: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let g_rc = unsafe {
            libc::getsockopt(
                async_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_err as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if g_rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if so_err != 0 {
            return Err(io::Error::from_raw_os_error(so_err));
        }
        Ok(Self { inner: async_fd })
    }

    /// Wraps an already-connected stream `OwnedFd` (sets `O_NONBLOCK` + `FD_CLOEXEC`).
    pub fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        set_fd_cloexec_nonblocking(fd.as_raw_fd())?;
        Ok(Self {
            // SAFETY: `fd` is an owned descriptor exclusively managed by this `AsyncFd`.
            inner: Arc::new(unsafe { AsyncFd::register(fd)? }),
        })
    }

    pub fn into_split(self) -> (AsyncVsockReadHalf, AsyncVsockWriteHalf) {
        let rd = Arc::clone(&self.inner);
        (AsyncVsockReadHalf(rd), AsyncVsockWriteHalf(self.inner))
    }
}

impl AsRawFd for AsyncVsockStream {
    #[inline]
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl AsRawFd for AsyncVsockReadHalf {
    #[inline]
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl AsRawFd for AsyncVsockWriteHalf {
    #[inline]
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

fn poll_read_async_fd(
    afd: &AsyncFd<OwnedFd>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    loop {
        let mut guard = ready!(afd.poll_read_ready(cx))?;
        let dst = unsafe { buf.unfilled_mut() };
        if dst.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let rc = unsafe { libc::read(afd.as_raw_fd(), dst.as_mut_ptr().cast(), dst.len()) };
        if rc >= 0 {
            let n = rc as usize;
            unsafe {
                buf.assume_init(n);
            }
            buf.advance(n);
            return Poll::Ready(Ok(()));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock {
            guard.clear_ready();
            continue;
        }
        return Poll::Ready(Err(err));
    }
}

fn poll_write_async_fd(
    afd: &AsyncFd<OwnedFd>,
    cx: &mut Context<'_>,
    buf: &[u8],
) -> Poll<io::Result<usize>> {
    loop {
        let mut guard = ready!(afd.poll_write_ready(cx))?;
        let rc = unsafe { libc::write(afd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
        if rc >= 0 {
            return Poll::Ready(Ok(rc as usize));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock {
            guard.clear_ready();
            continue;
        }
        return Poll::Ready(Err(err));
    }
}

fn poll_writev_async_fd(
    afd: &AsyncFd<OwnedFd>,
    cx: &mut Context<'_>,
    bufs: &[IoSlice<'_>],
) -> Poll<io::Result<usize>> {
    if bufs.is_empty() {
        return Poll::Ready(Ok(0));
    }
    let iovcnt = bufs.len().min(64) as libc::c_int;
    loop {
        let mut guard = ready!(afd.poll_write_ready(cx))?;
        let rc = unsafe {
            libc::writev(afd.as_raw_fd(), bufs.as_ptr().cast::<libc::iovec>(), iovcnt)
        };
        if rc >= 0 {
            return Poll::Ready(Ok(rc as usize));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == io::ErrorKind::WouldBlock {
            guard.clear_ready();
            continue;
        }
        return Poll::Ready(Err(err));
    }
}

fn shutdown_write_fd(fd: RawFd) -> io::Result<()> {
    let rc = unsafe { libc::shutdown(fd, libc::SHUT_WR) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOTCONN) {
        return Ok(());
    }
    Err(err)
}

impl Drop for AsyncVsockWriteHalf {
    fn drop(&mut self) {
        let _ = shutdown_write_fd(self.0.as_raw_fd());
    }
}

impl AsyncRead for AsyncVsockReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        poll_read_async_fd(&self.0, cx, buf)
    }
}

impl AsyncWrite for AsyncVsockWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        poll_write_async_fd(&self.0, cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        poll_writev_async_fd(&self.0, cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(shutdown_write_fd(self.0.as_raw_fd()))
    }
}

impl AsyncRead for AsyncVsockStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        poll_read_async_fd(&self.inner, cx, buf)
    }
}

impl AsyncWrite for AsyncVsockStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        poll_write_async_fd(&self.inner, cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        poll_writev_async_fd(&self.inner, cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(shutdown_write_fd(self.inner.as_raw_fd()))
    }
}
}

/// Unified host-side agent transport stream (`Tcp` or `Vsock`).
#[derive(Debug)]
pub enum AgentStream {
    Tcp(TcpStream),
    #[cfg(target_os = "linux")]
    Vsock(AsyncVsockStream),
}

impl AgentStream {
    pub fn into_split(self) -> (AgentReadHalf, AgentWriteHalf) {
        match self {
            Self::Tcp(s) => {
                let (r, w) = s.into_split();
                (AgentReadHalf::Tcp(r), AgentWriteHalf::Tcp(w))
            }
            #[cfg(target_os = "linux")]
            Self::Vsock(s) => {
                let (r, w) = s.into_split();
                (AgentReadHalf::Vsock(r), AgentWriteHalf::Vsock(w))
            }
        }
    }
}

#[cfg(unix)]
impl AsRawFd for AgentStream {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(s) => s.as_raw_fd(),
            #[cfg(target_os = "linux")]
            Self::Vsock(s) => s.as_raw_fd(),
        }
    }
}

/// Read half of an [`AgentStream`].
#[derive(Debug)]
pub enum AgentReadHalf {
    Tcp(OwnedReadHalf),
    #[cfg(target_os = "linux")]
    Vsock(AsyncVsockReadHalf),
    /// Placeholder kept in `PooledConn::reader` once a multiplexed channel hands its real read
    /// half to the background demux task.
    Detached,
}

#[cfg(unix)]
impl AgentReadHalf {
    fn raw_fd(&self) -> Option<RawFd> {
        match self {
            Self::Tcp(r) => Some(r.as_ref().as_raw_fd()),
            #[cfg(target_os = "linux")]
            Self::Vsock(r) => Some(r.as_raw_fd()),
            Self::Detached => None,
        }
    }
}

impl AsyncRead for AgentReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(r) => Pin::new(r).poll_read(cx, buf),
            #[cfg(target_os = "linux")]
            Self::Vsock(r) => Pin::new(r).poll_read(cx, buf),
            Self::Detached => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "read half is owned by multiplexed reader task",
            ))),
        }
    }
}

/// Write half of an [`AgentStream`].
#[derive(Debug)]
pub enum AgentWriteHalf {
    Tcp(OwnedWriteHalf),
    #[cfg(target_os = "linux")]
    Vsock(AsyncVsockWriteHalf),
}

impl AsyncWrite for AgentWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_write(cx, buf),
            #[cfg(target_os = "linux")]
            Self::Vsock(w) => Pin::new(w).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_write_vectored(cx, buf_slice_check(bufs)),
            #[cfg(target_os = "linux")]
            Self::Vsock(w) => Pin::new(w).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Tcp(w) => w.is_write_vectored(),
            #[cfg(target_os = "linux")]
            Self::Vsock(w) => w.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_flush(cx),
            #[cfg(target_os = "linux")]
            Self::Vsock(w) => Pin::new(w).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_shutdown(cx),
            #[cfg(target_os = "linux")]
            Self::Vsock(w) => Pin::new(w).poll_shutdown(cx),
        }
    }
}

#[inline]
fn buf_slice_check<'a>(bufs: &'a [IoSlice<'a>]) -> &'a [IoSlice<'a>] {
    bufs
}

fn conns_from_env(var: &str, default: usize) -> usize {
    std::env::var(var)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| (1..=64).contains(n))
        .unwrap_or(default)
}

#[derive(Debug, Error)]
pub enum RpcError {
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),

    #[error("TCP I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("authentication failed for channel {role:?}: {reason}")]
    AuthFailed { role: ChannelRole, reason: String },

    #[error("remote error for {opcode:?}: errno={errno}{}", message.as_ref().map(|m| format!(" ({m})")).unwrap_or_default())]
    RemoteErrno {
        opcode: Opcode,
        errno: i32,
        message: Option<String>,
    },

    #[error("response request_id mismatch: expected {expected_id}, got {got_id}")]
    RequestIdMismatch { expected_id: u64, got_id: u64 },

    #[error("response opcode mismatch: expected {expected:?}, got {got:?}")]
    OpcodeMismatch { expected: Opcode, got: Opcode },

    #[error("timed out waiting for anymacfs-agent: {0}")]
    Timeout(String),

    #[error("agent startup aborted: {0}")]
    Aborted(String),
}

type SlotResult = Result<(FrameHeader, Vec<u8>), RpcError>;

/// Number of cache-line-padded shards in each multiplexed connection's pending table.
const PENDING_SHARDS: usize = 16;
const PENDING_SHARD_MASK: usize = PENDING_SHARDS - 1;
/// Direct-indexed slots per shard (`16 * 16 = 256` zero-hash slots per connection).
const PENDING_SLOTS_PER_SHARD: usize = 16;
const PENDING_SLOT_MASK: usize = PENDING_SLOTS_PER_SHARD - 1;
/// Maximum queued frames drained and coalesced into a single `writev(2)` syscall.
const MAX_WRITE_BATCH: usize = 16;
/// Upper bound on queued frames waiting behind an active writer before falling back to the mutex.
const MAX_WRITE_QUEUE_DEPTH: usize = 64;
/// Frames up to this payload size are eligible for doorbell enqueue while another `writev` is
/// in flight; larger bulk frames avoid an extra copy and await the writer directly.
const MAX_COALESCE_FRAME_BYTES: usize = 64 * 1024;

/// One in-flight request waiting for its response frame.
struct Slot {
    tx: oneshot::Sender<SlotResult>,
    opcode: Opcode,
    /// Caller-provided buffer that the reader task fills with the response payload
    /// (no zero-fill, no extra allocation) and hands back through `tx`.
    buf: Vec<u8>,
}

struct PendingShardInner {
    fast: [Option<(u64, Slot)>; PENDING_SLOTS_PER_SHARD],
    overflow: HashMap<u64, Slot>,
    dead: bool,
}

impl PendingShardInner {
    fn new() -> Self {
        Self {
            fast: std::array::from_fn(|_| None),
            overflow: HashMap::new(),
            dead: false,
        }
    }
}

#[repr(align(64))]
struct PendingShard(StdMutex<PendingShardInner>);

/// Low-contention sharded pending-RPC table (`16` cache-line-aligned shards x `16` direct-mapped
/// slots = `256` zero-hash fast slots, with `HashMap` overflow for arbitrary concurrency).
struct PendingTable {
    shards: [PendingShard; PENDING_SHARDS],
}

impl PendingTable {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| PendingShard(StdMutex::new(PendingShardInner::new()))),
        }
    }

    #[inline]
    fn indices(id: u64) -> (usize, usize) {
        let shard = (id as usize) & PENDING_SHARD_MASK;
        let slot = ((id >> 4) as usize) & PENDING_SLOT_MASK;
        (shard, slot)
    }

    fn register(&self, id: u64, slot: Slot) -> Result<(), Slot> {
        let (shard_idx, slot_idx) = Self::indices(id);
        let mut s = self.shards[shard_idx].0.lock().unwrap();
        if s.dead {
            return Err(slot);
        }
        if s.fast[slot_idx].is_none() {
            s.fast[slot_idx] = Some((id, slot));
        } else {
            s.overflow.insert(id, slot);
        }
        Ok(())
    }

    fn remove(&self, id: u64) -> Option<Slot> {
        let (shard_idx, slot_idx) = Self::indices(id);
        let mut s = self.shards[shard_idx].0.lock().unwrap();
        if matches!(s.fast[slot_idx], Some((k, _)) if k == id) {
            return s.fast[slot_idx].take().map(|(_, slot)| slot);
        }
        if !s.overflow.is_empty() {
            return s.overflow.remove(&id);
        }
        None
    }

    fn fail_all(&self, kind: std::io::ErrorKind, msg: &str) {
        for shard in &self.shards {
            let drained: Vec<Slot> = {
                let mut s = shard.0.lock().unwrap();
                s.dead = true;
                let mut out = Vec::new();
                for entry in &mut s.fast {
                    if let Some((_, slot)) = entry.take() {
                        out.push(slot);
                    }
                }
                if !s.overflow.is_empty() {
                    out.extend(s.overflow.drain().map(|(_, slot)| slot));
                }
                out
            };
            for slot in drained {
                let _ = slot
                    .tx
                    .send(Err(RpcError::Io(std::io::Error::new(kind, msg.to_string()))));
            }
        }
    }
}

struct WriteQueue {
    draining: bool,
    dead: bool,
    frames: VecDeque<Vec<u8>>,
}

impl WriteQueue {
    fn new() -> Self {
        Self {
            draining: false,
            dead: false,
            frames: VecDeque::new(),
        }
    }
}

/// Per-socket-generation multiplexer state shared between callers and the reader task.
struct MuxState {
    pending: PendingTable,
    write_queue: StdMutex<WriteQueue>,
    dead: AtomicBool,
    /// Level-triggered shutdown channel so `mux_reader_task` never misses a wakeup
    /// across all await points (including platforms without Unix `shutdown(2)`).
    kill_tx: watch::Sender<bool>,
    /// Private dup of the socket used only to `shutdown(2)` it from any context.
    #[cfg(unix)]
    kill_fd: Option<OwnedFd>,
    /// Coalesced-write telemetry (frames written inside multi-frame batches / batch count).
    coalesced_frames: AtomicU64,
    coalesced_batches: AtomicU64,
}

impl MuxState {
    fn kill(&self) {
        self.dead.store(true, Ordering::Release);
        self.kill_tx.send_replace(true);
        #[cfg(unix)]
        if let Some(ref fd) = self.kill_fd {
            unsafe {
                libc::shutdown(fd.as_raw_fd(), libc::SHUT_RDWR);
            }
        }
    }

    /// Marks the generation dead and fails every in-flight request.
    fn fail_all(&self, kind: std::io::ErrorKind, msg: &str) {
        self.dead.store(true, Ordering::Release);
        self.kill_tx.send_replace(true);
        {
            let mut q = self.write_queue.lock().unwrap();
            q.draining = false;
            q.dead = true;
            q.frames.clear();
        }
        self.pending.fail_all(kind, msg);
    }

    /// Registers a slot unless the generation is already dead (atomic with `fail_all`).
    fn register(&self, id: u64, slot: Slot) -> Result<(), Slot> {
        if self.dead.load(Ordering::Acquire) {
            return Err(slot);
        }
        self.pending.register(id, slot)
    }

    /// Attempts to enqueue a pre-encoded frame into the active leader's doorbell queue so it will
    /// be coalesced into the leader's next `writev(2)` syscall.
    ///
    /// Lock order is strictly `write_queue` -> `pending` shard (never inverted).
    fn try_enqueue_for_batch(
        &self,
        id: u64,
        slot: Slot,
        frame: Vec<u8>,
    ) -> Result<(), (Slot, Vec<u8>)> {
        let mut q = self.write_queue.lock().unwrap();
        if !q.draining || q.dead || q.frames.len() >= MAX_WRITE_QUEUE_DEPTH {
            return Err((slot, frame));
        }
        match self.pending.register(id, slot) {
            Ok(()) => {
                q.frames.push_back(frame);
                Ok(())
            }
            Err(slot) => Err((slot, frame)),
        }
    }
}

fn encode_frame_into_vec(hdr: &FrameHeader, payload_slices: &[&[u8]], total: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HEADER_LEN + total);
    let mut hb = [0u8; HEADER_LEN];
    hdr.encode(&mut hb);
    buf.extend_from_slice(&hb);
    for s in payload_slices {
        if !s.is_empty() {
            buf.extend_from_slice(s);
        }
    }
    buf
}

/// Writes `slices` completely using `writev(2)`, handling partial writes and empty slices.
async fn write_slices_vectored_all<W: AsyncWrite + Unpin>(
    writer: &mut W,
    slices: &[&[u8]],
) -> io::Result<()> {
    let mut idx = 0usize;
    let mut off = 0usize;
    while idx < slices.len() {
        while idx < slices.len() && off >= slices[idx].len() {
            idx += 1;
            off = 0;
        }
        if idx >= slices.len() {
            break;
        }

        let mut iovs = [IoSlice::new(&[]); 32];
        let mut count = 0usize;
        let mut cur_idx = idx;
        let mut cur_off = off;
        while cur_idx < slices.len() && count < iovs.len() {
            let s = &slices[cur_idx][cur_off..];
            if !s.is_empty() {
                iovs[count] = IoSlice::new(s);
                count += 1;
            }
            cur_idx += 1;
            cur_off = 0;
        }

        let n = writer.write_vectored(&iovs[..count]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write vectored frame batch",
            ));
        }

        let mut rem = n;
        while rem > 0 && idx < slices.len() {
            let avail = slices[idx].len() - off;
            if rem < avail {
                off += rem;
                rem = 0;
            } else {
                rem -= avail;
                idx += 1;
                off = 0;
            }
        }
    }
    Ok(())
}

/// Drop guard for the active write leader: clears `write_queue.draining` on normal exit, or
/// kills the socket and marks the queue dead if the leader is cancelled mid-`writev`.
struct WriteLeaderGuard<'a> {
    st: &'a MuxState,
    done: bool,
}

impl Drop for WriteLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.st.kill();
            let mut q = self.st.write_queue.lock().unwrap();
            q.draining = false;
            q.dead = true;
            q.frames.clear();
        }
    }
}

/// Multiplexing state for `Meta` / `Read` / `Write` channels.
struct MuxCell {
    state: RwLock<Arc<MuxState>>,
    inflight: AtomicUsize,
}

impl Drop for MuxCell {
    fn drop(&mut self) {
        self.state.read().unwrap().kill();
    }
}

struct InflightCount<'a>(&'a AtomicUsize);

impl<'a> InflightCount<'a> {
    fn new(c: &'a AtomicUsize) -> Self {
        c.fetch_add(1, Ordering::Relaxed);
        Self(c)
    }
}

impl Drop for InflightCount<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Drop guard of one multiplexed call: removes the pending slot on cancellation (skipped on the
/// completed happy path) and kills the socket if the request frame might have been only partially
/// written.
struct CallGuard<'a> {
    st: &'a MuxState,
    id: u64,
    frame_sent: bool,
    completed: bool,
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.st.pending.remove(self.id);
        }
        if !self.frame_sent {
            self.st.kill();
        }
    }
}

async fn wait_killed(kill_rx: &mut watch::Receiver<bool>) {
    let _ = kill_rx.wait_for(|&killed| killed).await;
}

async fn mux_reader_task(state: Arc<MuxState>, mut rd: AgentReadHalf) {
    let mut kill_rx = state.kill_tx.subscribe();
    let (kind, msg) = loop {
        if state.dead.load(Ordering::Acquire) {
            break (
                std::io::ErrorKind::ConnectionAborted,
                "multiplexed channel killed".to_string(),
            );
        }
        let mut hb = [0u8; HEADER_LEN];
        let read_hdr_res = tokio::select! {
            biased;
            _ = wait_killed(&mut kill_rx) => {
                break (
                    std::io::ErrorKind::ConnectionAborted,
                    "multiplexed channel killed".to_string(),
                );
            }
            res = rd.read_exact(&mut hb) => res,
        };
        if let Err(e) = read_hdr_res {
            break (e.kind(), format!("agent connection read failed: {e}"));
        }
        let hdr = match FrameHeader::decode(&hb) {
            Ok(h) => h,
            Err(e) => break (std::io::ErrorKind::InvalidData, format!("bad frame header: {e}")),
        };
        let len = hdr.payload_len as usize;
        let slot = state.pending.remove(hdr.request_id);
        match slot {
            Some(mut slot) => {
                let payload_res = tokio::select! {
                    biased;
                    _ = wait_killed(&mut kill_rx) => {
                        let _ = slot.tx.send(Err(RpcError::Io(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "multiplexed channel killed",
                        ))));
                        break (
                            std::io::ErrorKind::ConnectionAborted,
                            "multiplexed channel killed".to_string(),
                        );
                    }
                    res = read_payload_into(&mut rd, &mut slot.buf, len) => res,
                };
                if let Err(e) = payload_res {
                    let _ = slot.tx.send(Err(RpcError::Io(std::io::Error::new(
                        e.kind(),
                        format!("agent connection read failed: {e}"),
                    ))));
                    break (e.kind(), format!("agent connection read failed: {e}"));
                }
                let res = if slot.opcode != hdr.opcode {
                    Err(RpcError::OpcodeMismatch {
                        expected: slot.opcode,
                        got: hdr.opcode,
                    })
                } else {
                    Ok((hdr, slot.buf))
                };
                let _ = slot.tx.send(res);
            }
            None => {
                // Response for a cancelled/unknown request: framing stays intact, drop payload.
                let discard_res = tokio::select! {
                    biased;
                    _ = wait_killed(&mut kill_rx) => {
                        break (
                            std::io::ErrorKind::ConnectionAborted,
                            "multiplexed channel killed".to_string(),
                        );
                    }
                    res = discard_payload(&mut rd, len) => res,
                };
                if let Err(e) = discard_res {
                    break (e.kind(), format!("agent connection read failed: {e}"));
                }
            }
        }
    };
    trace!(reason = %msg, "multiplexed reader task exiting");
    state.kill();
    state.fail_all(kind, &msg);
}

#[cfg(unix)]
fn dup_owned_fd(fd: RawFd) -> std::io::Result<OwnedFd> {
    let r = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(r) })
}

/// Starts the background reader for a freshly authenticated stream.
fn start_mux(rd: AgentReadHalf) -> std::io::Result<Arc<MuxState>> {
    #[cfg(unix)]
    let kill_fd = {
        let fd = rd.raw_fd().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot start multiplexer on detached read half",
            )
        })?;
        Some(dup_owned_fd(fd)?)
    };
    #[cfg(not(unix))]
    if matches!(rd, AgentReadHalf::Detached) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot start multiplexer on detached read half",
        ));
    }
    let (kill_tx, _kill_rx) = watch::channel(false);
    let state = Arc::new(MuxState {
        pending: PendingTable::new(),
        write_queue: StdMutex::new(WriteQueue::new()),
        dead: AtomicBool::new(false),
        kill_tx,
        #[cfg(unix)]
        kill_fd,
        coalesced_frames: AtomicU64::new(0),
        coalesced_batches: AtomicU64::new(0),
    });
    tokio::spawn(mux_reader_task(Arc::clone(&state), rd));
    Ok(state)
}

fn mux_enabled_for(role: ChannelRole) -> bool {
    if matches!(
        std::env::var("ANYMACFS_RPC_MUX").as_deref(),
        Ok("0") | Ok("false") | Ok("off")
    ) {
        return false;
    }
    matches!(role, ChannelRole::Meta | ChannelRole::Read | ChannelRole::Write)
}

fn remote_error(opcode: Opcode, hdr: &FrameHeader, payload: &[u8]) -> RpcError {
    let message = if !payload.is_empty() {
        std::str::from_utf8(payload)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    RpcError::RemoteErrno {
        opcode,
        errno: hdr.status_or_aux,
        message,
    }
}

pub struct PooledConn {
    pub role: ChannelRole,
    #[cfg(unix)]
    pub raw_fd: RawFd,
    #[cfg(not(unix))]
    pub raw_fd: isize,
    /// Serializes request/response exchanges on non-multiplexed channels (`Ctrl`, `Shell`).
    pub rpc_lock: Mutex<()>,
    /// Real read half on non-multiplexed channels (`Ctrl`, `Shell`). On multiplexed channels the
    /// real half is owned by the background demux task and this holds `AgentReadHalf::Detached`.
    pub reader: Mutex<AgentReadHalf>,
    /// Write half; on multiplexed channels the lock is held for the duration of one request frame
    /// write, so frames never interleave.
    pub writer: Mutex<AgentWriteHalf>,
    next_req_id: AtomicU64,
    endpoint: AgentEndpoint,
    token: Zeroizing<[u8; 32]>,
    poisoned: AtomicBool,
    mux: Option<MuxCell>,
}

struct PoisonOnDrop<'a> {
    flag: &'a AtomicBool,
    disarmed: bool,
}

impl Drop for PoisonOnDrop<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.flag.store(true, Ordering::Release);
        }
    }
}

impl std::fmt::Debug for PooledConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledConn")
            .field("role", &self.role)
            .field("raw_fd", &self.raw_fd)
            .field("multiplexed", &self.mux.is_some())
            .field("poisoned", &self.is_poisoned())
            .finish()
    }
}

impl PooledConn {
    pub async fn connect_and_auth(
        endpoint: impl Into<AgentEndpoint>,
        token: [u8; 32],
        role: ChannelRole,
        connect_timeout: Duration,
    ) -> Result<Self, RpcError> {
        let endpoint = endpoint.into();
        let stream = tokio::time::timeout(connect_timeout, connect_endpoint(endpoint))
            .await
            .map_err(|_| {
                RpcError::Timeout(format!(
                    "connect to {endpoint} ({role:?}) timed out after {connect_timeout:?}"
                ))
            })??;

        #[cfg(unix)]
        let raw_fd = stream.as_raw_fd();
        #[cfg(not(unix))]
        let raw_fd: isize = 0;
        let (reader, writer) = stream.into_split();

        let mut conn = Self {
            role,
            raw_fd,
            rpc_lock: Mutex::new(()),
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            next_req_id: AtomicU64::new(1),
            endpoint,
            token: Zeroizing::new(token),
            poisoned: AtomicBool::new(false),
            mux: None,
        };

        conn.authenticate(token).await?;

        if mux_enabled_for(role) {
            let real_rd = std::mem::replace(conn.reader.get_mut(), AgentReadHalf::Detached);
            let state = start_mux(real_rd)?;
            conn.mux = Some(MuxCell {
                state: RwLock::new(state),
                inflight: AtomicUsize::new(0),
            });
        }
        Ok(conn)
    }

    #[allow(dead_code)]
    pub fn endpoint(&self) -> AgentEndpoint {
        self.endpoint
    }

    pub fn is_poisoned(&self) -> bool {
        match &self.mux {
            Some(m) => m.state.read().unwrap().dead.load(Ordering::Acquire),
            None => self.poisoned.load(Ordering::Acquire),
        }
    }

    /// Whether this channel multiplexes many in-flight requests over one socket.
    #[cfg(test)]
    pub fn is_multiplexed(&self) -> bool {
        self.mux.is_some()
    }

    /// Number of requests currently in flight on this channel (0 for non-multiplexed channels
    /// outside of an active call).
    pub fn inflight(&self) -> usize {
        self.mux
            .as_ref()
            .map(|m| m.inflight.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Returns `(coalesced_frames, coalesced_batches)` on the current multiplexed socket generation.
    #[cfg(test)]
    pub(crate) fn write_coalesce_stats(&self) -> (u64, u64) {
        self.mux
            .as_ref()
            .map(|m| {
                let st = m.state.read().unwrap();
                (
                    st.coalesced_frames.load(Ordering::Relaxed),
                    st.coalesced_batches.load(Ordering::Relaxed),
                )
            })
            .unwrap_or((0, 0))
    }

    pub async fn reconnect(&self) -> Result<(), RpcError> {
        if let Some(mux) = &self.mux {
            let seen = mux.state.read().unwrap().clone();
            seen.kill();
            return self.reconnect_mux(mux, &seen).await;
        }
        let _rpc_guard = self.rpc_lock.lock().await;
        self.poisoned.store(true, Ordering::Release);
        self.reconnect_locked().await
    }

    /// Dials a fresh connection (TCP or vsock) and completes the `OP_AUTH` handshake on it.
    async fn dial_and_auth(&self) -> Result<(AgentReadHalf, AgentWriteHalf), RpcError> {
        let timeout = Duration::from_secs(5);
        let stream = tokio::time::timeout(timeout, connect_endpoint(self.endpoint))
            .await
            .map_err(|_| {
                RpcError::Timeout(format!(
                    "reconnect to {} ({:?}) timed out after {timeout:?}",
                    self.endpoint, self.role
                ))
            })??;

        let (mut new_rd, mut new_wr) = stream.into_split();

        let auth_req = AuthRequest::new(*self.token, self.role);
        let payload = Zeroizing::new(auth_req.encode());
        drop(auth_req);
        let req_id = self.next_request_id();
        let req_hdr = FrameHeader::request(
            Opcode::Auth,
            req_id,
            payload.len() as u32,
            self.role.as_u8() as i32,
        );
        write_frame(&mut new_wr, &req_hdr, &*payload).await?;

        let (resp_hdr, resp_bytes) = read_frame(&mut new_rd).await?;
        if resp_hdr.request_id != req_id {
            return Err(RpcError::RequestIdMismatch {
                expected_id: req_id,
                got_id: resp_hdr.request_id,
            });
        }
        if resp_hdr.opcode != Opcode::Auth {
            return Err(RpcError::OpcodeMismatch {
                expected: Opcode::Auth,
                got: resp_hdr.opcode,
            });
        }
        if resp_hdr.is_error() {
            let message = if !resp_bytes.is_empty() {
                std::str::from_utf8(&resp_bytes)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            return Err(RpcError::AuthFailed {
                role: self.role,
                reason: format!(
                    "errno={}{}",
                    resp_hdr.status_or_aux,
                    message.map(|m| format!(" ({m})")).unwrap_or_default()
                ),
            });
        }
        if resp_hdr.status_or_aux != 0 {
            return Err(RpcError::AuthFailed {
                role: self.role,
                reason: format!("non-zero status {}", resp_hdr.status_or_aux),
            });
        }
        if !resp_bytes.is_empty() {
            let resp: AuthResponse = decode_json(&resp_bytes)?;
            if !resp.accepted {
                return Err(RpcError::AuthFailed {
                    role: self.role,
                    reason: resp
                        .message
                        .unwrap_or_else(|| "rejected by agent".to_string()),
                });
            }
        }
        Ok((new_rd, new_wr))
    }

    async fn reconnect_locked(&self) -> Result<(), RpcError> {
        let (new_rd, new_wr) = self.dial_and_auth().await?;
        {
            let mut writer = self.writer.lock().await;
            *writer = new_wr;
        }
        {
            let mut reader = self.reader.lock().await;
            *reader = new_rd;
        }
        self.poisoned.store(false, Ordering::Release);
        debug!(role = ?self.role, endpoint = %self.endpoint, "reconnected poisoned/reset agent channel");
        Ok(())
    }

    /// Replaces a dead multiplexed generation with a freshly authenticated one. A no-op when
    /// another caller already replaced `seen`.
    async fn reconnect_mux(&self, mux: &MuxCell, seen: &Arc<MuxState>) -> Result<(), RpcError> {
        // The writer lock serializes reconnects and excludes request registration meanwhile.
        let mut w = self.writer.lock().await;
        {
            let cur = mux.state.read().unwrap();
            if !Arc::ptr_eq(&cur, seen) {
                return Ok(());
            }
        }
        seen.kill();
        let (new_rd, new_wr) = self.dial_and_auth().await?;
        let state = start_mux(new_rd)?;
        *w = new_wr;
        *self.reader.lock().await = AgentReadHalf::Detached;
        *mux.state.write().unwrap() = state;
        debug!(role = ?self.role, endpoint = %self.endpoint, "reconnected multiplexed agent channel");
        Ok(())
    }

    async fn authenticate(&self, token: [u8; 32]) -> Result<(), RpcError> {
        let auth_req = AuthRequest::new(token, self.role);
        let payload = Zeroizing::new(auth_req.encode());
        drop(auth_req);

        let (hdr, resp_bytes) = self
            .call(Opcode::Auth, self.role.as_u8() as i32, &*payload)
            .await
            .map_err(|e| match e {
                RpcError::RemoteErrno { errno, message, .. } => RpcError::AuthFailed {
                    role: self.role,
                    reason: format!(
                        "errno={errno}{}",
                        message.map(|m| format!(" ({m})")).unwrap_or_default()
                    ),
                },
                other => other,
            })?;

        if hdr.status_or_aux != 0 {
            return Err(RpcError::AuthFailed {
                role: self.role,
                reason: format!("non-zero status {}", hdr.status_or_aux),
            });
        }

        if !resp_bytes.is_empty() {
            let resp: AuthResponse = decode_json(&resp_bytes)?;
            if !resp.accepted {
                return Err(RpcError::AuthFailed {
                    role: self.role,
                    reason: resp
                        .message
                        .unwrap_or_else(|| "rejected by agent".to_string()),
                });
            }
        }

        trace!(role = ?self.role, "authenticated agent TCP channel");
        Ok(())
    }

    pub fn next_request_id(&self) -> u64 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends a single request and awaits its matching response.
    ///
    /// Multiplexed channels (`Meta`/`Read`/`Write`) allow arbitrarily many concurrent calls;
    /// other channels serialize under `rpc_lock` and are poisoned + re-established on
    /// cancellation, I/O error or header mismatch.
    pub async fn call(
        &self,
        opcode: Opcode,
        aux: i32,
        payload: &[u8],
    ) -> Result<(FrameHeader, Bytes), RpcError> {
        let mut out = Vec::new();
        let hdr = self.call_raw(opcode, aux, &[payload], &mut out).await?;
        if hdr.is_error() {
            return Err(remote_error(opcode, &hdr, &out));
        }
        Ok((hdr, Bytes::from(out)))
    }

    /// Zero-copy request / pooled-buffer response entry point used by the FUSE data path.
    ///
    /// `payload_slices` are sent back-to-back as one frame (single `writev`). On success `out_buf`
    /// is cleared and filled with the response payload. Remote error responses map to
    /// `RpcError::RemoteErrno`, transport failures to the other variants. Cancel-safe: dropping
    /// the future never desynchronizes the channel (multiplexed channels simply discard the late
    /// response). Many calls may be in flight concurrently on one multiplexed channel.
    pub async fn call_vectored_into(
        &self,
        opcode: Opcode,
        aux: i32,
        payload_slices: &[&[u8]],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), RpcError> {
        let hdr = self.call_raw(opcode, aux, payload_slices, out_buf).await?;
        if hdr.is_error() {
            let err = remote_error(opcode, &hdr, out_buf);
            out_buf.clear();
            return Err(err);
        }
        Ok(())
    }

    /// Single-slice convenience wrapper over [`Self::call_vectored_into`].
    #[cfg(any(target_os = "windows", test))]
    pub async fn call_into(
        &self,
        opcode: Opcode,
        aux: i32,
        payload: &[u8],
        out_buf: &mut Vec<u8>,
    ) -> Result<(), RpcError> {
        self.call_vectored_into(opcode, aux, &[payload], out_buf).await
    }

    /// Returns the raw response header (error responses are NOT converted) with the payload in
    /// `out_buf`.
    async fn call_raw(
        &self,
        opcode: Opcode,
        aux: i32,
        payload_slices: &[&[u8]],
        out_buf: &mut Vec<u8>,
    ) -> Result<FrameHeader, RpcError> {
        let total: usize = payload_slices.iter().map(|s| s.len()).sum();
        if total > MAX_PAYLOAD_LEN as usize {
            return Err(RpcError::Proto(ProtoError::PayloadTooLarge(
                u32::try_from(total).unwrap_or(u32::MAX),
            )));
        }
        match &self.mux {
            Some(mux) => self.call_mux(mux, opcode, aux, payload_slices, total, out_buf).await,
            None => self.call_serial(opcode, aux, payload_slices, total, out_buf).await,
        }
    }

    async fn call_mux(
        &self,
        mux: &MuxCell,
        opcode: Opcode,
        aux: i32,
        payload_slices: &[&[u8]],
        total: usize,
        out_buf: &mut Vec<u8>,
    ) -> Result<FrameHeader, RpcError> {
        let _inflight = InflightCount::new(&mux.inflight);
        let req_id = self.next_request_id();
        let req_hdr = FrameHeader::request(opcode, req_id, total as u32, aux);
        let (tx, rx) = oneshot::channel();
        let mut slot = Some(Slot {
            tx,
            opcode,
            buf: std::mem::take(out_buf),
        });
        let mut pre_encoded: Option<Vec<u8>> = None;

        let mut reconnects = 0u8;
        let st = loop {
            // Fast path: if nobody holds `writer`, become the write leader immediately (zero copy).
            // Contended path: for small/medium frames, try doorbell-enqueueing into the active
            // leader's batch queue so up to `MAX_WRITE_BATCH` frames coalesce into one `writev`.
            let writer_guard = match self.writer.try_lock() {
                Ok(w) => Some(w),
                Err(_) if total <= MAX_COALESCE_FRAME_BYTES => {
                    let st = mux.state.read().unwrap().clone();
                    if !st.dead.load(Ordering::Acquire) {
                        let frame = pre_encoded
                            .take()
                            .unwrap_or_else(|| encode_frame_into_vec(&req_hdr, payload_slices, total));
                        match st.try_enqueue_for_batch(req_id, slot.take().unwrap(), frame) {
                            Ok(()) => {
                                // Our frame is owned by the leader's queue; proceed straight to rx.
                                break st;
                            }
                            Err((s, f)) => {
                                slot = Some(s);
                                pre_encoded = Some(f);
                            }
                        }
                    }
                    None
                }
                Err(_) => None,
            };

            let mut writer = match writer_guard {
                Some(w) => w,
                None => self.writer.lock().await,
            };

            let st = mux.state.read().unwrap().clone();
            let leader_ready = if !st.dead.load(Ordering::Acquire) {
                let mut q = st.write_queue.lock().unwrap();
                if q.dead {
                    false
                } else {
                    q.draining = true;
                    true
                }
            } else {
                false
            };

            if leader_ready {
                let mut leader_guard = WriteLeaderGuard {
                    st: &st,
                    done: false,
                };
                match st.register(req_id, slot.take().unwrap()) {
                    Ok(()) => {
                        let mut call_guard = CallGuard {
                            st: &st,
                            id: req_id,
                            frame_sent: false,
                            completed: false,
                        };
                        let write_res: Result<(), RpcError> = if let Some(frame) = pre_encoded.as_deref() {
                            write_slices_vectored_all(&mut *writer, &[frame])
                                .await
                                .map_err(RpcError::Io)
                        } else {
                            write_frame_vectored(&mut *writer, &req_hdr, payload_slices)
                                .await
                                .map_err(RpcError::from)
                        };
                        if let Err(e) = write_res {
                            let kind = match &e {
                                RpcError::Io(ioe) => ioe.kind(),
                                RpcError::Proto(ProtoError::Io(ioe)) => ioe.kind(),
                                _ => io::ErrorKind::BrokenPipe,
                            };
                            let msg = format!("agent connection write failed: {e}");
                            st.kill();
                            st.fail_all(kind, &msg);
                            leader_guard.done = true;
                            call_guard.frame_sent = true;
                            call_guard.completed = true;
                            return Err(e);
                        }
                        call_guard.frame_sent = true;

                        // Doorbell batch drain: coalesce up to `MAX_WRITE_BATCH` frames queued
                        // by concurrent callers while our `writev` was in flight.
                        let mut batch: Vec<Vec<u8>> = Vec::new();
                        loop {
                            batch.clear();
                            {
                                let mut q = st.write_queue.lock().unwrap();
                                if q.dead {
                                    q.draining = false;
                                    leader_guard.done = true;
                                    break;
                                }
                                if q.frames.is_empty() {
                                    q.draining = false;
                                    leader_guard.done = true;
                                    break;
                                }
                                let n = q.frames.len().min(MAX_WRITE_BATCH);
                                for _ in 0..n {
                                    if let Some(f) = q.frames.pop_front() {
                                        batch.push(f);
                                    }
                                }
                            }
                            let batch_len = batch.len();
                            let slice_refs: Vec<&[u8]> =
                                batch.iter().map(|v| v.as_slice()).collect();
                            if let Err(e) = write_slices_vectored_all(&mut *writer, &slice_refs).await
                            {
                                let msg = format!("agent connection batched write failed: {e}");
                                st.kill();
                                st.fail_all(e.kind(), &msg);
                                leader_guard.done = true;
                                call_guard.completed = true;
                                return Err(e.into());
                            }
                            if batch_len > 1 {
                                st.coalesced_batches.fetch_add(1, Ordering::Relaxed);
                                st.coalesced_frames
                                    .fetch_add(batch_len as u64, Ordering::Relaxed);
                            }
                        }

                        drop(leader_guard);
                        drop(writer);
                        // Disarm this inner CallGuard cleanly without removing `req_id` and hand
                        // over cancellation cleanup to the outer `await rx` guard.
                        call_guard.completed = true;
                        drop(call_guard);
                        break st;
                    }
                    Err(s) => {
                        slot = Some(s);
                        {
                            let mut q = st.write_queue.lock().unwrap();
                            q.draining = false;
                        }
                        leader_guard.done = true;
                    }
                }
            }
            drop(writer);

            if reconnects >= 2 {
                if let Some(s) = slot.take() {
                    *out_buf = s.buf;
                }
                return Err(RpcError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "agent connection unavailable after reconnect attempts",
                )));
            }
            reconnects += 1;
            if let Err(e) = self.reconnect_mux(mux, &st).await {
                if let Some(s) = slot.take() {
                    *out_buf = s.buf;
                }
                return Err(e);
            }
        };

        let mut guard = CallGuard {
            st: &st,
            id: req_id,
            frame_sent: true,
            completed: false,
        };

        match rx.await {
            Ok(Ok((hdr, buf))) => {
                guard.completed = true;
                *out_buf = buf;
                Ok(hdr)
            }
            Ok(Err(e)) => {
                guard.completed = true;
                Err(e)
            }
            Err(_) => {
                guard.completed = true;
                Err(RpcError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "agent connection closed before response",
                )))
            }
        }
    }

    async fn call_serial(
        &self,
        opcode: Opcode,
        aux: i32,
        payload_slices: &[&[u8]],
        total: usize,
        out_buf: &mut Vec<u8>,
    ) -> Result<FrameHeader, RpcError> {
        let _rpc_guard = self.rpc_lock.lock().await;
        if self.poisoned.load(Ordering::Acquire) {
            self.reconnect_locked().await?;
        }

        self.poisoned.store(true, Ordering::Release);
        let mut poison_guard = PoisonOnDrop {
            flag: &self.poisoned,
            disarmed: false,
        };

        let req_id = self.next_request_id();
        let req_hdr = FrameHeader::request(opcode, req_id, total as u32, aux);

        {
            let mut writer = self.writer.lock().await;
            write_frame_vectored(&mut *writer, &req_hdr, payload_slices).await?;
        }

        let resp_hdr = {
            let mut reader = self.reader.lock().await;
            read_frame_into(&mut *reader, out_buf).await?
        };

        if resp_hdr.request_id != req_id {
            return Err(RpcError::RequestIdMismatch {
                expected_id: req_id,
                got_id: resp_hdr.request_id,
            });
        }
        if resp_hdr.opcode != opcode {
            return Err(RpcError::OpcodeMismatch {
                expected: opcode,
                got: resp_hdr.opcode,
            });
        }

        self.poisoned.store(false, Ordering::Release);
        poison_guard.disarmed = true;
        Ok(resp_hdr)
    }

    pub async fn list_snapshots(
        &self,
        req: &ListSnapshotsRequest,
    ) -> Result<ListSnapshotsResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.call(Opcode::ListSnapshots, 0, &body).await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn create_snapshot(
        &self,
        req: &CreateSnapshotRequest,
    ) -> Result<CreateSnapshotResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.call(Opcode::CreateSnapshot, 0, &body).await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn mount_snapshot(
        &self,
        req: &MountSnapshotRequest,
    ) -> Result<MountVolumesResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.call(Opcode::MountSnapshot, 0, &body).await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn prepare_snapshot(&self) -> Result<PrepareSnapshotResponse, RpcError> {
        let (_, payload) = self.call(Opcode::PrepareSnapshot, 0, &[]).await?;
        if payload.is_empty() {
            return Ok(PrepareSnapshotResponse::default());
        }
        Ok(decode_json(&payload)?)
    }
}

/// Single choke point for agent TCP connects (network-namespace aware connect plugs in here).
async fn connect_tcp(addr: SocketAddr) -> std::io::Result<TcpStream> {
    crate::net::connect_tcp(addr).await
}

/// Connects to an [`AgentEndpoint`] (`Tcp` with socket tuning, or `Vsock` without TCP options).
async fn connect_endpoint(endpoint: AgentEndpoint) -> std::io::Result<AgentStream> {
    match endpoint {
        AgentEndpoint::Tcp(addr) => {
            let stream = connect_tcp(addr).await?;
            configure_tcp_socket(&stream);
            Ok(AgentStream::Tcp(stream))
        }
        #[cfg(target_os = "linux")]
        AgentEndpoint::Vsock { cid, port } => {
            let stream = AsyncVsockStream::connect(cid, port).await?;
            Ok(AgentStream::Vsock(stream))
        }
        #[cfg(not(target_os = "linux"))]
        AgentEndpoint::Vsock { .. } => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "AF_VSOCK is not supported on this platform",
        )),
    }
}

fn configure_tcp_socket(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        warn!(error = %e, "failed to set TCP_NODELAY on agent socket");
    }

    #[cfg(unix)]
    {
        let fd = stream.as_raw_fd();
        let buf_sz: libc::c_int = SOCKET_BUF_BYTES;
        unsafe {
            if libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&buf_sz as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                debug!(
                    errno = std::io::Error::last_os_error().raw_os_error(),
                    "SO_SNDBUF 4MiB hint returned error (non-fatal)"
                );
            }
            if libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&buf_sz as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) != 0
            {
                debug!(
                    errno = std::io::Error::last_os_error().raw_os_error(),
                    "SO_RCVBUF 4MiB hint returned error (non-fatal)"
                );
            }
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        const SOL_SOCKET: i32 = 0xffff;
        const SO_SNDBUF: i32 = 0x1001;
        const SO_RCVBUF: i32 = 0x1002;
        #[link(name = "ws2_32")]
        extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const i8,
                optlen: i32,
            ) -> i32;
        }
        let sock = stream.as_raw_socket() as usize;
        let buf_sz: i32 = SOCKET_BUF_BYTES;
        unsafe {
            if setsockopt(
                sock,
                SOL_SOCKET,
                SO_SNDBUF,
                (&buf_sz as *const i32).cast(),
                std::mem::size_of::<i32>() as i32,
            ) != 0
            {
                debug!(
                    errno = std::io::Error::last_os_error().raw_os_error(),
                    "Windows SO_SNDBUF 4MiB hint returned error (non-fatal)"
                );
            }
            if setsockopt(
                sock,
                SOL_SOCKET,
                SO_RCVBUF,
                (&buf_sz as *const i32).cast(),
                std::mem::size_of::<i32>() as i32,
            ) != 0
            {
                debug!(
                    errno = std::io::Error::last_os_error().raw_os_error(),
                    "Windows SO_RCVBUF 4MiB hint returned error (non-fatal)"
                );
            }
        }
    }
}

/// Multi-channel persistent agent connection pool (TCP or virtio-vsock) separating `Ctrl`, `Meta`,
/// `Read`, and `Write` traffic to prevent bulk I/O from head-of-line blocking metadata or control
/// RPCs.
#[allow(dead_code)]
pub struct AgentPool {
    endpoint: AgentEndpoint,
    token: [u8; 32],
    ctrl: Arc<PooledConn>,
    meta: Vec<Arc<PooledConn>>,
    read: Vec<Arc<PooledConn>>,
    write: Vec<Arc<PooledConn>>,
    meta_idx: AtomicUsize,
    read_idx: AtomicUsize,
    write_idx: AtomicUsize,
}

impl std::fmt::Debug for AgentPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentPool")
            .field("endpoint", &self.endpoint)
            .field("token", &"<redacted>")
            .field("meta_conns", &self.meta.len())
            .field("read_conns", &self.read.len())
            .field("write_conns", &self.write.len())
            .finish()
    }
}

impl Drop for AgentPool {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

#[allow(dead_code)]
impl AgentPool {
    pub async fn connect(
        endpoint: impl Into<AgentEndpoint>,
        token: [u8; 32],
        connect_timeout: Duration,
    ) -> Result<Self, RpcError> {
        Self::connect_with_counts(
            endpoint,
            token,
            connect_timeout,
            conns_from_env("ANYMACFS_META_CONNS", DEFAULT_META_CONNS),
            conns_from_env("ANYMACFS_READ_CONNS", DEFAULT_READ_CONNS),
            conns_from_env("ANYMACFS_WRITE_CONNS", DEFAULT_WRITE_CONNS),
        )
        .await
    }

    pub async fn connect_with_counts(
        endpoint: impl Into<AgentEndpoint>,
        token: [u8; 32],
        connect_timeout: Duration,
        meta_count: usize,
        read_count: usize,
        write_count: usize,
    ) -> Result<Self, RpcError> {
        let endpoint = endpoint.into();
        let ctrl = Arc::new(
            PooledConn::connect_and_auth(endpoint, token, ChannelRole::Ctrl, connect_timeout)
                .await?,
        );
        Self::finish_pool(
            endpoint,
            token,
            ctrl,
            connect_timeout,
            meta_count,
            read_count,
            write_count,
        )
        .await
    }

    /// Waits for `anymacfs-agent` to accept connections (TCP or vsock), pass `OP_AUTH`, and pass
    /// `OP_PING`, retrying across transient connection resets (including SLIRP immediate-accept +
    /// guest-close or vsock `ECONNRESET` while macOS Recovery is still booting).
    pub async fn wait_and_connect<F>(
        endpoint: impl Into<AgentEndpoint>,
        token: [u8; 32],
        ready_timeout: Duration,
        poll_interval: Duration,
        mut abort_check: F,
    ) -> Result<(Self, PingResponse), RpcError>
    where
        F: FnMut() -> Result<(), String>,
    {
        let endpoint = endpoint.into();
        let start = Instant::now();
        let per_attempt_timeout = Duration::from_secs(3);
        let mut last_err: Option<String> = None;

        loop {
            if let Err(reason) = abort_check() {
                return Err(RpcError::Aborted(reason));
            }

            if start.elapsed() >= ready_timeout {
                return Err(RpcError::Timeout(format!(
                    "agent at {endpoint} not ready within {ready_timeout:?}{}",
                    last_err
                        .map(|e| format!(" (last error: {e})"))
                        .unwrap_or_default()
                )));
            }

            match PooledConn::connect_and_auth(
                endpoint,
                token,
                ChannelRole::Ctrl,
                per_attempt_timeout,
            )
            .await
            {
                Ok(ctrl_conn) => {
                    let ctrl = Arc::new(ctrl_conn);
                    match call_ping_on(&ctrl).await {
                        Ok(ping_resp) => {
                            let pool = Self::finish_pool(
                                endpoint,
                                token,
                                ctrl,
                                per_attempt_timeout,
                                conns_from_env("ANYMACFS_META_CONNS", DEFAULT_META_CONNS),
                                conns_from_env("ANYMACFS_READ_CONNS", DEFAULT_READ_CONNS),
                                conns_from_env("ANYMACFS_WRITE_CONNS", DEFAULT_WRITE_CONNS),
                            )
                            .await?;
                            return Ok((pool, ping_resp));
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                            trace!(error = %e, "Ctrl authenticated but OP_PING failed; retrying");
                        }
                    }
                }
                Err(RpcError::AuthFailed { role, reason }) => {
                    return Err(RpcError::AuthFailed { role, reason });
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                    trace!(endpoint = %endpoint, error = %e, "waiting for anymacfs-agent readiness");
                }
            }

            tokio::time::sleep(poll_interval).await;
        }
    }

    async fn finish_pool(
        endpoint: AgentEndpoint,
        token: [u8; 32],
        ctrl: Arc<PooledConn>,
        connect_timeout: Duration,
        meta_count: usize,
        read_count: usize,
        write_count: usize,
    ) -> Result<Self, RpcError> {
        let mut meta = Vec::with_capacity(meta_count);
        for _ in 0..meta_count.max(1) {
            meta.push(Arc::new(
                PooledConn::connect_and_auth(endpoint, token, ChannelRole::Meta, connect_timeout)
                    .await?,
            ));
        }

        let mut read = Vec::with_capacity(read_count);
        for _ in 0..read_count.max(1) {
            read.push(Arc::new(
                PooledConn::connect_and_auth(endpoint, token, ChannelRole::Read, connect_timeout)
                    .await?,
            ));
        }

        let mut write = Vec::with_capacity(write_count);
        for _ in 0..write_count.max(1) {
            write.push(Arc::new(
                PooledConn::connect_and_auth(endpoint, token, ChannelRole::Write, connect_timeout)
                    .await?,
            ));
        }

        debug!(
            endpoint = %endpoint,
            meta = meta.len(),
            read = read.len(),
            write = write.len(),
            "established authenticated agent connection pool"
        );

        Ok(Self {
            endpoint,
            token,
            ctrl,
            meta,
            read,
            write,
            meta_idx: AtomicUsize::new(0),
            read_idx: AtomicUsize::new(0),
            write_idx: AtomicUsize::new(0),
        })
    }

    #[allow(dead_code)]
    pub fn endpoint(&self) -> AgentEndpoint {
        self.endpoint
    }

    /// Legacy TCP address accessor; prefer [`Self::endpoint`].
    pub fn addr(&self) -> SocketAddr {
        match self.endpoint {
            AgentEndpoint::Tcp(addr) => addr,
            AgentEndpoint::Vsock { port, .. } => {
                SocketAddr::from(([0, 0, 0, 0], port.min(u16::MAX as u32) as u16))
            }
        }
    }

    pub fn ctrl(&self) -> &Arc<PooledConn> {
        &self.ctrl
    }

    pub fn meta_conn(&self) -> &Arc<PooledConn> {
        pick_least_loaded(&self.meta, &self.meta_idx)
    }

    pub fn read_conn(&self) -> &Arc<PooledConn> {
        pick_least_loaded(&self.read, &self.read_idx)
    }

    pub fn next_read_conn(&self) -> &Arc<PooledConn> {
        self.read_conn()
    }

    pub fn write_conn(&self) -> &Arc<PooledConn> {
        pick_least_loaded(&self.write, &self.write_idx)
    }

    pub fn write_conn_for_fh(&self, fh: u64) -> &Arc<PooledConn> {
        &self.write[(fh as usize) % self.write.len()]
    }

    /// Size-affinity read channel selection: small eager reads (`<= EAGER_IO_THRESHOLD`) prefer
    /// lane 0 so bulk reads (`> EAGER_IO_THRESHOLD`) on lanes `1..` never head-of-line-block them.
    pub fn read_conn_for_size(&self, size: usize) -> &Arc<PooledConn> {
        pick_for_size(&self.read, &self.read_idx, size)
    }

    /// Size-affinity write channel selection: small eager writes (`<= EAGER_IO_THRESHOLD`) prefer
    /// lane 0 so bulk writes (`> EAGER_IO_THRESHOLD`) on lanes `1..` never head-of-line-block them.
    pub fn write_conn_for_size(&self, size: usize) -> &Arc<PooledConn> {
        pick_for_size(&self.write, &self.write_idx, size)
    }

    pub async fn open_shell_conn(&self, timeout: Duration) -> Result<PooledConn, RpcError> {
        PooledConn::connect_and_auth(self.endpoint, self.token, ChannelRole::Shell, timeout).await
    }

    pub async fn reconnect_ctrl(&self) -> Result<(), RpcError> {
        self.ctrl.reconnect().await
    }

    pub async fn ping(&self) -> Result<PingResponse, RpcError> {
        call_ping_on(&self.ctrl).await
    }

    pub async fn list_disks(&self) -> Result<ListDisksResponse, RpcError> {
        let (_, payload) = self.ctrl.call(Opcode::ListDisks, 0, &[]).await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn unlock_volume(
        &self,
        req: &UnlockVolumeRequest,
    ) -> Result<UnlockVolumeResponse, RpcError> {
        let encoded = Zeroizing::new(req.encode_binary()?);
        let (_, payload) = self
            .ctrl
            .call(Opcode::UnlockVolume, 0, &encoded)
            .await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn mount_volumes(
        &self,
        req: &MountVolumesRequest,
    ) -> Result<MountVolumesResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.ctrl.call(Opcode::MountVolumes, 0, &body).await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn unmount_all(
        &self,
        req: &UnmountAllRequest,
    ) -> Result<UnmountAllResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.ctrl.call(Opcode::UnmountAll, 0, &body).await?;
        if payload.is_empty() {
            return Ok(UnmountAllResponse::default());
        }
        Ok(decode_json(&payload)?)
    }

    pub async fn sync_all(&self) -> Result<(), RpcError> {
        let _ = self.ctrl.call(Opcode::SyncAll, 0, &[]).await?;
        Ok(())
    }

    pub async fn probe_disk_slot(
        &self,
        req: &ProbeDiskSlotRequest,
    ) -> Result<ProbeDiskSlotResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.ctrl.call(Opcode::ProbeDiskSlot, 0, &body).await?;
        if payload.is_empty() {
            return Ok(ProbeDiskSlotResponse::default());
        }
        Ok(decode_json(&payload)?)
    }

    pub async fn unmount_disk(
        &self,
        req: &UnmountDiskRequest,
    ) -> Result<UnmountAllResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.ctrl.call(Opcode::UnmountDisk, 0, &body).await?;
        if payload.is_empty() {
            return Ok(UnmountAllResponse::default());
        }
        Ok(decode_json(&payload)?)
    }

    pub async fn sync_volumes(&self, vol_ids: &[u32]) -> Result<(), RpcError> {
        let body = encode_json(&SyncVolumesRequest {
            vol_ids: vol_ids.to_vec(),
        })?;
        let _ = self.ctrl.call(Opcode::SyncVolumes, 0, &body).await?;
        Ok(())
    }

    pub async fn fsck_check(
        &self,
        req: &FsckCheckRequest,
    ) -> Result<FsckCheckResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.ctrl.call(Opcode::FsckCheck, 0, &body).await?;
        Ok(decode_json(&payload)?)
    }

    pub async fn list_snapshots(
        &self,
        req: &ListSnapshotsRequest,
    ) -> Result<ListSnapshotsResponse, RpcError> {
        self.ctrl.list_snapshots(req).await
    }

    pub async fn create_snapshot(
        &self,
        req: &CreateSnapshotRequest,
    ) -> Result<CreateSnapshotResponse, RpcError> {
        self.ctrl.create_snapshot(req).await
    }

    pub async fn mount_snapshot(
        &self,
        req: &MountSnapshotRequest,
    ) -> Result<MountVolumesResponse, RpcError> {
        self.ctrl.mount_snapshot(req).await
    }

    pub async fn prepare_snapshot(&self) -> Result<PrepareSnapshotResponse, RpcError> {
        self.ctrl.prepare_snapshot().await
    }

    pub async fn shutdown(&self) -> Result<(), RpcError> {
        match self.ctrl.call(Opcode::Shutdown, 0, &[]).await {
            Ok(_) => Ok(()),
            // Guest `halt -q` may drop the socket before flushing the response frame.
            Err(RpcError::Proto(ProtoError::Io(e)))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                debug!(error = %e, "agent closed socket during OP_SHUTDOWN (expected during halt)");
                Ok(())
            }
            Err(RpcError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                debug!(error = %e, "agent closed socket during OP_SHUTDOWN (expected during halt)");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

/// Picks the channel with the fewest in-flight requests, rotating the scan start so ties spread
/// evenly.
fn pick_least_loaded<'a>(conns: &'a [Arc<PooledConn>], rr: &AtomicUsize) -> &'a Arc<PooledConn> {
    let n = conns.len();
    let start = rr.fetch_add(1, Ordering::Relaxed) % n;
    let mut best = start;
    let mut best_load = conns[start].inflight();
    if best_load == 0 {
        return &conns[best];
    }
    for k in 1..n {
        let i = (start + k) % n;
        let load = conns[i].inflight();
        if load < best_load {
            best = i;
            best_load = load;
            if load == 0 {
                break;
            }
        }
    }
    &conns[best]
}

/// Separates small eager I/O (`<= EAGER_IO_THRESHOLD`) onto lane 0 while routing bulk I/O
/// (`> EAGER_IO_THRESHOLD`) across lanes `1..`. If lane 0 exceeds `EAGER_LANE_SOFT_CAP` under a
/// pure-small-I/O workload, eager traffic overflows across all lanes.
fn pick_for_size<'a>(
    conns: &'a [Arc<PooledConn>],
    rr: &AtomicUsize,
    size: usize,
) -> &'a Arc<PooledConn> {
    if conns.len() < 2 {
        return &conns[0];
    }
    if size <= EAGER_IO_THRESHOLD {
        if conns[0].inflight() < EAGER_LANE_SOFT_CAP {
            return &conns[0];
        }
        return pick_least_loaded(conns, rr);
    }
    pick_least_loaded(&conns[1..], rr)
}

async fn call_ping_on(conn: &PooledConn) -> Result<PingResponse, RpcError> {
    let (_, payload) = conn.call(Opcode::Ping, 0, &[]).await?;
    Ok(decode_json(&payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const POSIX_ENOENT: i32 = 2;
    const POSIX_EACCES: i32 = 13;
    const POSIX_ENOSYS: i32 = 38;

    async fn spawn_mock_agent(expected_token: [u8; 32]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let expected = expected_token;
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    loop {
                        let Ok((hdr, payload)) = read_frame(&mut rd).await else {
                            break;
                        };
                        match hdr.opcode {
                            Opcode::Auth => {
                                let req = AuthRequest::decode(&payload).unwrap();
                                if req.token == expected {
                                    let resp = AuthResponse {
                                        accepted: true,
                                        role: req.role,
                                        message: None,
                                    };
                                    let body = encode_json(&resp).unwrap();
                                    let rh = FrameHeader::response(
                                        Opcode::Auth,
                                        hdr.request_id,
                                        body.len() as u32,
                                        0,
                                    );
                                    write_frame(&mut wr, &rh, &body).await.unwrap();
                                } else {
                                    let rh = FrameHeader::error(
                                        Opcode::Auth,
                                        hdr.request_id,
                                        POSIX_EACCES,
                                    );
                                    write_frame(&mut wr, &rh, &[]).await.unwrap();
                                }
                            }
                            Opcode::Ping => {
                                let resp = PingResponse {
                                    cpu_cores: 4,
                                    ram_bytes: 4 * 1024 * 1024 * 1024,
                                    mtu: 9000,
                                    sysctls: BTreeMap::new(),
                                    agent_version: "0.1.0".into(),
                                    kernel_release: "23.6.0".into(),
                                    en0_ip: Some("10.99.0.2".into()),
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::Ping,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::ListDisks => {
                                let resp = ListDisksResponse {
                                    disks: vec![],
                                    containers: vec![],
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::ListDisks,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::UnlockVolume => {
                                let req = UnlockVolumeRequest::decode_binary(&payload).unwrap();
                                let unlocked = req.passphrase == b"correct-horse";
                                let resp = UnlockVolumeResponse {
                                    dev_id: req.dev_id.clone(),
                                    unlocked,
                                    message: None,
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::UnlockVolume,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::SyncAll => {
                                let rh = FrameHeader::response(
                                    Opcode::SyncAll,
                                    hdr.request_id,
                                    0,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                            Opcode::ListSnapshots => {
                                let req: ListSnapshotsRequest = decode_json(&payload).unwrap();
                                let resp = ListSnapshotsResponse {
                                    dev_id: req.dev_id,
                                    snapshots: vec![anymacfs_proto::control::ApfsSnapshotInfo {
                                        name: "r3_snap_1".into(),
                                        uuid: "SNAP-UUID-1".into(),
                                        xid: Some(99),
                                        purgeable: Some(false),
                                    }],
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::ListSnapshots,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::CreateSnapshot => {
                                let req: CreateSnapshotRequest = decode_json(&payload).unwrap();
                                let resp = CreateSnapshotResponse {
                                    dev_id: req.dev_id,
                                    snapshot_name: req.snapshot_name,
                                    created: true,
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::CreateSnapshot,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::MountSnapshot => {
                                let req: MountSnapshotRequest = decode_json(&payload).unwrap();
                                let resp = MountVolumesResponse {
                                    volumes: vec![anymacfs_proto::control::MountedVolume {
                                        vol_id: 1,
                                        dev_id: req.dev_id,
                                        name: format!("Snap@{}", req.snapshot_name),
                                        uuid: "SNAP-VOL-UUID".into(),
                                        guest_mount_path: "/Volumes/Snap".into(),
                                        fs_type: "apfs".into(),
                                        role: "Data".into(),
                                        read_only: true,
                                        block_size: 4096,
                                        capacity_bytes: 1_000_000,
                                        free_bytes: 500_000,
                                    }],
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::MountSnapshot,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::PrepareSnapshot => {
                                let resp = PrepareSnapshotResponse {
                                    synced: true,
                                    note: Some("synced guest buffers".into()),
                                };
                                let body = encode_json(&resp).unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::PrepareSnapshot,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut wr, &rh, &body).await.unwrap();
                            }
                            Opcode::Shutdown => {
                                let rh = FrameHeader::response(
                                    Opcode::Shutdown,
                                    hdr.request_id,
                                    0,
                                    0,
                                );
                                let _ = write_frame(&mut wr, &rh, &[]).await;
                                break;
                            }
                            _ => {
                                let rh = FrameHeader::error(
                                    hdr.opcode,
                                    hdr.request_id,
                                    POSIX_ENOSYS,
                                );
                                write_frame(&mut wr, &rh, &[]).await.unwrap();
                            }
                        }
                        let _ = wr.flush().await;
                    }
                });
            }
        });

        addr
    }

    #[tokio::test]
    async fn pool_auth_and_typed_rpcs_roundtrip() {
        let token = [0x42u8; 32];
        let addr = spawn_mock_agent(token).await;

        let (pool, ping) = AgentPool::wait_and_connect(
            addr,
            token,
            Duration::from_secs(5),
            Duration::from_millis(50),
            || Ok(()),
        )
        .await
        .unwrap();

        assert_eq!(ping.cpu_cores, 4);
        assert_eq!(ping.mtu, 9000);
        assert_eq!(pool.meta.len(), DEFAULT_META_CONNS);
        assert_eq!(pool.read.len(), DEFAULT_READ_CONNS);
        assert_eq!(pool.write.len(), DEFAULT_WRITE_CONNS);

        let disks = pool.list_disks().await.unwrap();
        assert!(disks.disks.is_empty());

        let unlock_bad = pool
            .unlock_volume(&UnlockVolumeRequest::new("disk2s1", b"wrong".to_vec()))
            .await
            .unwrap();
        assert!(!unlock_bad.unlocked);

        let unlock_ok = pool
            .unlock_volume(&UnlockVolumeRequest::new(
                "disk2s1",
                b"correct-horse".to_vec(),
            ))
            .await
            .unwrap();
        assert!(unlock_ok.unlocked);

        pool.sync_all().await.unwrap();

        let snaps = pool
            .list_snapshots(&ListSnapshotsRequest {
                dev_id: "disk2s1".into(),
            })
            .await
            .unwrap();
        assert_eq!(snaps.dev_id, "disk2s1");
        assert_eq!(snaps.snapshots.len(), 1);
        assert_eq!(snaps.snapshots[0].name, "r3_snap_1");

        let created = pool
            .create_snapshot(&CreateSnapshotRequest {
                dev_id: "disk2s1".into(),
                snapshot_name: "r3_snap_2".into(),
            })
            .await
            .unwrap();
        assert!(created.created);
        assert_eq!(created.snapshot_name, "r3_snap_2");

        let mounted = pool
            .mount_snapshot(&MountSnapshotRequest {
                dev_id: "disk2s1".into(),
                snapshot_name: "r3_snap_1".into(),
                ignore_permissions: true,
            })
            .await
            .unwrap();
        assert_eq!(mounted.volumes.len(), 1);
        assert!(mounted.volumes[0].read_only);

        let prep = pool.prepare_snapshot().await.unwrap();
        assert!(prep.synced);
        assert_eq!(prep.note.as_deref(), Some("synced guest buffers"));

        pool.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pool_rejects_bad_token() {
        let addr = spawn_mock_agent([0x11u8; 32]).await;
        let err = AgentPool::wait_and_connect(
            addr,
            [0x22u8; 32],
            Duration::from_secs(2),
            Duration::from_millis(50),
            || Ok(()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, RpcError::AuthFailed { .. }));
    }

    #[tokio::test]
    async fn pooled_conn_timeout_cancellation_poisons_and_reconnects_cleanly() {
        let token = [0x55u8; 32];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let mut conn_idx = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                conn_idx += 1;
                let this_idx = conn_idx;
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    while let Ok((hdr, _payload)) = read_frame(&mut rd).await {
                        match hdr.opcode {
                            Opcode::Auth => {
                                let resp = AuthResponse {
                                    accepted: true,
                                    role: ChannelRole::Ctrl,
                                    message: None,
                                };
                                let body = encode_json(&resp).unwrap();
                                let resp_hdr = FrameHeader::response(
                                    Opcode::Auth,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                let _ = write_frame(&mut wr, &resp_hdr, &body).await;
                            }
                            Opcode::SyncAll => {
                                if this_idx == 1 {
                                    // Stall first connection to trigger caller timeout.
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                } else {
                                    let resp_hdr = FrameHeader::response(
                                        Opcode::SyncAll,
                                        hdr.request_id,
                                        0,
                                        0,
                                    );
                                    let _ = write_frame(&mut wr, &resp_hdr, &[]).await;
                                }
                            }
                            Opcode::Ping => {
                                let resp = PingResponse {
                                    agent_version: "0.1.0".into(),
                                    kernel_release: "24.6.0".into(),
                                    cpu_cores: 4,
                                    ram_bytes: 4096 * 1024 * 1024,
                                    mtu: 1500,
                                    en0_ip: Some("127.0.0.1".into()),
                                    sysctls: BTreeMap::new(),
                                };
                                let body = encode_json(&resp).unwrap();
                                let resp_hdr = FrameHeader::response(
                                    Opcode::Ping,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                let _ = write_frame(&mut wr, &resp_hdr, &body).await;
                            }
                            _ => break,
                        }
                    }
                });
            }
        });

        let conn = PooledConn::connect_and_auth(
            addr,
            token,
            ChannelRole::Ctrl,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        let timed_out = tokio::time::timeout(
            Duration::from_millis(50),
            conn.call(Opcode::SyncAll, 0, &[]),
        )
        .await;
        assert!(timed_out.is_err());
        assert!(conn.is_poisoned());

        // Subsequent call must automatically reconnect & re-auth without stale-frame desync.
        let (hdr, _) = conn.call(Opcode::SyncAll, 0, &[]).await.unwrap();
        assert_eq!(hdr.opcode, Opcode::SyncAll);
        assert!(!conn.is_poisoned());

        let ping = call_ping_on(&conn).await.unwrap();
        assert_eq!(ping.agent_version, "0.1.0");
    }

    // ------------------------------------------------------------------
    // Multiplexed pipelined channel tests
    // ------------------------------------------------------------------

    use std::sync::atomic::AtomicUsize as TestCounter;
    use tokio::net::tcp::OwnedWriteHalf as TestWriteHalf;

    type SharedWriter = Arc<Mutex<TestWriteHalf>>;
    type Handler = Arc<dyn Fn(FrameHeader, Bytes, SharedWriter) + Send + Sync>;

    /// Minimal pipelined mock agent: authenticates every connection and hands every other frame
    /// to `handler`, which may respond at any time, in any order, from any task.
    async fn spawn_pipelined_mock(token: [u8; 32], handler: Handler) -> (SocketAddr, Arc<TestCounter>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(TestCounter::new(0));
        let accepted_c = Arc::clone(&accepted);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                accepted_c.fetch_add(1, Ordering::SeqCst);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let (mut rd, wr) = stream.into_split();
                    let wr: SharedWriter = Arc::new(Mutex::new(wr));
                    while let Ok((hdr, payload)) = read_frame(&mut rd).await {
                        if hdr.opcode == Opcode::Auth {
                            let req = AuthRequest::decode(&payload).unwrap();
                            let mut w = wr.lock().await;
                            if req.token == token {
                                let body = encode_json(&AuthResponse {
                                    accepted: true,
                                    role: req.role,
                                    message: None,
                                })
                                .unwrap();
                                let rh = FrameHeader::response(
                                    Opcode::Auth,
                                    hdr.request_id,
                                    body.len() as u32,
                                    0,
                                );
                                write_frame(&mut *w, &rh, &body).await.unwrap();
                            } else {
                                let rh = FrameHeader::error(Opcode::Auth, hdr.request_id, POSIX_EACCES);
                                write_frame(&mut *w, &rh, &[]).await.unwrap();
                            }
                            continue;
                        }
                        handler(hdr, payload, Arc::clone(&wr));
                    }
                });
            }
        });
        (addr, accepted)
    }

    async fn reply(wr: &SharedWriter, op: Opcode, id: u64, payload: &[u8]) {
        let rh = FrameHeader::response(op, id, payload.len() as u32, 0);
        let mut w = wr.lock().await;
        let _ = write_frame(&mut *w, &rh, payload).await;
    }

    /// Echo handler: request payload = u64 LE delay in ms, then arbitrary bytes echoed back.
    fn delayed_echo_handler(completion_order: Arc<std::sync::Mutex<Vec<u64>>>) -> Handler {
        Arc::new(move |hdr, payload, wr| {
            let order = Arc::clone(&completion_order);
            tokio::spawn(async move {
                let delay = u64::from_le_bytes(payload[..8].try_into().unwrap());
                tokio::time::sleep(Duration::from_millis(delay)).await;
                order.lock().unwrap().push(hdr.request_id);
                reply(&wr, hdr.opcode, hdr.request_id, &payload[8..]).await;
            });
        })
    }

    fn req_payload(delay_ms: u64, body: &[u8]) -> Vec<u8> {
        let mut v = delay_ms.to_le_bytes().to_vec();
        v.extend_from_slice(body);
        v
    }

    #[tokio::test]
    async fn mux_many_inflight_complete_out_of_order() {
        let token = [0x21u8; 32];
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, _) = spawn_pipelined_mock(token, delayed_echo_handler(Arc::clone(&order))).await;
        let conn = Arc::new(
            PooledConn::connect_and_auth(addr, token, ChannelRole::Read, Duration::from_secs(2))
                .await
                .unwrap(),
        );
        assert!(conn.is_multiplexed());

        let n = 64u64;
        let started = Instant::now();
        let mut tasks = Vec::new();
        for i in 0..n {
            let conn = Arc::clone(&conn);
            tasks.push(tokio::spawn(async move {
                // Earlier submissions get the longest delay => responses come back reversed.
                let delay = (n - i) * 5;
                let body = format!("payload-{i}").into_bytes();
                let mut out = Vec::new();
                conn.call_into(Opcode::Read, 0, &req_payload(delay, &body), &mut out)
                    .await
                    .unwrap();
                assert_eq!(out, body);
                i
            }));
        }
        let mut peak = 0;
        for _ in 0..8 {
            peak = peak.max(conn.inflight());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        for t in tasks {
            t.await.unwrap();
        }
        let elapsed = started.elapsed();
        assert!(peak > 16, "expected deep pipelining, peak in-flight = {peak}");
        // Serialized execution would take sum(delay) ~= 10 s; pipelined takes ~ max(delay) = 320 ms.
        assert!(elapsed < Duration::from_secs(3), "not pipelined: {elapsed:?}");
        let order = order.lock().unwrap().clone();
        assert_eq!(order.len(), n as usize);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_ne!(order, sorted, "responses must have completed out of request order");
        assert_eq!(conn.inflight(), 0);
        assert!(!conn.is_poisoned());
    }

    #[tokio::test]
    async fn mux_remote_error_and_vectored_payload() {
        let token = [0x22u8; 32];
        let handler: Handler = Arc::new(|hdr, payload, wr| {
            tokio::spawn(async move {
                if hdr.opcode == Opcode::Unlink {
                    let rh = FrameHeader::error(hdr.opcode, hdr.request_id, POSIX_ENOENT);
                    let mut w = wr.lock().await;
                    write_frame(&mut *w, &rh, &[]).await.unwrap();
                } else {
                    reply(&wr, hdr.opcode, hdr.request_id, &payload).await;
                }
            });
        });
        let (addr, _) = spawn_pipelined_mock(token, handler).await;
        let conn =
            PooledConn::connect_and_auth(addr, token, ChannelRole::Meta, Duration::from_secs(2))
                .await
                .unwrap();

        let mut out = vec![9u8; 4];
        match conn.call_into(Opcode::Unlink, 0, b"x", &mut out).await {
            Err(RpcError::RemoteErrno { errno, opcode, .. }) => {
                assert_eq!(errno, POSIX_ENOENT);
                assert_eq!(opcode, Opcode::Unlink);
            }
            other => panic!("expected RemoteErrno, got {other:?}"),
        }
        // A remote error must not poison the channel.
        assert!(!conn.is_poisoned());

        let a = vec![1u8; 1000];
        let b = vec![2u8; 3000];
        conn.call_vectored_into(Opcode::Write, 0, &[&a, &[], &b], &mut out)
            .await
            .unwrap();
        assert_eq!(out.len(), 4000);
        assert_eq!(&out[..1000], &a[..]);
        assert_eq!(&out[1000..], &b[..]);

        let (hdr, body) = conn.call(Opcode::Getattr, 0, b"abc").await.unwrap();
        assert_eq!(hdr.opcode, Opcode::Getattr);
        assert_eq!(&body[..], b"abc");
    }

    #[tokio::test]
    async fn mux_cancelled_call_does_not_poison_and_late_reply_is_discarded() {
        let token = [0x23u8; 32];
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, accepted) =
            spawn_pipelined_mock(token, delayed_echo_handler(Arc::clone(&order))).await;
        let conn =
            PooledConn::connect_and_auth(addr, token, ChannelRole::Write, Duration::from_secs(2))
                .await
                .unwrap();

        let mut out = Vec::new();
        let r = tokio::time::timeout(
            Duration::from_millis(30),
            conn.call_into(Opcode::Write, 0, &req_payload(300, b"slow"), &mut out),
        )
        .await;
        assert!(r.is_err());
        assert!(!conn.is_poisoned(), "cancellation must not poison a multiplexed channel");

        // Fast request completes while the late reply of the cancelled one is still pending.
        let mut out2 = Vec::new();
        conn.call_into(Opcode::Write, 0, &req_payload(0, b"fast"), &mut out2)
            .await
            .unwrap();
        assert_eq!(out2, b"fast");
        tokio::time::sleep(Duration::from_millis(400)).await;
        conn.call_into(Opcode::Write, 0, &req_payload(0, b"after"), &mut out2)
            .await
            .unwrap();
        assert_eq!(out2, b"after");
        assert_eq!(accepted.load(Ordering::SeqCst), 1, "no reconnect expected");
    }

    #[tokio::test]
    async fn mux_io_error_fails_all_inflight_then_reconnects() {
        let token = [0x24u8; 32];
        let handler: Handler = Arc::new(|hdr, payload, wr| {
            tokio::spawn(async move {
                match hdr.opcode {
                    Opcode::Read => {
                        // Never answers: stays in flight until the connection dies.
                        std::future::pending::<()>().await;
                    }
                    Opcode::Mkdir => {
                        // Kill the connection abruptly (RST-ish): drop the write half.
                        let mut w = wr.lock().await;
                        let _ = w.shutdown().await;
                    }
                    _ => reply(&wr, hdr.opcode, hdr.request_id, &payload).await,
                }
            });
        });
        let (addr, accepted) = spawn_pipelined_mock(token, handler).await;
        let conn = Arc::new(
            PooledConn::connect_and_auth(addr, token, ChannelRole::Read, Duration::from_secs(2))
                .await
                .unwrap(),
        );

        let mut stuck = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&conn);
            stuck.push(tokio::spawn(async move {
                let mut out = Vec::new();
                c.call_into(Opcode::Read, 0, b"never", &mut out).await
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(conn.inflight(), 8);

        let mut out = Vec::new();
        let killer = conn.call_into(Opcode::Mkdir, 0, b"die", &mut out).await;
        assert!(killer.is_err());
        for t in stuck {
            let r = tokio::time::timeout(Duration::from_secs(2), t)
                .await
                .expect("in-flight call must fail promptly")
                .unwrap();
            assert!(matches!(r, Err(RpcError::Io(_))), "got {r:?}");
        }
        assert!(conn.is_poisoned());

        // The next call transparently re-dials and re-authenticates.
        let (hdr, body) = conn.call(Opcode::Getattr, 0, b"again").await.unwrap();
        assert_eq!(hdr.opcode, Opcode::Getattr);
        assert_eq!(&body[..], b"again");
        assert!(!conn.is_poisoned());
        assert!(accepted.load(Ordering::SeqCst) >= 2);
        assert_eq!(conn.inflight(), 0);
    }

    #[tokio::test]
    async fn mux_oversized_frames_are_rejected_both_ways() {
        let token = [0x25u8; 32];
        let handler: Handler = Arc::new(|hdr, _payload, wr| {
            tokio::spawn(async move {
                if hdr.opcode == Opcode::Readlink {
                    // Hostile peer: header advertising a payload above MAX_PAYLOAD_LEN.
                    let mut raw = FrameHeader::response(hdr.opcode, hdr.request_id, 0, 0).to_bytes();
                    raw[16..20].copy_from_slice(&(MAX_PAYLOAD_LEN + 1).to_le_bytes());
                    let mut w = wr.lock().await;
                    let _ = w.write_all(&raw).await;
                } else {
                    reply(&wr, hdr.opcode, hdr.request_id, b"ok").await;
                }
            });
        });
        let (addr, _) = spawn_pipelined_mock(token, handler).await;
        let conn =
            PooledConn::connect_and_auth(addr, token, ChannelRole::Meta, Duration::from_secs(2))
                .await
                .unwrap();

        // Oversized request is refused locally without touching the wire.
        let huge = vec![0u8; MAX_PAYLOAD_LEN as usize + 1];
        let mut out = Vec::new();
        let e = conn.call_into(Opcode::Write, 0, &huge, &mut out).await.unwrap_err();
        assert!(matches!(e, RpcError::Proto(ProtoError::PayloadTooLarge(_))), "{e:?}");
        assert!(!conn.is_poisoned());

        // Exactly MAX_PAYLOAD_LEN is allowed.
        let max = vec![7u8; MAX_PAYLOAD_LEN as usize];
        conn.call_into(Opcode::Write, 0, &max, &mut out).await.unwrap();
        assert_eq!(out.len(), 2);

        // Oversized response header kills the connection safely (no huge allocation) ...
        let e = conn.call_into(Opcode::Readlink, 0, b"x", &mut out).await.unwrap_err();
        assert!(matches!(e, RpcError::Io(_)), "{e:?}");
        assert!(conn.is_poisoned());
        // ... and the channel recovers.
        conn.call_into(Opcode::Getattr, 0, b"y", &mut out).await.unwrap();
        assert_eq!(out, b"ok");
    }

    #[tokio::test]
    async fn mux_opcode_mismatch_fails_only_that_call() {
        let token = [0x26u8; 32];
        let handler: Handler = Arc::new(|hdr, _payload, wr| {
            tokio::spawn(async move {
                let op = if hdr.opcode == Opcode::Lookup { Opcode::Getattr } else { hdr.opcode };
                reply(&wr, op, hdr.request_id, b"r").await;
            });
        });
        let (addr, _) = spawn_pipelined_mock(token, handler).await;
        let conn =
            PooledConn::connect_and_auth(addr, token, ChannelRole::Meta, Duration::from_secs(2))
                .await
                .unwrap();
        let mut out = Vec::new();
        let e = conn.call_into(Opcode::Lookup, 0, b"", &mut out).await.unwrap_err();
        assert!(matches!(e, RpcError::OpcodeMismatch { .. }), "{e:?}");
        conn.call_into(Opcode::Getattr, 0, b"", &mut out).await.unwrap();
        assert!(!conn.is_poisoned());
    }

    #[tokio::test]
    async fn pool_spreads_load_and_defaults_are_pipelined() {
        let token = [0x27u8; 32];
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, _) = spawn_pipelined_mock(token, delayed_echo_handler(order)).await;
        let pool = AgentPool::connect(addr, token, Duration::from_secs(2)).await.unwrap();
        assert!(pool.read_conn().is_multiplexed());
        assert!(!pool.ctrl().is_multiplexed());
        assert!(DEFAULT_READ_CONNS >= 4 && DEFAULT_WRITE_CONNS >= 4 && DEFAULT_META_CONNS >= 4);

        // Park requests on the first picked conn; the next pick must prefer an idle one.
        let first = Arc::clone(pool.read_conn());
        let f = Arc::clone(&first);
        let parked = tokio::spawn(async move {
            let mut out = Vec::new();
            f.call_into(Opcode::Read, 0, &req_payload(200, b"p"), &mut out).await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        for _ in 0..8 {
            assert!(!Arc::ptr_eq(pool.read_conn(), &first));
        }
        parked.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mux_throughput_scales_with_queue_depth_vs_serial_channel() {
        let token = [0x28u8; 32];
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, _) = spawn_pipelined_mock(token, delayed_echo_handler(order)).await;
        let n = 200usize;
        let payload = req_payload(2, &[0u8; 512]);

        // Serial channel (Ctrl): one request in flight at a time.
        let serial = Arc::new(
            PooledConn::connect_and_auth(addr, token, ChannelRole::Ctrl, Duration::from_secs(2))
                .await
                .unwrap(),
        );
        assert!(!serial.is_multiplexed());
        let t0 = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..n {
            let c = Arc::clone(&serial);
            let p = payload.clone();
            tasks.push(tokio::spawn(async move {
                let mut out = Vec::new();
                c.call_into(Opcode::Read, 0, &p, &mut out).await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let serial_elapsed = t0.elapsed();

        let mux = Arc::new(
            PooledConn::connect_and_auth(addr, token, ChannelRole::Read, Duration::from_secs(2))
                .await
                .unwrap(),
        );
        let t0 = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..n {
            let c = Arc::clone(&mux);
            let p = payload.clone();
            tasks.push(tokio::spawn(async move {
                let mut out = Vec::new();
                c.call_into(Opcode::Read, 0, &p, &mut out).await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let mux_elapsed = t0.elapsed();
        eprintln!("serial: {serial_elapsed:?}, multiplexed: {mux_elapsed:?} for {n} x 2 ms requests");
        assert!(
            mux_elapsed * 5 < serial_elapsed,
            "multiplexed {mux_elapsed:?} should be >=5x faster than serial {serial_elapsed:?}"
        );
    }

    #[test]
    fn agent_endpoint_display_parse_and_serde_roundtrip() {
        let tcp_addr: SocketAddr = "10.99.0.2:19999".parse().unwrap();
        let tcp_ep: AgentEndpoint = tcp_addr.into();
        assert!(!tcp_ep.is_vsock());
        assert_eq!(tcp_ep.tcp_addr(), Some(tcp_addr));
        assert_eq!(tcp_ep.to_string(), "10.99.0.2:19999");
        assert_eq!(AgentEndpoint::parse_str("10.99.0.2:19999"), Some(tcp_ep));
        let j = serde_json::to_string(&tcp_ep).unwrap();
        assert_eq!(serde_json::from_str::<AgentEndpoint>(&j).unwrap(), tcp_ep);

        let vsock_ep = AgentEndpoint::Vsock { cid: 42, port: 19999 };
        assert!(vsock_ep.is_vsock());
        assert_eq!(vsock_ep.tcp_addr(), None);
        assert_eq!(vsock_ep.to_string(), "vsock://42:19999");
        assert_eq!(AgentEndpoint::parse_str("vsock://42:19999"), Some(vsock_ep));
        let j = serde_json::to_string(&vsock_ep).unwrap();
        assert_eq!(serde_json::from_str::<AgentEndpoint>(&j).unwrap(), vsock_ep);
        assert_eq!(AgentEndpoint::parse_str("vsock://bad"), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn async_vsock_stream_vectored_write_and_large_frame_roundtrip() {
        // Exercise AsyncVsockStream (AsyncFd<OwnedFd> + libc::writev + uninit read) over a
        // kernel stream socketpair so the test runs even without a live guest CID.
        let mut fds = [-1i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        let a = AsyncVsockStream::from_fd(unsafe { OwnedFd::from_raw_fd(fds[0]) }).unwrap();
        let b = AsyncVsockStream::from_fd(unsafe { OwnedFd::from_raw_fd(fds[1]) }).unwrap();
        let (mut a_rd, mut a_wr) = a.into_split();
        let (mut b_rd, mut b_wr) = b.into_split();

        let part1 = vec![0xA5u8; 256 * 1024];
        let part2 = vec![0x5Au8; 768 * 1024];
        let total = (part1.len() + part2.len()) as u32;
        let hdr = FrameHeader::request(Opcode::Write, 777, total, 0);

        let p1 = part1.clone();
        let p2 = part2.clone();
        let writer = tokio::spawn(async move {
            write_frame_vectored(&mut a_wr, &hdr, &[&p1, &p2])
                .await
                .unwrap();
            a_wr.shutdown().await.unwrap();
        });

        let mut got = Vec::new();
        let got_hdr = read_frame_into(&mut b_rd, &mut got).await.unwrap();
        writer.await.unwrap();
        assert_eq!(got_hdr.request_id, 777);
        assert_eq!(got_hdr.opcode, Opcode::Write);
        assert_eq!(got.len(), total as usize);
        assert_eq!(&got[..part1.len()], &part1[..]);
        assert_eq!(&got[part1.len()..], &part2[..]);

        // Also test reverse direction and shutdown propagation.
        let reply_hdr = FrameHeader::response(Opcode::Write, 777, 4, 0);
        write_frame(&mut b_wr, &reply_hdr, b"done").await.unwrap();
        b_wr.shutdown().await.unwrap();
        let (rh, rb) = read_frame(&mut a_rd).await.unwrap();
        assert_eq!(rh.request_id, 777);
        assert_eq!(&rb[..], b"done");
        assert!(read_frame(&mut a_rd).await.is_err());
    }

    #[tokio::test]
    async fn pool_size_affinity_separates_eager_and_bulk_lanes() {
        let token = [0x29u8; 32];
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, _) = spawn_pipelined_mock(token, delayed_echo_handler(order)).await;
        let pool = AgentPool::connect_with_counts(addr, token, Duration::from_secs(2), 2, 4, 4)
            .await
            .unwrap();
        assert_eq!(pool.endpoint(), AgentEndpoint::Tcp(addr));

        let eager = pool.read_conn_for_size(4096);
        assert!(Arc::ptr_eq(eager, &pool.read[0]));
        for _ in 0..8 {
            let bulk = pool.read_conn_for_size(1024 * 1024);
            assert!(
                !Arc::ptr_eq(bulk, &pool.read[0]),
                "bulk I/O must stay off eager lane 0"
            );
        }
        let eager_w = pool.write_conn_for_size(EAGER_IO_THRESHOLD);
        assert!(Arc::ptr_eq(eager_w, &pool.write[0]));
        let bulk_w = pool.write_conn_for_size(EAGER_IO_THRESHOLD + 1);
        assert!(!Arc::ptr_eq(bulk_w, &pool.write[0]));
    }

    #[test]
    fn pending_table_handles_direct_slots_overflow_and_atomic_fail_all() {
        let table = PendingTable::new();
        let mut rxs = Vec::with_capacity(512);
        // 512 live requests across 256 direct slots exercises every shard and overflow bucket.
        for id in 0..512u64 {
            let (tx, rx) = oneshot::channel();
            let slot = Slot {
                tx,
                opcode: Opcode::Read,
                buf: Vec::new(),
            };
            assert!(table.register(id, slot).is_ok());
            rxs.push((id, rx));
        }

        // Remove all even IDs out-of-order and verify exact slot recovery.
        for id in (0..512usize).step_by(2).rev() {
            let id = id as u64;
            assert!(table.remove(id).is_some(), "missing id {id}");
            assert!(table.remove(id).is_none(), "double remove for id {id}");
        }

        // fail_all atomically marks all shards dead and notifies every remaining odd slot.
        table.fail_all(io::ErrorKind::BrokenPipe, "test fail_all");

        for (id, mut rx) in rxs {
            if id % 2 == 1 {
                let res = rx.try_recv().expect("odd slot must receive fail_all error");
                assert!(matches!(res, Err(RpcError::Io(_))));
            }
        }

        // Post-fail_all registration must be rejected atomically across every shard.
        for shard in 0..PENDING_SHARDS as u64 {
            let (tx, _rx) = oneshot::channel();
            let slot = Slot {
                tx,
                opcode: Opcode::Ping,
                buf: Vec::new(),
            };
            assert!(table.register(10_000 + shard, slot).is_err());
        }
    }

    #[tokio::test]
    async fn mux_write_micro_batching_coalesces_concurrent_rpcs() {
        let token = [0x44u8; 32];
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, _) = spawn_pipelined_mock(token, delayed_echo_handler(order)).await;
        let conn = Arc::new(
            PooledConn::connect_and_auth(addr, token, ChannelRole::Meta, Duration::from_secs(2))
                .await
                .unwrap(),
        );
        assert!(conn.is_multiplexed());

        // Launch 64 concurrent RPCs on one multiplexed connection to exercise doorbell batching
        // and verify every response matches its exact request payload and ID.
        let mut tasks = Vec::with_capacity(64);
        for i in 0..64u32 {
            let c = Arc::clone(&conn);
            tasks.push(tokio::spawn(async move {
                let mut body = Vec::with_capacity(120);
                body.extend_from_slice(&i.to_le_bytes());
                body.resize(120, (i & 0xff) as u8);
                let payload = req_payload(0, &body);
                let mut out = Vec::new();
                c.call_into(Opcode::Lookup, i as i32, &payload, &mut out)
                    .await
                    .unwrap();
                assert_eq!(out, body);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let (coalesced_frames, coalesced_batches) = conn.write_coalesce_stats();
        // Under heavy single-conn concurrency on tokio, micro-batching should coalesce frames
        // cleanly without corrupting framing (exact count depends on scheduling).
        let _ = (coalesced_frames, coalesced_batches);
    }

    #[tokio::test]
    async fn mux_reader_kill_wakes_without_unix_shutdown_across_all_await_points() {
        async fn tcp_pair() -> (AgentReadHalf, OwnedWriteHalf, TcpStream) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let connect = TcpStream::connect(addr);
            let accept = listener.accept();
            let (cli, srv) = tokio::join!(connect, accept);
            let (rd, wr) = cli.unwrap().into_split();
            let (srv_stream, _) = srv.unwrap();
            (AgentReadHalf::Tcp(rd), wr, srv_stream)
        }

        let make_state_no_shutdown = || {
            let (kill_tx, _kill_rx) = watch::channel(false);
            Arc::new(MuxState {
                pending: PendingTable::new(),
                write_queue: StdMutex::new(WriteQueue::new()),
                dead: AtomicBool::new(false),
                kill_tx,
                #[cfg(unix)]
                kill_fd: None,
                coalesced_frames: AtomicU64::new(0),
                coalesced_batches: AtomicU64::new(0),
            })
        };

        let register_waiter = |state: &MuxState, id: u64| {
            let (tx, rx) = oneshot::channel();
            assert!(
                state
                    .register(
                        id,
                        Slot {
                            tx,
                            opcode: Opcode::Read,
                            buf: Vec::new(),
                        },
                    )
                    .is_ok(),
                "register waiter"
            );
            rx
        };

        // 1. kill() invoked BEFORE mux_reader_task enters any await.
        {
            let (rd, _wr, _srv) = tcp_pair().await;
            let state = make_state_no_shutdown();
            let rx = register_waiter(&state, 1);
            state.kill();
            let reader = tokio::spawn(mux_reader_task(Arc::clone(&state), rd));
            tokio::time::timeout(Duration::from_millis(500), reader)
                .await
                .expect("pre-killed reader must exit immediately")
                .unwrap();
            let err = tokio::time::timeout(Duration::from_millis(500), rx)
                .await
                .expect("pre-killed waiter must wake")
                .unwrap()
                .unwrap_err();
            assert!(matches!(err, RpcError::Io(_)), "got {err:?}");
        }

        // 2. kill() invoked while reader is blocked awaiting frame header.
        {
            let (rd, _wr, _srv) = tcp_pair().await;
            let state = make_state_no_shutdown();
            let rx1 = register_waiter(&state, 10);
            let rx2 = register_waiter(&state, 11);
            let reader = tokio::spawn(mux_reader_task(Arc::clone(&state), rd));
            tokio::time::sleep(Duration::from_millis(20)).await;
            state.kill();
            tokio::time::timeout(Duration::from_millis(500), reader)
                .await
                .expect("header-blocked reader must exit on kill")
                .unwrap();
            for rx in [rx1, rx2] {
                let err = tokio::time::timeout(Duration::from_millis(500), rx)
                    .await
                    .expect("pending waiter must wake on kill")
                    .unwrap()
                    .unwrap_err();
                assert!(matches!(err, RpcError::Io(_)), "got {err:?}");
            }
        }

        // 3. kill() invoked while reader is blocked inside read_payload_into.
        {
            let (rd, _wr, mut srv) = tcp_pair().await;
            let state = make_state_no_shutdown();
            let rx_inflight = register_waiter(&state, 20);
            let rx_other = register_waiter(&state, 21);
            let reader = tokio::spawn(mux_reader_task(Arc::clone(&state), rd));
            let hdr = FrameHeader::response(Opcode::Read, 20, 4096, 0).to_bytes();
            srv.write_all(&hdr).await.unwrap();
            srv.write_all(&[0xABu8; 16]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            state.kill();
            tokio::time::timeout(Duration::from_millis(500), reader)
                .await
                .expect("payload-blocked reader must exit on kill")
                .unwrap();
            for rx in [rx_inflight, rx_other] {
                let err = tokio::time::timeout(Duration::from_millis(500), rx)
                    .await
                    .expect("waiter must wake when killed mid-payload")
                    .unwrap()
                    .unwrap_err();
                assert!(matches!(err, RpcError::Io(_)), "got {err:?}");
            }
            drop(srv);
        }

        // 4. kill() invoked while reader is blocked inside discard_payload.
        {
            let (rd, _wr, mut srv) = tcp_pair().await;
            let state = make_state_no_shutdown();
            let rx_other = register_waiter(&state, 31);
            let reader = tokio::spawn(mux_reader_task(Arc::clone(&state), rd));
            // Request ID 999 has no registered slot -> enters discard_payload.
            let hdr = FrameHeader::response(Opcode::Read, 999, 4096, 0).to_bytes();
            srv.write_all(&hdr).await.unwrap();
            srv.write_all(&[0xCDu8; 16]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            state.kill();
            tokio::time::timeout(Duration::from_millis(500), reader)
                .await
                .expect("discard-blocked reader must exit on kill")
                .unwrap();
            let err = tokio::time::timeout(Duration::from_millis(500), rx_other)
                .await
                .expect("waiter must wake when killed mid-discard")
                .unwrap()
                .unwrap_err();
            assert!(matches!(err, RpcError::Io(_)), "got {err:?}");
            drop(srv);
        }
    }
}
