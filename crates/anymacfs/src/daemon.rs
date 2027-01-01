use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::{InProcessReply, InProcessRequest, NativeEngineHandle, NativeEngineOptions};

const MAX_DAEMON_IPC_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_POOLED_CLIENT_CONNS: usize = 4;

#[cfg(unix)]
pub const DEFAULT_DAEMON_ENDPOINT: &str = "/run/anymacfs/daemon.sock";
#[cfg(unix)]
pub const DAEMON_ENDPOINT_ENV: &str = "ANYMACFS_DAEMON_SOCK";

#[cfg(target_os = "windows")]
pub const DEFAULT_DAEMON_ENDPOINT: &str = r"\\.\pipe\io.anymacfs.daemon";
#[cfg(target_os = "windows")]
pub const DAEMON_ENDPOINT_ENV: &str = "ANYMACFS_DAEMON_PIPE";

/// Kernel-verified caller identity attached to requests arriving over the local daemon IPC socket/pipe.
#[derive(Debug, Clone, Default)]
pub struct DaemonPeerContext {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub default_mount_base: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DaemonRequestFrame {
    req_id: u64,
    req: InProcessRequest,
}

#[derive(Debug, Serialize, Deserialize)]
struct DaemonResponseFrame {
    req_id: u64,
    reply: Result<InProcessReply, String>,
}

pub fn default_daemon_endpoint() -> String {
    if let Ok(val) = env::var(DAEMON_ENDPOINT_ENV) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(unix)]
    if let Ok(val) = env::var("ANYMACFS_DAEMON_PIPE") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(target_os = "windows")]
    if let Ok(val) = env::var("ANYMACFS_DAEMON_SOCK") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_DAEMON_ENDPOINT.to_string()
}

fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<()> {
    let payload = serde_json::to_vec(msg).context("序列化守护服务 IPC 帧失败")?;
    if payload.len() > MAX_DAEMON_IPC_FRAME_BYTES {
        bail!("守护服务 IPC 帧超过大小上限: {} 字节", payload.len());
    }
    let len_bytes = (payload.len() as u32).to_be_bytes();
    writer
        .write_all(&len_bytes)
        .context("写入守护服务 IPC 帧长度失败")?;
    writer
        .write_all(&payload)
        .context("写入守护服务 IPC 帧负载失败")?;
    writer.flush().context("刷新守护服务 IPC 通道失败")?;
    Ok(())
}

fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    loop {
        match reader.read(&mut len_buf[..1]) {
            Ok(0) => return Ok(None),
            Ok(1) => break,
            Ok(_) => unreachable!(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            // Windows Named Pipe returns ERROR_BROKEN_PIPE (109 -> BrokenPipe) when peer closes cleanly.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(None),
            Err(e) => return Err(e).context("读取守护服务 IPC 帧头失败"),
        }
    }
    reader
        .read_exact(&mut len_buf[1..])
        .context("读取守护服务 IPC 帧长度失败")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_DAEMON_IPC_FRAME_BYTES {
        bail!("守护服务 IPC 帧长度超出上限: {len} 字节");
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .context("读取守护服务 IPC 帧内容失败")?;
    let msg = serde_json::from_slice(&payload).context("反序列化守护服务 IPC 帧失败")?;
    Ok(Some(msg))
}

#[cfg(any(target_os = "windows", test))]
fn request_uses_default_mount_base(req: &InProcessRequest) -> bool {
    if !req.method.eq_ignore_ascii_case("POST") {
        return false;
    }
    let path = req
        .path_and_query
        .split('?')
        .next()
        .unwrap_or(&req.path_and_query);
    if path != "/api/v1/mount" {
        return false;
    }
    if req.body.is_empty() {
        return true;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&req.body) else {
        return false;
    };
    match val.get("mount_point") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => s.trim().is_empty(),
        _ => false,
    }
}

fn serve_client_connection<S: Read + Write>(
    mut stream: S,
    engine: Arc<NativeEngineHandle>,
    mut peer: Option<DaemonPeerContext>,
    mut resolve_peer: impl FnMut(&S) -> DaemonPeerContext,
    mut prepare_peer_for_req: impl FnMut(&S, &DaemonPeerContext, &InProcessRequest),
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let frame: DaemonRequestFrame = match read_frame(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                debug!(error = %e, "守护服务 IPC 客户端连接断开");
                break;
            }
        };
        let peer_ctx = peer.get_or_insert_with(|| resolve_peer(&stream)).clone();
        prepare_peer_for_req(&stream, &peer_ctx, &frame.req);
        let reply = engine.call_in_process_with_peer_sync(frame.req, Some(peer_ctx));
        let resp = DaemonResponseFrame {
            req_id: frame.req_id,
            reply: Ok(reply),
        };
        if let Err(e) = write_frame(&mut stream, &resp) {
            debug!(error = %e, "守护服务回写 IPC 响应失败");
            break;
        }
    }
}

// ============================================================================
// Cross-Platform Pooled Daemon IPC Client
// ============================================================================

#[cfg(unix)]
type ClientConn = std::os::unix::net::UnixStream;
#[cfg(target_os = "windows")]
type ClientConn = fs::File;

/// Thread-safe, zero-TCP-port local IPC client to the privileged AnyMacFS background daemon.
///
/// Uses a bounded idle connection pool (one in-flight request per connection) so concurrent
/// UI status polling never blocks behind long-running operations, Win32 synchronous Named Pipe
/// handles never contend on simultaneous read/write, and daemon restarts reconnect transparently.
pub struct DaemonIpcClient {
    endpoint: String,
    pool: StdMutex<Vec<ClientConn>>,
    next_id: AtomicU64,
}

