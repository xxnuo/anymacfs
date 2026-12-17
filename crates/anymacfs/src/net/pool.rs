use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant};

use anymacfs_proto::control::{
    decode_json, encode_json, AuthRequest, AuthResponse, ChannelRole, FsckCheckRequest,
    FsckCheckResponse, ListDisksResponse, MountVolumesRequest, MountVolumesResponse, PingResponse,
    UnlockVolumeRequest, UnlockVolumeResponse, UnmountAllRequest, UnmountAllResponse,
};
use anymacfs_proto::{
    discard_payload, read_frame, read_frame_into, read_payload_into, write_frame,
    write_frame_vectored, FrameHeader, Opcode, ProtoError, HEADER_LEN, MAX_PAYLOAD_LEN,
};
use bytes::Bytes;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex};
use tracing::{debug, trace, warn};
use zeroize::{Zeroize, Zeroizing};

pub const SOCKET_BUF_BYTES: i32 = 4 * 1024 * 1024; // 4 MiB
/// Each data channel is fully multiplexed (many in-flight requests per socket); several sockets
/// per role spread TCP/CPU work across cores on both ends.
pub const DEFAULT_META_CONNS: usize = 4;
pub const DEFAULT_READ_CONNS: usize = 4;
pub const DEFAULT_WRITE_CONNS: usize = 4;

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

/// One in-flight request waiting for its response frame.
struct Slot {
    tx: oneshot::Sender<SlotResult>,
    opcode: Opcode,
    /// Caller-provided buffer that the reader task fills with the response payload
    /// (no zero-fill, no extra allocation) and hands back through `tx`.
    buf: Vec<u8>,
}

/// Per-socket-generation multiplexer state shared between callers and the reader task.
struct MuxState {
    pending: StdMutex<HashMap<u64, Slot>>,
    dead: AtomicBool,
    /// Private dup of the socket used only to `shutdown(2)` it from any context.
    kill_fd: OwnedFd,
}

impl MuxState {
    fn kill(&self) {
        self.dead.store(true, Ordering::Release);
        unsafe {
            libc::shutdown(self.kill_fd.as_raw_fd(), libc::SHUT_RDWR);
        }
    }

    /// Marks the generation dead and fails every in-flight request.
    fn fail_all(&self, kind: std::io::ErrorKind, msg: &str) {
        let slots: Vec<Slot> = {
            let mut p = self.pending.lock().unwrap();
            self.dead.store(true, Ordering::Release);
            p.drain().map(|(_, s)| s).collect()
        };
        for slot in slots {
            let _ = slot
                .tx
                .send(Err(RpcError::Io(std::io::Error::new(kind, msg.to_string()))));
        }
    }

    /// Registers a slot unless the generation is already dead (atomic with `fail_all`).
    fn register(&self, id: u64, slot: Slot) -> Result<(), Slot> {
        let mut p = self.pending.lock().unwrap();
        if self.dead.load(Ordering::Acquire) {
            return Err(slot);
        }
        p.insert(id, slot);
        Ok(())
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

/// Drop guard of one multiplexed call: removes the pending slot on cancellation and kills the
/// socket if the request frame might have been only partially written.
struct CallGuard<'a> {
    st: &'a MuxState,
    id: u64,
    frame_sent: bool,
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        self.st.pending.lock().unwrap().remove(&self.id);
        if !self.frame_sent {
            self.st.kill();
        }
    }
}

async fn mux_reader_task(state: Arc<MuxState>, mut rd: OwnedReadHalf) {
    let (kind, msg) = loop {
        let mut hb = [0u8; HEADER_LEN];
        if let Err(e) = rd.read_exact(&mut hb).await {
            break (e.kind(), format!("agent connection read failed: {e}"));
        }
        let hdr = match FrameHeader::decode(&hb) {
            Ok(h) => h,
            Err(e) => break (std::io::ErrorKind::InvalidData, format!("bad frame header: {e}")),
        };
        let len = hdr.payload_len as usize;
        let slot = state.pending.lock().unwrap().remove(&hdr.request_id);
        match slot {
            Some(mut slot) => {
                if let Err(e) = read_payload_into(&mut rd, &mut slot.buf, len).await {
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
                if let Err(e) = discard_payload(&mut rd, len).await {
                    break (e.kind(), format!("agent connection read failed: {e}"));
                }
            }
        }
    };
    trace!(reason = %msg, "multiplexed reader task exiting");
    state.fail_all(kind, &msg);
}

fn dup_owned_fd(fd: RawFd) -> std::io::Result<OwnedFd> {
    let r = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(r) })
}

/// Creates an independent tokio read half on a dup of `fd`. It is never read from; it only keeps
/// the legacy `PooledConn::reader` field populated for multiplexed channels.
fn dup_read_half(fd: RawFd) -> std::io::Result<OwnedReadHalf> {
    let owned = dup_owned_fd(fd)?;
    let std_stream = std::net::TcpStream::from(owned);
    std_stream.set_nonblocking(true)?;
    let (rd, wr) = TcpStream::from_std(std_stream)?.into_split();
    wr.forget();
    Ok(rd)
}

