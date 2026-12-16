use std::net::SocketAddr;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anymacfs_proto::control::{
    decode_json, encode_json, AuthRequest, AuthResponse, ChannelRole, FsckCheckRequest,
    FsckCheckResponse, ListDisksResponse, MountVolumesRequest, MountVolumesResponse, PingResponse,
    UnlockVolumeRequest, UnlockVolumeResponse, UnmountAllRequest, UnmountAllResponse,
};
use anymacfs_proto::{read_frame, write_frame, FrameHeader, Opcode, ProtoError};
use bytes::Bytes;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tracing::{debug, trace, warn};
use zeroize::{Zeroize, Zeroizing};

pub const SOCKET_BUF_BYTES: i32 = 4 * 1024 * 1024; // 4 MiB
pub const DEFAULT_META_CONNS: usize = 2;
pub const DEFAULT_READ_CONNS: usize = 2;
pub const DEFAULT_WRITE_CONNS: usize = 2;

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

pub struct PooledConn {
    pub role: ChannelRole,
    pub raw_fd: RawFd,
    pub rpc_lock: Mutex<()>,
    pub reader: Mutex<OwnedReadHalf>,
    pub writer: Mutex<OwnedWriteHalf>,
    next_req_id: AtomicU64,
    addr: SocketAddr,
    token: Zeroizing<[u8; 32]>,
    poisoned: AtomicBool,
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
            .field("poisoned", &self.poisoned.load(Ordering::Relaxed))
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
        let stream = tokio::time::timeout(connect_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| {
                RpcError::Timeout(format!(
                    "TCP connect to {addr} ({role:?}) timed out after {connect_timeout:?}"
                ))
            })??;

        configure_tcp_socket(&stream);
        let raw_fd = stream.as_raw_fd();
        let (reader, writer) = stream.into_split();

        let conn = Self {
            role,
            raw_fd,
            rpc_lock: Mutex::new(()),
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            next_req_id: AtomicU64::new(1),
            addr,
            token: Zeroizing::new(token),
            poisoned: AtomicBool::new(false),
        };

        conn.authenticate(token).await?;
        Ok(conn)
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    pub async fn reconnect(&self) -> Result<(), RpcError> {
        let _rpc_guard = self.rpc_lock.lock().await;
        self.poisoned.store(true, Ordering::Release);
        self.reconnect_locked().await
    }

    async fn reconnect_locked(&self) -> Result<(), RpcError> {
        let timeout = Duration::from_secs(5);
        let stream = tokio::time::timeout(timeout, TcpStream::connect(self.addr))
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
        new_wr.flush().await?;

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

    /// Sends a single request frame and awaits its matching response frame under `rpc_lock`.
    ///
    /// Cancellation-safe: if an in-flight call is cancelled (e.g. via `tokio::time::timeout`),
    /// fails with an I/O error, or sees a mismatched header, the connection is marked poisoned
    /// and automatically re-established + re-authenticated on the next `call`.
    pub async fn call(
        &self,
        opcode: Opcode,
        aux: i32,
        payload: &[u8],
    ) -> Result<(FrameHeader, Bytes), RpcError> {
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
        let req_hdr = FrameHeader::request(opcode, req_id, payload.len() as u32, aux);

        {
            let mut writer = self.writer.lock().await;
            write_frame(&mut *writer, &req_hdr, payload).await?;
            writer.flush().await?;
        }

        let (resp_hdr, resp_payload) = {
            let mut reader = self.reader.lock().await;
            read_frame(&mut *reader).await?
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

        if resp_hdr.is_error() {
            let message = if !resp_payload.is_empty() {
                std::str::from_utf8(&resp_payload)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            return Err(RpcError::RemoteErrno {
                opcode,
                errno: resp_hdr.status_or_aux,
                message,
            });
        }

        Ok((resp_hdr, resp_payload))
    }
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
            DEFAULT_META_CONNS,
            DEFAULT_READ_CONNS,
            DEFAULT_WRITE_CONNS,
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
                                DEFAULT_META_CONNS,
                                DEFAULT_READ_CONNS,
                                DEFAULT_WRITE_CONNS,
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
        let idx = self.meta_idx.fetch_add(1, Ordering::Relaxed) % self.meta.len();
        &self.meta[idx]
    }

    pub fn read_conn(&self) -> &Arc<PooledConn> {
        let idx = self.read_idx.fetch_add(1, Ordering::Relaxed) % self.read.len();
        &self.read[idx]
    }

    pub fn write_conn(&self) -> &Arc<PooledConn> {
        let idx = self.write_idx.fetch_add(1, Ordering::Relaxed) % self.write.len();
        &self.write[idx]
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

async fn call_ping_on(conn: &PooledConn) -> Result<PingResponse, RpcError> {
    let (_, payload) = conn.call(Opcode::Ping, 0, &[]).await?;
    Ok(decode_json(&payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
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
}