impl DaemonIpcClient {
    /// Connects to the default platform daemon endpoint if a healthy daemon is listening.
    pub fn connect_default() -> Option<Self> {
        Self::connect_endpoint(&default_daemon_endpoint()).ok()
    }

    /// Connects to `endpoint` and performs a fast `/api/v1/health` handshake.
    pub fn connect_endpoint(endpoint: &str) -> Result<Self> {
        let trimmed = endpoint.trim();
        if trimmed.is_empty() {
            bail!("守护服务 IPC 地址不能为空");
        }
        let conn = connect_client_conn(trimmed)?;
        let client = Self {
            endpoint: trimmed.to_string(),
            pool: StdMutex::new(vec![conn]),
            next_id: AtomicU64::new(1),
        };
        let health = client
            .call_sync(InProcessRequest {
                method: "GET".to_string(),
                path_and_query: "/api/v1/health".to_string(),
                body: Vec::new(),
            })
            .map_err(|e| anyhow::anyhow!("守护服务健康握手失败: {e}"))?;
        if health.status != 200 {
            bail!("守护服务健康检查返回非 200 状态码: {}", health.status);
        }
        Ok(client)
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn exchange_once(&self, conn: &mut ClientConn, req_id: u64, req: &InProcessRequest) -> Result<InProcessReply> {
        let frame = DaemonRequestFrame {
            req_id,
            req: req.clone(),
        };
        write_frame(conn, &frame)?;
        let Some(resp) = read_frame::<_, DaemonResponseFrame>(conn)? else {
            bail!("守护服务连接在响应前关闭");
        };
        if resp.req_id != req_id {
            bail!(
                "守护服务响应帧 ID 不匹配 (expected={}, got={})",
                req_id,
                resp.req_id
            );
        }
        resp.reply.map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub fn call_sync(&self, req: InProcessRequest) -> std::result::Result<InProcessReply, String> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let pooled = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();

        if let Some(mut conn) = pooled {
            match self.exchange_once(&mut conn, req_id, &req) {
                Ok(reply) => {
                    self.return_conn(conn);
                    return Ok(reply);
                }
                Err(first_err) => {
                    debug!(
                        endpoint = %self.endpoint,
                        error = %first_err,
                        "缓存的守护服务 IPC 连接失效，正在自动重连重试"
                    );
                }
            }
        }

        let mut fresh = connect_client_conn(&self.endpoint)
            .map_err(|e| format!("连接 AnyMacFS 后台服务失败 ({}): {e}", self.endpoint))?;
        let reply = self
            .exchange_once(&mut fresh, req_id, &req)
            .map_err(|e| format!("请求 AnyMacFS 后台服务失败: {e}"))?;
        self.return_conn(fresh);
        Ok(reply)
    }

    fn return_conn(&self, conn: ClientConn) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_POOLED_CLIENT_CONNS {
            guard.push(conn);
        }
    }
}

// ============================================================================
// Unix Domain Socket Implementation (`SO_PEERCRED` Authenticated)
// ============================================================================

#[cfg(unix)]
fn connect_client_conn(endpoint: &str) -> Result<ClientConn> {
    let stream = std::os::unix::net::UnixStream::connect(endpoint)
        .with_context(|| format!("无法连接 Unix 套接字 {endpoint}"))?;
    let _ = stream.set_nonblocking(false);
    Ok(stream)
}

#[cfg(unix)]
mod unix_daemon {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    struct SocketFileGuard(PathBuf);

    impl Drop for SocketFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn lookup_passwd_uid(uid: u32) -> Option<(String, u32, PathBuf)> {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() && !pwd.pw_dir.is_null() {
            let user = unsafe { CStr::from_ptr(pwd.pw_name) }
                .to_string_lossy()
                .into_owned();
            let home = unsafe { CStr::from_ptr(pwd.pw_dir) }
                .to_string_lossy()
                .into_owned();
            if !user.is_empty() && !home.is_empty() {
                return Some((user, pwd.pw_gid, PathBuf::from(home)));
            }
        }
        None
    }

