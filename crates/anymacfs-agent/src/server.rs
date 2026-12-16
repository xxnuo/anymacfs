use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::net::SocketAddr;
use std::os::unix::io::AsRawFd;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anymacfs_proto::control::{
    decode_json, encode_json, AuthRequest, AuthResponse, ChannelRole, FsckCheckRequest,
    MountVolumesRequest, PingResponse, UnmountAllRequest, UnlockVolumeRequest,
};
use anymacfs_proto::fs::{
    darwin_to_linux_errno, FallocateReq, FlushReq, FsyncReq, GetattrReq, GetxattrReq, LinkReq,
    ListxattrReq, LookupReq, MkdirReq, MknodReq, OpenReq, OpendirResp, PathTarget, ReadReq,
    ReaddirPlusReq, ReleaseReq, ReleasedirReq, RemovexattrReq, RenameReq, SetattrReq, SetxattrReq,
    StatfsReq, SymlinkReq, WriteHeader,
};
use anymacfs_proto::{read_frame_into, write_frame, FrameHeader, Opcode};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tracing::{debug, error, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::diskutil::{self, darwin_errno, DiskError, MountRegistry};
use crate::fd_pool::os_errno_to_linux;
use crate::fs_ops::FsState;

const SOCKET_BUF_BYTES: libc::c_int = 4 * 1024 * 1024; // 4 MiB

/// Shared runtime configuration & state passed to all connection handlers.
pub struct AgentState {
    pub token: Zeroizing<[u8; 32]>,
    pub iface: String,
    pub mounts: MountRegistry,
    pub fs: Arc<FsState>,
}

impl AgentState {
    pub fn new(token: Zeroizing<[u8; 32]>, iface: String) -> Self {
        Self {
            token,
            iface,
            mounts: MountRegistry::new(),
            fs: Arc::new(FsState::new()),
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
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, peer, st).await {
                        debug!("connection {} closed: {}", peer, e);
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

async fn send_error(
    stream: &mut TcpStream,
    opcode: Opcode,
    request_id: u64,
    darwin_err: i32,
) -> anyhow::Result<()> {
    let linux_err = darwin_to_linux_errno(darwin_err);
    send_linux_error(stream, opcode, request_id, linux_err).await
}

async fn send_linux_error(
    stream: &mut TcpStream,
    opcode: Opcode,
    request_id: u64,
    linux_err: i32,
) -> anyhow::Result<()> {
    let hdr = FrameHeader::error(opcode, request_id, linux_err);
    write_frame(stream, &hdr, &[]).await?;
    Ok(())
}

async fn send_data_ok(
    stream: &mut TcpStream,
    opcode: Opcode,
    request_id: u64,
    payload: &[u8],
) -> anyhow::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("data response payload exceeds u32::MAX"))?;
    let hdr = FrameHeader::response(opcode, request_id, len, 0);
    write_frame(stream, &hdr, payload).await?;
    Ok(())
}

async fn send_json_ok<T: serde::Serialize>(
    stream: &mut TcpStream,
    opcode: Opcode,
    request_id: u64,
    body: &T,
) -> anyhow::Result<()> {
    let payload = encode_json(body)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("response payload exceeds u32::MAX"))?;
    let hdr = FrameHeader::response(opcode, request_id, len, 0);
    write_frame(stream, &hdr, &payload).await?;
    Ok(())
}

async fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: Arc<AgentState>,
) -> anyhow::Result<()> {
    configure_socket(&stream);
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

    // 2. Main authenticated RPC loop.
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

        if hdr.opcode.is_control() {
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
    stream: &mut TcpStream,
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
                    write_frame(stream, &resp_hdr, &[]).await?;
                }
                Err(linux_err) => {
                    send_linux_error(stream, Opcode::SyncAll, hdr.request_id, linux_err).await?;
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
            match diskutil::fsck_check(&req).await {
                Ok(resp) => send_json_ok(stream, Opcode::FsckCheck, hdr.request_id, &resp).await?,
                Err(e) => send_error_disk(stream, hdr, e).await?,
            }
        }
        Opcode::ShellPty | Opcode::ShellResize | Opcode::ShellExit => {
            dispatch_shell_pty(stream, hdr, payload).await?;
        }
        Opcode::Shutdown => {
            info!("OP_SHUTDOWN received; replying OK and scheduling /sbin/halt -q");
            let resp_hdr = FrameHeader::response(Opcode::Shutdown, hdr.request_id, 0, 0);
            write_frame(stream, &resp_hdr, &[]).await?;
            stream.flush().await?;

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
    stream: &mut TcpStream,
    hdr: FrameHeader,
    err: DiskError,
) -> anyhow::Result<()> {
    warn!("control opcode {:?} failed: {}", hdr.opcode, err);
    send_error(stream, hdr.opcode, hdr.request_id, err.darwin_errno).await
}

/// Dispatches all `0x20..=0x4B` data-plane opcodes onto `FsState` via `spawn_blocking`.
async fn dispatch_data_plane(
    stream: &mut TcpStream,
    _role: ChannelRole,
    hdr: FrameHeader,
    payload: &mut Vec<u8>,
    state: &Arc<AgentState>,
) -> anyhow::Result<()> {
    let einval = os_errno_to_linux(libc::EINVAL);

    // Hot-path OP_READ uses pooled 1 MiB buffer directly for zero-copy response framing.
    if hdr.opcode == Opcode::Read {
        let req = match ReadReq::decode(payload) {
            Ok(r) => r,
            Err(_) => return send_linux_error(stream, hdr.opcode, hdr.request_id, einval).await,
        };
        let st = Arc::clone(state);
        let res = tokio::task::spawn_blocking(move || st.fs.read(&req))
            .await
            .map_err(|e| anyhow::anyhow!("fs.read task panicked: {e}"))?;
        return match res {
            Ok(data) => send_data_ok(stream, hdr.opcode, hdr.request_id, data.as_slice()).await,
            Err(err) => send_linux_error(stream, hdr.opcode, hdr.request_id, err).await,
        };
    }

    // Hot-path OP_WRITE moves reusable connection buffer into `spawn_blocking` and returns it
    // without allocating or copying the write payload.
    if hdr.opcode == Opcode::Write {
        let wh = match WriteHeader::decode(payload) {
            Ok(w) => w,
            Err(_) => return send_linux_error(stream, hdr.opcode, hdr.request_id, einval).await,
        };
        let owned = std::mem::take(payload);
        let st = Arc::clone(state);
        let (returned, res) = tokio::task::spawn_blocking(move || {
            let r = st.fs.write(&wh, &owned[WriteHeader::ENCODED_LEN..]);
            (owned, r)
        })
        .await
        .map_err(|e| anyhow::anyhow!("fs.write task panicked: {e}"))?;
        *payload = returned;
        return match res {
            Ok(resp) => send_data_ok(stream, hdr.opcode, hdr.request_id, &resp.encode()).await,
            Err(err) => send_linux_error(stream, hdr.opcode, hdr.request_id, err).await,
        };
    }

    let st = Arc::clone(state);
    let op = hdr.opcode;
    let res: Result<Vec<u8>, i32> = match op {
        Opcode::Lookup => {
            let Ok(req) = LookupReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.lookup(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.lookup panicked: {e}"))?
        }
        Opcode::Getattr => {
            let Ok(req) = GetattrReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.getattr(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.getattr panicked: {e}"))?
        }
        Opcode::Setattr => {
            let Ok(req) = SetattrReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.setattr(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.setattr panicked: {e}"))?
        }
        Opcode::Readlink => {
            let Ok(req) = PathTarget::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.readlink(&st.mounts, &req).and_then(|r| {
                    r.encode()
                        .map_err(|_| os_errno_to_linux(libc::EIO))
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.readlink panicked: {e}"))?
        }
        Opcode::Symlink => {
            let Ok(req) = SymlinkReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.symlink(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.symlink panicked: {e}"))?
        }
        Opcode::Mknod => {
            let Ok(req) = MknodReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.mknod(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.mknod panicked: {e}"))?
        }
        Opcode::Mkdir => {
            let Ok(req) = MkdirReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.mkdir(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.mkdir panicked: {e}"))?
        }
        Opcode::Unlink => {
            let Ok(req) = PathTarget::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.unlink(&st.mounts, &req).map(|()| Vec::new())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.unlink panicked: {e}"))?
        }
        Opcode::Rmdir => {
            let Ok(req) = PathTarget::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.rmdir(&st.mounts, &req).map(|()| Vec::new())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.rmdir panicked: {e}"))?
        }
        Opcode::Rename => {
            let Ok(req) = RenameReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.rename(&st.mounts, &req).map(|()| Vec::new())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.rename panicked: {e}"))?
        }
        Opcode::Link => {
            let Ok(req) = LinkReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.link(&st.mounts, &req).map(|a| a.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.link panicked: {e}"))?
        }
        Opcode::Statfs => {
            let Ok(req) = StatfsReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.statfs(&st.mounts, &req).map(|s| s.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.statfs panicked: {e}"))?
        }
        Opcode::Open => {
            let Ok(req) = OpenReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.open(&st.mounts, &req).map(|r| r.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.open panicked: {e}"))?
        }
        Opcode::Flush => {
            let Ok(req) = FlushReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || st.fs.flush(&req).map(|()| Vec::new()))
                .await
                .map_err(|e| anyhow::anyhow!("fs.flush panicked: {e}"))?
        }
        Opcode::Release => {
            let Ok(req) = ReleaseReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || st.fs.release(&req).map(|()| Vec::new()))
                .await
                .map_err(|e| anyhow::anyhow!("fs.release panicked: {e}"))?
        }
        Opcode::Fsync => {
            let Ok(req) = FsyncReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || st.fs.fsync(&req).map(|()| Vec::new()))
                .await
                .map_err(|e| anyhow::anyhow!("fs.fsync panicked: {e}"))?
        }
        Opcode::Fallocate => {
            let Ok(req) = FallocateReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || st.fs.fallocate(&req).map(|()| Vec::new()))
                .await
                .map_err(|e| anyhow::anyhow!("fs.fallocate panicked: {e}"))?
        }
        Opcode::Opendir => {
            let Ok(req) = PathTarget::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs
                    .opendir(&st.mounts, &req)
                    .map(|dh| OpendirResp { dh }.encode().to_vec())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.opendir panicked: {e}"))?
        }
        Opcode::Readdirplus => {
            let Ok(req) = ReaddirPlusReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.readdirplus(&req).and_then(|r| {
                    r.encode()
                        .map_err(|_| os_errno_to_linux(libc::EIO))
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.readdirplus panicked: {e}"))?
        }
        Opcode::Releasedir => {
            let Ok(req) = ReleasedirReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || st.fs.releasedir(&req).map(|()| Vec::new()))
                .await
                .map_err(|e| anyhow::anyhow!("fs.releasedir panicked: {e}"))?
        }
        Opcode::Getxattr => {
            let Ok(req) = GetxattrReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.getxattr(&st.mounts, &req).and_then(|r| {
                    r.encode()
                        .map_err(|_| os_errno_to_linux(libc::EIO))
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.getxattr panicked: {e}"))?
        }
        Opcode::Listxattr => {
            let Ok(req) = ListxattrReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.listxattr(&st.mounts, &req).and_then(|r| {
                    r.encode()
                        .map_err(|_| os_errno_to_linux(libc::EIO))
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.listxattr panicked: {e}"))?
        }
        Opcode::Setxattr => {
            let Ok(req) = SetxattrReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.setxattr(&st.mounts, &req).map(|()| Vec::new())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.setxattr panicked: {e}"))?
        }
        Opcode::Removexattr => {
            let Ok(req) = RemovexattrReq::decode(payload) else {
                return send_linux_error(stream, op, hdr.request_id, einval).await;
            };
            tokio::task::spawn_blocking(move || {
                st.fs.removexattr(&st.mounts, &req).map(|()| Vec::new())
            })
            .await
            .map_err(|e| anyhow::anyhow!("fs.removexattr panicked: {e}"))?
        }
        _ => Err(os_errno_to_linux(libc::ENOSYS)),
    };

    match res {
        Ok(resp_bytes) => send_data_ok(stream, op, hdr.request_id, &resp_bytes).await,
        Err(linux_err) => send_linux_error(stream, op, hdr.request_id, linux_err).await,
    }
}

/// M3 hook: interactive PTY shell dispatcher (`OP_SHELL_PTY` / `OP_SHELL_RESIZE` / `OP_SHELL_EXIT`),
/// returning `ENOSYS` stub until M3.
async fn dispatch_shell_pty(
    stream: &mut TcpStream,
    hdr: FrameHeader,
    _payload: &[u8],
) -> anyhow::Result<()> {
    send_error(stream, hdr.opcode, hdr.request_id, darwin_errno::ENOSYS).await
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
}
