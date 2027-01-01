use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::io::{self, IoSlice};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use anymacfs_proto::control::{
    decode_json, encode_json, AuthRequest, AuthResponse, ChannelRole, CreateSnapshotRequest,
    FsckCheckRequest, ListSnapshotsRequest, MountSnapshotRequest, MountVolumesRequest,
    PingResponse, ProbeDiskSlotRequest, ShellExit, ShellPtyOpen, ShellResize, SyncVolumesRequest,
    UnmountAllRequest, UnmountDiskRequest, UnlockVolumeRequest,
};
use anymacfs_proto::fs::{
    darwin_to_linux_errno, CopyFileRangeReq, FallocateReq, FlushReq, FsyncReq, GetattrReq,
    GetxattrReq, LinkReq, ListxattrReq, LookupReq, MkdirReq, MknodReq, OpenReq, OpendirResp,
    PathTarget, ReadReq, ReaddirPlusReq, ReleaseReq, ReleasedirReq, RemovexattrReq, RenameReq,
    SetattrReq, SetxattrReq, StatfsReq, SymlinkReq, WriteHeader,
};
use anymacfs_proto::{
    read_frame, read_frame_into, read_payload_into, write_all_vectored, write_frame,
    BatchCreateWriteCloseReq, BatchOpendirReq, BatchReleaseReq, BatchUnlinkReq,
    BatchWriteCloseReq, FrameHeader, Opcode, WriteCloseHeader, HEADER_LEN, MAX_PAYLOAD_LEN,
};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::diskutil::{self, darwin_errno, DiskError, MountRegistry};
use crate::fd_pool::{os_errno_to_linux, put_req_buf, take_req_buf, WorkerPool};
use crate::fs_ops::{FsState, ReadData};

const SOCKET_BUF_BYTES: libc::c_int = 4 * 1024 * 1024; // 4 MiB
const MAX_ACTIVE_PTYS: usize = 8;
const AF_VSOCK_NUM: u16 = 40;
/// macOS `AppleVirtIOSocket` deadlocks even in **blocking** mode on any single `write`/`writev`
/// call where `total_len > 65536 && (total_len % 65536) != 0` (e.g. `[24B header, 64K/256K body]`),
/// and stalls `kqueue` `EVFILT_WRITE` on async writes > 64 KiB. Capping every vsock write syscall
/// at 65,536 B (64 KiB) is 100% deadlock-free and achieves ~5.58 GB/s G->H (faster than 128K/256K).
const MAX_VSOCK_WRITE_CHUNK: usize = 65536;

// ============================================================================
// Non-blocking AF_VSOCK async stream (Darwin/Linux) & unified AgentStream
// ============================================================================

#[derive(Debug)]
struct AsyncVsockStream {
    inner: Arc<AsyncFd<OwnedFd>>,
}

#[derive(Debug)]
struct AsyncVsockReadHalf(Arc<AsyncFd<OwnedFd>>);

#[derive(Debug)]
struct AsyncVsockWriteHalf(Arc<AsyncFd<OwnedFd>>);

impl AsyncVsockStream {
    fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        set_cloexec(fd.as_raw_fd())?;
        set_nonblocking(fd.as_raw_fd())?;
        #[cfg(target_os = "macos")]
        unsafe {
            let one: libc::c_int = 1;
            let _ = libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        Ok(Self {
            // SAFETY: `fd` is an owned descriptor exclusively managed by this `AsyncFd`.
            inner: Arc::new(unsafe { AsyncFd::register(fd)? }),
        })
    }

    fn into_split(self) -> (AsyncVsockReadHalf, AsyncVsockWriteHalf) {
        let rd = Arc::clone(&self.inner);
        (AsyncVsockReadHalf(rd), AsyncVsockWriteHalf(self.inner))
    }

    fn into_owned_fd(self) -> io::Result<OwnedFd> {
        let afd = Arc::try_unwrap(self.inner).map_err(|_| {
            io::Error::new(
                io::ErrorKind::Other,
                "cannot extract OwnedFd while AsyncVsockStream is shared",
            )
        })?;
        Ok(afd.into_inner())
    }
}

fn clear_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
    let len = buf.len().min(MAX_VSOCK_WRITE_CHUNK);
    loop {
        let mut guard = ready!(afd.poll_write_ready(cx))?;
        let rc = unsafe { libc::write(afd.as_raw_fd(), buf.as_ptr().cast(), len) };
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
    let mut capped: [IoSlice<'_>; 64] = [IoSlice::new(&[]); 64];
    let mut count = 0usize;
    let mut budget = MAX_VSOCK_WRITE_CHUNK;
    for s in bufs {
        if count == capped.len() || budget == 0 {
            break;
        }
        let bytes: &[u8] = s;
        if bytes.is_empty() {
            continue;
        }
        let take = bytes.len().min(budget);
        capped[count] = IoSlice::new(&bytes[..take]);
        count += 1;
        budget -= take;
    }
    if count == 0 {
        return Poll::Ready(Ok(0));
    }
    loop {
        let mut guard = ready!(afd.poll_write_ready(cx))?;
        let rc = unsafe {
            libc::writev(
                afd.as_raw_fd(),
                capped.as_ptr().cast::<libc::iovec>(),
                count as libc::c_int,
            )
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

enum AgentStream {
    Tcp(TcpStream),
    Vsock(AsyncVsockStream),
}

enum AgentReadHalf {
    Tcp(OwnedReadHalf),
    Vsock(AsyncVsockReadHalf),
}

enum AgentWriteHalf {
    Tcp(OwnedWriteHalf),
    Vsock(AsyncVsockWriteHalf),
}

impl AgentStream {
    fn from_vsock_fd(fd: OwnedFd) -> io::Result<Self> {
        Ok(Self::Vsock(AsyncVsockStream::from_fd(fd)?))
    }

    fn into_split(self) -> (AgentReadHalf, AgentWriteHalf) {
        match self {
            Self::Tcp(s) => {
                let (r, w) = s.into_split();
                (AgentReadHalf::Tcp(r), AgentWriteHalf::Tcp(w))
            }
            Self::Vsock(s) => {
                let (r, w) = s.into_split();
                (AgentReadHalf::Vsock(r), AgentWriteHalf::Vsock(w))
            }
        }
    }
}

impl AsyncRead for AgentStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Vsock(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for AgentStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Vsock(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::Vsock(s) => Pin::new(s).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Tcp(s) => s.is_write_vectored(),
            Self::Vsock(s) => s.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Vsock(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Vsock(s) => Pin::new(s).poll_shutdown(cx),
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
            Self::Vsock(r) => Pin::new(r).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for AgentWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_write(cx, buf),
            Self::Vsock(w) => Pin::new(w).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_write_vectored(cx, bufs),
            Self::Vsock(w) => Pin::new(w).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Tcp(w) => w.is_write_vectored(),
            Self::Vsock(w) => w.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_flush(cx),
            Self::Vsock(w) => Pin::new(w).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_shutdown(cx),
            Self::Vsock(w) => Pin::new(w).poll_shutdown(cx),
        }
    }
}

fn accept_stream_nonblocking(listen_fd: RawFd) -> io::Result<(OwnedFd, String)> {
    loop {
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len: libc::socklen_t =
            std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        let fd = unsafe {
            libc::accept(
                listen_fd,
                (&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr>(),
                &mut len,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let family = storage.ss_family as u16;
        let peer_label = if family == AF_VSOCK_NUM && (len as usize) >= 12 {
            // Both Darwin and Linux sockaddr_vm place svm_port at bytes 4..8 and svm_cid at 8..12.
            let raw = unsafe {
                std::slice::from_raw_parts(
                    (&storage as *const libc::sockaddr_storage).cast::<u8>(),
                    12,
                )
            };
            let port = u32::from_ne_bytes([raw[4], raw[5], raw[6], raw[7]]);
            let cid = u32::from_ne_bytes([raw[8], raw[9], raw[10], raw[11]]);
            format!("vsock://{cid}:{port}")
        } else {
            format!("stream-fd:{fd}")
        };
        return Ok((owned, peer_label));
    }
}

/// Shared runtime configuration & state passed to all connection handlers.
pub struct AgentState {
    pub token: Zeroizing<[u8; 32]>,
    pub iface: String,
    pub mounts: MountRegistry,
    pub fs: Arc<FsState>,
    pub pty_slots: Arc<Semaphore>,
}

impl AgentState {
    pub fn new(token: Zeroizing<[u8; 32]>, iface: String) -> Self {
        Self {
            token,
            iface,
            mounts: MountRegistry::new(),
            fs: Arc::new(FsState::new()),
            pty_slots: Arc::new(Semaphore::new(MAX_ACTIVE_PTYS)),
        }
    }
}

/// Runs the TCP RPC accept loop until fatal listener error.
pub async fn run_server(listener: TcpListener, state: Arc<AgentState>) -> anyhow::Result<()> {
    let local_addr = listener.local_addr()?;
    info!("anymacfs-agent listening on {}", local_addr);

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let st = Arc::clone(&state);
                let peer_label = peer.to_string();
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_connection(AgentStream::Tcp(stream), peer_label.clone(), st).await
                    {
                        debug!("connection {} closed: {}", peer_label, e);
                    }
                });
            }
            Err(e) => {
                error!("TCP accept error: {}", e);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Runs the `AF_VSOCK` RPC accept loop on a bound, listening socket `OwnedFd`, feeding every
/// accepted connection into the same pipelined worker / batched-`writev` engine as [`run_server`].
#[allow(dead_code)]
pub async fn run_vsock_server(
    listener_fd: OwnedFd,
    state: Arc<AgentState>,
) -> anyhow::Result<()> {
    set_cloexec(listener_fd.as_raw_fd())?;
    set_nonblocking(listener_fd.as_raw_fd())?;
    // SAFETY: `listener_fd` is an owned descriptor exclusively managed by this `AsyncFd`.
    let listener = unsafe { AsyncFd::register(listener_fd)? };
    info!(
        "anymacfs-agent listening on AF_VSOCK (fd={})",
        listener.as_raw_fd()
    );

    loop {
        let mut guard = listener.readable().await?;
        match guard.try_io(|inner| accept_stream_nonblocking(inner.as_raw_fd())) {
            Ok(Ok((conn_fd, peer_label))) => {
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    match AgentStream::from_vsock_fd(conn_fd) {
                        Ok(stream) => {
                            if let Err(e) =
                                handle_connection(stream, peer_label.clone(), st).await
                            {
                                debug!("vsock connection {} closed: {}", peer_label, e);
                            }
                        }
                        Err(e) => {
                            warn!("failed to wrap accepted vsock stream {}: {}", peer_label, e);
                        }
                    }
                });
            }
            Ok(Err(e)) => {
                error!("vsock accept error: {}", e);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(_would_block) => continue,
        }
    }
}

fn configure_socket(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        warn!("failed to set TCP_NODELAY: {}", e);
    }

    let fd = stream.as_raw_fd();
    unsafe {
        let val = SOCKET_BUF_BYTES;
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        if libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&val as *const libc::c_int).cast(),
            len,
        ) != 0
        {
            debug!(
                "setsockopt(SO_SNDBUF={}) failed: {}",
                val,
                std::io::Error::last_os_error()
            );
        }
        if libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&val as *const libc::c_int).cast(),
            len,
        ) != 0
        {
            debug!(
                "setsockopt(SO_RCVBUF={}) failed: {}",
                val,
                std::io::Error::last_os_error()
            );
        }
    }
}

#[inline]
pub fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

/// Destination for response frames: a raw socket (serial channels) or the pipelined writer queue.
trait FrameOut {
    async fn send_frame(&mut self, hdr: &FrameHeader, payload: &[u8]) -> anyhow::Result<()>;
    async fn flush_out(&mut self) -> anyhow::Result<()>;
}

impl FrameOut for AgentStream {
    async fn send_frame(&mut self, hdr: &FrameHeader, payload: &[u8]) -> anyhow::Result<()> {
        write_frame(self, hdr, payload).await?;
        Ok(())
    }

    async fn flush_out(&mut self) -> anyhow::Result<()> {
        self.flush().await?;
        Ok(())
    }
}

/// Single-shot response slot on a pipelined channel (holds the request's in-flight permit).
struct ChanOut<'a> {
    tx: &'a mpsc::Sender<Response>,
    queued_replies: Option<&'a AtomicUsize>,
    permit: Option<OwnedSemaphorePermit>,
}

impl FrameOut for ChanOut<'_> {
    async fn send_frame(&mut self, hdr: &FrameHeader, payload: &[u8]) -> anyhow::Result<()> {
        let permit = self
            .permit
            .take()
            .ok_or_else(|| anyhow::anyhow!("only one response per request is allowed"))?;
        let body = if payload.is_empty() {
            RespBody::Empty
        } else {
            RespBody::Bytes(payload.to_vec())
        };
        if let Some(q) = self.queued_replies {
            q.fetch_add(1, Ordering::AcqRel);
        }
        match self
            .tx
            .send(Response {
                hdr: *hdr,
                body,
                _permit: permit,
            })
            .await
        {
            Ok(()) => Ok(()),
            Err(_) => {
                if let Some(q) = self.queued_replies {
                    q.fetch_sub(1, Ordering::AcqRel);
                }
                Err(anyhow::anyhow!("response writer closed"))
            }
        }
    }

    async fn flush_out(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn send_error(
    stream: &mut impl FrameOut,
    opcode: Opcode,
    request_id: u64,
    darwin_err: i32,
) -> anyhow::Result<()> {
    let linux_err = darwin_to_linux_errno(darwin_err);
    send_linux_error(stream, opcode, request_id, linux_err).await
}

async fn send_linux_error(
    stream: &mut impl FrameOut,
    opcode: Opcode,
    request_id: u64,
    linux_err: i32,
) -> anyhow::Result<()> {
    let hdr = FrameHeader::error(opcode, request_id, linux_err);
    stream.send_frame(&hdr, &[]).await?;
    Ok(())
}

async fn send_data_ok(
    stream: &mut impl FrameOut,
    opcode: Opcode,
    request_id: u64,
    payload: &[u8],
) -> anyhow::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("data response payload exceeds u32::MAX"))?;
    let hdr = FrameHeader::response(opcode, request_id, len, 0);
    stream.send_frame(&hdr, payload).await?;
    Ok(())
}

async fn send_json_ok<T: serde::Serialize>(
    stream: &mut impl FrameOut,
    opcode: Opcode,
    request_id: u64,
    body: &T,
) -> anyhow::Result<()> {
    let payload = encode_json(body)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("response payload exceeds u32::MAX"))?;
    let hdr = FrameHeader::response(opcode, request_id, len, 0);
    stream.send_frame(&hdr, &payload).await?;
    Ok(())
}