    fn user_in_privileged_or_desktop_group(user: &str, primary_gid: u32) -> bool {
        let Ok(c_user) = CString::new(user) else {
            return false;
        };
        let mut ngroups: libc::c_int = 64;
        let mut groups = vec![0 as libc::gid_t; ngroups as usize];
        let rc = unsafe {
            libc::getgrouplist(
                c_user.as_ptr(),
                primary_gid as libc::gid_t,
                groups.as_mut_ptr(),
                &mut ngroups,
            )
        };
        if rc < 0 && ngroups > 0 {
            groups.resize(ngroups as usize, 0);
            let _ = unsafe {
                libc::getgrouplist(
                    c_user.as_ptr(),
                    primary_gid as libc::gid_t,
                    groups.as_mut_ptr(),
                    &mut ngroups,
                )
            };
        }
        let count = (ngroups.max(0) as usize).min(groups.len());
        for &gid in &groups[..count] {
            let mut grp: libc::group = unsafe { std::mem::zeroed() };
            let mut buf = vec![0u8; 4096];
            let mut res: *mut libc::group = std::ptr::null_mut();
            let grc = unsafe {
                libc::getgrgid_r(
                    gid,
                    &mut grp,
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                    &mut res,
                )
            };
            if grc == 0 && !res.is_null() && !grp.gr_name.is_null() {
                let name = unsafe { CStr::from_ptr(grp.gr_name) }.to_string_lossy();
                if matches!(
                    name.as_ref(),
                    "wheel" | "sudo" | "adm" | "plugdev" | "disk" | "users"
                ) {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn is_unix_peer_authorized_with(
        peer_uid: u32,
        daemon_euid: u32,
        allowed_uid_env: Option<&str>,
        run_user_root: &Path,
        passwd_info: Option<&(String, u32, PathBuf)>,
    ) -> bool {
        if peer_uid == 0 || peer_uid == daemon_euid {
            return true;
        }
        if peer_uid == 65534 {
            return false;
        }
        if let Some(raw) = allowed_uid_env {
            if raw
                .split(',')
                .filter_map(|s| s.trim().parse::<u32>().ok())
                .any(|u| u == peer_uid)
            {
                return true;
            }
        }

        // Primary check on systemd-logind desktops: active user runtime dir `/run/user/<uid>` owned by `<uid>`.
        let user_rt = run_user_root.join(peer_uid.to_string());
        if let Ok(meta) = fs::symlink_metadata(&user_rt) {
            if meta.is_dir() && meta.uid() == peer_uid {
                return true;
            }
        }

        // Fallback for non-systemd distros (OpenRC/runit) without `/run/user/*`:
        // allow real interactive human accounts (uid >= 1000 with an existing `/home/*` directory or desktop group).
        let has_any_logind_sessions = fs::read_dir(run_user_root)
            .ok()
            .is_some_and(|mut it| it.next().is_some());
        if !has_any_logind_sessions && peer_uid >= 1000 {
            if let Some((user, gid, home)) = passwd_info {
                if home.starts_with("/home/") && home.is_dir() {
                    return true;
                }
                if user_in_privileged_or_desktop_group(user, *gid) {
                    return true;
                }
            }
        }

        false
    }

    fn verify_unix_peer(stream: &UnixStream) -> Result<DaemonPeerContext> {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
                &mut len,
            )
        };
        if rc != 0 || (len as usize) < std::mem::size_of::<libc::ucred>() {
            return Err(std::io::Error::last_os_error()).context("读取 SO_PEERCRED 客户端凭据失败");
        }

        let daemon_euid = unsafe { libc::geteuid() };
        let passwd_info = lookup_passwd_uid(cred.uid);
        let allowed_env = env::var("ANYMACFS_ALLOWED_UID").ok();
        if !is_unix_peer_authorized_with(
            cred.uid,
            daemon_euid,
            allowed_env.as_deref(),
            Path::new("/run/user"),
            passwd_info.as_ref(),
        ) {
            bail!(
                "拒绝未授权本地进程访问守护服务 (pid={}, uid={}, gid={})",
                cred.pid,
                cred.uid,
                cred.gid
            );
        }

        let default_mount_base = if cred.uid != 0 {
            passwd_info
                .map(|(_, _, home)| home.join("MacDrives"))
        } else {
            None
        };

        Ok(DaemonPeerContext {
            uid: Some(cred.uid),
            gid: Some(cred.gid),
            default_mount_base,
        })
    }

    pub fn serve_unix_daemon(
        endpoint: &str,
        engine: Arc<NativeEngineHandle>,
        stop: Arc<AtomicBool>,
        ready_tx: Option<std::sync::mpsc::Sender<()>>,
    ) -> Result<()> {
        let sock_path = PathBuf::from(endpoint);
        if let Some(parent) = sock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("创建守护服务套接字目录失败: {}", parent.display()))?;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
            }
        }

        if sock_path.exists() {
            if DaemonIpcClient::connect_endpoint(endpoint).is_ok() {
                bail!("AnyMacFS 后台守护服务已在运行 ({endpoint})");
            }
            let _ = fs::remove_file(&sock_path);
        }

        let listener = UnixListener::bind(&sock_path)
            .with_context(|| format!("绑定守护服务套接字失败: {}", sock_path.display()))?;
        let _guard = SocketFileGuard(sock_path.clone());
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o666))
            .with_context(|| format!("设置守护服务套接字权限失败: {}", sock_path.display()))?;

        info!(
            socket = %sock_path.display(),
            euid = unsafe { libc::geteuid() },
            "AnyMacFS 特权后台守护服务已就绪"
        );
        if let Some(tx) = ready_tx {
            let _ = tx.send(());
        }

        let wake_path = sock_path.clone();
        let stop_watch = Arc::clone(&stop);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("anymacfs-daemon-stop-watch".to_string())
            .spawn(move || {
                while !stop_watch.load(Ordering::Acquire) {
                    if done_rx.recv_timeout(Duration::from_millis(100)).is_ok() {
                        return;
                    }
                }
                let _ = UnixStream::connect(&wake_path);
            })
            .ok();

        for incoming in listener.incoming() {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let stream = match incoming {
                Ok(s) => s,
                Err(e) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    warn!(error = %e, "接受守护服务连接异常");
                    continue;
                }
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            let peer = match verify_unix_peer(&stream) {
                Ok(p) => p,
                Err(e) => {
                    warn!(error = %e, "拒绝守护服务 IPC 连接");
                    continue;
                }
            };
            let eng = Arc::clone(&engine);
            let st = Arc::clone(&stop);
            let _ = std::thread::Builder::new()
                .name("anymacfs-daemon-client".to_string())
                .spawn(move || {
                    let _ = stream.set_nonblocking(false);
                    serve_client_connection(
                        stream,
                        eng,
                        Some(peer),
                        |_| DaemonPeerContext::default(),
                        |_, _, _| {},
                        st,
                    );
                });
        }

        let _ = done_tx.send(());
        Ok(())
    }
}