/// Starts the background reader for a freshly authenticated socket. Returns the new state and
/// the dummy read half for the legacy field.
fn start_mux(rd: OwnedReadHalf) -> std::io::Result<(Arc<MuxState>, OwnedReadHalf)> {
    let fd = rd.as_ref().as_raw_fd();
    let compat = dup_read_half(fd)?;
    let state = Arc::new(MuxState {
        pending: StdMutex::new(HashMap::new()),
        dead: AtomicBool::new(false),
        kill_fd: dup_owned_fd(fd)?,
    });
    tokio::spawn(mux_reader_task(Arc::clone(&state), rd));
    Ok((state, compat))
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
    pub raw_fd: RawFd,
    /// Serializes request/response exchanges on non-multiplexed channels (`Ctrl`, `Shell`).
    pub rpc_lock: Mutex<()>,
    /// Real read half on non-multiplexed channels. On multiplexed channels the real half is owned
    /// by the background reader and this holds an unused dup (kept for source compatibility).
    pub reader: Mutex<OwnedReadHalf>,
    /// Write half; on multiplexed channels the lock is held for the duration of one request frame
    /// write, so frames never interleave.
    pub writer: Mutex<OwnedWriteHalf>,
    next_req_id: AtomicU64,
    addr: SocketAddr,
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
        addr: SocketAddr,
        token: [u8; 32],
        role: ChannelRole,
        connect_timeout: Duration,
    ) -> Result<Self, RpcError> {
        let stream = tokio::time::timeout(connect_timeout, connect_tcp(addr))
            .await
            .map_err(|_| {
                RpcError::Timeout(format!(
                    "TCP connect to {addr} ({role:?}) timed out after {connect_timeout:?}"
                ))
            })??;

        configure_tcp_socket(&stream);
        let raw_fd = stream.as_raw_fd();
        let (reader, writer) = stream.into_split();

        let mut conn = Self {
            role,
            raw_fd,
            rpc_lock: Mutex::new(()),
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            next_req_id: AtomicU64::new(1),
            addr,
            token: Zeroizing::new(token),
            poisoned: AtomicBool::new(false),
            mux: None,
        };

        conn.authenticate(token).await?;

        if mux_enabled_for(role) {
            let tmp = dup_read_half(raw_fd)?;
            let real_rd = std::mem::replace(conn.reader.get_mut(), tmp);
            let (state, compat) = start_mux(real_rd)?;
            *conn.reader.get_mut() = compat;
            conn.mux = Some(MuxCell {
                state: RwLock::new(state),
                inflight: AtomicUsize::new(0),
            });
        }
        Ok(conn)
    }

    pub fn is_poisoned(&self) -> bool {
        match &self.mux {
            Some(m) => m.state.read().unwrap().dead.load(Ordering::Acquire),
            None => self.poisoned.load(Ordering::Acquire),
        }
    }

    /// Whether this channel multiplexes many in-flight requests over one socket.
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

    /// Dials a fresh TCP connection and completes the `OP_AUTH` handshake on it.
    async fn dial_and_auth(&self) -> Result<(OwnedReadHalf, OwnedWriteHalf), RpcError> {
        let timeout = Duration::from_secs(5);
        let stream = tokio::time::timeout(timeout, connect_tcp(self.addr))
            .await
            .map_err(|_| {
                RpcError::Timeout(format!(
                    "TCP reconnect to {} ({:?}) timed out after {timeout:?}",
                    self.addr, self.role
                ))
            })??;

        configure_tcp_socket(&stream);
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
        debug!(role = ?self.role, addr = %self.addr, "reconnected poisoned/reset agent TCP channel");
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
        let (state, compat) = start_mux(new_rd)?;
        *w = new_wr;
        *self.reader.lock().await = compat;
        *mux.state.write().unwrap() = state;
        debug!(role = ?self.role, addr = %self.addr, "reconnected multiplexed agent TCP channel");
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

        let mut reconnects = 0u8;
        let (mut writer, st) = loop {
            let writer = self.writer.lock().await;
            let st = mux.state.read().unwrap().clone();
            if !st.dead.load(Ordering::Acquire) {
                match st.register(req_id, slot.take().unwrap()) {
                    Ok(()) => break (writer, st),
                    Err(s) => slot = Some(s),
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
            frame_sent: false,
        };
        let write_res = write_frame_vectored(&mut *writer, &req_hdr, payload_slices).await;
        drop(writer);
        match write_res {
            Ok(()) => guard.frame_sent = true,
            Err(e) => {
                // Partial frame may be on the wire: the socket is unusable.
                st.kill();
                return Err(e.into());
            }
        }

        match rx.await {
            Ok(Ok((hdr, buf))) => {
                *out_buf = buf;
                Ok(hdr)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(RpcError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "agent connection closed before response",
            ))),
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
}

/// Single choke point for agent TCP connects (network-namespace aware connect plugs in here).
async fn connect_tcp(addr: SocketAddr) -> std::io::Result<TcpStream> {
    TcpStream::connect(addr).await
}

fn configure_tcp_socket(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        warn!(error = %e, "failed to set TCP_NODELAY on agent socket");
    }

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

/// Multi-channel persistent TCP connection pool separating `Ctrl`, `Meta`, `Read`, and `Write`
/// traffic to prevent bulk I/O from head-of-line blocking metadata or control RPCs.
#[allow(dead_code)]
pub struct AgentPool {
    addr: SocketAddr,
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
            .field("addr", &self.addr)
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
        addr: SocketAddr,
        token: [u8; 32],
        connect_timeout: Duration,
    ) -> Result<Self, RpcError> {
        Self::connect_with_counts(
            addr,
            token,
            connect_timeout,
            conns_from_env("ANYMACFS_META_CONNS", DEFAULT_META_CONNS),
            conns_from_env("ANYMACFS_READ_CONNS", DEFAULT_READ_CONNS),
            conns_from_env("ANYMACFS_WRITE_CONNS", DEFAULT_WRITE_CONNS),
        )
        .await
    }

    pub async fn connect_with_counts(
        addr: SocketAddr,
        token: [u8; 32],
        connect_timeout: Duration,
        meta_count: usize,
        read_count: usize,
        write_count: usize,
    ) -> Result<Self, RpcError> {
        let ctrl = Arc::new(
            PooledConn::connect_and_auth(addr, token, ChannelRole::Ctrl, connect_timeout).await?,
        );
        Self::finish_pool(addr, token, ctrl, connect_timeout, meta_count, read_count, write_count)
            .await
    }

    /// Waits for `anymacfs-agent` to accept TCP connections, pass `OP_AUTH`, and pass `OP_PING`,
    /// retrying across transient connection resets (including SLIRP immediate-accept + guest-close
    /// while macOS Recovery is still booting).
    pub async fn wait_and_connect<F>(
        addr: SocketAddr,
        token: [u8; 32],
        ready_timeout: Duration,
        poll_interval: Duration,
        mut abort_check: F,
    ) -> Result<(Self, PingResponse), RpcError>
    where
        F: FnMut() -> Result<(), String>,
    {
        let start = Instant::now();
        let per_attempt_timeout = Duration::from_secs(3);
        let mut last_err: Option<String> = None;

        loop {
            if let Err(reason) = abort_check() {
                return Err(RpcError::Aborted(reason));
            }

            if start.elapsed() >= ready_timeout {
                return Err(RpcError::Timeout(format!(
                    "agent at {addr} not ready within {ready_timeout:?}{}",
                    last_err
                        .map(|e| format!(" (last error: {e})"))
                        .unwrap_or_default()
                )));
            }

            match PooledConn::connect_and_auth(addr, token, ChannelRole::Ctrl, per_attempt_timeout)
                .await
            {
                Ok(ctrl_conn) => {
                    let ctrl = Arc::new(ctrl_conn);
                    match call_ping_on(&ctrl).await {
                        Ok(ping_resp) => {
                            let pool = Self::finish_pool(
                                addr,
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
                    trace!(addr = %addr, error = %e, "waiting for anymacfs-agent TCP readiness");
                }
            }

            tokio::time::sleep(poll_interval).await;
        }
    }

    async fn finish_pool(
        addr: SocketAddr,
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
                PooledConn::connect_and_auth(addr, token, ChannelRole::Meta, connect_timeout)
                    .await?,
            ));
        }

        let mut read = Vec::with_capacity(read_count);
        for _ in 0..read_count.max(1) {
            read.push(Arc::new(
                PooledConn::connect_and_auth(addr, token, ChannelRole::Read, connect_timeout)
                    .await?,
            ));
        }

        let mut write = Vec::with_capacity(write_count);
        for _ in 0..write_count.max(1) {
            write.push(Arc::new(
                PooledConn::connect_and_auth(addr, token, ChannelRole::Write, connect_timeout)
                    .await?,
            ));
        }

        debug!(
            addr = %addr,
            meta = meta.len(),
            read = read.len(),
            write = write.len(),
            "established authenticated agent connection pool"
        );

        Ok(Self {
            addr,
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

    pub fn addr(&self) -> SocketAddr {
        self.addr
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

    pub fn write_conn(&self) -> &Arc<PooledConn> {
        pick_least_loaded(&self.write, &self.write_idx)
    }

    pub async fn open_shell_conn(&self, timeout: Duration) -> Result<PooledConn, RpcError> {
        PooledConn::connect_and_auth(self.addr, self.token, ChannelRole::Shell, timeout).await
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

    pub async fn fsck_check(
        &self,
        req: &FsckCheckRequest,
    ) -> Result<FsckCheckResponse, RpcError> {
        let body = encode_json(req)?;
        let (_, payload) = self.ctrl.call(Opcode::FsckCheck, 0, &body).await?;
        Ok(decode_json(&payload)?)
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
                                        libc::EACCES,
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
                                    libc::ENOSYS,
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
                                let rh = FrameHeader::error(Opcode::Auth, hdr.request_id, libc::EACCES);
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
                    let rh = FrameHeader::error(hdr.opcode, hdr.request_id, libc::ENOENT);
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
                assert_eq!(errno, libc::ENOENT);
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
}