async fn handle_connection(
    mut stream: AgentStream,
    peer: String,
    state: Arc<AgentState>,
) -> anyhow::Result<()> {
    if let AgentStream::Tcp(ref tcp) = stream {
        configure_socket(tcp);
    }
    let mut buf = Vec::with_capacity(64 * 1024);

    // 1. Enforce OP_AUTH as the very first frame on every TCP connection.
    let auth_hdr = read_frame_into(&mut stream, &mut buf).await?;
    if auth_hdr.opcode != Opcode::Auth {
        buf.zeroize();
        warn!(
            "rejected unauthenticated connection from {} (first opcode={:?})",
            peer, auth_hdr.opcode
        );
        let _ = send_error(&mut stream, auth_hdr.opcode, auth_hdr.request_id, darwin_errno::EACCES).await;
        let _ = stream.shutdown().await;
        return Ok(());
    }

    let auth_req = match AuthRequest::decode(&buf) {
        Ok(req) => {
            buf.zeroize();
            req
        }
        Err(e) => {
            buf.zeroize();
            warn!("malformed OP_AUTH payload from {}: {}", peer, e);
            let _ = send_error(&mut stream, Opcode::Auth, auth_hdr.request_id, darwin_errno::EINVAL).await;
            let _ = stream.shutdown().await;
            return Ok(());
        }
    };

    if !constant_time_eq_32(&auth_req.token, &state.token) {
        warn!("invalid OP_AUTH token from {} (role={:?})", peer, auth_req.role);
        let _ = send_error(&mut stream, Opcode::Auth, auth_hdr.request_id, darwin_errno::EACCES).await;
        let _ = stream.shutdown().await;
        return Ok(());
    }

    let role: ChannelRole = auth_req.role;
    drop(auth_req);
    debug!("authenticated channel {:?} from {}", role, peer);

    let auth_resp = AuthResponse {
        accepted: true,
        role,
        message: None,
    };
    send_json_ok(&mut stream, Opcode::Auth, auth_hdr.request_id, &auth_resp).await?;

    // 2a. Data channels run the pipelined (out-of-order, multi-in-flight) engine.
    if matches!(role, ChannelRole::Meta | ChannelRole::Read | ChannelRole::Write) {
        return handle_data_connection(stream, role, peer, state).await;
    }

    // 2b. Serial authenticated RPC loop (Ctrl / Shell).
    loop {
        let hdr = match read_frame_into(&mut stream, &mut buf).await {
            Ok(h) => h,
            Err(anymacfs_proto::ProtoError::Io(e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                debug!("peer {} ({:?}) disconnected cleanly", peer, role);
                break;
            }
            Err(e) => return Err(e.into()),
        };

        if role == ChannelRole::Shell && hdr.opcode == Opcode::ShellPty {
            return run_shell_pty_session(stream, hdr, &buf, &state).await;
        } else if hdr.opcode.is_control() {
            let should_close = handle_control_frame(&mut stream, role, hdr, &mut buf, &state).await?;
            if should_close {
                break;
            }
        } else if hdr.opcode.is_data() {
            dispatch_data_plane(&mut stream, role, hdr, &mut buf, &state).await?;
        } else {
            send_error(&mut stream, hdr.opcode, hdr.request_id, darwin_errno::ENOSYS).await?;
        }
    }

    Ok(())
}

async fn handle_control_frame(
    stream: &mut impl FrameOut,
    _role: ChannelRole,
    hdr: FrameHeader,
    payload: &mut Vec<u8>,
    state: &Arc<AgentState>,
) -> anyhow::Result<bool> {
    match hdr.opcode {
        Opcode::Auth => {
            // Re-authenticating on an already-authenticated stream is rejected.
            payload.zeroize();
            send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
        }
        Opcode::Ping => {
            let resp = collect_ping_response(&state.iface).await;
            send_json_ok(stream, Opcode::Ping, hdr.request_id, &resp).await?;
        }
        Opcode::ListDisks => match diskutil::list_disks().await {
            Ok(resp) => send_json_ok(stream, Opcode::ListDisks, hdr.request_id, &resp).await?,
            Err(e) => send_error_disk(stream, hdr, e).await?,
        },
        Opcode::RescanDisks => match diskutil::rescan_disks().await {
            Ok(resp) => send_json_ok(stream, Opcode::RescanDisks, hdr.request_id, &resp).await?,
            Err(e) => send_error_disk(stream, hdr, e).await?,
        },
        Opcode::UnlockVolume => {
            let decoded = match UnlockVolumeRequest::decode_binary(payload) {
                Ok(r) => Ok(r),
                Err(_) if payload.first() == Some(&b'{') => decode_json::<UnlockVolumeRequest>(payload),
                Err(e) => Err(e),
            };
            payload.zeroize();

            match decoded {
                Ok(mut req) => {
                    let res = diskutil::unlock_volume(&req).await;
                    req.zeroize();
                    match res {
                        Ok(resp) => {
                            send_json_ok(stream, Opcode::UnlockVolume, hdr.request_id, &resp).await?
                        }
                        Err(e) => send_error_disk(stream, hdr, e).await?,
                    }
                }
                Err(e) => {
                    warn!("invalid OP_UNLOCK_VOLUME payload: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                }
            }
        }
        Opcode::MountVolumes => {
            let req: MountVolumesRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_MOUNT_VOLUMES JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            match diskutil::mount_volumes(&state.mounts, &req).await {
                Ok(resp) => {
                    state.fs.sync_volumes(&state.mounts);
                    send_json_ok(stream, Opcode::MountVolumes, hdr.request_id, &resp).await?
                }
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::UnmountAll => {
            let req: UnmountAllRequest = if payload.is_empty() {
                UnmountAllRequest::default()
            } else {
                match decode_json(payload) {
                    Ok(r) => r,
                    Err(e) => {
                        warn!("invalid OP_UNMOUNT_ALL JSON: {}", e);
                        send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                        return Ok(false);
                    }
                }
            };
            // Flush dirty FDs, close all pinned/cached FDs, and clear dir snapshots before unmountDisk.
            let fs = Arc::clone(&state.fs);
            match tokio::task::spawn_blocking(move || fs.pool.drain_and_sync_all()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("drain_and_sync_all reported errno {e} before unmount_all"),
                Err(e) => warn!("drain_and_sync_all task panicked: {e}"),
            }
            state.fs.clear_volumes();

            match diskutil::unmount_all(&state.mounts, &req).await {
                Ok(resp) => send_json_ok(stream, Opcode::UnmountAll, hdr.request_id, &resp).await?,
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::SyncAll => {
            let fs = Arc::clone(&state.fs);
            let res = tokio::task::spawn_blocking(move || fs.pool.sync_all_dirty())
                .await
                .map_err(|e| anyhow::anyhow!("sync_all_dirty task panicked: {e}"))?;
            match res {
                Ok(()) => {
                    let resp_hdr = FrameHeader::response(Opcode::SyncAll, hdr.request_id, 0, 0);
                    stream.send_frame(&resp_hdr, &[]).await?;
                }
                Err(linux_err) => {
                    send_linux_error(stream, Opcode::SyncAll, hdr.request_id, linux_err).await?;
                }
            }
        }
        Opcode::ProbeDiskSlot => {
            let req: ProbeDiskSlotRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_PROBE_DISK_SLOT JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            match diskutil::probe_disk_slot(&req).await {
                Ok(resp) => {
                    send_json_ok(stream, Opcode::ProbeDiskSlot, hdr.request_id, &resp).await?
                }
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::UnmountDisk => {
            let req: UnmountDiskRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_UNMOUNT_DISK JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            match diskutil::unmount_disk(&state.mounts, &state.fs, &req).await {
                Ok(resp) => {
                    send_json_ok(stream, Opcode::UnmountDisk, hdr.request_id, &resp).await?
                }
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::SyncVolumes => {
            let req: SyncVolumesRequest = if payload.is_empty() {
                SyncVolumesRequest::default()
            } else {
                match decode_json(payload) {
                    Ok(r) => r,
                    Err(e) => {
                        warn!("invalid OP_SYNC_VOLUMES JSON: {}", e);
                        send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL)
                            .await?;
                        return Ok(false);
                    }
                }
            };
            let fs = Arc::clone(&state.fs);
            let vol_ids = req.vol_ids;
            let res = tokio::task::spawn_blocking(move || fs.sync_volume_ids(&vol_ids))
                .await
                .map_err(|e| anyhow::anyhow!("sync_volume_ids task panicked: {e}"))?;
            match res {
                Ok(()) => {
                    let resp_hdr =
                        FrameHeader::response(Opcode::SyncVolumes, hdr.request_id, 0, 0);
                    stream.send_frame(&resp_hdr, &[]).await?;
                }
                Err(linux_err) => {
                    send_linux_error(stream, Opcode::SyncVolumes, hdr.request_id, linux_err)
                        .await?;
                }
            }
        }
        Opcode::FsckCheck => {
            let req: FsckCheckRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_FSCK_CHECK JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            match diskutil::fsck_check(&state.mounts, &req).await {
                Ok(resp) => send_json_ok(stream, Opcode::FsckCheck, hdr.request_id, &resp).await?,
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::ListSnapshots => {
            let req: ListSnapshotsRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_LIST_SNAPSHOTS JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            match diskutil::list_snapshots(&req).await {
                Ok(resp) => {
                    send_json_ok(stream, Opcode::ListSnapshots, hdr.request_id, &resp).await?
                }
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::CreateSnapshot => {
            let req: CreateSnapshotRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_CREATE_SNAPSHOT JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            let fs = Arc::clone(&state.fs);
            let _ = tokio::task::spawn_blocking(move || fs.pool.sync_all_dirty()).await;
            match diskutil::create_snapshot(&state.mounts, &req).await {
                Ok(resp) => {
                    send_json_ok(stream, Opcode::CreateSnapshot, hdr.request_id, &resp).await?
                }
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::MountSnapshot => {
            let req: MountSnapshotRequest = match decode_json(payload) {
                Ok(r) => r,
                Err(e) => {
                    warn!("invalid OP_MOUNT_SNAPSHOT JSON: {}", e);
                    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EINVAL).await?;
                    return Ok(false);
                }
            };
            match diskutil::mount_snapshot(&state.mounts, &req).await {
                Ok(resp) => {
                    state.fs.sync_volumes(&state.mounts);
                    send_json_ok(stream, Opcode::MountSnapshot, hdr.request_id, &resp).await?
                }
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::PrepareSnapshot => {
            let resp = diskutil::prepare_snapshot().await;
            send_json_ok(stream, Opcode::PrepareSnapshot, hdr.request_id, &resp).await?;
        }
        Opcode::ShellPty | Opcode::ShellResize | Opcode::ShellExit => {
            dispatch_shell_pty(stream, hdr, payload).await?;
        }
        Opcode::Shutdown => {
            info!("OP_SHUTDOWN received; replying OK and scheduling /sbin/halt -q");
            let resp_hdr = FrameHeader::response(Opcode::Shutdown, hdr.request_id, 0, 0);
            stream.send_frame(&resp_hdr, &[]).await?;
            stream.flush_out().await?;

            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                unsafe {
                    libc::sync();
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = Command::new("/sbin/halt")
                        .arg("-q")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                }
                #[cfg(not(target_os = "macos"))]
                {
                    debug!("non-macOS host: skipping /sbin/halt -q");
                }
            });
            return Ok(true);
        }
        _ => {
            send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::ENOSYS).await?;
        }
    }
    Ok(false)
}

async fn send_error_disk(
    stream: &mut impl FrameOut,
    hdr: FrameHeader,
    err: DiskError,
) -> anyhow::Result<()> {
    warn!("control opcode {:?} failed: {}", hdr.opcode, err);
    let linux_err = darwin_to_linux_errno(err.darwin_errno);
    let mut msg = err.message.as_str();
    if msg.len() > 4096 {
        let mut end = 4096;
        while end > 0 && !msg.is_char_boundary(end) {
            end -= 1;
        }
        msg = &msg[..end];
    }
    if msg.is_empty() {
        return send_linux_error(stream, hdr.opcode, hdr.request_id, linux_err).await;
    }
    let payload = msg.as_bytes();
    let resp_hdr = FrameHeader::new(
        hdr.opcode,
        anymacfs_proto::frame::FLAG_RESPONSE | anymacfs_proto::frame::FLAG_ERROR,
        hdr.request_id,
        payload.len() as u32,
        linux_err,
    );
    stream.send_frame(&resp_hdr, payload).await?;
    Ok(())
}

/// Response body of one data-plane operation (kept un-copied until the writer task sends it).
pub(crate) enum RespBody {
    Empty,
    Bytes(Vec<u8>),
    Read(ReadData),
}

impl RespBody {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Bytes(v) => v.as_slice(),
            Self::Read(r) => r.as_slice(),
        }
    }
}

/// Executes one `0x20..=0x4B` data-plane opcode synchronously (blocking syscalls) and returns the
/// encoded response body or a Linux errno. Runs on a worker thread, never on the async reactor.
pub(crate) fn exec_data_op(
    st: &AgentState,
    op: Opcode,
    payload: &[u8],
) -> Result<RespBody, i32> {
    let einval = os_errno_to_linux(libc::EINVAL);
    let eio = os_errno_to_linux(libc::EIO);
    macro_rules! dec {
        ($ty:ty) => {
            <$ty>::decode(payload).map_err(|_| einval)?
        };
    }
    macro_rules! bytes {
        ($e:expr) => {
            $e.map(|a| RespBody::Bytes(a.encode().to_vec()))
        };
    }
    macro_rules! unit {
        ($e:expr) => {
            $e.map(|()| RespBody::Empty)
        };
    }
    macro_rules! enc {
        ($e:expr) => {
            $e.and_then(|r| r.encode().map(RespBody::Bytes).map_err(|_| eio))
        };
    }

    match op {
        Opcode::Read => {
            let req = dec!(ReadReq);
            st.fs.read(&req).map(RespBody::Read)
        }
        Opcode::Write => {
            let wh = WriteHeader::decode(payload).map_err(|_| einval)?;
            st.fs
                .write(&wh, &payload[WriteHeader::ENCODED_LEN..])
                .map(|r| RespBody::Bytes(r.encode().to_vec()))
        }
        Opcode::Lookup => {
            let req = dec!(LookupReq);
            bytes!(st.fs.lookup(&st.mounts, &req))
        }
        Opcode::Getattr => {
            let req = dec!(GetattrReq);
            bytes!(st.fs.getattr(&st.mounts, &req))
        }
        Opcode::Setattr => {
            let req = dec!(SetattrReq);
            bytes!(st.fs.setattr(&st.mounts, &req))
        }
        Opcode::Readlink => {
            let req = dec!(PathTarget);
            enc!(st.fs.readlink(&st.mounts, &req))
        }
        Opcode::Symlink => {
            let req = dec!(SymlinkReq);
            bytes!(st.fs.symlink(&st.mounts, &req))
        }
        Opcode::Mknod => {
            let req = dec!(MknodReq);
            bytes!(st.fs.mknod(&st.mounts, &req))
        }
        Opcode::Mkdir => {
            let req = dec!(MkdirReq);
            bytes!(st.fs.mkdir(&st.mounts, &req))
        }
        Opcode::Unlink => {
            let req = dec!(PathTarget);
            unit!(st.fs.unlink(&st.mounts, &req))
        }
        Opcode::Rmdir => {
            let req = dec!(PathTarget);
            unit!(st.fs.rmdir(&st.mounts, &req))
        }
        Opcode::Rename => {
            let req = dec!(RenameReq);
            unit!(st.fs.rename(&st.mounts, &req))
        }
        Opcode::Link => {
            let req = dec!(LinkReq);
            bytes!(st.fs.link(&st.mounts, &req))
        }
        Opcode::Statfs => {
            let req = dec!(StatfsReq);
            bytes!(st.fs.statfs(&st.mounts, &req))
        }
        Opcode::BatchUnlink => {
            let req = dec!(BatchUnlinkReq);
            bytes!(st.fs.batch_unlink(&st.mounts, &req))
        }
        Opcode::Open => {
            let req = dec!(OpenReq);
            bytes!(st.fs.open(&st.mounts, &req))
        }
        Opcode::Flush => {
            let req = dec!(FlushReq);
            unit!(st.fs.flush(&req))
        }
        Opcode::Release => {
            let req = dec!(ReleaseReq);
            unit!(st.fs.release(&req))
        }
        Opcode::Fsync => {
            let req = dec!(FsyncReq);
            unit!(st.fs.fsync(&req))
        }
        Opcode::Fallocate => {
            let req = dec!(FallocateReq);
            unit!(st.fs.fallocate(&req))
        }
        Opcode::CopyFileRange => {
            let req = dec!(CopyFileRangeReq);
            bytes!(st.fs.copy_file_range(&st.mounts, &req))
        }
        Opcode::WriteClose => {
            let wh = WriteCloseHeader::decode(payload).map_err(|_| einval)?;
            st.fs
                .write_close(&wh, &payload[WriteCloseHeader::ENCODED_LEN..])
                .map(|r| RespBody::Bytes(r.encode().to_vec()))
        }
        Opcode::BatchRelease => {
            let req = dec!(BatchReleaseReq);
            bytes!(st.fs.batch_release(&req))
        }
        Opcode::BatchWriteClose => {
            let req = dec!(BatchWriteCloseReq);
            bytes!(st.fs.batch_write_close(&req))
        }
        Opcode::BatchCreateWriteClose => {
            let req = dec!(BatchCreateWriteCloseReq);
            enc!(st.fs.batch_create_write_close(&st.mounts, req))
        }
        Opcode::Opendir => {
            const OPENDIR_INITIAL_MAX_BYTES: usize = 256 * 1024;
            let req = dec!(PathTarget);
            st.fs
                .opendir_with_initial(&st.mounts, &req, OPENDIR_INITIAL_MAX_BYTES)
                .and_then(|(dh, initial)| {
                    OpendirResp::encode_with_initial(dh, &initial)
                        .map(RespBody::Bytes)
                        .map_err(|_| eio)
                })
        }
        Opcode::Readdirplus => {
            let req = dec!(ReaddirPlusReq);
            enc!(st.fs.readdirplus(&req))
        }
        Opcode::Releasedir => {
            let req = dec!(ReleasedirReq);
            unit!(st.fs.releasedir(&req))
        }
        Opcode::BatchOpendir => {
            let req = dec!(BatchOpendirReq);
            enc!(st.fs.batch_opendir(&st.mounts, &req))
        }
        Opcode::Getxattr => {
            let req = dec!(GetxattrReq);
            enc!(st.fs.getxattr(&st.mounts, &req))
        }
        Opcode::Listxattr => {
            let req = dec!(ListxattrReq);
            enc!(st.fs.listxattr(&st.mounts, &req))
        }
        Opcode::Setxattr => {
            let req = dec!(SetxattrReq);
            unit!(st.fs.setxattr(&st.mounts, &req))
        }
        Opcode::Removexattr => {
            let req = dec!(RemovexattrReq);
            unit!(st.fs.removexattr(&st.mounts, &req))
        }
        _ => Err(os_errno_to_linux(libc::ENOSYS)),
    }
}

/// Serial data-plane dispatch used by non-pipelined channels (`Ctrl`): one blocking worker task per
/// request, response written inline.
async fn dispatch_data_plane(
    stream: &mut AgentStream,
    _role: ChannelRole,
    hdr: FrameHeader,
    payload: &mut Vec<u8>,
    state: &Arc<AgentState>,
) -> anyhow::Result<()> {
    let st = Arc::clone(state);
    let op = hdr.opcode;
    let owned = std::mem::take(payload);
    let (owned, res) = tokio::task::spawn_blocking(move || {
        let r = exec_data_op(&st, op, &owned);
        (owned, r)
    })
    .await
    .map_err(|e| anyhow::anyhow!("data-plane task panicked: {e}"))?;
    *payload = owned;
    match res {
        Ok(body) => send_data_ok(stream, op, hdr.request_id, body.as_slice()).await,
        Err(linux_err) => send_linux_error(stream, op, hdr.request_id, linux_err).await,
    }
}

// ============================================================================
// Pipelined data-plane connection (Meta / Read / Write channels)
// ============================================================================

/// Maximum requests in flight per connection (bounds buffered request/response memory).
const MAX_INFLIGHT: usize = 128;
/// Responses coalesced into one `writev`.
const WRITE_BATCH: usize = 32;

struct Response {
    hdr: FrameHeader,
    body: RespBody,
    _permit: OwnedSemaphorePermit,
}

impl Response {
    fn ok(op: Opcode, id: u64, body: RespBody, permit: OwnedSemaphorePermit) -> Self {
        let len = u32::try_from(body.as_slice().len()).unwrap_or(u32::MAX);
        if len > MAX_PAYLOAD_LEN {
            return Self::err(op, id, os_errno_to_linux(libc::EIO), permit);
        }
        Self {
            hdr: FrameHeader::response(op, id, len, 0),
            body,
            _permit: permit,
        }
    }

    fn err(op: Opcode, id: u64, linux_errno: i32, permit: OwnedSemaphorePermit) -> Self {
        Self {
            hdr: FrameHeader::error(op, id, linux_errno),
            body: RespBody::Empty,
            _permit: permit,
        }
    }
}

impl AgentWriteHalf {
    fn raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(w) => w.as_ref().as_raw_fd(),
            Self::Vsock(w) => w.0.as_raw_fd(),
        }
    }
}

/// Single writer path of one connection: batches queued responses into one vectored write.
async fn response_writer(mut wr: AgentWriteHalf, mut rx: mpsc::Receiver<Response>) {
    let raw_fd = wr.raw_fd();
    let mut batch: Vec<Response> = Vec::with_capacity(WRITE_BATCH);
    let mut had_err = false;
    loop {
        let n = rx.recv_many(&mut batch, WRITE_BATCH).await;
        if n == 0 {
            break;
        }
        let hdrs: Vec<[u8; HEADER_LEN]> = batch.iter().map(|r| r.hdr.to_bytes()).collect();
        let res = {
            let mut slices: Vec<&[u8]> = Vec::with_capacity(batch.len() * 2);
            for (r, h) in batch.iter().zip(hdrs.iter()) {
                slices.push(&h[..]);
                let b = r.body.as_slice();
                if !b.is_empty() {
                    slices.push(b);
                }
            }
            write_all_vectored(&mut wr, &mut slices).await
        };
        batch.clear();
        if let Err(e) = res {
            warn!("response writer failed: {e}");
            had_err = true;
            break;
        }
    }
    rx.close();
    if had_err {
        // Wake the sibling reader and force peer EOF/error instead of leaving a half-dead socket.
        unsafe {
            libc::shutdown(raw_fd, libc::SHUT_RDWR);
        }
    } else {
        let _ = wr.shutdown().await;
    }
}

/// Per-(volume, file handle) ordering domain. `Write` ops run concurrently with each other but
/// never overtake an earlier `Flush`/`Fsync`/`Fallocate`/`Release`; those barrier ops wait for all
/// earlier ops on the same handle.
struct Lane {
    state: StdMutex<LaneState>,
    notify: Notify,
}

#[derive(Default)]
struct LaneState {
    inflight: BTreeSet<u64>,
    barriers: BTreeSet<u64>,
}

impl Lane {
    fn is_ready(&self, ticket: u64, barrier: bool) -> bool {
        let st = self.state.lock().unwrap();
        if barrier {
            st.inflight.iter().next().copied() == Some(ticket)
        } else {
            st.barriers.iter().next().map_or(true, |&b| b > ticket)
        }
    }

    async fn wait_ready(&self, ticket: u64, barrier: bool) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_ready(ticket, barrier) {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Default)]
struct Lanes {
    map: StdMutex<HashMap<(u32, u64), Arc<Lane>>>,
    next: AtomicU64,
}

struct LaneTicket {
    key: (u32, u64),
    lane: Arc<Lane>,
    ticket: u64,
    barrier: bool,
    ready: bool,
}

impl Lanes {
    fn enter(&self, key: (u32, u64), barrier: bool) -> LaneTicket {
        let mut map = self.map.lock().unwrap();
        let lane = map
            .entry(key)
            .or_insert_with(|| {
                Arc::new(Lane {
                    state: StdMutex::new(LaneState::default()),
                    notify: Notify::new(),
                })
            })
            .clone();
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        let ready = {
            let mut st = lane.state.lock().unwrap();
            let ready = if barrier {
                st.inflight.is_empty()
            } else {
                st.barriers.is_empty()
            };
            st.inflight.insert(ticket);
            if barrier {
                st.barriers.insert(ticket);
            }
            ready
        };
        LaneTicket {
            key,
            lane,
            ticket,
            barrier,
            ready,
        }
    }

    fn leave(&self, t: &LaneTicket) {
        let mut map = self.map.lock().unwrap();
        let empty = {
            let mut st = t.lane.state.lock().unwrap();
            st.inflight.remove(&t.ticket);
            if t.barrier {
                st.barriers.remove(&t.ticket);
            }
            st.inflight.is_empty()
        };
        if empty {
            if let Some(cur) = map.get(&t.key) {
                if Arc::ptr_eq(cur, &t.lane) {
                    map.remove(&t.key);
                }
            }
        }
        drop(map);
        t.lane.notify.notify_waiters();
    }

    fn enter_many(&self, keys: Vec<(u32, u64)>, barrier: bool) -> LaneTickets {
        match keys.len() {
            0 => LaneTickets::None,
            1 => LaneTickets::One(self.enter(keys[0], barrier)),
            _ => {
                let mut map = self.map.lock().unwrap();
                let mut tickets = Vec::with_capacity(keys.len());
                for key in keys {
                    let lane = map
                        .entry(key)
                        .or_insert_with(|| {
                            Arc::new(Lane {
                                state: StdMutex::new(LaneState::default()),
                                notify: Notify::new(),
                            })
                        })
                        .clone();
                    let ticket = self.next.fetch_add(1, Ordering::Relaxed);
                    let ready = {
                        let mut st = lane.state.lock().unwrap();
                        let ready = if barrier {
                            st.inflight.is_empty()
                        } else {
                            st.barriers.is_empty()
                        };
                        st.inflight.insert(ticket);
                        if barrier {
                            st.barriers.insert(ticket);
                        }
                        ready
                    };
                    tickets.push(LaneTicket {
                        key,
                        lane,
                        ticket,
                        barrier,
                        ready,
                    });
                }
                LaneTickets::Many(tickets)
            }
        }
    }

    fn enter_for_op(&self, op: Opcode, payload: &[u8]) -> LaneTickets {
        match op {
            Opcode::BatchWriteClose => {
                let Ok(req) = BatchWriteCloseReq::decode(payload) else {
                    return LaneTickets::None;
                };
                let mut seen: Vec<(u32, u64)> = req
                    .items
                    .iter()
                    .map(|item| (item.header.vol_id, item.header.fh))
                    .collect();
                seen.sort_unstable();
                seen.dedup();
                self.enter_many(seen, true)
            }
            Opcode::BatchRelease => {
                let Ok(req) = BatchReleaseReq::decode(payload) else {
                    return LaneTickets::None;
                };
                let mut seen: Vec<(u32, u64)> =
                    req.handles.iter().map(|h| (h.vol_id, h.fh)).collect();
                seen.sort_unstable();
                seen.dedup();
                self.enter_many(seen, true)
            }
            _ => match lane_of(op, payload) {
                Some((k, b)) => LaneTickets::One(self.enter(k, b)),
                None => LaneTickets::None,
            },
        }
    }
}

enum LaneTickets {
    None,
    One(LaneTicket),
    Many(Vec<LaneTicket>),
}

impl LaneTickets {
    fn is_ready(&self) -> bool {
        match self {
            Self::None => true,
            Self::One(t) => t.ready,
            Self::Many(v) => v.iter().all(|t| t.ready),
        }
    }

    fn waiters(&self) -> Vec<(Arc<Lane>, u64, bool)> {
        match self {
            Self::None => Vec::new(),
            Self::One(t) => {
                if t.ready {
                    Vec::new()
                } else {
                    vec![(Arc::clone(&t.lane), t.ticket, t.barrier)]
                }
            }
            Self::Many(v) => v
                .iter()
                .filter(|t| !t.ready)
                .map(|t| (Arc::clone(&t.lane), t.ticket, t.barrier))
                .collect(),
        }
    }

    fn leave(&self, lanes: &Lanes) {
        match self {
            Self::None => {}
            Self::One(t) => lanes.leave(t),
            Self::Many(v) => {
                for t in v {
                    lanes.leave(t);
                }
            }
        }
    }
}

/// Ordering lane of a request, if its opcode participates in per-handle ordering.
fn lane_of(op: Opcode, payload: &[u8]) -> Option<((u32, u64), bool)> {
    match op {
        Opcode::Write => WriteHeader::decode(payload).ok().map(|w| ((w.vol_id, w.fh), false)),
        Opcode::Flush => FlushReq::decode(payload).ok().map(|r| ((r.vol_id, r.fh), true)),
        Opcode::Fsync => FsyncReq::decode(payload).ok().map(|r| ((r.vol_id, r.fh), true)),
        Opcode::Fallocate => FallocateReq::decode(payload).ok().map(|r| ((r.vol_id, r.fh), true)),
        Opcode::CopyFileRange => CopyFileRangeReq::decode(payload)
            .ok()
            .map(|r| ((r.dst_vol_id, r.dst_fh), true)),
        Opcode::Release => ReleaseReq::decode(payload).ok().map(|r| ((r.vol_id, r.fh), true)),
        Opcode::WriteClose => WriteCloseHeader::decode(payload)
            .ok()
            .map(|w| ((w.vol_id, w.fh), true)),
        _ => None,
    }
}

const VSOCK_READ_BUF_SIZE: usize = 65536;
const GUEST_INLINE_MAX_PAYLOAD: u32 = 16384;

#[inline]
fn guest_inline_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("ANYMACFS_GUEST_INLINE")
            .map(|v| v.trim() != "0")
            .unwrap_or(true)
    })
}

/// 64 KiB buffered reader over a blocking `AF_VSOCK` descriptor that coalesces frame header +
/// small payload reads into a single `read(2)` syscall while streaming payloads > 64 KiB
/// directly into the destination buffer without double-copying.
struct VsockBufReader {
    fd: RawFd,
    buf: Box<[u8; VSOCK_READ_BUF_SIZE]>,
    pos: usize,
    filled: usize,
}

impl VsockBufReader {
    fn new(fd: RawFd) -> Self {
        let buf: Box<[u8; VSOCK_READ_BUF_SIZE]> = vec![0u8; VSOCK_READ_BUF_SIZE]
            .into_boxed_slice()
            .try_into()
            .expect("exact 64 KiB buffer");
        Self {
            fd,
            buf,
            pos: 0,
            filled: 0,
        }
    }

    #[inline]
    fn buffered_remaining(&self) -> usize {
        self.filled - self.pos
    }

    fn fill_buf(&mut self) -> io::Result<usize> {
        if self.pos < self.filled {
            return Ok(self.filled - self.pos);
        }
        self.pos = 0;
        self.filled = 0;
        loop {
            let rc = unsafe {
                libc::read(
                    self.fd,
                    self.buf.as_mut_ptr().cast(),
                    VSOCK_READ_BUF_SIZE,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            self.filled = rc as usize;
            return Ok(self.filled);
        }
    }

    fn read_header(&mut self, dst: &mut [u8; HEADER_LEN]) -> io::Result<bool> {
        if self.buffered_remaining() >= HEADER_LEN {
            dst.copy_from_slice(&self.buf[self.pos..self.pos + HEADER_LEN]);
            self.pos += HEADER_LEN;
            return Ok(true);
        }
        let mut got = 0usize;
        while got < HEADER_LEN {
            if self.buffered_remaining() == 0 {
                let n = self.fill_buf()?;
                if n == 0 {
                    if got == 0 {
                        return Ok(false);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading frame header",
                    ));
                }
            }
            let take = (HEADER_LEN - got).min(self.buffered_remaining());
            dst[got..got + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            got += take;
        }
        Ok(true)
    }

    fn read_payload(&mut self, out: &mut Vec<u8>, len: usize) -> io::Result<()> {
        out.clear();
        if len == 0 {
            return Ok(());
        }
        out.reserve(len);

        // Copy any buffered prefix first.
        let avail = self.buffered_remaining();
        if avail > 0 {
            let take = len.min(avail);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            if out.len() == len {
                return Ok(());
            }
        }

        let rem = len - out.len();
        if rem >= VSOCK_READ_BUF_SIZE {
            // Large payload: read remainder directly into `out` without extra copy.
            let mut got = out.len();
            while got < len {
                let spare = out.spare_capacity_mut();
                let to_read = (len - got).min(spare.len());
                let rc = unsafe { libc::read(self.fd, spare.as_mut_ptr().cast(), to_read) };
                if rc == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading frame payload",
                    ));
                }
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                got += rc as usize;
                // SAFETY: `libc::read` initialized `rc` bytes starting at `out.len()`.
                unsafe {
                    out.set_len(got);
                }
            }
            return Ok(());
        }

        // Small/medium payload: refill 64 KiB buffer so pipelined next frames are prefetched.
        while out.len() < len {
            let n = self.fill_buf()?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading frame payload",
                ));
            }
            let take = (len - out.len()).min(self.buffered_remaining());
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
        }
        Ok(())
    }
}

fn write_all_vectored_blocking(
    fd: RawFd,
    slices: &mut [&[u8]],
    max_chunk: usize,
) -> io::Result<()> {
    const WINDOW: usize = 64;
    let mut idx = 0;
    while idx < slices.len() {
        if slices[idx].is_empty() {
            idx += 1;
            continue;
        }
        let mut io_bufs: [IoSlice<'_>; WINDOW] = [IoSlice::new(&[]); WINDOW];
        let mut count = 0usize;
        let mut budget = max_chunk;
        for s in &slices[idx..] {
            if count == WINDOW || budget == 0 {
                break;
            }
            if s.is_empty() {
                continue;
            }
            let take = s.len().min(budget);
            io_bufs[count] = IoSlice::new(&s[..take]);
            count += 1;
            budget -= take;
        }
        let rc = unsafe {
            libc::writev(
                fd,
                io_bufs.as_ptr().cast::<libc::iovec>(),
                count as libc::c_int,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let n = rc as usize;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "writev returned 0 bytes on vsock stream",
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

fn write_single_response_blocking(fd: RawFd, resp: &Response) -> io::Result<()> {
    let hdr_bytes = resp.hdr.to_bytes();
    let body = resp.body.as_slice();
    if body.is_empty() {
        let mut slices: [&[u8]; 1] = [&hdr_bytes[..]];
        write_all_vectored_blocking(fd, &mut slices, MAX_VSOCK_WRITE_CHUNK)
    } else {
        let mut slices: [&[u8]; 2] = [&hdr_bytes[..], body];
        write_all_vectored_blocking(fd, &mut slices, MAX_VSOCK_WRITE_CHUNK)
    }
}

#[derive(Clone)]
struct VsockReplyTx {
    tx: mpsc::Sender<Response>,
    queued_replies: Arc<AtomicUsize>,
}

impl VsockReplyTx {
    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    fn blocking_send(&self, resp: Response) -> Result<(), mpsc::error::SendError<Response>> {
        self.queued_replies.fetch_add(1, Ordering::AcqRel);
        match self.tx.blocking_send(resp) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.queued_replies.fetch_sub(1, Ordering::AcqRel);
                Err(e)
            }
        }
    }

    async fn send(&self, resp: Response) -> Result<(), mpsc::error::SendError<Response>> {
        self.queued_replies.fetch_add(1, Ordering::AcqRel);
        match self.tx.send(resp).await {
            Ok(()) => Ok(()),
            Err(e) => {
                self.queued_replies.fetch_sub(1, Ordering::AcqRel);
                Err(e)
            }
        }
    }
}

/// Blocking-thread pipelined data-plane engine for `AF_VSOCK` channels.
///
/// macOS `AppleVirtIOSocket` fails or drops `kqueue` `EVFILT_WRITE` wakeups when a non-blocking
/// `write`/`writev` exceeds 64 KiB or hits `EAGAIN`. Using dedicated blocking reader/writer OS
/// threads with 64 KiB-capped `writev` avoids `kqueue` entirely on the data plane while keeping
/// full out-of-order pipelining across `WorkerPool` and batched response writes.
async fn handle_vsock_data_connection(
    owned_fd: OwnedFd,
    role: ChannelRole,
    peer: String,
    state: Arc<AgentState>,
) -> anyhow::Result<()> {
    clear_nonblocking(owned_fd.as_raw_fd())?;
    let fd = Arc::new(owned_fd);
    let (raw_tx, mut rx) = mpsc::channel::<Response>(MAX_INFLIGHT + 8);
    let wr_lock = Arc::new(StdMutex::new(()));
    let queued_replies = Arc::new(AtomicUsize::new(0));
    let tx = VsockReplyTx {
        tx: raw_tx,
        queued_replies: Arc::clone(&queued_replies),
    };
    let rt = tokio::runtime::Handle::current();

    let wr_fd = Arc::clone(&fd);
    let wr_peer = peer.clone();
    let wr_lock_c = Arc::clone(&wr_lock);
    let wr_queued = Arc::clone(&queued_replies);
    let wr_handle = std::thread::Builder::new()
        .name("amfs-vsock-wr".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut batch: Vec<Response> = Vec::with_capacity(WRITE_BATCH);
            while let Some(first) = rx.blocking_recv() {
                batch.push(first);
                while batch.len() < WRITE_BATCH {
                    match rx.try_recv() {
                        Ok(r) => batch.push(r),
                        Err(_) => break,
                    }
                }
                let count = batch.len();
                let hdrs: Vec<[u8; HEADER_LEN]> =
                    batch.iter().map(|r| r.hdr.to_bytes()).collect();
                let res = {
                    let _guard = wr_lock_c.lock().expect("vsock wr_lock poisoned");
                    let mut slices: Vec<&[u8]> = Vec::with_capacity(batch.len() * 2);
                    for (r, h) in batch.iter().zip(hdrs.iter()) {
                        slices.push(&h[..]);
                        let b = r.body.as_slice();
                        if !b.is_empty() {
                            slices.push(b);
                        }
                    }
                    write_all_vectored_blocking(
                        wr_fd.as_raw_fd(),
                        &mut slices,
                        MAX_VSOCK_WRITE_CHUNK,
                    )
                };
                batch.clear();
                wr_queued.fetch_sub(count, Ordering::AcqRel);
                if let Err(e) = res {
                    warn!("vsock response writer ({}) failed: {}", wr_peer, e);
                    rx.close();
                    unsafe {
                        libc::shutdown(wr_fd.as_raw_fd(), libc::SHUT_RDWR);
                    }
                    return;
                }
            }
            rx.close();
            let _ = shutdown_write_fd(wr_fd.as_raw_fd());
        })?;

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<anyhow::Result<()>>();
    let rd_fd = Arc::clone(&fd);
    std::thread::Builder::new()
        .name("amfs-vsock-rd".to_string())
        .stack_size(512 * 1024)
        .spawn(move || {
            let permits = Arc::new(Semaphore::new(MAX_INFLIGHT));
            let lanes = Arc::new(Lanes::default());
            let pool = WorkerPool::global();
            let mut reader = VsockBufReader::new(rd_fd.as_raw_fd());
            let inline_enabled = guest_inline_enabled();
            let mut res: anyhow::Result<()> = Ok(());

            loop {
                let permit = match Arc::clone(&permits).try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => match rt.block_on(Arc::clone(&permits).acquire_owned()) {
                        Ok(p) => p,
                        Err(_) => {
                            res = Err(anyhow::anyhow!("inflight semaphore closed"));
                            break;
                        }
                    },
                };

                let mut hb = [0u8; HEADER_LEN];
                match reader.read_header(&mut hb) {
                    Ok(true) => {}
                    Ok(false) => {
                        debug!("vsock peer {} ({:?}) disconnected cleanly", peer, role);
                        break;
                    }
                    Err(e) => {
                        res = Err(e.into());
                        break;
                    }
                }
                let hdr = match FrameHeader::decode(&hb) {
                    Ok(h) => h,
                    Err(e) => {
                        res = Err(e.into());
                        break;
                    }
                };
                let mut payload = take_req_buf();
                if let Err(e) = reader.read_payload(&mut payload, hdr.payload_len as usize) {
                    put_req_buf(payload);
                    res = Err(e.into());
                    break;
                }
                let op = hdr.opcode;
                let id = hdr.request_id;

                if tx.is_closed() {
                    put_req_buf(payload);
                    break;
                }

                if op.is_data() {
                    let lane_tickets = lanes.enter_for_op(op, &payload);
                    let ready = lane_tickets.is_ready();
                    let barrier_needed = !ready;
                    if inline_enabled
                        && hdr.payload_len <= GUEST_INLINE_MAX_PAYLOAD
                        && reader.buffered_remaining() == 0
                        && !barrier_needed
                    {
                        let op_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            exec_data_op(&state, op, &payload)
                        }))
                        .unwrap_or_else(|_| Err(os_errno_to_linux(libc::EIO)));
                        put_req_buf(payload);
                        lane_tickets.leave(&lanes);
                        let inflight = MAX_INFLIGHT - permits.available_permits();
                        let resp = match op_res {
                            Ok(body) => Response::ok(op, id, body, permit),
                            Err(e) => Response::err(op, id, e, permit),
                        };
                        if inflight == 1 && queued_replies.load(Ordering::Acquire) == 0 {
                            if let Ok(_wr_guard) = wr_lock.try_lock() {
                                if queued_replies.load(Ordering::Acquire) == 0 {
                                    if let Err(e) =
                                        write_single_response_blocking(rd_fd.as_raw_fd(), &resp)
                                    {
                                        res = Err(e.into());
                                        break;
                                    }
                                    continue;
                                }
                            }
                        }
                        if tx.blocking_send(resp).is_err() {
                            break;
                        }
                        continue;
                    }
                    let st = Arc::clone(&state);
                    let txc = tx.clone();
                    let lanes_c = Arc::clone(&lanes);
                    let waiters = lane_tickets.waiters();
                    let job = move || {
                        let op_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            exec_data_op(&st, op, &payload)
                        }))
                        .unwrap_or_else(|_| Err(os_errno_to_linux(libc::EIO)));
                        put_req_buf(payload);
                        lane_tickets.leave(&lanes_c);
                        let resp = match op_res {
                            Ok(body) => Response::ok(op, id, body, permit),
                            Err(e) => Response::err(op, id, e, permit),
                        };
                        let _ = txc.blocking_send(resp);
                    };
                    if ready {
                        pool.submit(job);
                    } else {
                        rt.spawn(async move {
                            for (lane, ticket, barrier) in waiters {
                                lane.wait_ready(ticket, barrier).await;
                            }
                            pool.submit(job);
                        });
                    }
                } else if op == Opcode::Ping {
                    put_req_buf(payload);
                    let txc = tx.clone();
                    let iface = state.iface.clone();
                    rt.spawn(async move {
                        let resp = collect_ping_response(&iface).await;
                        let r = match encode_json(&resp) {
                            Ok(body) => Response::ok(op, id, RespBody::Bytes(body), permit),
                            Err(_) => Response::err(op, id, os_errno_to_linux(libc::EIO), permit),
                        };
                        let _ = txc.send(r).await;
                    });
                } else if op.is_control() {
                    let quiesce = rt.block_on(
                        Arc::clone(&permits).acquire_many_owned((MAX_INFLIGHT - 1) as u32),
                    );
                    let _quiesce = match quiesce {
                        Ok(q) => q,
                        Err(_) => {
                            put_req_buf(payload);
                            res = Err(anyhow::anyhow!("inflight semaphore closed"));
                            break;
                        }
                    };
                    let mut out = ChanOut {
                        tx: &tx.tx,
                        queued_replies: Some(&tx.queued_replies),
                        permit: Some(permit),
                    };
                    let ctrl_res = rt.block_on(handle_control_frame(
                        &mut out,
                        role,
                        hdr,
                        &mut payload,
                        &state,
                    ));
                    put_req_buf(payload);
                    match ctrl_res {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                    }
                } else {
                    put_req_buf(payload);
                    let errno = darwin_to_linux_errno(darwin_errno::ENOSYS);
                    if tx.blocking_send(Response::err(op, id, errno, permit)).is_err() {
                        break;
                    }
                }
            }

            drop(tx);
            if res.is_err() {
                unsafe {
                    libc::shutdown(rd_fd.as_raw_fd(), libc::SHUT_RDWR);
                }
            }
            let _ = wr_handle.join();
            let _ = done_tx.send(res);
        })?;

    done_rx
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("vsock reader thread terminated unexpectedly")))
}