// ============================================================================
// Windows Named Pipe + SCM Windows Service Implementation
// ============================================================================

#[cfg(target_os = "windows")]
fn connect_client_conn(endpoint: &str) -> Result<ClientConn> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

    let wide: Vec<u16> = endpoint.encode_utf16().chain(std::iter::once(0)).collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            return Ok(unsafe { fs::File::from_raw_handle(handle as _) });
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_BUSY {
            let now = std::time::Instant::now();
            if now < deadline {
                let wait_ms = (deadline - now).as_millis().clamp(1, 250) as u32;
                if unsafe { WaitNamedPipeW(wide.as_ptr(), wait_ms) } == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                continue;
            }
            bail!("打开命名管道 {endpoint} 超时 (ERROR_PIPE_BUSY)");
        }
        bail!("打开命名管道 {endpoint} 失败 (Win32 error={err})");
    }
}

#[cfg(target_os = "windows")]
mod win_daemon {
    use super::*;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE,
        INVALID_HANDLE_VALUE, NO_ERROR,
    };
    use windows_sys::Win32::Security::{RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
        PIPE_WAIT,
    };
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            StringSecurityDescriptor: *const u16,
            StringSDRevision: u32,
            SecurityDescriptor: *mut *mut std::ffi::c_void,
            SecurityDescriptorSize: *mut u32,
        ) -> i32;
    }

    #[link(name = "userenv")]
    unsafe extern "system" {
        fn GetUserProfileDirectoryW(
            hToken: HANDLE,
            lpProfileDir: *mut u16,
            lpcchSize: *mut u32,
        ) -> i32;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct PipeSecurityAttrs {
        sd: *mut std::ffi::c_void,
        sa: SECURITY_ATTRIBUTES,
    }

    impl PipeSecurityAttrs {
        /// Protected DACL granting full control to `LocalSystem` (`SY`) and `Administrators` (`BA`),
        /// read/write access to local human user accounts (`INTERACTIVE` `IU` + `BUILTIN\Users` `BU`,
        /// paired with `PIPE_REJECT_REMOTE_CLIENTS` to block remote SMB access and excluding
        /// `LOCAL SERVICE` / `NETWORK SERVICE`), plus an explicit Medium Mandatory Integrity Label
        /// (`S:(ML;;NW;;;ME)`) so Medium-Integrity desktop clients can connect to the Session 0
        /// `LocalSystem` pipe while Low-Integrity/AppContainer sandboxes are rejected.
        fn local_users_pipe() -> Result<Self> {
            const SDDL_REVISION_1: u32 = 1;
            let sddl =
                to_wide_nul("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)(A;;GRGW;;;BU)S:(ML;;NW;;;ME)");
            let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || sd.is_null() {
                bail!(
                    "构建命名管道安全描述符失败 (Win32 error={})",
                    unsafe { GetLastError() }
                );
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            Ok(Self { sd, sa })
        }
    }

    impl Drop for PipeSecurityAttrs {
        fn drop(&mut self) {
            if !self.sd.is_null() {
                unsafe {
                    let _ = LocalFree(self.sd);
                }
                self.sd = std::ptr::null_mut();
            }
        }
    }

    struct RevertImpersonationGuard;
    impl Drop for RevertImpersonationGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RevertToSelf();
            }
        }
    }

    pub(super) fn resolve_pipe_peer_context(pipe: HANDLE) -> DaemonPeerContext {
        if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
            return DaemonPeerContext::default();
        }
        let _revert = RevertImpersonationGuard;
        let mut tok: HANDLE = std::ptr::null_mut();
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut tok) } == 0
            || tok.is_null()
        {
            return DaemonPeerContext::default();
        }
        let mut buf = vec![0u16; 520];
        let mut len = buf.len() as u32;
        let ok = unsafe { GetUserProfileDirectoryW(tok, buf.as_mut_ptr(), &mut len) };
        unsafe {
            CloseHandle(tok);
        }
        if ok == 0 {
            return DaemonPeerContext::default();
        }
        let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let profile = String::from_utf16_lossy(&buf[..nul_pos]).trim().to_string();
        if profile.is_empty()
            || profile
                .to_ascii_lowercase()
                .contains(r"\system32\config\systemprofile")
        {
            return DaemonPeerContext::default();
        }
        let mac_drives = PathBuf::from(profile).join("MacDrives");
        // Do NOT create `<profile>\MacDrives` eagerly during read-only handshake/status/list calls:
        // an elevated admin probe (`TokenOwner = BUILTIN\Administrators`) would prematurely create
        // `MacDrives` with Administrators ownership even when no default mount was requested.
        DaemonPeerContext {
            uid: None,
            gid: None,
            default_mount_base: Some(mac_drives),
        }
    }

    fn query_token_sid_bytes(tok: HANDLE, info_class: i32) -> Option<Vec<u8>> {
        use windows_sys::Win32::Security::{
            GetLengthSid, GetTokenInformation, IsValidSid, SID_AND_ATTRIBUTES,
        };
        let mut needed: u32 = 0;
        unsafe {
            let _ = GetTokenInformation(tok, info_class, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 || needed > 4096 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                tok,
                info_class,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 || (needed as usize) < std::mem::size_of::<SID_AND_ATTRIBUTES>() {
            return None;
        }
        // Both `TOKEN_USER` (1) and `TOKEN_OWNER` (4) begin with a `PSID` pointer at offset 0.
        let psid = unsafe { *(buf.as_ptr().cast::<*mut std::ffi::c_void>()) };
        if psid.is_null() || unsafe { IsValidSid(psid) } == 0 {
            return None;
        }
        let len = unsafe { GetLengthSid(psid) } as usize;
        if !(8..=68).contains(&len) {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(psid.cast::<u8>(), len) }.to_vec())
    }

    fn enable_process_privilege_best_effort(priv_name: &str) {
        use windows_sys::Win32::Foundation::LUID;
        use windows_sys::Win32::Security::{
            AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut tok: HANDLE = std::ptr::null_mut();
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut tok,
            )
        } == 0
            || tok.is_null()
        {
            return;
        }
        let name_w = to_wide_nul(priv_name);
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        if unsafe { LookupPrivilegeValueW(std::ptr::null(), name_w.as_ptr(), &mut luid) } != 0 {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            unsafe {
                let _ = AdjustTokenPrivileges(
                    tok,
                    0,
                    &tp,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
        unsafe {
            CloseHandle(tok);
        }
    }

    fn set_path_owner_sid_best_effort(path: &Path, user_sid: &[u8]) {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn SetNamedSecurityInfoW(
                pObjectName: *mut u16,
                ObjectType: i32,
                SecurityInfo: u32,
                psidOwner: *mut std::ffi::c_void,
                psidGroup: *mut std::ffi::c_void,
                pDacl: *mut std::ffi::c_void,
                pSacl: *mut std::ffi::c_void,
            ) -> u32;
        }

        const SE_FILE_OBJECT: i32 = 1;
        const OWNER_SECURITY_INFORMATION: u32 = 1;
        // Skip `NT AUTHORITY\SYSTEM` (`S-1-5-18`: revision=1, subauth_count=1, authority=5, rid=18).
        const LOCAL_SYSTEM_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        if user_sid == LOCAL_SYSTEM_SID {
            return;
        }

        enable_process_privilege_best_effort("SeRestorePrivilege");
        enable_process_privilege_best_effort("SeTakeOwnershipPrivilege");
        let mut path_w = to_wide_nul(&path.to_string_lossy());
        unsafe {
            let _ = SetNamedSecurityInfoW(
                path_w.as_mut_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                user_sid.as_ptr() as *mut std::ffi::c_void,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
    }

    /// Ensures `<profile>\MacDrives` exists right when a default-directory `POST /api/v1/mount`
    /// arrives over the Named Pipe: creates it while impersonating the client (inheriting the
    /// user profile's DACL) and ensures its Owner SID matches the client's `TokenUser` SID
    /// (rather than `NT AUTHORITY\SYSTEM` or split-token `BUILTIN\Administrators`).
    pub(super) fn ensure_pipe_peer_mount_base(pipe: HANDLE, mac_drives: &Path) {
        if mac_drives.exists() {
            return;
        }
        let mut user_sid: Option<Vec<u8>> = None;
        let mut owner_sid: Option<Vec<u8>> = None;
        let created = {
            if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
                return;
            }
            let _revert = RevertImpersonationGuard;
            let mut tok: HANDLE = std::ptr::null_mut();
            if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut tok) } != 0
                && !tok.is_null()
            {
                // TokenUser = 1, TokenOwner = 4
                user_sid = query_token_sid_bytes(tok, 1);
                owner_sid = query_token_sid_bytes(tok, 4);
                unsafe {
                    CloseHandle(tok);
                }
            }
            !mac_drives.exists() && fs::create_dir_all(mac_drives).is_ok()
        };
        if created {
            if let Some(ref u_sid) = user_sid {
                if owner_sid.as_deref() != Some(u_sid.as_slice()) {
                    set_path_owner_sid_best_effort(mac_drives, u_sid);
                }
            }
        }
    }

    struct OwnedPipeServer(HANDLE);
    unsafe impl Send for OwnedPipeServer {}

    impl Read for OwnedPipeServer {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut file = unsafe { fs::File::from_raw_handle(self.0 as _) };
            let res = file.read(buf);
            std::mem::forget(file);
            res
        }
    }

    impl Write for OwnedPipeServer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut file = unsafe { fs::File::from_raw_handle(self.0 as _) };
            let res = file.write(buf);
            std::mem::forget(file);
            res
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let mut file = unsafe { fs::File::from_raw_handle(self.0 as _) };
            let res = file.flush();
            std::mem::forget(file);
            res
        }
    }

    impl Drop for OwnedPipeServer {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = DisconnectNamedPipe(self.0);
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub fn serve_windows_daemon(
        endpoint: &str,
        engine: Arc<NativeEngineHandle>,
        stop: Arc<AtomicBool>,
        ready_tx: Option<std::sync::mpsc::Sender<()>>,
    ) -> Result<()> {
        let pipe_w = to_wide_nul(endpoint);
        let sec = PipeSecurityAttrs::local_users_pipe()?;
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

        let mut first_instance = true;
        let wake_endpoint = endpoint.to_string();
        let stop_watch = Arc::clone(&stop);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("anymacfs-daemon-stop-watch".to_string())
            .spawn(move || {
                while !stop_watch.load(Ordering::Acquire) {
                    if done_rx.recv_timeout(Duration::from_millis(100)).is_ok() {
                        return;
                    }
                }
                let _ = connect_client_conn(&wake_endpoint);
            })
            .ok();

        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let open_mode = if first_instance {
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                PIPE_ACCESS_DUPLEX
            };
            let pipe = unsafe {
                CreateNamedPipeW(
                    pipe_w.as_ptr(),
                    open_mode,
                    pipe_mode,
                    PIPE_UNLIMITED_INSTANCES,
                    65536,
                    65536,
                    0,
                    &sec.sa,
                )
            };
            if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                let err = unsafe { GetLastError() };
                if first_instance {
                    bail!(
                        "创建守护服务命名管道 {endpoint} 失败（可能已有服务实例正在运行，Win32 error={err}）"
                    );
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                warn!(error = err, "创建命名管道实例失败");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }

            if first_instance {
                first_instance = false;
                info!(pipe = %endpoint, "AnyMacFS Windows 后台守护服务已就绪");
                if let Some(ref tx) = ready_tx {
                    let _ = tx.send(());
                }
            }

            let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
            if connected == 0 {
                let err = unsafe { GetLastError() };
                if err != ERROR_PIPE_CONNECTED {
                    if err != ERROR_NO_DATA && !stop.load(Ordering::Acquire) {
                        debug!(error = err, "ConnectNamedPipe 未完成连接");
                    }
                    unsafe {
                        let _ = CloseHandle(pipe);
                    }
                    continue;
                }
            }

            if stop.load(Ordering::Acquire) {
                unsafe {
                    let _ = DisconnectNamedPipe(pipe);
                    let _ = CloseHandle(pipe);
                }
                break;
            }

            // Defer ImpersonateNamedPipeClient until after the first client frame is read,
            // since Win32 Named Pipes require at least one read before impersonation succeeds.
            let server_conn = OwnedPipeServer(pipe);
            let eng = Arc::clone(&engine);
            let st = Arc::clone(&stop);
            let _ = std::thread::Builder::new()
                .name("anymacfs-daemon-client".to_string())
                .spawn(move || {
                    serve_client_connection(
                        server_conn,
                        eng,
                        None,
                        |conn| resolve_pipe_peer_context(conn.0),
                        |conn, peer_ctx, req| {
                            if request_uses_default_mount_base(req) {
                                if let Some(ref base) = peer_ctx.default_mount_base {
                                    ensure_pipe_peer_mount_base(conn.0, base);
                                }
                            }
                        },
                        st,
                    );
                });
        }

        let _ = done_tx.send(());
        Ok(())
    }

    struct ScmServiceContext {
        service_name: String,
        endpoint: String,
        stop: Arc<AtomicBool>,
        status_handle: StdMutex<SERVICE_STATUS_HANDLE>,
    }

    // SAFETY: SERVICE_STATUS_HANDLE is an opaque SCM handle synchronized under StdMutex.
    unsafe impl Send for ScmServiceContext {}
    unsafe impl Sync for ScmServiceContext {}

    static SCM_CTX: OnceLock<ScmServiceContext> = OnceLock::new();

    fn report_scm_status(
        handle: SERVICE_STATUS_HANDLE,
        state: u32,
        win32_exit_code: u32,
        wait_hint_ms: u32,
    ) {
        if handle.is_null() {
            return;
        }
        let controls = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: win32_exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn scm_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut std::ffi::c_void,
        _context: *mut std::ffi::c_void,
    ) -> u32 {
        let Some(ctx) = SCM_CTX.get() else {
            return NO_ERROR;
        };
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                let sh = *ctx.status_handle.lock().unwrap_or_else(|e| e.into_inner());
                report_scm_status(sh, SERVICE_STOP_PENDING, 0, 25_000);
                ctx.stop.store(true, Ordering::Release);
                let _ = connect_client_conn(&ctx.endpoint);
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => NO_ERROR,
        }
    }

    unsafe extern "system" fn scm_service_main(_argc: u32, _argv: *mut *mut u16) {
        let Some(ctx) = SCM_CTX.get() else {
            return;
        };
        let name_w = to_wide_nul(&ctx.service_name);
        let sh = unsafe {
            RegisterServiceCtrlHandlerExW(name_w.as_ptr(), Some(scm_ctrl_handler), std::ptr::null_mut())
        };
        if sh.is_null() {
            return;
        }
        *ctx.status_handle.lock().unwrap_or_else(|e| e.into_inner()) = sh;
        report_scm_status(sh, SERVICE_START_PENDING, 0, 15_000);

        let engine = match NativeEngineHandle::start_daemon_with_options(NativeEngineOptions::default()) {
            Ok(h) => Arc::new(h),
            Err(e) => {
                warn!(error = %e, "Windows 服务启动引擎失败");
                report_scm_status(sh, SERVICE_STOPPED, 1064, 0);
                return;
            }
        };

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let sh_ready = sh as usize;
        std::thread::spawn(move || {
            if ready_rx.recv().is_ok() {
                report_scm_status(sh_ready as SERVICE_STATUS_HANDLE, SERVICE_RUNNING, 0, 0);
            }
        });

        let serve_res = serve_windows_daemon(
            &ctx.endpoint,
            Arc::clone(&engine),
            Arc::clone(&ctx.stop),
            Some(ready_tx),
        );

        report_scm_status(sh, SERVICE_STOP_PENDING, 0, 25_000);
        engine.shutdown_shared();
        drop(engine);

        let exit_code = if serve_res.is_ok() { 0 } else { 1064 };
        report_scm_status(sh, SERVICE_STOPPED, exit_code, 0);
    }

    pub fn run_as_windows_service(service_name: &str, endpoint: &str) -> Result<()> {
        let _ = SCM_CTX.set(ScmServiceContext {
            service_name: service_name.to_string(),
            endpoint: endpoint.to_string(),
            stop: Arc::new(AtomicBool::new(false)),
            status_handle: StdMutex::new(std::ptr::null_mut()),
        });
        let mut name_w = to_wide_nul(service_name);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name_w.as_mut_ptr(),
                lpServiceProc: Some(scm_service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: std::ptr::null_mut(),
                lpServiceProc: None,
            },
        ];
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            bail!(
                "StartServiceCtrlDispatcherW 失败 (Win32 error={err})；若在终端直接运行，请去掉 --windows-service"
            );
        }
        Ok(())
    }
}

// ============================================================================
// Daemon Entrypoints & Testable Server Handle
// ============================================================================

pub struct RunningDaemonServer {
    endpoint: String,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<Result<()>>>,
    engine: Option<Arc<NativeEngineHandle>>,
}

impl RunningDaemonServer {
    pub fn start_with_engine(endpoint: String, engine: NativeEngineHandle) -> Result<Self> {
        let engine = Arc::new(engine);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

        let ep_bg = endpoint.clone();
        let eng_bg = Arc::clone(&engine);
        let stop_bg = Arc::clone(&stop);

        let worker = std::thread::Builder::new()
            .name("anymacfs-daemon-listener".to_string())
            .spawn(move || {
                #[cfg(unix)]
                {
                    unix_daemon::serve_unix_daemon(&ep_bg, eng_bg, stop_bg, Some(ready_tx))
                }
                #[cfg(target_os = "windows")]
                {
                    win_daemon::serve_windows_daemon(&ep_bg, eng_bg, stop_bg, Some(ready_tx))
                }
            })
            .context("启动守护服务监听线程失败")?;

        if ready_rx.recv_timeout(Duration::from_secs(10)).is_err() {
            stop.store(true, Ordering::Release);
            return match worker.join() {
                Ok(Err(e)) => Err(e),
                _ => bail!("等待守护服务 IPC 监听就绪超时 ({endpoint})"),
            };
        }

        Ok(Self {
            endpoint,
            stop,
            worker: Some(worker),
            engine: Some(engine),
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(engine) = self.engine.take() {
            match Arc::try_unwrap(engine) {
                Ok(owned) => owned.shutdown(),
                Err(shared) => shared.shutdown_shared(),
            }
        }
    }
}

impl Drop for RunningDaemonServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn run_daemon_command(args: &crate::config::DaemonArgs) -> Result<()> {
    let endpoint = args
        .socket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_daemon_endpoint);

    #[cfg(target_os = "windows")]
    if args.windows_service {
        let svc_name = args
            .service_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("AnyMacFS");
        return win_daemon::run_as_windows_service(svc_name, &endpoint);
    }

    let engine = NativeEngineHandle::start_daemon_with_options(NativeEngineOptions::default())?;
    let mut server = RunningDaemonServer::start_with_engine(endpoint, engine)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建守护服务信号监听运行时失败")?;
    rt.block_on(wait_for_termination_signal());

    info!("收到停机信号，正在安全卸载已连接磁盘并停止 AnyMacFS 守护服务...");
    server.shutdown();
    Ok(())
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match sigint.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn unix_peer_auth_checks_root_self_logind_and_rejects_nobody() {
        use std::os::unix::fs::MetadataExt;
        let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("daemon-peer-auth-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let my_uid = unsafe { libc::geteuid() };
        let my_rt = tmp.join(my_uid.to_string());
        fs::create_dir_all(&my_rt).unwrap();
        assert_eq!(fs::metadata(&my_rt).unwrap().uid(), my_uid);

        // Root and self are always authorized.
        assert!(unix_daemon::is_unix_peer_authorized_with(0, 1000, None, &tmp, None));
        assert!(unix_daemon::is_unix_peer_authorized_with(1000, 1000, None, &tmp, None));

        // Active logind user owning `/run/user/<uid>` is authorized when daemon runs as root (0).
        if my_uid != 0 {
            assert!(unix_daemon::is_unix_peer_authorized_with(my_uid, 0, None, &tmp, None));
        }

        // `nobody` (65534) and system service accounts without `/run/user/<uid>` are rejected.
        assert!(!unix_daemon::is_unix_peer_authorized_with(65534, 0, None, &tmp, None));
        assert!(!unix_daemon::is_unix_peer_authorized_with(33, 0, None, &tmp, None));

        // Explicit `ANYMACFS_ALLOWED_UID` override authorizes matching UID.
        assert!(unix_daemon::is_unix_peer_authorized_with(
            2345,
            0,
            Some("1001, 2345"),
            &tmp,
            None
        ));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn daemon_server_supports_pooled_concurrent_clients_and_survives_client_drop() {
        let sandbox = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("daemon-ipc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sandbox);
        let cache_dir = sandbox.join("cache");
        let run_dir = sandbox.join("run");
        let mnt_dir = sandbox.join("mnt");
        for d in [&cache_dir, &run_dir, &mnt_dir] {
            fs::create_dir_all(d).unwrap();
        }
        #[cfg(unix)]
        let sock_path = {
            let p = format!("/tmp/amfs-dtest-{}.sock", std::process::id());
            let _ = fs::remove_file(&p);
            p
        };
        #[cfg(target_os = "windows")]
        let sock_path = format!(r"\\.\pipe\io.anymacfs.dtest.{}", std::process::id());

        let engine = NativeEngineHandle::start_daemon_with_options(NativeEngineOptions {
            cache_dir: Some(cache_dir),
            run_dir: Some(run_dir),
            mount_point: Some(mnt_dir),
            assets_dir: None,
            idle_timeout_secs: Some(0),
        })
        .expect("start test engine");

        let mut server =
            RunningDaemonServer::start_with_engine(sock_path.clone(), engine).expect("start daemon");

        // Second server on the same active socket must refuse to clobber it.
        {
            let engine2 = NativeEngineHandle::start_daemon_with_options(NativeEngineOptions {
                cache_dir: Some(sandbox.join("c2")),
                run_dir: Some(sandbox.join("r2")),
                mount_point: Some(sandbox.join("m2")),
                assets_dir: None,
                idle_timeout_secs: Some(0),
            })
            .unwrap();
            assert!(RunningDaemonServer::start_with_engine(sock_path.clone(), engine2).is_err());
        }

        // Client 1 connects, makes concurrent requests across threads, then disconnects (drops).
        {
            let client1 = Arc::new(DaemonIpcClient::connect_endpoint(&sock_path).unwrap());
            let mut threads = Vec::new();
            for _ in 0..6 {
                let c = Arc::clone(&client1);
                threads.push(std::thread::spawn(move || {
                    for _ in 0..5 {
                        let rep = c
                            .call_sync(InProcessRequest {
                                method: "GET".into(),
                                path_and_query: "/api/v1/status".into(),
                                body: Vec::new(),
                            })
                            .expect("concurrent status call");
                        assert_eq!(rep.status, 200);
                    }
                }));
            }
            for t in threads {
                t.join().unwrap();
            }
        }

        // Daemon must still be alive after Client 1 dropped! Client 2 connects cleanly.
        let client2 = DaemonIpcClient::connect_endpoint(&sock_path).expect("client 2 after drop");
        let rep2 = client2
            .call_sync(InProcessRequest {
                method: "GET".into(),
                path_and_query: "/api/v1/health".into(),
                body: Vec::new(),
            })
            .unwrap();
        assert_eq!(rep2.status, 200);
        let raw_disks = client2
            .call_sync(InProcessRequest {
                method: "GET".into(),
                path_and_query: "/api/v1/disks?raw=true".into(),
                body: Vec::new(),
            })
            .unwrap();
        assert_eq!(raw_disks.status, 200);
        let _: Vec<crate::disk::DiscoveredDisk> =
            serde_json::from_slice(&raw_disks.body).expect("parse raw DiscoveredDisk list");
        drop(client2);

        server.shutdown();
        #[cfg(unix)]
        assert!(!std::path::Path::new(&sock_path).exists());
        let _ = fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn request_uses_default_mount_base_filters_readonly_and_explicit_mountpoint() {
        assert!(!request_uses_default_mount_base(&InProcessRequest {
            method: "GET".into(),
            path_and_query: "/api/v1/health".into(),
            body: Vec::new(),
        }));
        assert!(!request_uses_default_mount_base(&InProcessRequest {
            method: "GET".into(),
            path_and_query: "/api/v1/status".into(),
            body: Vec::new(),
        }));
        assert!(!request_uses_default_mount_base(&InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: br#"{"target":"a.img","mount_point":"W:"}"#.to_vec(),
        }));
        assert!(request_uses_default_mount_base(&InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: br#"{"target":"a.img"}"#.to_vec(),
        }));
        assert!(request_uses_default_mount_base(&InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: br#"{"target":"a.img","mount_point":null}"#.to_vec(),
        }));
        assert!(request_uses_default_mount_base(&InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/mount".into(),
            body: br#"{"target":"a.img","mount_point":"  "}"#.to_vec(),
        }));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_pipe_impersonation_resolves_client_profile_after_first_read() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
        };
        use windows_sys::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        };