/// Runs the authenticated request loop of a `Meta` / `Read` / `Write` channel: keeps reading
/// frames while blocking syscalls run on the warm worker pool; responses complete out of order.
async fn handle_data_connection(
    stream: AgentStream,
    role: ChannelRole,
    peer: String,
    state: Arc<AgentState>,
) -> anyhow::Result<()> {
    if let AgentStream::Vsock(vsock) = stream {
        let fd = vsock.into_owned_fd()?;
        return handle_vsock_data_connection(fd, role, peer, state).await;
    }
    let (mut rd, wr) = stream.into_split();
    let (tx, rx) = mpsc::channel::<Response>(MAX_INFLIGHT + 8);
    tokio::spawn(response_writer(wr, rx));
    let permits = Arc::new(Semaphore::new(MAX_INFLIGHT));
    let lanes = Arc::new(Lanes::default());
    let pool = WorkerPool::global();

    loop {
        let permit = Arc::clone(&permits)
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("inflight semaphore closed"))?;

        let mut hb = [0u8; HEADER_LEN];
        match rd.read_exact(&mut hb).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                debug!("peer {} ({:?}) disconnected cleanly", peer, role);
                break;
            }
            Err(e) => return Err(e.into()),
        }
        let hdr = FrameHeader::decode(&hb)?;
        let mut payload = take_req_buf();
        read_payload_into(&mut rd, &mut payload, hdr.payload_len as usize).await?;
        let op = hdr.opcode;
        let id = hdr.request_id;

        if tx.is_closed() {
            put_req_buf(payload);
            break;
        }

        if op.is_data() {
            let lane_tickets = lanes.enter_for_op(op, &payload);
            let st = Arc::clone(&state);
            let txc = tx.clone();
            let lanes_c = Arc::clone(&lanes);
            let ready = lane_tickets.is_ready();
            let waiters = lane_tickets.waiters();
            let job = move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    exec_data_op(&st, op, &payload)
                }))
                .unwrap_or_else(|_| Err(os_errno_to_linux(libc::EIO)));
                put_req_buf(payload);
                lane_tickets.leave(&lanes_c);
                let resp = match res {
                    Ok(body) => Response::ok(op, id, body, permit),
                    Err(e) => Response::err(op, id, e, permit),
                };
                let _ = txc.blocking_send(resp);
            };
            if ready {
                pool.submit(job);
            } else {
                tokio::spawn(async move {
                    for (lane, ticket, barrier) in waiters {
                        lane.wait_ready(ticket, barrier).await;
                    }
                    pool.submit(job);
                });
            }
        } else if op == Opcode::Ping {
            put_req_buf(payload);
            let txc = tx.clone();
            let iface = state.iface.clone();
            tokio::spawn(async move {
                let resp = collect_ping_response(&iface).await;
                let r = match encode_json(&resp) {
                    Ok(body) => Response::ok(op, id, RespBody::Bytes(body), permit),
                    Err(_) => Response::err(op, id, os_errno_to_linux(libc::EIO), permit),
                };
                let _ = txc.send(r).await;
            });
        } else if op.is_control() {
            // Rare control opcodes on a data channel: quiesce in-flight data ops first, then run
            // the serial handler inline (same semantics as the `Ctrl` channel).
            let _quiesce = Arc::clone(&permits)
                .acquire_many_owned((MAX_INFLIGHT - 1) as u32)
                .await
                .map_err(|_| anyhow::anyhow!("inflight semaphore closed"))?;
            let mut out = ChanOut {
                tx: &tx,
                queued_replies: None,
                permit: Some(permit),
            };
            let should_close =
                handle_control_frame(&mut out, role, hdr, &mut payload, &state).await?;
            put_req_buf(payload);
            if should_close {
                break;
            }
        } else {
            put_req_buf(payload);
            let errno = darwin_to_linux_errno(darwin_errno::ENOSYS);
            if tx.send(Response::err(op, id, errno, permit)).await.is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// Rejects `OP_SHELL_PTY` / `OP_SHELL_RESIZE` / `OP_SHELL_EXIT` when sent outside an active
/// `ChannelRole::Shell` PTY session.
async fn dispatch_shell_pty(
    stream: &mut impl FrameOut,
    hdr: FrameHeader,
    _payload: &[u8],
) -> anyhow::Result<()> {
    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::EACCES).await
}