        let pipe_name = format!(r"\\.\pipe\io.anymacfs.imp.{}", std::process::id());
        let pipe_w: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let server_pipe = unsafe {
            CreateNamedPipeW(
                pipe_w.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                2,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert!(server_pipe != INVALID_HANDLE_VALUE && !server_pipe.is_null());

        let client_name = pipe_name.clone();
        let client_thread = std::thread::spawn(move || {
            let mut client = connect_client_conn(&client_name).expect("connect test pipe");
            client.write_all(b"ping").expect("write byte");
            client.flush().unwrap();
            std::thread::sleep(Duration::from_millis(50));
        });

        let _ = unsafe { ConnectNamedPipe(server_pipe, std::ptr::null_mut()) };
        let mut buf = [0u8; 4];
        {
            use std::os::windows::io::FromRawHandle;
            let mut f = unsafe { fs::File::from_raw_handle(server_pipe as _) };
            f.read_exact(&mut buf).expect("server read first bytes");
            let _ = f.as_raw_handle();
            std::mem::forget(f);
        }
        assert_eq!(&buf, b"ping");

        let peer = win_daemon::resolve_pipe_peer_context(server_pipe);
        let base = peer
            .default_mount_base
            .expect("ImpersonateNamedPipeClient after read must resolve user MacDrives base");
        assert!(
            base.ends_with("MacDrives"),
            "expected <profile>\\MacDrives, got {}",
            base.display()
        );
        let sandbox_base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("imp-macdrives-{}", std::process::id()))
            .join("MacDrives");
        let _ = fs::remove_dir_all(sandbox_base.parent().unwrap());
        win_daemon::ensure_pipe_peer_mount_base(server_pipe, &sandbox_base);
        assert!(
            sandbox_base.is_dir(),
            "expected ensure_pipe_peer_mount_base to create directory: {}",
            sandbox_base.display()
        );
        let _ = fs::remove_dir_all(sandbox_base.parent().unwrap());

        client_thread.join().unwrap();
        unsafe {
            let _ = DisconnectNamedPipe(server_pipe);
            let _ = CloseHandle(server_pipe);
        }
    }
}