fn set_cloexec(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn apply_pty_winsize(master_fd: RawFd, cols: u16, rows: u16) -> std::io::Result<()> {
    let ws = libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ as _, &ws) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn spawn_pty_shell(
    cols: u16,
    rows: u16,
    cmd: Option<&str>,
) -> std::io::Result<(OwnedFd, std::process::Child)> {
    let mut ws = libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    set_cloexec(master_fd.as_raw_fd())?;
    set_cloexec(slave_fd.as_raw_fd())?;
    let _ = apply_pty_winsize(master_fd.as_raw_fd(), cols, rows);

    let mut command = std::process::Command::new("/bin/sh");
    if let Some(c) = cmd.map(str::trim).filter(|s| !s.is_empty()) {
        command.args(["-c", c]);
    } else {
        command.arg("-i");
    }
    if std::env::var_os("TERM").is_none() {
        command.env("TERM", "xterm-256color");
    }

    let s_raw = slave_fd.as_raw_fd();
    let m_raw = master_fd.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(s_raw, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(s_raw, libc::STDIN_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(s_raw, libc::STDOUT_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(s_raw, libc::STDERR_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if s_raw > libc::STDERR_FILENO {
                libc::close(s_raw);
            }
            if m_raw > libc::STDERR_FILENO && m_raw != s_raw {
                libc::close(m_raw);
            }
            Ok(())
        });
    }

    let child = command.spawn()?;
    drop(slave_fd);
    set_nonblocking(master_fd.as_raw_fd())?;
    Ok((master_fd, child))
}

async fn write_all_pty(pty: &AsyncFd<OwnedFd>, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let mut guard = pty.writable().await?;
        match guard.try_io(|inner| {
            let n = unsafe {
                libc::write(
                    inner.as_raw_fd(),
                    data.as_ptr().cast::<libc::c_void>(),
                    data.len(),
                )
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(0)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "PTY master write returned 0",
                ));
            }
            Ok(Ok(n)) => {
                data = &data[n..];
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
    Ok(())
}

fn try_read_pty_nonblocking(fd: RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let n = unsafe {
            libc::read(
                fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1))
}

async fn reap_pty_child(mut child: std::process::Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGHUP);
        }
    }
    let _ = tokio::task::spawn_blocking(move || {
        for _ in 0..10 {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    })
    .await;
}

async fn run_shell_pty_session(
    mut stream: AgentStream,
    hdr: FrameHeader,
    payload: &[u8],
    state: &Arc<AgentState>,
) -> anyhow::Result<()> {
    let Ok(_permit) = state.pty_slots.clone().try_acquire_owned() else {
        warn!("OP_SHELL_PTY rejected: max concurrent PTY limit ({MAX_ACTIVE_PTYS}) reached");
        send_error(&mut stream, Opcode::ShellPty, hdr.request_id, darwin_errno::EBUSY).await?;
        let _ = stream.shutdown().await;
        return Ok(());
    };

    let open_req: ShellPtyOpen = if payload.is_empty() {
        ShellPtyOpen {
            cols: 80,
            rows: 24,
            cmd: None,
        }
    } else {
        match decode_json(payload) {
            Ok(r) => r,
            Err(e) => {
                warn!("invalid OP_SHELL_PTY JSON: {}", e);
                send_error(
                    &mut stream,
                    Opcode::ShellPty,
                    hdr.request_id,
                    darwin_errno::EINVAL,
                )
                .await?;
                return Ok(());
            }
        }
    };

    let (master_fd, mut child) =
        match spawn_pty_shell(open_req.cols, open_req.rows, open_req.cmd.as_deref()) {
            Ok(pair) => pair,
            Err(e) => {
                error!("failed to spawn PTY shell: {}", e);
                let linux_err = os_errno_to_linux(e.raw_os_error().unwrap_or(libc::EIO));
                send_linux_error(&mut stream, Opcode::ShellPty, hdr.request_id, linux_err).await?;
                return Ok(());
            }
        };

    #[allow(deprecated)]
    let pty = match AsyncFd::new(master_fd) {
        Ok(p) => p,
        Err(e) => {
            reap_pty_child(child).await;
            return Err(e.into());
        }
    };

    // Signal PTY ready before entering full-duplex stream mode.
    let ready_hdr = FrameHeader::response(Opcode::ShellPty, hdr.request_id, 0, 0);
    if let Err(e) = write_frame(&mut stream, &ready_hdr, &[]).await {
        drop(pty);
        reap_pty_child(child).await;
        return Err(e.into());
    }
    if let Err(e) = stream.flush().await {
        drop(pty);
        reap_pty_child(child).await;
        return Err(e.into());
    }

    let (mut tcp_rd, mut tcp_wr) = stream.into_split();
    let (tx_in, mut rx_in) = mpsc::channel::<Result<(FrameHeader, bytes::Bytes), anymacfs_proto::ProtoError>>(32);

    let reader_task = tokio::spawn(async move {
        loop {
            let res = read_frame(&mut tcp_rd).await;
            let is_err = res.is_err();
            if tx_in.send(res).await.is_err() || is_err {
                break;
            }
        }
    });

    let mut read_buf = vec![0u8; 32 * 1024];
    let mut exit_code: Option<i32> = None;
    let mut client_disconnected = false;
    let mut poll_child = tokio::time::interval(Duration::from_millis(150));
    poll_child.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;

            maybe_frame = rx_in.recv() => {
                match maybe_frame {
                    Some(Ok((in_hdr, in_payload))) => {
                        match in_hdr.opcode {
                            Opcode::ShellPty => {
                                if !in_payload.is_empty() {
                                    if let Err(e) = write_all_pty(&pty, &in_payload).await {
                                        debug!("PTY master write ended: {}", e);
                                        break;
                                    }
                                }
                            }
                            Opcode::ShellResize => {
                                match ShellResize::decode(&in_payload) {
                                    Ok(sz) => {
                                        if let Err(e) = apply_pty_winsize(pty.as_raw_fd(), sz.cols, sz.rows) {
                                            debug!("TIOCSWINSZ failed: {}", e);
                                        }
                                    }
                                    Err(e) => {
                                        debug!("invalid OP_SHELL_RESIZE payload: {}", e);
                                    }
                                }
                            }
                            Opcode::ShellExit => {
                                debug!("client requested OP_SHELL_EXIT");
                                client_disconnected = true;
                                break;
                            }
                            other => {
                                debug!("unexpected opcode {:?} on Shell channel", other);
                            }
                        }
                    }
                    Some(Err(anymacfs_proto::ProtoError::Io(e)))
                        if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                    {
                        client_disconnected = true;
                        break;
                    }
                    Some(Err(e)) => {
                        debug!("Shell TCP read error: {}", e);
                        client_disconnected = true;
                        break;
                    }
                    None => {
                        client_disconnected = true;
                        break;
                    }
                }
            }

            ready_res = pty.readable() => {
                let mut guard = match ready_res {
                    Ok(g) => g,
                    Err(e) => {
                        debug!("PTY AsyncFd readable error: {}", e);
                        break;
                    }
                };
                let mut pty_eof = false;
                loop {
                    match guard.try_io(|inner| try_read_pty_nonblocking(inner.as_raw_fd(), &mut read_buf)) {
                        Ok(Ok(0)) => {
                            pty_eof = true;
                            break;
                        }
                        Ok(Ok(n)) => {
                            let out_hdr = FrameHeader::request(Opcode::ShellPty, 0, n as u32, 0);
                            if write_frame(&mut tcp_wr, &out_hdr, &read_buf[..n]).await.is_err() {
                                client_disconnected = true;
                                break;
                            }
                        }
                        Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => {
                            // EIO on PTY master is standard EOF when all slave FDs close.
                            pty_eof = true;
                            break;
                        }
                        Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            break;
                        }
                        Ok(Err(e)) => {
                            debug!("PTY master read error: {}", e);
                            pty_eof = true;
                            break;
                        }
                        Err(_would_block) => {
                            break;
                        }
                    }
                }
                let _ = tcp_wr.flush().await;
                if client_disconnected || pty_eof {
                    break;
                }
            }

            _ = poll_child.tick() => {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_code = Some(exit_status_code(status));
                        // Drain any remaining buffered bytes from PTY master.
                        loop {
                            match try_read_pty_nonblocking(pty.as_raw_fd(), &mut read_buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let out_hdr = FrameHeader::request(Opcode::ShellPty, 0, n as u32, 0);
                                    if write_frame(&mut tcp_wr, &out_hdr, &read_buf[..n]).await.is_err() {
                                        client_disconnected = true;
                                        break;
                                    }
                                }
                            }
                        }
                        let _ = tcp_wr.flush().await;
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        debug!("PTY child try_wait error: {}", e);
                        break;
                    }
                }
            }
        }
    }

    reader_task.abort();

    if client_disconnected {
        reap_pty_child(child).await;
    } else {
        let code = match exit_code {
            Some(c) => c,
            None => tokio::task::spawn_blocking(move || {
                match child.wait() {
                    Ok(st) => exit_status_code(st),
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        1
                    }
                }
            })
            .await
            .unwrap_or(1),
        };
        if let Ok(exit_body) = encode_json(&ShellExit { code }) {
            let exit_hdr = FrameHeader::request(
                Opcode::ShellExit,
                0,
                exit_body.len() as u32,
                code,
            );
            let _ = write_frame(&mut tcp_wr, &exit_hdr, &exit_body).await;
            let _ = tcp_wr.flush().await;
        }
    }

    let _ = tcp_wr.shutdown().await;
    Ok(())
}

// ============================================================================
// System introspection (`sysctlbyname` + `ifconfig`)
// ============================================================================

#[cfg(target_os = "macos")]
pub fn sysctl_int(name: &str) -> Option<i64> {
    let cname = CString::new(name).ok()?;
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    match len {
        4 => Some(i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64),
        8 => Some(i64::from_ne_bytes(buf)),
        _ => None,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn sysctl_int(_name: &str) -> Option<i64> {
    None
}

#[cfg(target_os = "macos")]
pub fn sysctl_string(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    let mut len: libc::size_t = 0;
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    let rc2 = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc2 != 0 {
        return None;
    }
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

#[cfg(not(target_os = "macos"))]
pub fn sysctl_string(_name: &str) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
pub fn sysctl_set_i32(name: &str, value: i32) -> Result<(), std::io::Error> {
    let cname = CString::new(name)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid sysctl name"))?;
    let mut val = value;
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (&mut val as *mut i32).cast(),
            std::mem::size_of::<i32>(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn sysctl_set_i32(_name: &str, _value: i32) -> Result<(), std::io::Error> {
    Ok(())
}

pub fn query_cpu_cores() -> u32 {
    if let Some(n) = sysctl_int("hw.ncpu") {
        if let Ok(v) = u32::try_from(n) {
            if v > 0 {
                return v;
            }
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

async fn query_iface_mtu_and_ip(iface: &str) -> (u32, Option<String>) {
    let out = Command::new("/sbin/ifconfig")
        .arg(iface)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await;

    let Ok(out) = out else {
        return (1500, None);
    };
    if !out.status.success() {
        return (1500, None);
    }

    let text = String::from_utf8_lossy(&out.stdout);
    parse_ifconfig_output(&text)
}

pub fn parse_ifconfig_output(text: &str) -> (u32, Option<String>) {
    let mut mtu = 1500u32;
    let mut ip = None;

    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for w in tokens.windows(2) {
            if w[0] == "mtu" {
                if let Ok(v) = w[1].parse::<u32>() {
                    mtu = v;
                }
            } else if w[0] == "inet" && ip.is_none() {
                ip = Some(w[1].to_string());
            }
        }
    }
    (mtu, ip)
}

async fn collect_ping_response(iface: &str) -> PingResponse {
    let cpu_cores = query_cpu_cores();
    let ram_bytes = sysctl_int("hw.memsize")
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0);
    let kernel_release = sysctl_string("kern.osrelease").unwrap_or_else(|| "unknown".to_string());

    let mut sysctls = BTreeMap::new();
    for key in [
        "kern.ipc.maxsockbuf",
        "net.inet.tcp.sendspace",
        "net.inet.tcp.recvspace",
        "net.inet.tcp.rfc1323",
        "net.inet.tcp.delayed_ack",
    ] {
        if let Some(val) = sysctl_int(key) {
            sysctls.insert(key.to_string(), val.to_string());
        }
    }

    let (mtu, en0_ip) = query_iface_mtu_and_ip(iface).await;

    PingResponse {
        cpu_cores,
        ram_bytes,
        mtu,
        sysctls,
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        kernel_release,
        en0_ip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymacfs_proto::{read_frame, write_frame};

    #[test]
    fn parse_darwin_ifconfig() {
        let sample = "\
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 9000
\tether 52:54:00:12:34:56
\tinet 10.99.0.2 netmask 0xfffffffc broadcast 10.99.0.3
\tmedia: autoselect (10Gbase-T <full-duplex>)
\tstatus: active";
        let (mtu, ip) = parse_ifconfig_output(sample);
        assert_eq!(mtu, 9000);
        assert_eq!(ip.as_deref(), Some("10.99.0.2"));
    }

    #[test]
    fn constant_time_compare() {
        let a = [0x42u8; 32];
        let mut b = [0x42u8; 32];
        assert!(constant_time_eq_32(&a, &b));
        b[31] = 0x43;
        assert!(!constant_time_eq_32(&a, &b));
    }

    #[tokio::test]
    async fn auth_and_ping_and_enosys_rpc() {
        let token = Zeroizing::new([0x7Au8; 32]);
        let state = Arc::new(AgentState::new(token, "en0".to_string()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(run_server(listener, state));

        // 1. Non-OP_AUTH first frame must be rejected with EACCES and closed.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let hdr = FrameHeader::request(Opcode::Ping, 1, 0, 0);
            write_frame(&mut client, &hdr, &[]).await.unwrap();
            let (resp, _) = read_frame(&mut client).await.unwrap();
            assert!(resp.is_error());
            assert_eq!(resp.status_or_aux, darwin_to_linux_errno(darwin_errno::EACCES));
        }

        // 2. Bad token must be rejected with EACCES.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let bad_auth = AuthRequest::new([0x11u8; 32], ChannelRole::Ctrl).encode();
            let hdr = FrameHeader::request(Opcode::Auth, 2, bad_auth.len() as u32, 0);
            write_frame(&mut client, &hdr, &bad_auth).await.unwrap();
            let (resp, _) = read_frame(&mut client).await.unwrap();
            assert!(resp.is_error());
            assert_eq!(resp.status_or_aux, darwin_to_linux_errno(darwin_errno::EACCES));
        }

        // 3. Valid OP_AUTH + OP_PING + OP_SYNC_ALL + M2 stub ENOSYS.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let ok_auth = AuthRequest::new([0x7Au8; 32], ChannelRole::Ctrl).encode();
            let hdr = FrameHeader::request(Opcode::Auth, 10, ok_auth.len() as u32, 0);
            write_frame(&mut client, &hdr, &ok_auth).await.unwrap();
            let (resp, body) = read_frame(&mut client).await.unwrap();
            assert!(!resp.is_error());
            let ar: AuthResponse = decode_json(&body).unwrap();
            assert!(ar.accepted);
            assert_eq!(ar.role, ChannelRole::Ctrl);

            let ping_hdr = FrameHeader::request(Opcode::Ping, 11, 0, 0);
            write_frame(&mut client, &ping_hdr, &[]).await.unwrap();
            let (ping_resp_hdr, ping_body) = read_frame(&mut client).await.unwrap();
            assert!(!ping_resp_hdr.is_error());
            let pr: PingResponse = decode_json(&ping_body).unwrap();
            assert!(pr.cpu_cores >= 1);
            assert_eq!(pr.agent_version, env!("CARGO_PKG_VERSION"));

            let sync_hdr = FrameHeader::request(Opcode::SyncAll, 12, 0, 0);
            write_frame(&mut client, &sync_hdr, &[]).await.unwrap();
            let (sync_resp_hdr, _) = read_frame(&mut client).await.unwrap();
            assert!(!sync_resp_hdr.is_error());

            let rescan_hdr = FrameHeader::request(Opcode::RescanDisks, 14, 0, 0);
            write_frame(&mut client, &rescan_hdr, &[]).await.unwrap();
            let (rescan_resp_hdr, rescan_body) = read_frame(&mut client).await.unwrap();
            assert!(!rescan_resp_hdr.is_error());
            let _rescan_resp: anymacfs_proto::control::RescanDisksResponse =
                decode_json(&rescan_body).unwrap();

            let lookup_hdr = FrameHeader::request(Opcode::Lookup, 13, 0, 0);
            write_frame(&mut client, &lookup_hdr, &[]).await.unwrap();
            let (lookup_resp_hdr, _) = read_frame(&mut client).await.unwrap();
            assert!(lookup_resp_hdr.is_error());
            assert_eq!(lookup_resp_hdr.status_or_aux, os_errno_to_linux(libc::EINVAL));
        }

        srv.abort();
    }

    #[tokio::test]
    async fn data_plane_tcp_roundtrip_open_write_read_sync_release() {
        use anymacfs_proto::fs::{OpenResp, StatAttr, WriteResp, PROTO_O_CREAT, PROTO_O_RDWR};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("server_dp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let token = Zeroizing::new([0x88u8; 32]);
        let state = Arc::new(AgentState::new(token, "en0".to_string()));
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk9".into(),
            container_dev: None,
            dev_id: "disk9s1".into(),
            name: "RpcVol".into(),
            uuid: "uuid-9".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(run_server(listener, Arc::clone(&state)));

        let mut client = TcpStream::connect(addr).await.unwrap();
        let auth = AuthRequest::new([0x88u8; 32], ChannelRole::Read).encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
            &auth,
        )
        .await
        .unwrap();
        let (auth_resp, _) = read_frame(&mut client).await.unwrap();
        assert!(!auth_resp.is_error());

        // OP_OPEN (create)
        let open_req = OpenReq {
            vol_id,
            rel_path: "hello.txt".into(),
            flags: PROTO_O_RDWR | PROTO_O_CREAT,
            mode: 0o644,
        }
        .encode()
        .unwrap();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Open, 2, open_req.len() as u32, 0),
            &open_req,
        )
        .await
        .unwrap();
        let (open_hdr, open_body) = read_frame(&mut client).await.unwrap();
        assert!(!open_hdr.is_error());
        let open_resp = OpenResp::decode(&open_body).unwrap();

        // OP_WRITE
        let wh = WriteHeader {
            vol_id,
            fh: open_resp.fh,
            offset: 0,
            write_flags: 0,
        }
        .encode();
        let mut wr_payload = Vec::with_capacity(wh.len() + 11);
        wr_payload.extend_from_slice(&wh);
        wr_payload.extend_from_slice(b"hello world");
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Write, 3, wr_payload.len() as u32, 0),
            &wr_payload,
        )
        .await
        .unwrap();
        let (wr_hdr, wr_body) = read_frame(&mut client).await.unwrap();
        assert!(!wr_hdr.is_error());
        assert_eq!(WriteResp::decode(&wr_body).unwrap().written, 11);

        // OP_SYNC_ALL flushes dirty fd without closing it
        write_frame(&mut client, &FrameHeader::request(Opcode::SyncAll, 4, 0, 0), &[])
            .await
            .unwrap();
        let (sync_hdr, _) = read_frame(&mut client).await.unwrap();
        assert!(!sync_hdr.is_error());

        // OP_READ
        let rd_req = ReadReq {
            vol_id,
            fh: open_resp.fh,
            offset: 6,
            size: 32,
        }
        .encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Read, 5, rd_req.len() as u32, 0),
            &rd_req,
        )
        .await
        .unwrap();
        let (rd_hdr, rd_body) = read_frame(&mut client).await.unwrap();
        assert!(!rd_hdr.is_error());
        assert_eq!(rd_body.as_ref(), b"world");

        // OP_LOOKUP
        let lk_req = PathTarget::new(vol_id, "hello.txt").encode().unwrap();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Lookup, 6, lk_req.len() as u32, 0),
            &lk_req,
        )
        .await
        .unwrap();
        let (lk_hdr, lk_body) = read_frame(&mut client).await.unwrap();
        assert!(!lk_hdr.is_error());
        assert_eq!(StatAttr::decode(&lk_body).unwrap().size, 11);

        // OP_RELEASE
        let rel_req = ReleaseReq {
            vol_id,
            fh: open_resp.fh,
            flags: 0,
        }
        .encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Release, 7, rel_req.len() as u32, 0),
            &rel_req,
        )
        .await
        .unwrap();
        let (rel_hdr, _) = read_frame(&mut client).await.unwrap();
        assert!(!rel_hdr.is_error());

        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shell_pty_interactive_resize_and_cmd_roundtrip() {
        let token = Zeroizing::new([0x99u8; 32]);
        let state = Arc::new(AgentState::new(token, "en0".to_string()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(run_server(listener, Arc::clone(&state)));

        // 1. Non-Shell channel must reject OP_SHELL_PTY with EACCES.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let auth = AuthRequest::new([0x99u8; 32], ChannelRole::Ctrl).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
                &auth,
            )
            .await
            .unwrap();
            let (resp, _) = read_frame(&mut client).await.unwrap();
            assert!(!resp.is_error());

            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::ShellPty, 2, 0, 0),
                &[],
            )
            .await
            .unwrap();
            let (err_hdr, _) = read_frame(&mut client).await.unwrap();
            assert!(err_hdr.is_error());
            assert_eq!(
                err_hdr.status_or_aux,
                darwin_to_linux_errno(darwin_errno::EACCES)
            );
        }

        // 2. Shell channel with explicit `cmd` and exit code.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let auth = AuthRequest::new([0x99u8; 32], ChannelRole::Shell).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
                &auth,
            )
            .await
            .unwrap();
            let (resp, _) = read_frame(&mut client).await.unwrap();
            assert!(!resp.is_error());

            let open = encode_json(&ShellPtyOpen {
                cols: 90,
                rows: 30,
                cmd: Some("echo CMD_HELLO_PTY && exit 7".to_string()),
            })
            .unwrap();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::ShellPty, 2, open.len() as u32, 0),
                &open,
            )
            .await
            .unwrap();
            let (ready_hdr, _) = read_frame(&mut client).await.unwrap();
            assert_eq!(ready_hdr.opcode, Opcode::ShellPty);
            assert!(!ready_hdr.is_error());

            let mut captured = Vec::new();
            let mut got_exit: Option<i32> = None;
            loop {
                let Ok((hdr, body)) = read_frame(&mut client).await else {
                    break;
                };
                match hdr.opcode {
                    Opcode::ShellPty => captured.extend_from_slice(&body),
                    Opcode::ShellExit => {
                        let exit: ShellExit = decode_json(&body).unwrap();
                        got_exit = Some(exit.code);
                        break;
                    }
                    other => panic!("unexpected opcode {other:?}"),
                }
            }
            let text = String::from_utf8_lossy(&captured);
            assert!(text.contains("CMD_HELLO_PTY"), "output was: {text:?}");
            assert_eq!(got_exit, Some(7));
        }

        // 3. Interactive Shell channel with OP_SHELL_RESIZE + stdin + exit.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let auth = AuthRequest::new([0x99u8; 32], ChannelRole::Shell).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
                &auth,
            )
            .await
            .unwrap();
            let _ = read_frame(&mut client).await.unwrap();

            let open = encode_json(&ShellPtyOpen {
                cols: 80,
                rows: 24,
                cmd: None,
            })
            .unwrap();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::ShellPty, 2, open.len() as u32, 0),
                &open,
            )
            .await
            .unwrap();
            let (ready_hdr, _) = read_frame(&mut client).await.unwrap();
            assert!(!ready_hdr.is_error());

            // Resize to 105x42.
            let resize = ShellResize {
                cols: 105,
                rows: 42,
            }
            .encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::ShellResize, 3, resize.len() as u32, 0),
                &resize,
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Send command to verify size and exit cleanly.
            let cmd = b"stty size && echo INTERACTIVE_OK && exit 5\n";
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::ShellPty, 4, cmd.len() as u32, 0),
                cmd,
            )
            .await
            .unwrap();

            let mut captured = Vec::new();
            let mut got_exit: Option<i32> = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                let Ok(res) =
                    tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client)).await
                else {
                    break;
                };
                let Ok((hdr, body)) = res else {
                    break;
                };
                match hdr.opcode {
                    Opcode::ShellPty => captured.extend_from_slice(&body),
                    Opcode::ShellExit => {
                        let exit: ShellExit = decode_json(&body).unwrap();
                        got_exit = Some(exit.code);
                        break;
                    }
                    _ => {}
                }
            }
            let text = String::from_utf8_lossy(&captured);
            assert!(text.contains("42 105"), "expected resized '42 105', got: {text:?}");
            assert!(text.contains("INTERACTIVE_OK"), "output was: {text:?}");
            assert_eq!(got_exit, Some(5));
        }

        srv.abort();
    }

    // ------------------------------------------------------------------
    // Pipelined data-plane engine tests
    // ------------------------------------------------------------------

    #[test]
    fn lanes_order_barriers_after_earlier_ops() {
        let lanes = Lanes::default();
        let key = (1u32, 42u64);
        let w0 = lanes.enter(key, false);
        let w1 = lanes.enter(key, false);
        assert!(w0.ready && w1.ready, "writes run concurrently");
        let b = lanes.enter(key, true);
        assert!(!b.ready, "fsync must wait for earlier writes");
        let w2 = lanes.enter(key, false);
        assert!(!w2.ready, "write must not overtake an earlier barrier");
        // Other handles are independent.
        assert!(lanes.enter((1, 43), true).ready);

        assert!(!b.lane.is_ready(b.ticket, true));
        lanes.leave(&w0);
        assert!(!b.lane.is_ready(b.ticket, true));
        lanes.leave(&w1);
        assert!(b.lane.is_ready(b.ticket, true));
        assert!(!w2.lane.is_ready(w2.ticket, false));
        lanes.leave(&b);
        assert!(w2.lane.is_ready(w2.ticket, false));
        lanes.leave(&w2);
        // Lanes are garbage-collected once idle (no per-handle leak on long-lived channels).
        assert_eq!(lanes.map.lock().unwrap().len(), 1);
    }

    #[test]
    fn worker_pool_runs_all_jobs_concurrently() {
        let pool = WorkerPool::global();
        let barrier = Arc::new(std::sync::Barrier::new(9));
        let done = Arc::new(AtomicU64::new(0));
        for _ in 0..8 {
            let b = Arc::clone(&barrier);
            let d = Arc::clone(&done);
            // All 8 jobs must be running at once for the barrier to release.
            pool.submit(move || {
                b.wait();
                d.fetch_add(1, Ordering::SeqCst);
            });
        }
        barrier.wait();
        for _ in 0..200 {
            if done.load(Ordering::SeqCst) == 8 {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("worker jobs did not complete");
    }

    async fn pipelined_test_agent(
        tag: &str,
        role: ChannelRole,
    ) -> (TcpStream, u32, std::path::PathBuf, tokio::task::JoinHandle<anyhow::Result<()>>) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("server_pipe_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let token = Zeroizing::new([0x99u8; 32]);
        let state = Arc::new(AgentState::new(token, "en0".to_string()));
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk9".into(),
            container_dev: None,
            dev_id: "disk9s1".into(),
            name: "PipeVol".into(),
            uuid: "uuid-p".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(run_server(listener, Arc::clone(&state)));

        let mut client = TcpStream::connect(addr).await.unwrap();
        let auth = AuthRequest::new([0x99u8; 32], role).encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
            &auth,
        )
        .await
        .unwrap();
        let (auth_resp, _) = read_frame(&mut client).await.unwrap();
        assert!(!auth_resp.is_error());
        (client, vol_id, root, srv)
    }

    #[tokio::test]
    async fn pipelined_channel_serves_deep_queue_with_correct_data_and_errors() {
        use anymacfs_proto::fs::{OpenResp, WriteResp, PROTO_O_CREAT, PROTO_O_RDWR};
        use std::collections::HashMap;

        let (mut client, vol_id, root, srv) =
            pipelined_test_agent("deep", ChannelRole::Write).await;

        let open_req = OpenReq {
            vol_id,
            rel_path: "big.bin".into(),
            flags: PROTO_O_RDWR | PROTO_O_CREAT,
            mode: 0o644,
        }
        .encode()
        .unwrap();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Open, 2, open_req.len() as u32, 0),
            &open_req,
        )
        .await
        .unwrap();
        let (h, body) = read_frame(&mut client).await.unwrap();
        assert!(!h.is_error());
        let fh = OpenResp::decode(&body).unwrap().fh;

        let (mut rd, mut wr) = client.into_split();
        let collector = tokio::spawn(async move {
            let mut got: HashMap<u64, (FrameHeader, Vec<u8>)> = HashMap::new();
            let mut order = Vec::new();
            while got.len() < 96 + 1 + 1 + 96 {
                let (h, b) = read_frame(&mut rd).await.unwrap();
                order.push(h.request_id);
                got.insert(h.request_id, (h, b.to_vec()));
            }
            (got, order)
        });

        // 96 writes + one fsync barrier + a write to a bogus handle + 96 reads, all pipelined
        // without waiting for any response.
        let block = |i: u64| vec![(i as u8).wrapping_mul(7).wrapping_add(1); 4096];
        for i in 0..96u64 {
            let wh = WriteHeader { vol_id, fh, offset: i * 4096, write_flags: 0 }.encode();
            let mut payload = wh.to_vec();
            payload.extend_from_slice(&block(i));
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Write, 1000 + i, payload.len() as u32, 0),
                &payload,
            )
            .await
            .unwrap();
        }
        let fs_req = FsyncReq { vol_id, fh, datasync: false }.encode();
        write_frame(
            &mut wr,
            &FrameHeader::request(Opcode::Fsync, 2000, fs_req.len() as u32, 0),
            &fs_req,
        )
        .await
        .unwrap();
        let bad = WriteHeader { vol_id, fh: fh + 9999, offset: 0, write_flags: 0 }.encode();
        write_frame(
            &mut wr,
            &FrameHeader::request(Opcode::Write, 3000, bad.len() as u32, 0),
            &bad,
        )
        .await
        .unwrap();
        for i in 0..96u64 {
            let rq = ReadReq { vol_id, fh, offset: i * 4096, size: 4096 }.encode();
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Read, 4000 + i, rq.len() as u32, 0),
                &rq,
            )
            .await
            .unwrap();
        }

        let (got, order) = tokio::time::timeout(Duration::from_secs(20), collector)
            .await
            .expect("pipelined responses timed out")
            .unwrap();
        assert_eq!(order.len(), 194);
        for i in 0..96u64 {
            let (h, b) = &got[&(1000 + i)];
            assert!(!h.is_error(), "write {i} failed: {}", h.status_or_aux);
            assert_eq!(WriteResp::decode(b).unwrap().written, 4096);
        }
        let (h, _) = &got[&2000];
        assert!(!h.is_error());
        let (h, b) = &got[&3000];
        assert!(h.is_error());
        assert!(b.is_empty());
        assert_eq!(h.opcode, Opcode::Write);
        assert_ne!(h.status_or_aux, 0);
        for i in 0..96u64 {
            let (h, b) = &got[&(4000 + i)];
            assert!(!h.is_error());
            assert_eq!(h.opcode, Opcode::Read);
            // Reads were issued after writes on the same channel but may overtake them in
            // execution; only already-written blocks are guaranteed. Whatever is returned must be
            // either the full block or zero/short (sparse) data, never garbage.
            assert!(b.is_empty() || *b == block(i) || b.iter().all(|&x| x == 0));
        }
        // After everything completed the file must contain every block in order.
        let on_disk = std::fs::read(root.join("big.bin")).unwrap();
        assert_eq!(on_disk.len(), 96 * 4096);
        for i in 0..96u64 {
            assert_eq!(&on_disk[(i as usize) * 4096..(i as usize + 1) * 4096], &block(i)[..]);
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pipelined_channel_rejects_oversized_header_and_survives_other_connections() {
        let (mut client, _vol, root, srv) = pipelined_test_agent("huge", ChannelRole::Read).await;
        let mut raw = FrameHeader::request(Opcode::Read, 9, 0, 0).to_bytes();
        raw[16..20].copy_from_slice(&(MAX_PAYLOAD_LEN + 1).to_le_bytes());
        use tokio::io::AsyncWriteExt as _;
        client.write_all(&raw).await.unwrap();
        // The agent must drop this connection (EOF) rather than allocate or hang.
        let r = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client))
            .await
            .expect("agent did not close the connection");
        assert!(r.is_err());
        // The listener keeps serving.
        let (mut c2, _, _, _) = {
            let addr = client.peer_addr().unwrap();
            let mut c = TcpStream::connect(addr).await.unwrap();
            let auth = AuthRequest::new([0x99u8; 32], ChannelRole::Meta).encode();
            write_frame(
                &mut c,
                &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
                &auth,
            )
            .await
            .unwrap();
            let (ar, _) = read_frame(&mut c).await.unwrap();
            assert!(!ar.is_error());
            (c, 0u32, (), ())
        };
        write_frame(&mut c2, &FrameHeader::request(Opcode::Lookup, 5, 0, 0), &[])
            .await
            .unwrap();
        let (h, _) = read_frame(&mut c2).await.unwrap();
        assert_eq!(h.status_or_aux, os_errno_to_linux(libc::EINVAL));
        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pipelined_channel_runs_control_ops_after_quiescing() {
        let (mut client, _vol, root, srv) = pipelined_test_agent("ctl", ChannelRole::Meta).await;
        write_frame(&mut client, &FrameHeader::request(Opcode::Ping, 5, 0, 0), &[])
            .await
            .unwrap();
        let (h, body) = read_frame(&mut client).await.unwrap();
        assert!(!h.is_error());
        let pr: PingResponse = decode_json(&body).unwrap();
        assert_eq!(pr.agent_version, env!("CARGO_PKG_VERSION"));
        write_frame(&mut client, &FrameHeader::request(Opcode::SyncAll, 6, 0, 0), &[])
            .await
            .unwrap();
        let (h, _) = read_frame(&mut client).await.unwrap();
        assert!(!h.is_error());
        assert_eq!(h.opcode, Opcode::SyncAll);
        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_vsock_server_accepts_and_pipelines_over_async_fd() {
        use anymacfs_proto::fs::{OpenResp, WriteResp, PROTO_O_CREAT, PROTO_O_RDWR};

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("server_vsock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let token = Zeroizing::new([0xA7u8; 32]);
        let state = Arc::new(AgentState::new(token, "en0".to_string()));
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk9".into(),
            container_dev: None,
            dev_id: "disk9s1".into(),
            name: "VsockVol".into(),
            uuid: "uuid-v".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        // Pass a raw listening stream OwnedFd to run_vsock_server to exercise the exact
        // AsyncFd<OwnedFd> accept + AsyncVsockStream (read/writev) + pipelined worker path.
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        let listener_fd: OwnedFd = std_listener.into();
        let srv = tokio::spawn(run_vsock_server(listener_fd, Arc::clone(&state)));

        let mut client = TcpStream::connect(addr).await.unwrap();
        let auth = AuthRequest::new([0xA7u8; 32], ChannelRole::Write).encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
            &auth,
        )
        .await
        .unwrap();
        let (ar, _) = read_frame(&mut client).await.unwrap();
        assert!(!ar.is_error());

        let open_req = OpenReq {
            vol_id,
            rel_path: "vsock.bin".into(),
            flags: PROTO_O_RDWR | PROTO_O_CREAT,
            mode: 0o644,
        }
        .encode()
        .unwrap();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Open, 2, open_req.len() as u32, 0),
            &open_req,
        )
        .await
        .unwrap();
        let (oh, ob) = read_frame(&mut client).await.unwrap();
        assert!(!oh.is_error());
        let fh = OpenResp::decode(&ob).unwrap().fh;

        // Pipeline 32 x 16 KiB writes + fsync, then verify read back.
        let (mut rd, mut wr) = client.into_split();
        let collector = tokio::spawn(async move {
            let mut got = HashMap::new();
            while got.len() < 33 {
                let (h, b) = read_frame(&mut rd).await.unwrap();
                got.insert(h.request_id, (h, b.to_vec()));
            }
            (got, rd)
        });

        for i in 0..32u64 {
            let wh = WriteHeader {
                vol_id,
                fh,
                offset: i * 16384,
                write_flags: 0,
            }
            .encode();
            let mut payload = Vec::with_capacity(wh.len() + 16384);
            payload.extend_from_slice(&wh);
            payload.resize(wh.len() + 16384, (i as u8).wrapping_add(1));
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Write, 100 + i, payload.len() as u32, 0),
                &payload,
            )
            .await
            .unwrap();
        }
        let fs_req = FsyncReq {
            vol_id,
            fh,
            datasync: false,
        }
        .encode();
        write_frame(
            &mut wr,
            &FrameHeader::request(Opcode::Fsync, 200, fs_req.len() as u32, 0),
            &fs_req,
        )
        .await
        .unwrap();

        let (got, mut rd) = tokio::time::timeout(Duration::from_secs(10), collector)
            .await
            .expect("vsock pipelined replies timed out")
            .unwrap();
        for i in 0..32u64 {
            let (h, b) = &got[&(100 + i)];
            assert!(!h.is_error());
            assert_eq!(WriteResp::decode(b).unwrap().written, 16384);
        }
        assert!(!got[&200].0.is_error());

        // Exercise exact 64 KiB frame boundary sizes (65512 + 24 = 65536, 65513 + 24 = 65537)
        // plus full 512 KiB read over the blocking 64 KiB-chunked vsock writer.
        for (req_id, sz) in [(298u64, 65512u32), (299u64, 65513u32), (300u64, 32 * 16384)] {
            let rq = ReadReq {
                vol_id,
                fh,
                offset: 0,
                size: sz,
            }
            .encode();
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Read, req_id, rq.len() as u32, 0),
                &rq,
            )
            .await
            .unwrap();
            let (rh, rb) = read_frame(&mut rd).await.unwrap();
            assert!(!rh.is_error());
            assert_eq!(rh.request_id, req_id);
            assert_eq!(rb.len(), sz as usize);
            for (idx, &byte) in rb.iter().enumerate() {
                let expected = ((idx / 16384) as u8).wrapping_add(1);
                assert_eq!(byte, expected, "mismatch at offset {idx} for size {sz}");
            }
        }

        // Pipeline 16 x 512 KiB = 8 MiB concurrent G->H reads on the same vsock connection.
        let reader = tokio::spawn(async move {
            let mut got = HashMap::new();
            while got.len() < 16 {
                let (h, b) = read_frame(&mut rd).await.unwrap();
                got.insert(h.request_id, (h, b.len()));
            }
            got
        });
        for i in 0..16u64 {
            let rq = ReadReq {
                vol_id,
                fh,
                offset: 0,
                size: 32 * 16384,
            }
            .encode();
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Read, 400 + i, rq.len() as u32, 0),
                &rq,
            )
            .await
            .unwrap();
        }
        let got_reads = tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .expect("8 MiB pipelined vsock reads timed out")
            .unwrap();
        for i in 0..16u64 {
            let (h, len) = &got_reads[&(400 + i)];
            assert!(!h.is_error());
            assert_eq!(*len, 32 * 16384);
        }

        drop(wr);
        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn blocking_vsock_writer_caps_non_aligned_frames_to_64k() {
        assert_eq!(MAX_VSOCK_WRITE_CHUNK, 65536);
        let mut fds = [-1i32; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        let wr_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let rd_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // Non-64K-aligned frame sizes that deadlock AppleVirtIOSocket if sent >64K in one writev:
        // 24 + 65536 = 65560, 24 + 262144 = 262168.
        let hdr1 = FrameHeader::response(Opcode::Read, 1, 65536, 0).to_bytes();
        let body1 = vec![0xA5u8; 65536];
        let hdr2 = FrameHeader::response(Opcode::Read, 2, 262144, 0).to_bytes();
        let body2 = vec![0x5Au8; 262144];
        let expected_len = hdr1.len() + body1.len() + hdr2.len() + body2.len();

        let reader = std::thread::spawn(move || {
            let mut out = Vec::with_capacity(expected_len);
            let mut buf = [0u8; 16384];
            loop {
                let n = unsafe { libc::read(rd_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                assert!(n >= 0);
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n as usize]);
            }
            out
        });

        let mut slices: [&[u8]; 4] = [&hdr1, &body1, &hdr2, &body2];
        write_all_vectored_blocking(wr_fd.as_raw_fd(), &mut slices, MAX_VSOCK_WRITE_CHUNK).unwrap();
        drop(wr_fd);

        let got = reader.join().unwrap();
        assert_eq!(got.len(), expected_len);
        assert_eq!(&got[..24], &hdr1);
        assert_eq!(&got[24..24 + 65536], &body1[..]);
        assert_eq!(&got[24 + 65536..48 + 65536], &hdr2);
        assert_eq!(&got[48 + 65536..], &body2[..]);
    }

    #[test]
    fn copy_file_range_lane_barrier_and_opendir_initial_exec_data_op() {
        let cfr = CopyFileRangeReq {
            src_vol_id: 1,
            src_fh: 10,
            src_off: 0,
            dst_vol_id: 1,
            dst_fh: 22,
            dst_off: 0,
            len: 4096,
            flags: 0,
            src_rel_path: "a".into(),
            dst_rel_path: "b".into(),
        };
        let encoded = cfr.encode().unwrap();
        assert_eq!(lane_of(Opcode::CopyFileRange, &encoded), Some(((1, 22), true)));

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("srv_opendir_init_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("d/one.txt"), b"1").unwrap();
        std::fs::write(root.join("d/two.txt"), b"22").unwrap();

        let state = AgentState::new(Zeroizing::new([0u8; 32]), "en0".into());
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk99".into(),
            container_dev: None,
            dev_id: "disk99s1".into(),
            name: "SrvTest".into(),
            uuid: "u".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        let req_bytes = PathTarget::new(vol_id, "d").encode().unwrap();
        let body = exec_data_op(&state, Opcode::Opendir, &req_bytes).unwrap();
        let (dh, initial) = OpendirResp::decode_ext(body.as_slice()).unwrap();
        let batch = initial.expect("Opendir must piggyback initial ReaddirPlusResp");
        assert!(batch.eof);
        assert_eq!(batch.entries.len(), 2);

        let rel_bytes = ReleasedirReq { vol_id, dh }.encode();
        exec_data_op(&state, Opcode::Releasedir, &rel_bytes).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn prepare_snapshot_control_rpc_roundtrip() {
        let token = Zeroizing::new([0x42u8; 32]);
        let state = Arc::new(AgentState::new(token.clone(), "en0".into()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            let _ = run_server(listener, srv_state).await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let auth_payload = AuthRequest {
            token: *token,
            role: ChannelRole::Ctrl,
        }
        .encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Auth, 1, auth_payload.len() as u32, 0),
            &auth_payload,
        )
        .await
        .unwrap();
        let (ah, _) = read_frame(&mut client).await.unwrap();
        assert!(!ah.is_error());

        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::PrepareSnapshot, 2, 0, 0),
            &[],
        )
        .await
        .unwrap();
        let (ph, pb) = read_frame(&mut client).await.unwrap();
        assert!(!ph.is_error());
        assert_eq!(ph.opcode, Opcode::PrepareSnapshot);
        let resp: anymacfs_proto::control::PrepareSnapshotResponse = decode_json(&pb).unwrap();
        assert!(resp.synced);

        drop(client);
        srv.abort();
    }

    #[test]
    fn write_close_lane_barrier_and_batch_release_exec_data_op() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("srv_wc_br_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = AgentState::new(Zeroizing::new([0u8; 32]), "en0".into());
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk99".into(),
            container_dev: None,
            dev_id: "disk99s1".into(),
            name: "SrvTest".into(),
            uuid: "u".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        // Open file for WriteClose
        let open_req = OpenReq {
            vol_id,
            flags: anymacfs_proto::fs::PROTO_O_WRONLY
                | anymacfs_proto::fs::PROTO_O_CREAT
                | anymacfs_proto::fs::PROTO_O_TRUNC,
            mode: 0o644,
            rel_path: "wc.txt".into(),
        };
        let open_body = exec_data_op(&state, Opcode::Open, &open_req.encode().unwrap()).unwrap();
        let open_resp = anymacfs_proto::fs::OpenResp::decode(open_body.as_slice()).unwrap();

        let mut wc_payload = Vec::new();
        WriteCloseHeader {
            vol_id,
            fh: open_resp.fh,
            offset: 0,
            flags: anymacfs_proto::WRITE_CLOSE_HAS_DATA | anymacfs_proto::WRITE_CLOSE_DATASYNC,
            mtime_sec: 0,
            mtime_nsec: 0,
        }
        .encode_into(&mut wc_payload);
        wc_payload.extend_from_slice(b"hello-r4");

        // Verify WriteClose is registered as a per-handle barrier in lane_of
        assert_eq!(
            lane_of(Opcode::WriteClose, &wc_payload),
            Some(((vol_id, open_resp.fh), true))
        );

        let wc_body = exec_data_op(&state, Opcode::WriteClose, &wc_payload).unwrap();
        let wc_resp = anymacfs_proto::WriteCloseResp::decode(wc_body.as_slice()).unwrap();
        assert_eq!(wc_resp.written, 8);
        assert_eq!(std::fs::read(root.join("wc.txt")).unwrap(), b"hello-r4");
        assert_eq!(state.fs.pool.active_fds.len(), 0);

        // Open 2 handles and close via BatchRelease
        let mut handles = Vec::new();
        for _ in 0..2 {
            let b = exec_data_op(
                &state,
                Opcode::Open,
                &OpenReq {
                    vol_id,
                    flags: anymacfs_proto::fs::PROTO_O_RDONLY,
                    mode: 0,
                    rel_path: "wc.txt".into(),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            let r = anymacfs_proto::fs::OpenResp::decode(b.as_slice()).unwrap();
            handles.push(anymacfs_proto::fs::HandleTarget::new(vol_id, r.fh));
        }
        let br_payload = BatchReleaseReq { handles }.encode().unwrap();
        let br_body = exec_data_op(&state, Opcode::BatchRelease, &br_payload).unwrap();
        let br_resp = anymacfs_proto::BatchReleaseResp::decode(br_body.as_slice()).unwrap();
        assert_eq!(br_resp.closed, 2);
        assert_eq!(br_resp.first_errno, 0);
        assert_eq!(state.fs.pool.active_fds.len(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vsock_buf_reader_handles_small_pipelined_and_large_frames() {
        let mut fds = [-1i32; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        let rd_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let small1 = b"first-small-frame".to_vec();
        let small2 = b"second-pipelined-frame".to_vec();
        let large: Vec<u8> = (0..(96 * 1024)).map(|i| (i & 0xff) as u8).collect();

        let h1 = FrameHeader::request(Opcode::Ping, 1, small1.len() as u32, 0).to_bytes();
        let h2 = FrameHeader::request(Opcode::Ping, 2, small2.len() as u32, 0).to_bytes();
        let h3 = FrameHeader::request(Opcode::Write, 3, large.len() as u32, 0).to_bytes();

        let writer = std::thread::spawn(move || {
            let mut combined = Vec::new();
            combined.extend_from_slice(&h1);
            combined.extend_from_slice(&small1);
            combined.extend_from_slice(&h2);
            combined.extend_from_slice(&small2);
            combined.extend_from_slice(&h3);
            combined.extend_from_slice(&large);

            let mut off = 0;
            while off < combined.len() {
                let n = unsafe {
                    libc::write(
                        wr_fd.as_raw_fd(),
                        combined[off..].as_ptr().cast(),
                        combined.len() - off,
                    )
                };
                assert!(n > 0);
                off += n as usize;
            }
            drop(wr_fd);
        });

        let mut reader = VsockBufReader::new(rd_fd.as_raw_fd());
        let mut hb = [0u8; HEADER_LEN];
        let mut payload = Vec::new();

        // Frame 1: small frame, with frame 2 already buffered behind it
        assert!(reader.read_header(&mut hb).unwrap());
        let d1 = FrameHeader::decode(&hb).unwrap();
        assert_eq!(d1.request_id, 1);
        reader.read_payload(&mut payload, d1.payload_len as usize).unwrap();
        assert_eq!(payload, b"first-small-frame");
        assert!(
            reader.buffered_remaining() > 0,
            "pipelined frame 2 should already be prefetched in 64 KiB buffer"
        );

        // Frame 2: small frame served from buffer
        assert!(reader.read_header(&mut hb).unwrap());
        let d2 = FrameHeader::decode(&hb).unwrap();
        assert_eq!(d2.request_id, 2);
        reader.read_payload(&mut payload, d2.payload_len as usize).unwrap();
        assert_eq!(payload, b"second-pipelined-frame");

        // Frame 3: large > 64 KiB frame (buffered prefix + direct read remainder)
        assert!(reader.read_header(&mut hb).unwrap());
        let d3 = FrameHeader::decode(&hb).unwrap();
        assert_eq!(d3.request_id, 3);
        assert_eq!(d3.payload_len as usize, 96 * 1024);
        reader.read_payload(&mut payload, d3.payload_len as usize).unwrap();
        assert_eq!(payload.len(), 96 * 1024);
        assert!(payload.iter().enumerate().all(|(i, &b)| b == (i & 0xff) as u8));

        // Clean EOF at frame boundary
        assert!(!reader.read_header(&mut hb).unwrap());
        writer.join().unwrap();
    }

    #[test]
    fn batch_write_close_lane_barrier_and_batch_opendir_exec_data_op() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("srv_bwc_bod_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("d1")).unwrap();
        std::fs::create_dir_all(root.join("d2")).unwrap();
        std::fs::write(root.join("d1/x.txt"), b"x").unwrap();
        std::fs::write(root.join("d2/y.txt"), b"yy").unwrap();

        let state = AgentState::new(Zeroizing::new([0u8; 32]), "en0".into());
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk99".into(),
            container_dev: None,
            dev_id: "disk99s1".into(),
            name: "SrvTest".into(),
            uuid: "u".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        // Open two files and verify BatchWriteClose enters barrier tickets on both handles
        // (and deduplicates repeated handles without self-deadlocking).
        let open_w = |name: &str| {
            let b = exec_data_op(
                &state,
                Opcode::Open,
                &OpenReq {
                    vol_id,
                    flags: anymacfs_proto::fs::PROTO_O_WRONLY
                        | anymacfs_proto::fs::PROTO_O_CREAT
                        | anymacfs_proto::fs::PROTO_O_TRUNC,
                    mode: 0o644,
                    rel_path: name.into(),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
            anymacfs_proto::fs::OpenResp::decode(b.as_slice()).unwrap().fh
        };
        let fh1 = open_w("f1.txt");
        let fh2 = open_w("f2.txt");

        let bwc_req = BatchWriteCloseReq {
            items: vec![
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: fh1,
                        offset: 0,
                        flags: anymacfs_proto::WRITE_CLOSE_HAS_DATA,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: b"one".to_vec(),
                },
                anymacfs_proto::BatchWriteCloseItem {
                    header: WriteCloseHeader {
                        vol_id,
                        fh: fh2,
                        offset: 0,
                        flags: anymacfs_proto::WRITE_CLOSE_HAS_DATA,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    },
                    data: b"two".to_vec(),
                },
            ],
        };
        let bwc_payload = bwc_req.encode().unwrap();

        let lanes = Lanes::default();
        let w_ticket = lanes.enter((vol_id, fh2), false);
        assert!(w_ticket.ready);
        let bwc_tickets = lanes.enter_for_op(Opcode::BatchWriteClose, &bwc_payload);
        assert!(
            !bwc_tickets.is_ready(),
            "BatchWriteClose must wait behind in-flight write on fh2"
        );
        lanes.leave(&w_ticket);
        bwc_tickets.leave(&lanes);

        let bwc_body = exec_data_op(&state, Opcode::BatchWriteClose, &bwc_payload).unwrap();
        let bwc_resp = anymacfs_proto::BatchWriteCloseResp::decode(bwc_body.as_slice()).unwrap();
        assert_eq!(bwc_resp.closed, 2);
        assert_eq!(bwc_resp.first_errno, 0);
        assert_eq!(std::fs::read(root.join("f1.txt")).unwrap(), b"one");
        assert_eq!(std::fs::read(root.join("f2.txt")).unwrap(), b"two");
        assert_eq!(state.fs.pool.active_fds.len(), 0);

        // Execute BatchOpendir via exec_data_op with partial ENOENT.
        let bod_req = BatchOpendirReq {
            vol_id,
            max_entry_bytes_per_dir: 64 * 1024,
            rel_paths: vec!["d1".into(), "missing".into(), "d2".into()],
        };
        let bod_body = exec_data_op(&state, Opcode::BatchOpendir, &bod_req.encode().unwrap()).unwrap();
        let bod_resp = anymacfs_proto::BatchOpendirResp::decode(bod_body.as_slice()).unwrap();
        assert_eq!(bod_resp.dirs.len(), 3);
        assert_eq!(bod_resp.dirs[0].errno, 0);
        assert!(bod_resp.dirs[0].listing.eof);
        assert_ne!(bod_resp.dirs[0].dh & anymacfs_proto::STATELESS_EOF_DH_FLAG, 0);
        assert_eq!(bod_resp.dirs[1].errno, os_errno_to_linux(libc::ENOENT));
        assert_eq!(bod_resp.dirs[1].dh, 0);
        assert_eq!(bod_resp.dirs[2].errno, 0);
        assert!(bod_resp.dirs[2].listing.eof);
        assert_ne!(bod_resp.dirs[2].dh & anymacfs_proto::STATELESS_EOF_DH_FLAG, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn vsock_qd1_direct_reply_and_pipelined_ordering() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("srv_vsock_qd1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.txt"), b"alpha").unwrap();

        let state = Arc::new(AgentState::new(Zeroizing::new([0u8; 32]), "en0".into()));
        let vol_id = state.mounts.allocate_vol_id();
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk99".into(),
            container_dev: None,
            dev_id: "disk99s1".into(),
            name: "VsockQd1Test".into(),
            uuid: "u".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        let mut fds = [-1i32; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        let srv_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let cli_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let srv_state = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            let _ = handle_vsock_data_connection(
                srv_fd,
                ChannelRole::Meta,
                "vsock-test".into(),
                srv_state,
            )
            .await;
        });

        let cli_stream = AsyncVsockStream::from_fd(cli_fd).unwrap();
        let (mut rd, mut wr) = cli_stream.into_split();

        // Phase 1: 32 sequential QD=1 Lookup requests (exercises direct inline write on amfs-vsock-rd).
        let lookup_payload = LookupReq {
            vol_id,
            rel_path: "sub/a.txt".into(),
        }
        .encode()
        .unwrap();
        for i in 1..=32u64 {
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Lookup, i, lookup_payload.len() as u32, 0),
                &lookup_payload,
            )
            .await
            .unwrap();
            let (rh, rb) = read_frame(&mut rd).await.unwrap();
            assert!(!rh.is_error());
            assert_eq!(rh.request_id, i);
            let attr = anymacfs_proto::fs::StatAttr::decode(&rb).unwrap();
            assert_eq!(attr.size, 5);
        }

        // Phase 2: Pipelined burst of 24 concurrent Lookup requests (exercises WorkerPool + amfs-vsock-wr).
        let collector = tokio::spawn(async move {
            let mut got = HashMap::new();
            while got.len() < 24 {
                let (h, b) = read_frame(&mut rd).await.unwrap();
                got.insert(h.request_id, (h, b));
            }
            (got, rd)
        });
        for i in 100..124u64 {
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Lookup, i, lookup_payload.len() as u32, 0),
                &lookup_payload,
            )
            .await
            .unwrap();
        }
        let (got, mut rd) = tokio::time::timeout(Duration::from_secs(10), collector)
            .await
            .expect("pipelined burst timed out")
            .unwrap();
        for i in 100..124u64 {
            let (h, b) = &got[&i];
            assert!(!h.is_error());
            assert_eq!(anymacfs_proto::fs::StatAttr::decode(b).unwrap().size, 5);
        }

        // Phase 3: Return to QD=1 sequential requests after pipelined burst to verify wr_lock/queued_replies return to 0 cleanly.
        for i in 200..216u64 {
            write_frame(
                &mut wr,
                &FrameHeader::request(Opcode::Lookup, i, lookup_payload.len() as u32, 0),
                &lookup_payload,
            )
            .await
            .unwrap();
            let (rh, rb) = read_frame(&mut rd).await.unwrap();
            assert!(!rh.is_error());
            assert_eq!(rh.request_id, i);
            assert_eq!(anymacfs_proto::fs::StatAttr::decode(&rb).unwrap().size, 5);
        }

        drop(wr);
        let _ = tokio::time::timeout(Duration::from_secs(5), srv).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exec_data_op_batch_create_write_close_and_batch_unlink() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("srv_batch_cwc_unlink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let state = AgentState::new(Zeroizing::new([0x55; 32]), "en0".into());
        let vol_id = 1u32;
        state.mounts.register(crate::diskutil::ActiveMount {
            vol_id,
            disk_id: "disk9".into(),
            container_dev: None,
            dev_id: "disk9s1".into(),
            name: "BatchVol".into(),
            uuid: "uuid-batch".into(),
            fs_type: "apfs".into(),
            role: "None".into(),
            mount_path: root.clone(),
            read_only: false,
            disk_ejectable: false,
        });
        state.fs.sync_volumes(&state.mounts);

        let cwc_req = BatchCreateWriteCloseReq {
            vol_id,
            items: (0..4)
                .map(|i| anymacfs_proto::BatchCreateWriteCloseItem {
                    rel_path: format!("f{i}.txt"),
                    mode: 0o644,
                    flags: anymacfs_proto::fs::PROTO_O_WRONLY
                        | anymacfs_proto::fs::PROTO_O_CREAT
                        | anymacfs_proto::fs::PROTO_O_TRUNC,
                    write_close_flags: anymacfs_proto::WRITE_CLOSE_HAS_DATA,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    data: format!("payload-{i}").into_bytes(),
                })
                .collect(),
        };
        let cwc_body =
            exec_data_op(&state, Opcode::BatchCreateWriteClose, &cwc_req.encode().unwrap())
                .unwrap();
        let cwc_resp =
            anymacfs_proto::BatchCreateWriteCloseResp::decode(cwc_body.as_slice()).unwrap();
        assert_eq!(cwc_resp.results.len(), 4);
        for (i, r) in cwc_resp.results.iter().enumerate() {
            assert_eq!(r.errno, 0);
            assert_eq!(r.attr.unwrap().size, format!("payload-{i}").len() as u64);
        }

        let unlink_req = BatchUnlinkReq {
            vol_id,
            rel_paths: vec![
                "f0.txt".into(),
                "f1.txt".into(),
                "nope.txt".into(),
                "f2.txt".into(),
                "f3.txt".into(),
            ],
        };
        let unlink_body =
            exec_data_op(&state, Opcode::BatchUnlink, &unlink_req.encode().unwrap()).unwrap();
        let unlink_resp =
            anymacfs_proto::BatchUnlinkResp::decode(unlink_body.as_slice()).unwrap();
        assert_eq!(unlink_resp.unlinked, 4);
        assert_eq!(unlink_resp.first_errno, os_errno_to_linux(libc::ENOENT));
        for i in 0..4 {
            assert!(!root.join(format!("f{i}.txt")).exists());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn auth_rejects_wrong_first_opcode_malformed_payload_bad_token_and_reauth() {
        let token = Zeroizing::new([0x77u8; 32]);
        let state = Arc::new(AgentState::new(token.clone(), "en0".into()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            let _ = run_server(listener, srv_state).await;
        });

        let eacces = darwin_to_linux_errno(darwin_errno::EACCES);
        let einval = darwin_to_linux_errno(darwin_errno::EINVAL);

        // 1. Wrong first opcode (Ping before Auth) -> EACCES + close.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Ping, 1, 0, 0),
                &[],
            )
            .await
            .unwrap();
            let (rh, _) = read_frame(&mut client).await.unwrap();
            assert!(rh.is_error());
            assert_eq!(rh.opcode, Opcode::Ping);
            assert_eq!(rh.status_or_aux, eacces);
            assert!(read_frame(&mut client).await.is_err());
        }

        // 2. Malformed OP_AUTH payload (truncated) -> EINVAL + close.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let bad_payload = [0xAAu8; 10];
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 2, bad_payload.len() as u32, 0),
                &bad_payload,
            )
            .await
            .unwrap();
            let (rh, _) = read_frame(&mut client).await.unwrap();
            assert!(rh.is_error());
            assert_eq!(rh.opcode, Opcode::Auth);
            assert_eq!(rh.status_or_aux, einval);
            assert!(read_frame(&mut client).await.is_err());
        }

        // 3. Bad token -> EACCES + close.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let bad_auth = AuthRequest::new([0x11u8; 32], ChannelRole::Ctrl).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 3, bad_auth.len() as u32, 0),
                &bad_auth,
            )
            .await
            .unwrap();
            let (rh, _) = read_frame(&mut client).await.unwrap();
            assert!(rh.is_error());
            assert_eq!(rh.opcode, Opcode::Auth);
            assert_eq!(rh.status_or_aux, eacces);
            assert!(read_frame(&mut client).await.is_err());
        }

        // 4. Re-auth attempt after already authenticated -> EINVAL, connection stays usable.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let good_auth = AuthRequest::new(*token, ChannelRole::Ctrl).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 4, good_auth.len() as u32, 0),
                &good_auth,
            )
            .await
            .unwrap();
            let (ah, ab) = read_frame(&mut client).await.unwrap();
            assert!(!ah.is_error());
            let resp: AuthResponse = decode_json(&ab).unwrap();
            assert!(resp.accepted);
            assert_eq!(resp.role, ChannelRole::Ctrl);

            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 5, good_auth.len() as u32, 0),
                &good_auth,
            )
            .await
            .unwrap();
            let (reauth_hdr, _) = read_frame(&mut client).await.unwrap();
            assert!(reauth_hdr.is_error());
            assert_eq!(reauth_hdr.opcode, Opcode::Auth);
            assert_eq!(reauth_hdr.status_or_aux, einval);

            // Connection remains alive after rejected re-auth.
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Ping, 6, 0, 0),
                &[],
            )
            .await
            .unwrap();
            let (ph, _) = read_frame(&mut client).await.unwrap();
            assert!(!ph.is_error());
            assert_eq!(ph.opcode, Opcode::Ping);
        }

        srv.abort();
    }

    #[tokio::test]
    async fn op_shutdown_replies_ok_and_closes_connection_gracefully() {
        let token = Zeroizing::new([0x88u8; 32]);
        let state = Arc::new(AgentState::new(token.clone(), "en0".into()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            let _ = run_server(listener, srv_state).await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let auth = AuthRequest::new(*token, ChannelRole::Ctrl).encode();
        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
            &auth,
        )
        .await
        .unwrap();
        let (ah, _) = read_frame(&mut client).await.unwrap();
        assert!(!ah.is_error());

        write_frame(
            &mut client,
            &FrameHeader::request(Opcode::Shutdown, 42, 0, 0),
            &[],
        )
        .await
        .unwrap();
        let (sh, sb) = read_frame(&mut client).await.unwrap();
        assert!(!sh.is_error());
        assert_eq!(sh.opcode, Opcode::Shutdown);
        assert_eq!(sh.request_id, 42);
        assert!(sb.is_empty());

        // Server exits its serial RPC loop cleanly after OP_SHUTDOWN, closing the stream.
        let eof_res = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client))
            .await
            .expect("shutdown close timed out");
        assert!(
            matches!(
                eof_res,
                Err(anymacfs_proto::ProtoError::Io(ref e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof
            ),
            "expected clean UnexpectedEof after OP_SHUTDOWN, got {:?}",
            eof_res
        );

        srv.abort();
    }

    #[tokio::test]
    async fn shell_pty_rejected_outside_shell_role() {
        let token = Zeroizing::new([0x99u8; 32]);
        let state = Arc::new(AgentState::new(token.clone(), "en0".into()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            let _ = run_server(listener, srv_state).await;
        });

        let eacces = darwin_to_linux_errno(darwin_errno::EACCES);

        // Ctrl channel rejects ShellPty / ShellResize / ShellExit with EACCES.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let auth = AuthRequest::new(*token, ChannelRole::Ctrl).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
                &auth,
            )
            .await
            .unwrap();
            let (ah, _) = read_frame(&mut client).await.unwrap();
            assert!(!ah.is_error());

            for (idx, op) in [Opcode::ShellPty, Opcode::ShellResize, Opcode::ShellExit]
                .into_iter()
                .enumerate()
            {
                let req_id = 10 + idx as u64;
                write_frame(
                    &mut client,
                    &FrameHeader::request(op, req_id, 0, 0),
                    &[],
                )
                .await
                .unwrap();
                let (rh, _) = read_frame(&mut client).await.unwrap();
                assert!(rh.is_error(), "{op:?} must fail on Ctrl channel");
                assert_eq!(rh.opcode, op);
                assert_eq!(rh.request_id, req_id);
                assert_eq!(rh.status_or_aux, eacces);
            }

            // Channel remains healthy for legitimate control opcodes.
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Ping, 20, 0, 0),
                &[],
            )
            .await
            .unwrap();
            let (ph, _) = read_frame(&mut client).await.unwrap();
            assert!(!ph.is_error());
        }

        // Data channel (Meta) also rejects ShellPty with EACCES.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let auth = AuthRequest::new(*token, ChannelRole::Meta).encode();
            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::Auth, 1, auth.len() as u32, 0),
                &auth,
            )
            .await
            .unwrap();
            let (ah, _) = read_frame(&mut client).await.unwrap();
            assert!(!ah.is_error());

            write_frame(
                &mut client,
                &FrameHeader::request(Opcode::ShellPty, 30, 0, 0),
                &[],
            )
            .await
            .unwrap();
            let (rh, _) = read_frame(&mut client).await.unwrap();
            assert!(rh.is_error(), "ShellPty must fail on Meta data channel");
            assert_eq!(rh.opcode, Opcode::ShellPty);
            assert_eq!(rh.request_id, 30);
            assert_eq!(rh.status_or_aux, eacces);
        }

        srv.abort();
    }

    #[tokio::test]
    async fn lanes_batch_opposite_order_never_deadlocks() {
        let make_bwc = |handles: &[(u32, u64)]| {
            BatchWriteCloseReq {
                items: handles
                    .iter()
                    .map(|&(vol_id, fh)| anymacfs_proto::BatchWriteCloseItem {
                        header: WriteCloseHeader {
                            vol_id,
                            fh,
                            offset: 0,
                            flags: anymacfs_proto::WRITE_CLOSE_HAS_DATA,
                            mtime_sec: 0,
                            mtime_nsec: 0,
                        },
                        data: b"x".to_vec(),
                    })
                    .collect(),
            }
            .encode()
            .unwrap()
        };
        let make_brel = |handles: &[(u32, u64)]| {
            BatchReleaseReq {
                handles: handles
                    .iter()
                    .map(|&(vol_id, fh)| anymacfs_proto::fs::HandleTarget::new(vol_id, fh))
                    .collect(),
            }
            .encode()
            .unwrap()
        };

        let key_a = (1u32, 10u64);
        let key_b = (1u32, 20u64);
        let lanes = Arc::new(Lanes::default());

        // Verify sorting and deduplication on unsorted/duplicated input [B, A, B].
        let dedup_bwc = lanes.enter_for_op(
            Opcode::BatchWriteClose,
            &make_bwc(&[key_b, key_a, key_b]),
        );
        match &dedup_bwc {
            LaneTickets::Many(v) => {
                let keys: Vec<(u32, u64)> = v.iter().map(|t| t.key).collect();
                assert_eq!(keys, vec![key_a, key_b]);
            }
            _ => panic!("expected LaneTickets::Many for 2 distinct handles"),
        }
        dedup_bwc.leave(&lanes);

        let dedup_brel = lanes.enter_for_op(
            Opcode::BatchRelease,
            &make_brel(&[key_b, key_a, key_a]),
        );
        match &dedup_brel {
            LaneTickets::Many(v) => {
                let keys: Vec<(u32, u64)> = v.iter().map(|t| t.key).collect();
                assert_eq!(keys, vec![key_a, key_b]);
            }
            _ => panic!("expected LaneTickets::Many for 2 distinct handles"),
        }
        dedup_brel.leave(&lanes);

        // Concurrently submit opposite-order [A, B] and [B, A] batches for both opcodes.
        let cases = [
            (
                Opcode::BatchWriteClose,
                make_bwc(&[key_a, key_b]),
                make_bwc(&[key_b, key_a]),
            ),
            (
                Opcode::BatchRelease,
                make_brel(&[key_a, key_b]),
                make_brel(&[key_b, key_a]),
            ),
        ];

        tokio::time::timeout(Duration::from_secs(5), async {
            for (op, ab_payload, ba_payload) in cases {
                for _ in 0..64 {
                    let start = Arc::new(tokio::sync::Barrier::new(2));
                    let l1 = Arc::clone(&lanes);
                    let l2 = Arc::clone(&lanes);
                    let s1 = Arc::clone(&start);
                    let s2 = Arc::clone(&start);
                    let p1 = ab_payload.clone();
                    let p2 = ba_payload.clone();

                    let t1 = tokio::spawn(async move {
                        s1.wait().await;
                        let tickets = l1.enter_for_op(op, &p1);
                        for (lane, ticket, barrier) in tickets.waiters() {
                            lane.wait_ready(ticket, barrier).await;
                        }
                        tokio::task::yield_now().await;
                        tickets.leave(&l1);
                    });

                    let t2 = tokio::spawn(async move {
                        s2.wait().await;
                        let tickets = l2.enter_for_op(op, &p2);
                        for (lane, ticket, barrier) in tickets.waiters() {
                            lane.wait_ready(ticket, barrier).await;
                        }
                        tokio::task::yield_now().await;
                        tickets.leave(&l2);
                    });

                    t1.await.unwrap();
                    t2.await.unwrap();
                }
            }
        })
        .await
        .expect("concurrent opposite-order batch lane acquisition must not deadlock");
    }
}
