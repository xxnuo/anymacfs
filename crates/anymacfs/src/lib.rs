mod config;
pub mod config_store;
pub mod daemon;
pub mod desktop;
#[cfg(target_os = "windows")]
mod desktop_win;
mod disk;
mod embedded;
mod fuse;
mod lifecycle;
mod net;
mod qemu;
pub mod timemachine;
mod web;
pub mod winfsp;

pub use config::has_desktop_gui_session;
pub use config::is_container_env;
pub use daemon::{
    default_daemon_endpoint, DaemonIpcClient, DaemonPeerContext, RunningDaemonServer,
    DAEMON_ENDPOINT_ENV, DEFAULT_DAEMON_ENDPOINT,
};
pub use disk::{
    check_host_mount_conflicts, evaluate_health_status, inspect_host_mount_conflicts,
    parse_nvme_health_log_page_512, parse_smartctl_json, query_disk_health,
    resolve_host_mount_conflicts, AutoUnmountedHostMount, DiskHealthInfo, DiskSafetyError,
    HostMountConflictItem, HostMountConflictReport, NvmeHealthParsed,
};
pub use lifecycle::{IoStatsSnapshot, MountedDiskEntry, MountedVolumeStatus, SessionPhase};
pub use web::{
    BoxFuture, DiskListResult, FsckVolumeParams, FsckVolumeResult, HotplugPromptEvent,
    MountController, MountParams, SetVolumeAccessParams, SetVolumeAccessResult, UnlockParams,
    UnmountParams, UnmountResult, WebAppState, WebControllerError,
};

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, BufWriter, Write as _};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::io::{FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

tokio::task_local! {
    pub(crate) static PEER_MOUNT_BASE: Option<PathBuf>;
}

/// Returns the task-local `PEER_MOUNT_BASE` active inside an async mount/wake/snapshot task, if any.
pub fn current_peer_mount_base() -> Option<PathBuf> {
    PEER_MOUNT_BASE.try_with(Clone::clone).ok().flatten()
}

const WIRE_ENOENT: i32 = 2;
const WIRE_EACCES: i32 = 13;
const WIRE_EBUSY: i32 = 16;
const WIRE_EEXIST: i32 = 17;
const WIRE_EINVAL: i32 = 22;
const WIRE_EROFS: i32 = 30;
const WIRE_ENOTSUP: i32 = 95;
const WIRE_ETIMEDOUT: i32 = 110;

fn is_rofs_io_error(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::EROFS)
    }
    #[cfg(target_os = "windows")]
    {
        // ERROR_WRITE_PROTECT (19)
        e.raw_os_error() == Some(19)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = e;
        false
    }
}
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex as StdMutex;
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

use anymacfs_dmg::bootimg::{ensure_boot_img, BootImgOptions};
use anymacfs_dmg::{ensure_recovery_dmg, MacOsVersion};
use anymacfs_proto::control::{
    CreateSnapshotRequest, CreateSnapshotResponse, FsckCheckRequest, ListSnapshotsRequest,
    ListSnapshotsResponse, ProbeDiskSlotRequest, UnlockVolumeRequest, UnlockVolumeResponse,
    UnmountDiskRequest,
};
use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::http::{header, Method, Request as HttpRequest, Uri};
use clap::Parser;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use zeroize::Zeroize;

use config::{
    probe_kvm_rw, CacheAction, Cli, Command, DiskBus, FsckArgs, HealthArgs, InternalZstdArgs,
    MountEngine, RuntimeConfig, SecretString, StatusArgs, UnmountArgs, VolumeAccessArgs, WebArgs,
};
use disk::{format_disk_table, list_disks, DiscoveredDisk};
use fuse::{mount_and_serve, mount_and_serve_ro, FuseMountConfig, FuseSessionHandle};
use lifecycle::{
    build_ro_open_options, collect_locked_ro_volumes, collect_locked_target_volumes,
    collect_unlocked_target_volumes, ctrl_sock_path, decide_engine_route, map_ro_error,
    mount_target_snapshot, mount_target_volumes, query_status_via_sock,
    resolve_existing_ctrl_sock, ro_vfs_options_from_cfg, ro_volume_matches_filter,
    ro_volume_to_mounted_volume, run_mount_flow_with_options, run_native_ro_mount_flow,
    trigger_unmount_via_sock, unmount_fuse_mountpoint, CtrlSockServer, CtrlStatusResponse,
    CtrlUnmountResponse, EffectiveEngineChoice, FuseHandleLike, LifecycleError,
    LifecycleObserver, MountFlowOptions, ShutdownCoordinator, TargetDiskSelection,
    AGENT_READY_TIMEOUT, COLD_BOOT_RETRY_TIMEOUT, GUEST_SYNC_TIMEOUT, GUEST_UNMOUNT_TIMEOUT,
};
use net::{AgentPool, RpcError};
use qemu::{AttachedDiskSlot, QemuVm};
use web::{
    collect_ro_volume_selectors, format_host_usage_hint_for_mode, serve_web_with_listener,
    HostDiskInfo, HostPartitionInfo,
};

pub fn run_cli_from_env() -> Result<()> {
    let cli = Cli::parse();
    run_cli(cli)
}

pub fn run_cli_from_iter<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            e.print()?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    run_cli(cli)
}

fn run_cli(cli: Cli) -> Result<()> {
    if let Some(Command::InternalZstd(ref args)) = cli.command {
        return run_internal_zstd(args);
    }
    if let Some(Command::Daemon(ref args)) = cli.command {
        return daemon::run_daemon_command(args);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 Tokio 运行时失败")?;
    rt.block_on(async_main(cli))
}

// ============================================================================
// Zero-Port In-Process Engine Handle & Anonymous AF_UNIX Socketpair IPC
// ============================================================================

#[cfg(unix)]
const MAX_IPC_FRAME_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InProcessRequest {
    pub method: String,
    pub path_and_query: String,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InProcessReply {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl InProcessReply {
    fn error_json(status: u16, code: &str, message: impl Into<String>) -> Self {
        let body = serde_json::to_vec(&serde_json::json!({
            "ok": false,
            "error": code,
            "message": message.into(),
        }))
        .unwrap_or_default();
        Self {
            status,
            content_type: "application/json".to_string(),
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body,
        }
    }
}

/// Headless, zero-TCP-port in-process AnyMacFS engine handle for embedding directly
/// inside native desktop frontends or serving over an anonymous `AF_UNIX` `socketpair`.
#[derive(Debug, Clone, Default)]
pub struct NativeEngineOptions {
    pub cache_dir: Option<PathBuf>,
    pub run_dir: Option<PathBuf>,
    pub mount_point: Option<PathBuf>,
    pub assets_dir: Option<PathBuf>,
    pub idle_timeout_secs: Option<u64>,
}

struct NativeEngineLifecycle {
    runtime: Option<tokio::runtime::Runtime>,
    bg_tasks: Vec<JoinHandle<()>>,
}

pub struct NativeEngineHandle {
    lifecycle: StdMutex<NativeEngineLifecycle>,
    #[allow(dead_code)]
    state: WebAppState,
    controller: Option<Arc<LiveWebController>>,
    router: axum::Router,
}

fn apply_daemon_default_dirs(cfg: &mut RuntimeConfig, opts: &NativeEngineOptions) {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        if opts.cache_dir.is_none() && std::env::var_os("CACHE_DIR").is_none() {
            cfg.cache_dir = std::env::var("CACHE_DIRECTORY")
                .ok()
                .map(|s| s.split(':').next().unwrap_or("").trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/var/cache/anymacfs"));
        }
        if opts.run_dir.is_none() && std::env::var_os("RUN_DIR").is_none() {
            cfg.run_dir = std::env::var("RUNTIME_DIRECTORY")
                .ok()
                .map(|s| s.split(':').next().unwrap_or("").trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/run/anymacfs"));
        }
    }

    #[cfg(target_os = "windows")]
    if desktop::is_privileged_user() {
        let prog_data = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("AnyMacFS");
        if opts.cache_dir.is_none() && std::env::var_os("CACHE_DIR").is_none() {
            cfg.cache_dir = prog_data.join("cache");
        }
        if opts.run_dir.is_none() && std::env::var_os("RUN_DIR").is_none() {
            cfg.run_dir = prog_data.join("run");
        }
    }
}

impl NativeEngineHandle {
    /// Starts the embedded engine with default configuration, zero TCP ports bound,
    /// and authentication disabled (trusted local in-process or socketpair caller).
    pub fn start() -> Result<Self> {
        Self::start_inner(NativeEngineOptions::default(), false)
    }

    /// Starts the embedded engine with explicit directory / idle overrides for isolated testing.
    pub fn start_with_options(opts: NativeEngineOptions) -> Result<Self> {
        Self::start_inner(opts, false)
    }

    /// Starts the privileged background daemon engine using system-wide cache/run directories.
    pub fn start_daemon_with_options(opts: NativeEngineOptions) -> Result<Self> {
        Self::start_inner(opts, true)
    }

    /// Starts an isolated `NativeEngineHandle` backed by a caller-supplied `MountController` and
    /// explicit `config_path`, without spawning background hotplug/idle monitors.
    pub fn start_with_controller(
        opts: NativeEngineOptions,
        config_path: Option<PathBuf>,
        controller: Arc<dyn MountController>,
    ) -> Result<Self> {
        let cli = Cli::try_parse_from(["anymacfs"]).context("解析默认配置参数失败")?;
        let mut cfg = RuntimeConfig::from_env_and_cli(&cli, None).context("加载默认配置失败")?;
        if let Some(cache_dir) = opts.cache_dir {
            cfg.cache_dir = cache_dir;
        }
        if let Some(run_dir) = opts.run_dir {
            cfg.run_dir = run_dir;
        }
        if let Some(mount_point) = opts.mount_point {
            cfg.mount_point = mount_point;
        }
        if let Some(assets_dir) = opts.assets_dir {
            cfg.assets_dir = assets_dir;
        }
        if let Some(idle_timeout_secs) = opts.idle_timeout_secs {
            cfg.idle_timeout_secs = idle_timeout_secs;
        }
        cfg.web_token = None;
        cfg.web_no_auth = true;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("创建嵌入式引擎 Tokio 运行时失败")?;

        let auth = web::WebAuthPolicy {
            auth_required: false,
            expected_token: None,
            auto_generated: false,
        };
        let state = WebAppState::with_auth_policy_and_config_path(
            cfg,
            SessionPhase::Idle,
            true,
            controller,
            auth,
            config_path,
        );
        let router = web::build_web_router(state.clone());

        Ok(Self {
            lifecycle: StdMutex::new(NativeEngineLifecycle {
                runtime: Some(runtime),
                bg_tasks: Vec::new(),
            }),
            state,
            controller: None,
            router,
        })
    }

    /// Returns a reference to the underlying `WebAppState` (useful for tests and inspection).
    pub fn web_state(&self) -> &WebAppState {
        &self.state
    }

    fn start_inner(opts: NativeEngineOptions, daemon_mode: bool) -> Result<Self> {
        let cli = Cli::try_parse_from(["anymacfs"]).context("解析默认配置参数失败")?;
        let mut cfg = RuntimeConfig::from_env_and_cli(&cli, None).context("加载默认配置失败")?;
        if daemon_mode {
            apply_daemon_default_dirs(&mut cfg, &opts);
        }
        if let Some(cache_dir) = opts.cache_dir {
            cfg.cache_dir = cache_dir;
        }
        let custom_run_dir = opts.run_dir.is_some();
        if let Some(run_dir) = opts.run_dir {
            cfg.run_dir = run_dir;
        }
        if let Some(mount_point) = opts.mount_point {
            cfg.mount_point = mount_point;
        }
        if let Some(assets_dir) = opts.assets_dir {
            cfg.assets_dir = assets_dir;
        }
        if let Some(idle_timeout_secs) = opts.idle_timeout_secs {
            cfg.idle_timeout_secs = idle_timeout_secs;
        }
        cfg.web_token = None;
        cfg.web_no_auth = true;

        init_tracing(cfg.debug);
        cfg.ensure_runtime_ready()
            .context("准备内置运行时组件失败")?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("创建嵌入式引擎 Tokio 运行时失败")?;

        let controller = LiveWebController::new(cfg.clone(), true);
        let auth = web::WebAuthPolicy {
            auth_required: false,
            expected_token: None,
            auto_generated: false,
        };
        let has_env_config_path = std::env::var_os("ANYMACFS_CONFIG_PATH")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        let config_path = if has_env_config_path || !custom_run_dir {
            crate::config_store::resolve_active_config_path()
        } else {
            Some(cfg.run_dir.join("config.json"))
        };
        let state = WebAppState::with_auth_policy_and_config_path(
            cfg.clone(),
            SessionPhase::Idle,
            true,
            Arc::clone(&controller) as Arc<dyn MountController>,
            auth,
            config_path,
        );
        controller.bind_web_state(state.clone());

        let bg_tasks = runtime.block_on(async {
            web::spawn_prewarm_snapshot_files(cfg.cache_dir.clone(), "native engine startup");
            let (idle_task, hotplug_task) = web::spawn_web_background_monitors(state.clone());
            vec![idle_task, hotplug_task]
        });

        let router = web::build_web_router(state.clone());

        Ok(Self {
            lifecycle: StdMutex::new(NativeEngineLifecycle {
                runtime: Some(runtime),
                bg_tasks,
            }),
            state,
            controller: Some(controller),
            router,
        })
    }

    /// Dispatches an API request directly through the in-memory Axum router (no TCP).
    pub fn call_in_process(&self, req: InProcessRequest) -> oneshot::Receiver<InProcessReply> {
        self.call_in_process_with_peer(req, None)
    }

    /// Dispatches an API request with optional kernel-verified local daemon peer credentials.
    pub fn call_in_process_with_peer(
        &self,
        req: InProcessRequest,
        peer: Option<DaemonPeerContext>,
    ) -> oneshot::Receiver<InProcessReply> {
        let (tx, rx) = oneshot::channel();
        let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref rt) = guard.runtime else {
            let _ = tx.send(InProcessReply::error_json(
                503,
                "engine_stopped",
                "引擎已关闭",
            ));
            return rx;
        };

        let mut svc = self.router.clone();
        rt.spawn(async move {
            let method = match Method::from_bytes(req.method.trim().as_bytes()) {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(InProcessReply::error_json(
                        400,
                        "invalid_method",
                        format!("无效的 HTTP 方法: {e}"),
                    ));
                    return;
                }
            };
            let uri: Uri = match req.path_and_query.parse() {
                Ok(u) => u,
                Err(e) => {
                    let _ = tx.send(InProcessReply::error_json(
                        400,
                        "invalid_uri",
                        format!("无效的请求路径: {e}"),
                    ));
                    return;
                }
            };

            let mut builder = HttpRequest::builder().method(method.clone()).uri(uri);
            if !req.body.is_empty() && matches!(method, Method::POST | Method::PUT | Method::PATCH)
            {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
            }

            let mut http_req = match builder.body(Body::from(req.body)) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(InProcessReply::error_json(
                        400,
                        "invalid_request",
                        format!("构建内存请求失败: {e}"),
                    ));
                    return;
                }
            };
            if let Some(peer_ctx) = peer {
                http_req.extensions_mut().insert(peer_ctx);
            }

            let _ = std::future::poll_fn(|cx| {
                <axum::Router as tower_service::Service<HttpRequest<Body>>>::poll_ready(
                    &mut svc, cx,
                )
            })
            .await;
            let resp = match <axum::Router as tower_service::Service<HttpRequest<Body>>>::call(
                &mut svc, http_req,
            )
            .await
            {
                Ok(r) => r,
                Err(never) => match never {},
            };

            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let headers = resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_string(), val.to_string()))
                })
                .collect();
            let body = match axum::body::to_bytes(resp.into_body(), usize::MAX).await {
                Ok(b) => b.to_vec(),
                Err(e) => {
                    let _ = tx.send(InProcessReply::error_json(
                        500,
                        "body_read_error",
                        format!("读取响应体失败: {e}"),
                    ));
                    return;
                }
            };

            let _ = tx.send(InProcessReply {
                status,
                content_type,
                headers,
                body,
            });
        });

        rx
    }

    /// Blocking convenience wrapper around `call_in_process`. Must not be called from inside a Tokio worker thread.
    pub fn call_in_process_sync(&self, req: InProcessRequest) -> InProcessReply {
        self.call_in_process_with_peer_sync(req, None)
    }

    pub fn call_in_process_with_peer_sync(
        &self,
        req: InProcessRequest,
        peer: Option<DaemonPeerContext>,
    ) -> InProcessReply {
        let rx = self.call_in_process_with_peer(req, peer);
        rx.blocking_recv().unwrap_or_else(|_| {
            InProcessReply::error_json(503, "engine_stopped", "引擎已关闭或请求被取消")
        })
    }

    /// Cleanly ejects active mounts, stops QEMU, aborts background tasks, and shuts down Tokio.
    pub fn shutdown(self) {
        self.shutdown_shared();
    }

    /// Idempotent thread-safe shutdown usable from shared `Arc<NativeEngineHandle>` owners.
    pub fn shutdown_shared(&self) {
        let (tasks, rt_opt) = {
            let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let tasks = std::mem::take(&mut guard.bg_tasks);
            let rt_opt = guard.runtime.take();
            (tasks, rt_opt)
        };
        for task in tasks {
            task.abort();
        }
        if let Some(rt) = rt_opt {
            if let Some(ref controller) = self.controller {
                let controller = Arc::clone(controller);
                rt.block_on(async move {
                    controller.shutdown_active_on_exit().await;
                });
            }
            rt.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

impl Drop for NativeEngineHandle {
    fn drop(&mut self) {
        self.shutdown_shared();
    }
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
enum IpcCommand {
    Request(InProcessRequest),
    Shutdown,
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
enum IpcResponse {
    Reply(InProcessReply),
    ShutdownOk,
    Error { message: String },
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
struct IpcRequestFrame {
    req_id: u64,
    cmd: IpcCommand,
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
struct IpcResponseFrame {
    req_id: u64,
    resp: IpcResponse,
}

#[cfg(unix)]
pub use unix_ipc::{serve_ipc_stream, IpcEngineClient};

#[cfg(unix)]
mod unix_ipc {
use super::*;

fn write_ipc_frame<T: Serialize>(stream: &mut UnixStream, msg: &T) -> Result<()> {
    let payload = serde_json::to_vec(msg).context("序列化 IPC 消息失败")?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        bail!("IPC 消息过大: {} 字节", payload.len());
    }
    let len_bytes = (payload.len() as u32).to_be_bytes();
    stream.write_all(&len_bytes).context("写入 IPC 帧长度失败")?;
    stream.write_all(&payload).context("写入 IPC 帧数据失败")?;
    stream.flush().context("刷新 IPC 通道失败")?;
    Ok(())
}

pub(super) fn read_ipc_frame_from<R: std::io::Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    loop {
        match reader.read(&mut len_buf[..1]) {
            Ok(0) => return Ok(None),
            Ok(1) => break,
            Ok(_) => unreachable!(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e).context("读取 IPC 帧头失败"),
        }
    }
    reader
        .read_exact(&mut len_buf[1..])
        .context("读取 IPC 帧长度失败")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        bail!("IPC 帧长度超出上限: {len} 字节");
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .context("读取 IPC 帧内容失败")?;
    let msg = serde_json::from_slice(&payload).context("反序列化 IPC 消息失败")?;
    Ok(Some(msg))
}

fn read_ipc_frame<T: for<'de> Deserialize<'de>>(stream: &mut UnixStream) -> Result<Option<T>> {
    read_ipc_frame_from(stream)
}

fn send_ipc_response(writer: &StdMutex<UnixStream>, req_id: u64, resp: IpcResponse) -> Result<()> {
    let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
    write_ipc_frame(&mut guard, &IpcResponseFrame { req_id, resp })
}

/// Serves a `NativeEngineHandle` over an anonymous `AF_UNIX` `socketpair` stream using
/// multiplexed `req_id`-tagged length-prefixed JSON framing so long-polling requests
/// (e.g. `terminal/poll`) never block concurrent requests. Cleanly shuts down the engine
/// on `Shutdown` or EOF.
pub fn serve_ipc_stream(handle: NativeEngineHandle, mut stream: UnixStream) -> Result<()> {
    let _ = stream.set_nonblocking(false);
    let writer = Arc::new(StdMutex::new(
        stream.try_clone().context("克隆 IPC 写通道失败")?,
    ));
    loop {
        let frame = match read_ipc_frame::<IpcRequestFrame>(&mut stream) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                warn!(error = %e, "IPC 服务端读取命令失败，正在退出");
                break;
            }
        };

        let req_id = frame.req_id;
        match frame.cmd {
            IpcCommand::Shutdown => {
                let _ = send_ipc_response(&writer, req_id, IpcResponse::ShutdownOk);
                break;
            }
            IpcCommand::Request(req) => {
                let rx = handle.call_in_process(req);
                let writer_bg = Arc::clone(&writer);
                let spawned = {
                    let guard = handle.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref rt) = guard.runtime {
                        rt.spawn(async move {
                            let reply = rx.await.unwrap_or_else(|_| {
                                InProcessReply::error_json(
                                    503,
                                    "engine_stopped",
                                    "引擎已关闭或请求被取消",
                                )
                            });
                            if let Err(e) =
                                send_ipc_response(&writer_bg, req_id, IpcResponse::Reply(reply))
                            {
                                warn!(error = %e, req_id, "IPC 服务端回写响应失败");
                            }
                        });
                        true
                    } else {
                        false
                    }
                };
                if !spawned {
                    let _ = send_ipc_response(
                        &writer,
                        req_id,
                        IpcResponse::Reply(InProcessReply::error_json(
                            503,
                            "engine_stopped",
                            "引擎已关闭",
                        )),
                    );
                }
            }
        }
    }

    handle.shutdown();
    Ok(())
}

type IpcPendingMap =
    Arc<StdMutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<std::result::Result<IpcResponse, String>>>>>;

/// Thread-safe multiplexed client speaking to `serve_ipc_stream` over an anonymous `AF_UNIX`
/// `socketpair` without head-of-line blocking.
pub struct IpcEngineClient {
    writer: StdMutex<UnixStream>,
    next_id: AtomicU64,
    pending: IpcPendingMap,
}

impl IpcEngineClient {
    /// Takes ownership of an inherited raw `AF_UNIX` socket descriptor.
    ///
    /// # Safety
    /// `fd` must be a valid, open, uniquely owned `AF_UNIX` `SOCK_STREAM` file descriptor.
    pub unsafe fn from_raw_fd(fd: RawFd) -> std::io::Result<Self> {
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        Self::from_stream(stream)
    }

    pub fn from_stream(stream: UnixStream) -> std::io::Result<Self> {
        let _ = stream.set_nonblocking(false);
        let mut reader = stream.try_clone()?;
        let pending: IpcPendingMap = Arc::new(StdMutex::new(std::collections::HashMap::new()));
        let pending_bg = Arc::clone(&pending);
        std::thread::Builder::new()
            .name("anymacfs-ipc-reader".to_string())
            .spawn(move || {
                loop {
                    match read_ipc_frame::<IpcResponseFrame>(&mut reader) {
                        Ok(Some(frame)) => {
                            let tx = pending_bg
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&frame.req_id);
                            if let Some(tx) = tx {
                                let _ = tx.send(Ok(frame.resp));
                            }
                        }
                        Ok(None) => {
                            drain_pending_ipc(&pending_bg, "IPC 对端已关闭");
                            break;
                        }
                        Err(e) => {
                            drain_pending_ipc(&pending_bg, &format!("IPC 读通道错误: {e}"));
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            writer: StdMutex::new(stream),
            next_id: AtomicU64::new(1),
            pending,
        })
    }

    fn exchange(&self, cmd: IpcCommand) -> Result<IpcResponse> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id, tx);

        let write_res = {
            let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            write_ipc_frame(&mut guard, &IpcRequestFrame { req_id, cmd })
        };
        if let Err(err) = write_res {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req_id);
            return Err(err);
        }

        match rx.recv() {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(msg)) => bail!("{msg}"),
            Err(_) => bail!("IPC 对端已关闭"),
        }
    }

    pub fn call_sync(&self, req: InProcessRequest) -> Result<InProcessReply> {
        match self.exchange(IpcCommand::Request(req))? {
            IpcResponse::Reply(reply) => Ok(reply),
            IpcResponse::Error { message } => bail!("{message}"),
            other => bail!("意外的 IPC 响应类型: {other:?}"),
        }
    }

    pub fn shutdown(&self) -> Result<()> {
        match self.exchange(IpcCommand::Shutdown)? {
            IpcResponse::ShutdownOk => Ok(()),
            IpcResponse::Error { message } => bail!("{message}"),
            other => bail!("意外的 IPC 响应类型: {other:?}"),
        }
    }
}

fn drain_pending_ipc(pending: &IpcPendingMap, reason: &str) {
    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(reason.to_string()));
    }
}
}

fn run_internal_zstd(args: &InternalZstdArgs) -> Result<()> {
    if let Some(ref out_path) = args.compress {
        let out_file = fs::File::create(out_path)
            .with_context(|| format!("创建 zstd 输出文件失败: {}", out_path.display()))?;
        let mut encoder = zstd::stream::Encoder::new(BufWriter::new(out_file), 1)
            .context("初始化 zstd 编码器失败")?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        if threads > 1 {
            let _ = encoder.multithread(threads);
        }
        let stdin = std::io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        std::io::copy(&mut reader, &mut encoder).context("zstd 流式压缩失败")?;
        let mut writer = encoder.finish().context("完成 zstd 压缩流失败")?;
        writer.flush().context("刷新 zstd 输出缓冲失败")?;
        writer
            .get_ref()
            .sync_all()
            .context("落盘 zstd 输出文件失败")?;
        return Ok(());
    }

    if let Some(ref in_path) = args.decompress {
        let in_file = fs::File::open(in_path)
            .with_context(|| format!("打开 zstd 输入文件失败: {}", in_path.display()))?;
        let mut decoder = zstd::stream::Decoder::new(BufReader::new(in_file))
            .context("初始化 zstd 解码器失败")?;
        let stdout = std::io::stdout();
        let mut writer = BufWriter::new(stdout.lock());
        std::io::copy(&mut decoder, &mut writer).context("zstd 流式解压失败")?;
        writer.flush().context("刷新 stdout 解压缓冲失败")?;
        return Ok(());
    }

    bail!("__internal-zstd 需要指定 --compress <OUT> 或 --decompress <IN>");
}

async fn async_main(cli: Cli) -> Result<()> {
    let mount_args_override = match &cli.command {
        Some(Command::Mount(m)) => Some(m.clone()),
        _ => None,
    };

    let mut cfg = RuntimeConfig::from_env_and_cli(&cli, mount_args_override.as_ref())
        .context("解析配置失败")?;

    init_tracing(cfg.debug);

    match cli.command {
        Some(Command::Cache(cache_args)) => handle_cache(&cfg, cache_args.action).await,
        Some(Command::Mount(ref mount_args)) => {
            if cfg.target.is_none() && mount_args.auto {
                cfg.target = Some(resolve_auto_apple_disk()?);
            }
            handle_mount(&cfg).await
        }
        None => {
            if cfg.target.is_some() {
                handle_mount(&cfg).await
            } else if cli.default_mount.auto {
                cfg.target = Some(resolve_auto_apple_disk()?);
                handle_mount(&cfg).await
            } else {
                handle_web(&mut cfg, &WebArgs::default()).await
            }
        }
        Some(Command::List(args)) => handle_list(&args),
        Some(Command::Health(args)) => handle_health(&args).await,
        Some(Command::Unmount(args)) => handle_unmount(&cfg, &args).await,
        Some(Command::VolumeAccess(args)) => handle_volume_access(&cfg, &args).await,
        Some(Command::Fsck(args)) => handle_fsck(&cfg, &args).await,
        Some(Command::Status(args)) => handle_status(&cfg, &args).await,
        Some(Command::Web(args)) => handle_web(&mut cfg, &args).await,
        Some(Command::Daemon(_)) => unreachable!("daemon handled synchronously"),
        Some(Command::InternalZstd(_)) => unreachable!("__internal-zstd handled synchronously"),
    }
}

struct GlobalLogWriter(Vec<u8>);

impl std::io::Write for GlobalLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.0.is_empty() {
            let text = String::from_utf8_lossy(&self.0);
            for line in text.lines() {
                web::record_global_log_line(line);
            }
            self.0.clear();
        }
        Ok(())
    }
}

impl Drop for GlobalLogWriter {
    fn drop(&mut self) {
        let _ = std::io::Write::flush(self);
    }
}

#[derive(Clone, Copy)]
struct GlobalLogMakeWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for GlobalLogMakeWriter {
    type Writer = GlobalLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        GlobalLogWriter(Vec::new())
    }
}

struct BestEffortStderrWriter;

impl std::io::Write for BestEffortStderrWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::Write::write_all(&mut std::io::stderr(), buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::Write::flush(&mut std::io::stderr());
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct BestEffortStderrMakeWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BestEffortStderrMakeWriter {
    type Writer = BestEffortStderrWriter;

    fn make_writer(&'a self) -> Self::Writer {
        BestEffortStderrWriter
    }
}

fn init_tracing(debug: bool) {
    use tracing_subscriber::fmt::writer::MakeWriterExt as _;
    let default_level = if debug {
        "info,anymacfs=debug,anymacfs_dmg=debug"
    } else {
        "info"
    };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_level));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(BestEffortStderrMakeWriter.and(GlobalLogMakeWriter))
        .try_init();
}

fn handle_list(args: &config::ListArgs) -> Result<()> {
    let disks = if args.paths.is_empty() && !desktop::is_privileged_user() {
        query_raw_disks_via_daemon().unwrap_or_else(|| list_disks(&args.paths))?
    } else {
        list_disks(&args.paths)?
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&disks)?);
    } else {
        println!("{}", format_disk_table(&disks));
    }
    Ok(())
}

fn query_raw_disks_via_daemon() -> Option<Result<Vec<DiscoveredDisk>>> {
    let client = DaemonIpcClient::connect_default()?;
    let reply = client
        .call_sync(InProcessRequest {
            method: "GET".to_string(),
            path_and_query: "/api/v1/disks?raw=true".to_string(),
            body: Vec::new(),
        })
        .ok()?;
    if reply.status != 200 {
        return None;
    }
    let parsed: Vec<DiscoveredDisk> = serde_json::from_slice(&reply.body).ok()?;
    Some(Ok(parsed))
}

fn percent_encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct DaemonDiskHealthReply {
    health: DiskHealthInfo,
}

fn query_disk_health_via_daemon(device: &str, refresh: bool) -> Option<DiskHealthInfo> {
    let client = DaemonIpcClient::connect_default()?;
    let path_and_query = format!(
        "/api/v1/disks/health?device={}&refresh={}",
        percent_encode_query_value(device.trim()),
        if refresh { "true" } else { "false" }
    );
    let reply = client
        .call_sync(InProcessRequest {
            method: "GET".to_string(),
            path_and_query,
            body: Vec::new(),
        })
        .ok()?;
    if reply.status != 200 {
        return None;
    }
    let parsed: DaemonDiskHealthReply = serde_json::from_slice(&reply.body).ok()?;
    Some(parsed.health)
}

fn format_cli_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

async fn handle_health(args: &HealthArgs) -> Result<()> {
    let device = args.device.trim().to_string();
    if device.is_empty() {
        bail!("设备路径不能为空");
    }
    let refresh = args.refresh;
    let health = tokio::task::spawn_blocking(move || {
        query_disk_health_via_daemon(&device, refresh)
            .unwrap_or_else(|| disk::query_disk_health(&device))
    })
    .await
    .context("查询磁盘健康状态任务异常")?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&health)?);
        return Ok(());
    }

    let status_zh = match health.status.as_str() {
        "healthy" => "健康 (healthy)",
        "warning" => "警告 (warning)",
        "critical" => "严重警告 (critical)",
        "standby" => "休眠 (standby)",
        "permission_denied" => "需要特权后台服务或管理员权限 (permission_denied)",
        _ => "不支持 (unsupported)",
    };

    println!("磁盘健康 / SMART 报告: {}", health.device);
    println!("  健康状态: {status_zh}");
    println!("  数据来源: {}", health.source);
    if let Some(ref model) = health.model {
        println!("  磁盘型号: {model}");
    }
    let iface = health.interface_type.as_deref().unwrap_or("-");
    let media = health.media_type.as_deref().unwrap_or("-");
    if iface != "-" || media != "-" {
        println!("  接口介质: {iface} / {media}");
    }
    if let Some(ref serial) = health.serial {
        println!("  序列号:   {serial}");
    }
    if let Some(ref fw) = health.firmware {
        println!("  固件版本: {fw}");
    }
    if let Some(temp) = health.temperature_c {
        println!("  当前温度: {temp} °C");
    }
    if let Some(used) = health.percentage_used {
        let remain = 100u8.saturating_sub(used);
        println!("  剩余寿命: {remain}%（已磨损 {used}%）");
    }
    if let Some(spare) = health.available_spare {
        println!("  备用空间: {spare}%");
    }
    if let Some(hours) = health.power_on_hours {
        let days = hours / 24;
        if days > 0 {
            println!("  通电时长: {hours} 小时（约 {days} 天）");
        } else {
            println!("  通电时长: {hours} 小时");
        }
    }
    if let Some(cycles) = health.power_cycle_count {
        println!("  通电次数: {cycles} 次");
    }
    if health.data_read_bytes.is_some() || health.data_written_bytes.is_some() {
        let r = health
            .data_read_bytes
            .map(format_cli_bytes)
            .unwrap_or_else(|| "-".to_string());
        let w = health
            .data_written_bytes
            .map(format_cli_bytes)
            .unwrap_or_else(|| "-".to_string());
        println!("  累计读写: 读 {r} / 写 {w}");
    }
    if health.media_errors.is_some()
        || health.reallocated_sectors.is_some()
        || health.pending_sectors.is_some()
    {
        println!(
            "  错误统计: 媒体错误 {} / 重映射扇区 {} / 待重映射扇区 {}",
            health
                .media_errors
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            health
                .reallocated_sectors
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            health
                .pending_sectors
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
        );
    }
    if let Some(ref msg) = health.message {
        println!("  提示信息: {msg}");
    }
    Ok(())
}

// ============================================================================
// Live Web Controller (Multi-Disk Shared VM Engine) & Lifecycle Observer Bridge
// ============================================================================

struct SharedVmRuntime {
    vm: Arc<AsyncMutex<Option<QemuVm>>>,
    pool: Arc<AgentPool>,
    ctrl_sock: Option<CtrlSockServer>,
    ctrl_watcher: Option<JoinHandle<()>>,
    net_label: String,
    net_mtu: u32,
}

struct ManagedDiskSession {
    mount_id: String,
    canon_target: String,
    explicit_mount_point: bool,
    slot: AsyncMutex<Option<AttachedDiskSlot>>,
    disk_id: RwLock<Option<String>>,
    vol_ids: RwLock<Vec<u32>>,
    ro_session: RwLock<Option<Arc<anymacfs_ro::RoDiskSession>>>,
    fuse_handle: AsyncMutex<Option<Box<dyn FuseHandleLike>>>,
    target_lock: AsyncMutex<Option<crate::disk::TargetLockGuard>>,
    auto_created_subdir: AsyncMutex<Option<PathBuf>>,
    unlock_notify: Arc<Notify>,
    cancel_flag: Arc<AtomicBool>,
    skip_locked_flag: Arc<AtomicBool>,
    cleanup_done: Arc<Notify>,
    cleaned_up: AtomicBool,
    unmount_lock: AsyncMutex<()>,
    stats_task: AsyncMutex<Option<JoinHandle<()>>>,
    entry: RwLock<MountedDiskEntry>,
}

struct LiveWebController {
    base_cfg: RuntimeConfig,
    web_mode: bool,
    web_state: OnceLock<WebAppState>,
    self_weak: OnceLock<Weak<Self>>,
    shared_vm: Arc<AsyncMutex<Option<SharedVmRuntime>>>,
    shared_pool: Arc<RwLock<Option<Arc<AgentPool>>>>,
    shared_coordinator: Arc<RwLock<Option<Arc<ShutdownCoordinator>>>>,
    sessions: Arc<RwLock<BTreeMap<String, Arc<ManagedDiskSession>>>>,
    // Legacy single-disk companion WebUI handles (used only by CLI `anymacfs mount`).
    coordinator: Arc<RwLock<Option<Arc<ShutdownCoordinator>>>>,
    pool: Arc<RwLock<Option<Arc<AgentPool>>>>,
    cli_ro_session: Arc<RwLock<Option<Arc<anymacfs_ro::RoDiskSession>>>>,
    unlock_notify: Arc<Notify>,
    session_gen: Arc<AtomicU64>,
    next_mount_seq: Arc<AtomicU64>,
}

fn sanitize_mount_slug(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(
            ch,
            '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
        ) || ch.is_control()
        {
            cleaned.push('-');
        } else {
            cleaned.push(ch);
        }
    }
    let mut collapsed = cleaned.replace("..", "-");
    while collapsed.contains("  ") {
        collapsed = collapsed.replace("  ", " ");
    }
    let trimmed = collapsed
        .trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '-');
    let capped: String = trimmed.chars().take(48).collect();
    let final_str = capped.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '-');
    if final_str.is_empty() {
        "MacDisk".to_string()
    } else {
        final_str.to_string()
    }
}

fn is_synthetic_vm_media_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("ANYMACFS-") || upper.contains("QEMU") || upper.contains("VIRTIO")
}

pub(crate) fn resolve_host_block_display_name(target: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return None;
        }
        let canon = fs::canonicalize(trimmed).ok()?;
        let meta = fs::metadata(&canon).ok()?;
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_block_device() {
            return None;
        }
        let dev_name = canon.file_name()?.to_str()?;
        let sys_dev = Path::new("/sys/block").join(dev_name).join("device");
        let vendor = fs::read_to_string(sys_dev.join("vendor"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let model = fs::read_to_string(sys_dev.join("model"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if vendor.is_none() && model.is_none() {
            return None;
        }
        let formatted = format_disk_vendor_model(vendor.as_deref(), model.as_deref(), dev_name);
        let trimmed_fmt = formatted.trim();
        (!trimmed_fmt.is_empty()).then(|| trimmed_fmt.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        crate::disk::scan::query_windows_physical_drive_model(target)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = target;
        None
    }
}

fn derive_mount_slug(
    target_str: &str,
    host_display_name: Option<&str>,
    selection: &TargetDiskSelection,
    mounted_volumes: &[anymacfs_proto::control::MountedVolume],
) -> String {
    if mounted_volumes.len() == 1 && !mounted_volumes[0].name.trim().is_empty() {
        return sanitize_mount_slug(&mounted_volumes[0].name);
    }
    let target_path = Path::new(target_str);
    if !crate::disk::format::is_windows_raw_device_path(target_path)
        && target_path.extension().is_some()
    {
        if let Some(stem) = target_path.file_stem().and_then(|s| s.to_str()) {
            if !stem.trim().is_empty() {
                return sanitize_mount_slug(stem);
            }
        }
    }
    if let Some(host_name) = host_display_name.map(str::trim).filter(|s| !s.is_empty()) {
        return sanitize_mount_slug(host_name);
    }
    if !selection.disk.media_name.trim().is_empty()
        && !is_synthetic_vm_media_name(&selection.disk.media_name)
    {
        return sanitize_mount_slug(&selection.disk.media_name);
    }
    let target_fallback = derive_target_display_name(target_str);
    if !target_fallback.trim().is_empty() {
        return sanitize_mount_slug(&target_fallback);
    }
    sanitize_mount_slug(&selection.disk.dev_id)
}

pub(crate) fn derive_target_display_name(target: &str) -> String {
    let trimmed = target.trim();
    // On Windows, `Path::new(r"\\.\PhysicalDrive2").file_name()` returns `None` because
    // the whole string is parsed as a `DeviceNS` prefix. Strip the `\\.\` / `\\?\` prefix so
    // display names and `finder_root` never contain raw device backslashes.
    if let Some(rest) = trimmed
        .strip_prefix(r"\\.\")
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
    {
        let clean = rest.trim_matches(|c| c == '\\' || c == '/');
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    let p = Path::new(trimmed);
    p.file_stem()
        .or_else(|| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trimmed.to_string())
}

pub(crate) fn selection_for_disk_id(
    list: &anymacfs_proto::control::ListDisksResponse,
    target_disk_id: &str,
) -> Option<TargetDiskSelection> {
    let target_norm = lifecycle::normalize_dev_id(target_disk_id);
    let disk = list
        .disks
        .iter()
        .find(|d| lifecycle::normalize_dev_id(&d.dev_id) == target_norm)?
        .clone();
    let containers = list
        .containers
        .iter()
        .filter(|c| {
            c.physical_store
                .split(',')
                .any(|s| !s.is_empty() && lifecycle::dev_belongs_to_disk(s, &disk.dev_id))
                || lifecycle::normalize_dev_id(&c.container_dev) == target_norm
        })
        .cloned()
        .collect();
    let hfs_volumes = disk
        .partitions
        .iter()
        .filter(|p| lifecycle::is_mountable_non_apfs_fs(&p.fs_type))
        .cloned()
        .collect();
    Some(TargetDiskSelection {
        disk,
        containers,
        hfs_volumes,
    })
}

pub(crate) fn is_read_only_volume_fs(fs_type: &str) -> bool {
    matches!(
        fs_type.trim().to_ascii_lowercase().as_str(),
        "ntfs" | "cd9660" | "iso9660" | "udf"
    )
}

fn parse_disk_partition_index(disk_dev: &str, dev_id: &str) -> Option<u32> {
    let disk = lifecycle::normalize_dev_id(disk_dev);
    let dev = lifecycle::normalize_dev_id(dev_id);
    if disk.is_empty() {
        return None;
    }
    let suffix = dev.strip_prefix(&disk)?.strip_prefix('s')?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u32>().ok()
}

pub(crate) fn resolve_guest_volume_partition_index(
    disk_dev_id: &str,
    containers: &[anymacfs_proto::control::ApfsContainerInfo],
    vol_dev_id: &str,
) -> Option<u32> {
    let disk_norm = lifecycle::normalize_dev_id(disk_dev_id);
    let vol_norm = lifecycle::normalize_dev_id(vol_dev_id);
    if let Some(idx) = parse_disk_partition_index(&disk_norm, &vol_norm) {
        return Some(idx);
    }
    for cont in containers {
        let cont_norm = lifecycle::normalize_dev_id(&cont.container_dev);
        if vol_norm == cont_norm || parse_disk_partition_index(&cont_norm, &vol_norm).is_some() {
            for store in cont.physical_store.split(',') {
                let s = store.trim();
                if s.is_empty() {
                    continue;
                }
                if let Some(idx) = parse_disk_partition_index(&disk_norm, s) {
                    return Some(idx);
                }
            }
        }
    }
    None
}

pub(crate) fn volume_matches_ro_selector(
    v: &anymacfs_proto::control::MountedVolume,
    selectors: &[String],
) -> bool {
    let v_dev_norm = lifecycle::normalize_dev_id(&v.dev_id);
    selectors.iter().any(|raw| {
        let s = raw.trim();
        if s.is_empty() {
            return false;
        }
        let s_dev_norm = lifecycle::normalize_dev_id(s);
        v.dev_id.eq_ignore_ascii_case(s)
            || v_dev_norm.eq_ignore_ascii_case(&s_dev_norm)
            || (!v.uuid.is_empty() && v.uuid.eq_ignore_ascii_case(s))
            || (!v.name.is_empty() && v.name == s)
    })
}

fn volume_status_matches_selector(v: &MountedVolumeStatus, selector: &str) -> bool {
    let s = selector.trim();
    if s.is_empty() {
        return false;
    }
    let v_dev_norm = lifecycle::normalize_dev_id(&v.dev);
    let s_dev_norm = lifecycle::normalize_dev_id(s);
    v.dev.eq_ignore_ascii_case(s)
        || v_dev_norm.eq_ignore_ascii_case(&s_dev_norm)
        || (!v.uuid.is_empty() && v.uuid.eq_ignore_ascii_case(s))
        || (!v.name.is_empty() && v.name == s)
}

fn format_lifecycle_error(err: &LifecycleError) -> String {
    match err {
        LifecycleError::Rpc(RpcError::RemoteErrno {
            opcode,
            errno,
            message,
        }) => match message {
            Some(msg) if !msg.trim().is_empty() => {
                format!("{err}: {msg} (opcode={opcode:?}, errno={errno})")
            }
            _ => err.to_string(),
        },
        _ => err.to_string(),
    }
}

async fn canonical_target_string(raw: &str) -> String {
    let trimmed = raw.trim().to_string();
    tokio::fs::canonicalize(&trimmed)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(trimmed)
}

/// Joins a volume/mount child segment onto `base` while normalizing bare Windows drive letters
/// (e.g. `"M:"` -> `"M:\\"`) so `join_mount_subpath(Path::new("M:"), "Vol")` yields `"M:\\Vol"`
/// instead of the invalid drive-relative path `"M:Vol"`.
pub(crate) fn join_mount_subpath(base: &Path, child: &str) -> PathBuf {
    let clean_child = child.trim_start_matches(['/', '\\']);
    if let Some(s) = base.to_str() {
        let bytes = s.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            if clean_child.is_empty() {
                return PathBuf::from(format!("{s}\\"));
            }
            let win_child = clean_child.replace('/', "\\");
            return PathBuf::from(format!("{s}\\{win_child}"));
        }
        if bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            if clean_child.is_empty() {
                return PathBuf::from(s);
            }
            let win_child = if bytes[2] == b'\\' {
                clean_child.replace('/', "\\")
            } else {
                clean_child.replace('\\', "/")
            };
            return PathBuf::from(format!("{s}{win_child}"));
        }
    }
    if clean_child.is_empty() {
        base.to_path_buf()
    } else {
        base.join(clean_child)
    }
}

impl LiveWebController {
    fn new(base_cfg: RuntimeConfig, web_mode: bool) -> Arc<Self> {
        let ctrl = Arc::new(Self {
            base_cfg,
            web_mode,
            web_state: OnceLock::new(),
            self_weak: OnceLock::new(),
            shared_vm: Arc::new(AsyncMutex::new(None)),
            shared_pool: Arc::new(RwLock::new(None)),
            shared_coordinator: Arc::new(RwLock::new(None)),
            sessions: Arc::new(RwLock::new(BTreeMap::new())),
            coordinator: Arc::new(RwLock::new(None)),
            pool: Arc::new(RwLock::new(None)),
            cli_ro_session: Arc::new(RwLock::new(None)),
            unlock_notify: Arc::new(Notify::new()),
            session_gen: Arc::new(AtomicU64::new(0)),
            next_mount_seq: Arc::new(AtomicU64::new(1)),
        });
        let _ = ctrl.self_weak.set(Arc::downgrade(&ctrl));
        ctrl
    }

    fn bind_web_state(&self, state: WebAppState) {
        let _ = self.web_state.set(state);
    }

    fn runtime_mode_label(&self) -> &'static str {
        if is_container_env() {
            "container"
        } else {
            "native"
        }
    }

    fn current_pool(&self) -> Option<Arc<AgentPool>> {
        if let Some(p) = self
            .pool
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Some(p);
        }
        self.shared_pool
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn build_observer(&self) -> Arc<dyn LifecycleObserver> {
        let gen = self.session_gen.load(Ordering::SeqCst);
        Arc::new(WebLifecycleObserver {
            base_cfg: self.base_cfg.clone(),
            web_mode: self.web_mode,
            web_state: self.web_state.get().cloned(),
            coordinator: Arc::clone(&self.coordinator),
            pool: Arc::clone(&self.pool),
            ro_session: Arc::clone(&self.cli_ro_session),
            session_gen: Arc::clone(&self.session_gen),
            expected_gen: gen,
        })
    }

    fn build_mount_cfg(&self, mut params: MountParams) -> Result<RuntimeConfig, WebControllerError> {
        let target = params.target.trim().to_string();
        if target.is_empty() {
            return Err(WebControllerError::BadRequest(
                "请求参数 target 不能为空".to_string(),
            ));
        }

        let mut cfg = self.base_cfg.clone();
        cfg.target = Some(target);
        let peer_base = params
            .peer_mount_base
            .take()
            .or_else(|| PEER_MOUNT_BASE.try_with(Clone::clone).ok().flatten());
        if let Some(mp) = params.mount_point.take() {
            cfg.mount_point = mp;
        } else if let Some(ref base) = peer_base {
            cfg.mount_point = base.clone();
        }
        if let Some(ro) = params.read_only {
            cfg.read_only = ro;
        }
        if !params.read_only_partitions.is_empty() {
            cfg.read_only_partitions = params.read_only_partitions.clone();
        }
        if !params.read_only_volumes.is_empty() {
            cfg.read_only_volumes = params.read_only_volumes.clone();
        }
        if let Some(ip) = params.ignore_permissions {
            cfg.ignore_permissions = ip;
        }
        if let Some(puid) = params.puid {
            cfg.puid = puid;
        }
        if let Some(pgid) = params.pgid {
            cfg.pgid = pgid;
        }
        #[cfg(unix)]
        if let Some(ref base) = peer_base {
            ensure_peer_mount_base_dir(base, cfg.puid, cfg.pgid);
        }
        if let Some(vol) = params.volume.take() {
            let trimmed = vol.trim().to_string();
            cfg.volume = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        if let Some(snap) = params.snapshot.take() {
            let trimmed = snap.trim().to_string();
            cfg.snapshot = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        if let Some(kf) = params.key_file.take() {
            cfg.key_file = Some(kf);
        }
        if let Some(mut pass) = params.take_passphrase_zeroizing() {
            if !pass.is_empty() {
                let s = std::mem::take(&mut *pass);
                cfg.passphrase = Some(SecretString::new(s));
            }
        }
        if let Some(fb) = params.fast_boot {
            cfg.fast_boot = fb;
        }
        if let Some(ref mv) = params.macos_version {
            let trimmed = mv.trim();
            if !trimmed.is_empty() {
                cfg.macos_version = MacOsVersion::from_str(trimmed).map_err(|e| {
                    WebControllerError::BadRequest(format!("无效的 macOS 版本 '{trimmed}': {e}"))
                })?;
            }
        }
        if let Some(ref bus) = params.disk_bus {
            let trimmed = bus.trim();
            if !trimmed.is_empty() {
                cfg.disk_bus = <DiskBus as FromStr>::from_str(trimmed).map_err(|e| {
                    WebControllerError::BadRequest(format!("无效的磁盘总线 '{trimmed}': {e}"))
                })?;
            }
        }
        if let Some(ref eng) = params.engine {
            let trimmed = eng.trim();
            if !trimmed.is_empty() {
                cfg.engine = <MountEngine as FromStr>::from_str(trimmed).map_err(|e| {
                    WebControllerError::BadRequest(format!("无效的挂载引擎 '{trimmed}': {e}"))
                })?;
            }
        }
        if cfg.engine == MountEngine::Native {
            cfg.read_only = true;
        }

        Ok(cfg)
    }

    fn collect_session_entries(&self) -> Vec<MountedDiskEntry> {
        let sessions: Vec<Arc<ManagedDiskSession>> = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        sessions
            .into_iter()
            .map(|s| s.entry.read().unwrap_or_else(|e| e.into_inner()).clone())
            .collect()
    }

    async fn sync_snapshot_from_sessions(&self) {
        let entries = self.collect_session_entries();
        if let Some(state) = self.web_state.get() {
            let mut snap = state.snapshot.write().await;
            snap.mounts = entries.clone();
            snap.recompute_aggregate_from_mounts(&self.base_cfg);
            if let Some(coord) = self
                .shared_coordinator
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                coord.apply_aggregate_status(
                    snap.phase,
                    snap.target.clone(),
                    snap.mount_point.clone(),
                    snap.read_only,
                    snap.volumes.clone(),
                    entries,
                    snap.stats,
                    snap.error.clone(),
                );
            }
        } else if let Some(coord) = self
            .shared_coordinator
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            coord.set_mounts(entries);
        }
    }

    async fn set_session_stage(
        &self,
        session: &ManagedDiskSession,
        stage: &str,
        detail: &str,
        pct: u8,
    ) {
        {
            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
            e.stage = Some(stage.to_string());
            e.stage_detail = Some(detail.to_string());
            e.stage_pct = Some(pct.min(100));
        }
        self.sync_snapshot_from_sessions().await;
    }

    async fn shutdown_shared_vm_runtime(mut rt: SharedVmRuntime) {
        if let Some(watcher) = rt.ctrl_watcher.take() {
            watcher.abort();
        }
        if let Some(mut cs) = rt.ctrl_sock.take() {
            cs.shutdown();
        }
        if let Some(mut vm) = rt.vm.lock().await.take() {
            vm.shutdown(Some(&rt.pool)).await;
        }
    }

    async fn maybe_shutdown_shared_vm_if_empty(&self, force_stop_vm: bool) {
        if !force_stop_vm {
            return;
        }
        let has_active = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|s| {
                let phase = s.entry.read().unwrap_or_else(|e| e.into_inner()).phase;
                matches!(
                    phase,
                    SessionPhase::Booting
                        | SessionPhase::Locked
                        | SessionPhase::Mounted
                        | SessionPhase::Unmounting
                )
            });
        if has_active {
            return;
        }
        let rt_opt = {
            let mut guard = self.shared_vm.lock().await;
            // Re-check under shared_vm lock to avoid racing a concurrent launch.
            let still_active = self
                .sessions
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .any(|s| {
                    let phase = s.entry.read().unwrap_or_else(|e| e.into_inner()).phase;
                    matches!(
                        phase,
                        SessionPhase::Booting
                            | SessionPhase::Locked
                            | SessionPhase::Mounted
                            | SessionPhase::Unmounting
                    )
                });
            if still_active {
                None
            } else {
                *self.shared_pool.write().unwrap_or_else(|e| e.into_inner()) = None;
                *self
                    .shared_coordinator
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                guard.take()
            }
        };
        if let Some(rt) = rt_opt {
            info!("所有挂载盘已弹出，正在关闭共享 QEMU 虚拟机释放内存");
            Self::shutdown_shared_vm_runtime(rt).await;
            if let Some(state) = self.web_state.get() {
                let mut snap = state.snapshot.write().await;
                if snap.mounts.is_empty() {
                    snap.network_mode = "idle".to_string();
                }
            }
        }
    }

    async fn ensure_shared_vm(
        &self,
        mount_cfg: &RuntimeConfig,
        session: &ManagedDiskSession,
    ) -> Result<(Arc<AsyncMutex<Option<QemuVm>>>, Arc<AgentPool>, String, u32), WebControllerError>
    {
        let mut guard = self.shared_vm.lock().await;

        if let Some(existing) = guard.take() {
            let proc_alive = {
                let mut vmg = existing.vm.lock().await;
                vmg.as_mut().is_some_and(|v| v.check_alive().is_ok())
            };
            let ping_ok = if proc_alive {
                tokio::time::timeout(Duration::from_secs(5), existing.pool.ping())
                    .await
                    .is_ok_and(|r| r.is_ok())
            } else {
                false
            };
            if proc_alive && ping_ok {
                let vm_arc = Arc::clone(&existing.vm);
                let pool_arc = Arc::clone(&existing.pool);
                let net_label = existing.net_label.clone();
                let net_mtu = existing.net_mtu;
                *guard = Some(existing);
                return Ok((vm_arc, pool_arc, net_label, net_mtu));
            }
            warn!("共享 QEMU 虚拟机已无响应，正在清理并重新启动");
            *self.shared_pool.write().unwrap_or_else(|e| e.into_inner()) = None;
            *self
                .shared_coordinator
                .write()
                .unwrap_or_else(|e| e.into_inner()) = None;
            Self::shutdown_shared_vm_runtime(existing).await;
        }

        let ver_dir = mount_cfg.cache_dir.join(mount_cfg.macos_version.as_str());
        let has_recovery_cache = ver_dir.join(anymacfs_dmg::RAW_OK_FILENAME).is_file()
            || ver_dir.join("BaseSystem.dmg").is_file();
        if has_recovery_cache {
            self.set_session_stage(session, "preparing_recovery", "已命中本地 Apple 原版驱动缓存...", 22)
                .await;
        } else {
            self.set_session_stage(
                session,
                "downloading_recovery",
                "正在从 Apple 官方获取原版驱动镜像（仅首次需要，约 850 MB）...",
                18,
            )
            .await;
        }
        let recovery = ensure_recovery_dmg(&mount_cfg.cache_dir, mount_cfg.macos_version)
            .await
            .map_err(|e| WebControllerError::Internal(format!("准备 Recovery 镜像失败: {e}")))?;

        self.set_session_stage(session, "preparing_boot_image", "正在准备启动引导镜像...", 32)
            .await;
        let boot_img = ensure_boot_img(&BootImgOptions {
            cache_dir: mount_cfg.cache_dir.clone(),
            opencore_dir: mount_cfg.opencore_dir(),
            config_tmpl_path: None,
            model: Some(mount_cfg.macos_version.default_model().to_string()),
            debug: mount_cfg.debug,
        })
        .map_err(|e| WebControllerError::Internal(format!("准备启动引导镜像失败: {e}")))?;

        let effective_fast_boot = mount_cfg.fast_boot
            && (!cfg!(target_os = "windows") || qemu::windows_fast_boot_enabled());
        let has_snapshot = effective_fast_boot
            && qemu::snapshot::list_snapshots(&mount_cfg.cache_dir)
                .ok()
                .is_some_and(|snaps| snaps.iter().any(|s| s.complete_files));
        if effective_fast_boot && has_snapshot {
            self.set_session_stage(
                session,
                "restoring_snapshot",
                if cfg!(target_os = "windows") {
                    "正在从极速快照热恢复存储引擎（约 2~5 秒）..."
                } else {
                    "正在从极速快照热恢复存储引擎（约 1~2 秒）..."
                },
                45,
            )
            .await;
        } else if effective_fast_boot {
            self.set_session_stage(
                session,
                "building_snapshot",
                if cfg!(target_os = "windows") {
                    "正在首次初始化极速启动快照（仅首次约 1~2 分钟，后续秒开）..."
                } else {
                    "正在首次初始化 1 秒极速启动引擎（仅首次约 45 秒，后续插盘秒开）..."
                },
                42,
            )
            .await;
        } else {
            self.set_session_stage(
                session,
                "booting_vm",
                if cfg!(target_os = "windows") {
                    "正在启动 macOS 存储引擎（首次约 1~2 分钟，后续热插拔硬盘仅需数秒）..."
                } else {
                    "正在冷启动 macOS 原版存储引擎..."
                },
                42,
            )
            .await;
        }

        let mut vm_cfg = mount_cfg.clone();
        vm_cfg.target = None;

        let (mut vm, first_timeout, allow_cold_retry) = if vm_cfg.fast_boot {
            let (vm, used_snapshot) = QemuVm::launch_fast_boot_idle(&vm_cfg, &recovery, &boot_img)
                .await
                .map_err(|e| WebControllerError::Internal(format!("启动共享虚拟机失败: {e}")))?;
            let (timeout, retry) = if used_snapshot {
                info!("共享 FAST_BOOT 虚拟机快照热恢复完成（空槽位待挂载）");
                (Duration::from_secs(30), false)
            } else if cfg!(target_os = "linux") {
                info!("共享 FAST_BOOT 虚拟机首次冷启动并保存快照完成");
                (Duration::from_secs(30), false)
            } else {
                info!("共享虚拟机已冷启动，正在等待 macOS Recovery 存储引擎就绪");
                (COLD_BOOT_RETRY_TIMEOUT, true)
            };
            let freed = anymacfs_dmg::recovery::prune_redundant_recovery_dmg(
                &vm_cfg.cache_dir,
                vm_cfg.macos_version,
            );
            if freed > 0 {
                info!(
                    freed_mib = freed / (1024 * 1024),
                    "已清理冗余 BaseSystem.dmg 缓存"
                );
            }
            (vm, timeout, retry)
        } else {
            let vm = QemuVm::launch(&vm_cfg, &recovery, &boot_img)
                .await
                .map_err(|e| WebControllerError::Internal(format!("冷启动共享虚拟机失败: {e}")))?;
            (vm, COLD_BOOT_RETRY_TIMEOUT, true)
        };

        let mut wait_res = vm.wait_for_agent(first_timeout).await;
        if allow_cold_retry {
            if let Err(qemu::QemuError::AgentRpc(RpcError::Timeout(ref reason))) = wait_res {
                warn!(
                    reason = %reason,
                    "共享虚拟机冷启动等待 Agent 超时，清理后自动重试一次"
                );
                vm.shutdown(None).await;
                vm = if vm_cfg.fast_boot {
                    QemuVm::launch_fast_boot_idle(&vm_cfg, &recovery, &boot_img)
                        .await
                        .map(|(v, _)| v)
                } else {
                    QemuVm::launch(&vm_cfg, &recovery, &boot_img).await
                }
                .map_err(|e| WebControllerError::Internal(format!("重试启动共享虚拟机失败: {e}")))?;
                wait_res = vm.wait_for_agent(AGENT_READY_TIMEOUT).await;
            }
        }

        let (pool, ping) = match wait_res {
            Ok(ok) => ok,
            Err(e) => {
                vm.shutdown(None).await;
                return Err(WebControllerError::Internal(format!(
                    "等待 macOS Recovery 存储引擎就绪失败: {e}"
                )));
            }
        };

        let net_label = vm.net_mode().label().to_string();
        let net_mtu = ping.mtu.max(vm.net_mode().mtu());
        let coord = ShutdownCoordinator::new(&vm_cfg);
        coord.set_network_info(net_label.clone(), net_mtu);
        coord.set_agent_endpoint(vm.agent_endpoint(), vm.agent_token());

        let sock_path = ctrl_sock_path(&self.base_cfg);
        let (ctrl_sock, ctrl_watcher) = match CtrlSockServer::bind(&sock_path, Arc::clone(&coord))
        {
            Ok(srv) => {
                let weak_ctrl = self.self_weak.get().cloned().unwrap_or_default();
                let coord_bg = Arc::clone(&coord);
                let watcher = tokio::spawn(async move {
                    coord_bg.wait_shutdown_requested().await;
                    if let Some(ctrl) = weak_ctrl.upgrade() {
                        let res = ctrl
                            .unmount(UnmountParams {
                                mount_id: None,
                                target: None,
                                all: true,
                                force: false,
                                stop_vm: true,
                            })
                            .await;
                        match res {
                            Ok(r) => {
                                coord_bg
                                    .mark_shutdown_completed_async(CtrlUnmountResponse {
                                        ok: r.ok,
                                        message: r.message,
                                        warnings: r.warnings,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                coord_bg
                                    .mark_shutdown_completed_async(CtrlUnmountResponse {
                                        ok: false,
                                        message: e.to_string(),
                                        warnings: Vec::new(),
                                    })
                                    .await;
                            }
                        }
                    }
                });
                (Some(srv), Some(watcher))
            }
            Err(LifecycleError::CtrlSocketOccupied(p)) => {
                warn!(
                    sock = %p.display(),
                    "控制套接字已被另一运行实例占用，本实例仅通过 WebUI/API 管理"
                );
                (None, None)
            }
            Err(e) => {
                warn!(error = %e, "绑定控制套接字失败，继续以纯 WebUI/API 模式运行");
                (None, None)
            }
        };

        let vm_arc = Arc::new(AsyncMutex::new(Some(vm)));
        let pool_arc = Arc::new(pool);
        *self.shared_pool.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&pool_arc));
        *self
            .shared_coordinator
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&coord));
        *guard = Some(SharedVmRuntime {
            vm: Arc::clone(&vm_arc),
            pool: Arc::clone(&pool_arc),
            ctrl_sock,
            ctrl_watcher,
            net_label: net_label.clone(),
            net_mtu,
        });

        if let Some(state) = self.web_state.get() {
            let mut snap = state.snapshot.write().await;
            snap.network_mode = net_label.clone();
            snap.mtu = net_mtu;
            snap.snapshot_cached = true;
        }

        Ok((vm_arc, pool_arc, net_label, net_mtu))
    }

    async fn allocate_unique_mount_point_and_root(
        &self,
        session: &ManagedDiskSession,
        target_str: &str,
        requested_mp: &Path,
        selection: &TargetDiskSelection,
        mounted_volumes: &[anymacfs_proto::control::MountedVolume],
    ) -> Result<(PathBuf, String, String, Option<PathBuf>), WebControllerError> {
        let host_display_name = resolve_host_block_display_name(target_str);
        let base_slug = derive_mount_slug(
            target_str,
            host_display_name.as_deref(),
            selection,
            mounted_volumes,
        );
        self.allocate_unique_mount_point_for_slug(session, requested_mp, &base_slug)
            .await
    }

    async fn allocate_unique_mount_point_for_slug(
        &self,
        session: &ManagedDiskSession,
        requested_mp: &Path,
        base_slug: &str,
    ) -> Result<(PathBuf, String, String, Option<PathBuf>), WebControllerError> {
        let base_slug = base_slug.to_string();
        let mount_id = session.mount_id.clone();
        let explicit_mount_point = session.explicit_mount_point;
        let req_mp = requested_mp.to_path_buf();
        let base_mp = if explicit_mount_point {
            self.base_cfg.mount_point.clone()
        } else {
            req_mp.clone()
        };
        let sessions_arc = Arc::clone(&self.sessions);

        // Hold `self.sessions.write()` across candidate selection and reservation write so
        // concurrent mount requests sharing the same slug can never race and claim the same path.
        let (slug, mp, root, created_subdir, prev_entry_state) = tokio::task::spawn_blocking(
            move || -> Result<(String, PathBuf, String, Option<PathBuf>, Option<(PathBuf, String, String)>), WebControllerError> {
                let sessions_guard = sessions_arc.write().unwrap_or_else(|e| e.into_inner());
                let mut used_roots = HashSet::with_capacity(sessions_guard.len());
                let mut used_mps = HashSet::with_capacity(sessions_guard.len());
                for s in sessions_guard.values() {
                    if s.mount_id == mount_id {
                        continue;
                    }
                    let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                    used_roots.insert(e.finder_root.clone());
                    used_mps.insert(e.mount_point.clone());
                }

                let (slug, mp, created_subdir) = if explicit_mount_point {
                    if used_mps.contains(&req_mp) {
                        return Err(WebControllerError::Conflict(format!(
                            "挂载目录 {} 已被其他硬盘使用",
                            req_mp.display()
                        )));
                    }
                    let mut candidate = base_slug.clone();
                    let mut idx = 2usize;
                    while used_roots.contains(&format!("/{candidate}")) {
                        candidate = format!("{base_slug}-{idx}");
                        idx += 1;
                    }
                    (candidate, req_mp, None)
                } else {
                    let mut candidate = base_slug.clone();
                    let mut idx = 2usize;
                    loop {
                        let cand_root = format!("/{candidate}");
                        let cand_mp = join_mount_subpath(&base_mp, &candidate);
                        let mp_in_use = used_mps.contains(&cand_mp);
                        let non_empty_or_mounted = if cand_mp.exists() {
                            crate::fuse::is_mountpoint_in_mountinfo(&cand_mp, false)
                                || fs::read_dir(&cand_mp)
                                    .map(|mut it| it.next().is_some())
                                    .unwrap_or(false)
                        } else {
                            false
                        };
                        if !used_roots.contains(&cand_root)
                            && !mp_in_use
                            && !non_empty_or_mounted
                        {
                            let existed_before = cand_mp.exists();
                            let created = if existed_before {
                                None
                            } else {
                                Some(cand_mp.clone())
                            };
                            break (candidate, cand_mp, created);
                        }
                        candidate = format!("{base_slug}-{idx}");
                        idx += 1;
                    }
                };

                let root = format!("/{slug}");
                let prev_state = sessions_guard.get(&mount_id).map(|sess| {
                    let mut e = sess.entry.write().unwrap_or_else(|e| e.into_inner());
                    let prev = (
                        e.mount_point.clone(),
                        e.finder_root.clone(),
                        e.display_name.clone(),
                    );
                    e.mount_point = mp.clone();
                    e.finder_root = root.clone();
                    e.display_name = slug.clone();
                    prev
                });

                Ok((slug, mp, root, created_subdir, prev_state))
            },
        )
        .await
        .map_err(|e| WebControllerError::Internal(format!("分配挂载目录任务异常: {e}")))??;

        // If `session` was not yet registered in `self.sessions`, still reflect the reservation.
        let fallback_prev = if prev_entry_state.is_none() {
            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
            let prev = (
                e.mount_point.clone(),
                e.finder_root.clone(),
                e.display_name.clone(),
            );
            e.mount_point = mp.clone();
            e.finder_root = root.clone();
            e.display_name = slug.clone();
            Some(prev)
        } else {
            prev_entry_state
        };

        let mp_for_clean = mp.clone();
        let clean_res =
            tokio::task::spawn_blocking(move || crate::disk::cleanup_stale_fuse_mount(&mp_for_clean))
                .await
                .map_err(|e| WebControllerError::Internal(format!("自愈挂载目录任务异常: {e}")))?;

        if let Err(err) = clean_res {
            if let Some((prev_mp, prev_root, prev_display)) = fallback_prev {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.mount_point = prev_mp;
                e.finder_root = prev_root;
                e.display_name = prev_display;
            }
            return Err(WebControllerError::Conflict(err.to_string()));
        }

        let display_name = slug;
        Ok((mp, root, display_name, created_subdir))
    }

    async fn detach_and_clear_slot(
        &self,
        slot: AttachedDiskSlot,
        vm_arc: Option<&Arc<AsyncMutex<Option<QemuVm>>>>,
        pool_arc: Option<&Arc<AgentPool>>,
    ) -> Option<String> {
        let is_fast_slot = slot.slot_index.is_some();
        let serial_tag = slot.serial_tag.clone();
        let mut warning = None;
        if let Some(vm_mutex) = vm_arc {
            let vmg = vm_mutex.lock().await;
            if let Some(ref vm) = *vmg {
                if let Err(e) = vm.detach_target_disk(slot).await {
                    warning = Some(format!("热拔出虚拟槽位失败 ({serial_tag}): {e}"));
                }
            }
        }
        if is_fast_slot {
            if let Some(pool) = pool_arc {
                let req = ProbeDiskSlotRequest {
                    serial_tag,
                    clear_after_detach: true,
                };
                let _ = tokio::time::timeout(Duration::from_secs(3), pool.probe_disk_slot(&req))
                    .await;
            }
        }
        warning
    }

    async fn rollback_session(
        &self,
        session: &Arc<ManagedDiskSession>,
        err_msg: Option<String>,
        remove_from_map: bool,
    ) {
        if let Some(task) = session.stats_task.lock().await.take() {
            task.abort();
        }
        if let Some(mut fh) = session.fuse_handle.lock().await.take() {
            fh.set_shutting_down(true);
            let _ = fh.unmount().await;
        }
        *session.ro_session.write().unwrap_or_else(|e| e.into_inner()) = None;
        let disk_id = session
            .disk_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let vol_ids = session
            .vol_ids
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (vm_arc, pool_arc) = {
            let guard = self.shared_vm.lock().await;
            (
                guard.as_ref().map(|rt| Arc::clone(&rt.vm)),
                guard.as_ref().map(|rt| Arc::clone(&rt.pool)),
            )
        };
        if let (Some(did), Some(ref pool)) = (disk_id, pool_arc.as_ref()) {
            let req = UnmountDiskRequest {
                disk_id: did,
                vol_ids,
                force: true,
                eject: true,
            };
            let _ = tokio::time::timeout(GUEST_UNMOUNT_TIMEOUT, pool.unmount_disk(&req)).await;
        }
        if let Some(slot) = session.slot.lock().await.take() {
            if let Some(w) = self
                .detach_and_clear_slot(slot, vm_arc.as_ref(), pool_arc.as_ref())
                .await
            {
                warn!(mount_id = %session.mount_id, warning = %w, "回滚槽位警告");
            }
        }
        drop(session.target_lock.lock().await.take());
        if let Some(subdir) = session.auto_created_subdir.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_dir(&subdir);
            })
            .await;
        }

        if remove_from_map {
            self.sessions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.mount_id);
        } else if let Some(msg) = err_msg {
            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
            e.phase = SessionPhase::Error;
            e.stage = None;
            e.stage_detail = None;
            e.stage_pct = None;
            e.locked_devices.clear();
            e.error = Some(msg);
        }

        self.sync_snapshot_from_sessions().await;
        session.cleaned_up.store(true, Ordering::SeqCst);
        session.cleanup_done.notify_waiters();
        self.maybe_shutdown_shared_vm_if_empty(true).await;
    }

    fn find_native_ro_session_for_device(
        &self,
        dev_id: &str,
    ) -> Option<Arc<anymacfs_ro::RoDiskSession>> {
        let trimmed = dev_id.trim();
        let sessions: Vec<Arc<ManagedDiskSession>> = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut fallback = None;
        for sess in sessions {
            let Some(ro) = sess
                .ro_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            else {
                continue;
            };
            if trimmed.is_empty() {
                if fallback.is_none() {
                    fallback = Some(ro);
                }
            } else if ro
                .volumes()
                .iter()
                .any(|v| ro_volume_matches_filter(v, trimmed))
            {
                return Some(ro);
            }
        }
        if let Some(ro) = self
            .cli_ro_session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            if trimmed.is_empty()
                || ro
                    .volumes()
                    .iter()
                    .any(|v| ro_volume_matches_filter(v, trimmed))
            {
                return Some(ro);
            }
        }
        if trimmed.is_empty() {
            fallback
        } else {
            None
        }
    }

    /// Attempts to mount `session` using the pure-Rust VM-free read-only engine.
    /// Returns `Ok(None)` strictly when `allow_vm_fallback` is true and the engine
    /// returns `RoError::Unsupported` so `MountEngine::Auto` falls back seamlessly to VM.
    async fn try_mount_native_ro(
        &self,
        session: &Arc<ManagedDiskSession>,
        mount_cfg: &RuntimeConfig,
        target_str: &str,
        target_path: &Path,
        allow_vm_fallback: bool,
    ) -> Result<Option<()>, WebControllerError> {
        let mount_id = session.mount_id.clone();
        let runtime_mode = self.runtime_mode_label();

        {
            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
            e.engine = Some("native".to_string());
            e.disk_bus = Some("native-ro".to_string());
            e.read_only = true;
            e.stage = Some("probing_disk".to_string());
            e.stage_detail = Some("正在使用原生只读引擎识别分区与卷（免虚拟机）...".to_string());
            e.stage_pct = Some(30);
        }
        self.sync_snapshot_from_sessions().await;

        let ro_open_opts = build_ro_open_options(mount_cfg)
            .map_err(|e| WebControllerError::BadRequest(e.to_string()))?;
        let has_inline_secret =
            ro_open_opts.passphrase.is_some() || ro_open_opts.key_file.is_some();
        let open_path = target_path.to_path_buf();
        let open_res = tokio::task::spawn_blocking(move || {
            anymacfs_ro::RoDiskSession::open(&open_path, &ro_open_opts)
        })
        .await
        .map_err(|e| WebControllerError::Internal(format!("原生只读引擎任务异常: {e}")))?;

        let ro_session = match open_res {
            Ok(s) => Arc::new(s),
            Err(anymacfs_ro::RoError::Unsupported(reason)) if allow_vm_fallback => {
                let msg = format!(
                    "原生只读引擎不支持当前镜像/特性 ({reason})，正在自动回退到 macOS 虚拟机"
                );
                warn!(mount_id = %mount_id, target = %target_str, reason = %reason, "{msg}");
                if let Some(state) = self.web_state.get() {
                    state.push_log(msg).await;
                }
                return Ok(None);
            }
            Err(anymacfs_ro::RoError::Unsupported(reason)) => {
                return Err(WebControllerError::BadRequest(reason));
            }
            Err(anymacfs_ro::RoError::WrongPassword) => {
                return Err(WebControllerError::Unauthorized(
                    "密码错误，加密卷解锁失败".to_string(),
                ));
            }
            Err(e) => {
                return Err(WebControllerError::Internal(map_ro_error(e).to_string()));
            }
        };

        *session.ro_session.write().unwrap_or_else(|e| e.into_inner()) =
            Some(Arc::clone(&ro_session));

        if session.cancel_flag.load(Ordering::SeqCst) {
            self.rollback_session(session, None, true).await;
            return Ok(Some(()));
        }

        // Handle locked FileVault volumes in native RO mode (never boots QEMU).
        let mut skip_locked_volumes = false;
        let all_vols = ro_session.volumes();
        let locked_vols: Vec<anymacfs_ro::RoVolumeInfo> =
            collect_locked_ro_volumes(&all_vols, mount_cfg.volume.as_deref())
                .into_iter()
                .cloned()
                .collect();
        if !locked_vols.is_empty() {
            if has_inline_secret {
                return Err(WebControllerError::Unauthorized(format!(
                    "FileVault 加密卷 ({}) 解锁失败：密码错误或未能解锁",
                    locked_vols[0].dev_id
                )));
            }

            let build_preview = |vols: &[anymacfs_ro::RoVolumeInfo]| -> (Vec<String>, Vec<MountedVolumeStatus>) {
                let locked_now: Vec<&anymacfs_ro::RoVolumeInfo> =
                    collect_locked_ro_volumes(vols, mount_cfg.volume.as_deref());
                let locked_devs: Vec<String> =
                    locked_now.iter().map(|v| v.dev_id.clone()).collect();
                let filter = mount_cfg
                    .volume
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let mut statuses: Vec<MountedVolumeStatus> = vols
                    .iter()
                    .filter(|v| match filter {
                        Some(f) => ro_volume_matches_filter(v, f),
                        None => !lifecycle::is_system_apfs_role(&v.role),
                    })
                    .map(|v| MountedVolumeStatus {
                        vol_id: v.vol_id,
                        mount_id: Some(mount_id.clone()),
                        target: Some(target_str.to_string()),
                        mount_point: Some(mount_cfg.mount_point.clone()),
                        finder_path: None,
                        read_only: true,
                        can_toggle_read_only: false,
                        name: v.name.clone(),
                        uuid: v.uuid.clone(),
                        dev: v.dev_id.clone(),
                        fs_type: v.fs_type.clone(),
                        role: v.role.clone(),
                        encrypted: v.encrypted,
                        locked: v.locked,
                        mount_subpath: "/".to_string(),
                        capacity_bytes: v.capacity_bytes,
                        free_bytes: v.free_bytes,
                    })
                    .collect();
                statuses.sort_by_key(|v| (!v.locked, v.dev.clone()));
                (locked_devs, statuses)
            };

            let (locked_devs, preview_statuses) = build_preview(&all_vols);
            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.phase = SessionPhase::Locked;
                e.locked_devices = locked_devs;
                e.volumes = preview_statuses;
                e.stage = Some("waiting_unlock".to_string());
                e.stage_detail = Some("这块硬盘已加密，请输入密码解锁（原生只读模式）".to_string());
                e.stage_pct = Some(60);
            }
            self.sync_snapshot_from_sessions().await;

            loop {
                let notified = session.unlock_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if session.cancel_flag.load(Ordering::SeqCst) {
                    self.rollback_session(session, None, true).await;
                    return Ok(Some(()));
                }
                if session.skip_locked_flag.load(Ordering::SeqCst) {
                    let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                    e.phase = SessionPhase::Booting;
                    e.locked_devices.clear();
                    e.volumes.clear();
                    skip_locked_volumes = true;
                    break;
                }
                notified.await;
                if session.cancel_flag.load(Ordering::SeqCst) {
                    self.rollback_session(session, None, true).await;
                    return Ok(Some(()));
                }
                if session.skip_locked_flag.load(Ordering::SeqCst) {
                    let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                    e.phase = SessionPhase::Booting;
                    e.locked_devices.clear();
                    e.volumes.clear();
                    skip_locked_volumes = true;
                    break;
                }
                let latest = ro_session.volumes();
                if collect_locked_ro_volumes(&latest, mount_cfg.volume.as_deref()).is_empty() {
                    let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                    e.phase = SessionPhase::Booting;
                    e.locked_devices.clear();
                    e.volumes.clear();
                    break;
                }
                let (locked_devs, preview_statuses) = build_preview(&latest);
                {
                    let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                    e.locked_devices = locked_devs;
                    e.volumes = preview_statuses;
                }
                self.sync_snapshot_from_sessions().await;
            }
        }

        if session.cancel_flag.load(Ordering::SeqCst) {
            self.rollback_session(session, None, true).await;
            return Ok(Some(()));
        }

        let vfs_opts = ro_vfs_options_from_cfg(mount_cfg);
        let vol_filter = mount_cfg
            .volume
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if skip_locked_volumes
            && !ro_session.volumes().iter().any(|v| {
                !v.locked
                    && vol_filter
                        .as_deref()
                        .is_none_or(|f| ro_volume_matches_filter(v, f))
            })
        {
            return Err(WebControllerError::BadRequest(
                "这块硬盘全部内容均已加密，请输入密码解锁，或取消连接".to_string(),
            ));
        }

        self.set_session_stage(
            session,
            "starting_fuse",
            "正在挂载原生只读 FUSE 文件系统...",
            85,
        )
        .await;

        let sess_build = Arc::clone(&ro_session);
        let vfs = tokio::task::spawn_blocking(move || {
            sess_build.build_vfs(vol_filter.as_deref(), vfs_opts)
        })
        .await
        .map_err(|e| WebControllerError::Internal(format!("构建只读 VFS 任务异常: {e}")))?
        .map_err(|e| WebControllerError::Internal(map_ro_error(e).to_string()))?;
        let vfs = Arc::new(vfs);

        let mounted_volumes: Vec<anymacfs_proto::control::MountedVolume> = vfs
            .volumes()
            .iter()
            .map(ro_volume_to_mounted_volume)
            .collect();

        let base_slug = if mounted_volumes.len() == 1 && !mounted_volumes[0].name.trim().is_empty()
        {
            sanitize_mount_slug(&mounted_volumes[0].name)
        } else if target_path.extension().is_some() {
            target_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.trim().is_empty())
                .map(sanitize_mount_slug)
                .unwrap_or_else(|| sanitize_mount_slug(&derive_target_display_name(target_str)))
        } else {
            resolve_host_block_display_name(target_str)
                .map(|s| sanitize_mount_slug(&s))
                .unwrap_or_else(|| sanitize_mount_slug(&derive_target_display_name(target_str)))
        };

        let (host_mp, finder_root, display_name, created_subdir) = self
            .allocate_unique_mount_point_for_slug(session, &mount_cfg.mount_point, &base_slug)
            .await?;
        *session.auto_created_subdir.lock().await = created_subdir;

        let mut effective_fuse_cfg = mount_cfg.clone();
        effective_fuse_cfg.mount_point = host_mp.clone();
        effective_fuse_cfg.read_only = true;
        let fuse_cfg = FuseMountConfig::from_runtime_config(&effective_fuse_cfg);
        let handle = mount_and_serve_ro(fuse_cfg, Arc::clone(&vfs), &mounted_volumes)
            .await
            .map_err(|e| WebControllerError::Internal(format!("挂载原生只读 FUSE 失败: {e}")))?;

        let adapter = FuseSessionAdapter {
            handle,
            ctx_shutting_down: Arc::new(AtomicBool::new(false)),
        };
        let stats_reader = adapter.stats_reader();
        let routed = adapter.routed_subpaths();
        let vol_statuses: Vec<MountedVolumeStatus> = mounted_volumes
            .iter()
            .map(|v| {
                let subpath = routed
                    .iter()
                    .find(|(id, _)| *id == v.vol_id)
                    .map(|(_, p)| p.clone())
                    .unwrap_or_else(|| {
                        if mounted_volumes.len() == 1 {
                            "/".to_string()
                        } else {
                            format!("/{}", v.name)
                        }
                    });
                let finder_path = if mounted_volumes.len() == 1 || subpath == "/" {
                    finder_root.clone()
                } else {
                    format!("{finder_root}/{}", subpath.trim_start_matches('/'))
                };
                let vol_mount_point = if mounted_volumes.len() == 1 || subpath == "/" {
                    host_mp.clone()
                } else {
                    join_mount_subpath(&host_mp, &subpath)
                };
                MountedVolumeStatus {
                    vol_id: v.vol_id,
                    mount_id: Some(mount_id.clone()),
                    target: Some(target_str.to_string()),
                    mount_point: Some(vol_mount_point),
                    finder_path: Some(finder_path),
                    read_only: true,
                    can_toggle_read_only: false,
                    name: v.name.clone(),
                    uuid: v.uuid.clone(),
                    dev: v.dev_id.clone(),
                    fs_type: v.fs_type.clone(),
                    role: v.role.clone(),
                    encrypted: false,
                    locked: false,
                    mount_subpath: subpath,
                    capacity_bytes: v.capacity_bytes,
                    free_bytes: v.free_bytes,
                }
            })
            .collect();

        *session.fuse_handle.lock().await = Some(Box::new(adapter));

        {
            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
            e.phase = SessionPhase::Mounted;
            e.engine = Some("native".to_string());
            e.disk_bus = Some("native-ro".to_string());
            e.display_name = display_name;
            e.mount_point = host_mp.clone();
            e.finder_root = finder_root.clone();
            e.host_usage_hint = Some(format_host_usage_hint_for_mode(runtime_mode, &host_mp, true));
            e.read_only = true;
            e.locked_devices.clear();
            e.stage = None;
            e.stage_detail = None;
            e.stage_pct = None;
            e.error = None;
            e.volumes = vol_statuses;
        }
        self.sync_snapshot_from_sessions().await;

        if let Some(reader) = stats_reader {
            let weak_ctrl = self.self_weak.get().cloned().unwrap_or_default();
            let sess_bg = Arc::clone(session);
            let task = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    if sess_bg.cleaned_up.load(Ordering::SeqCst) {
                        break;
                    }
                    let st = reader();
                    {
                        let mut e = sess_bg.entry.write().unwrap_or_else(|e| e.into_inner());
                        if e.phase != SessionPhase::Mounted {
                            break;
                        }
                        e.stats = st;
                    }
                    if let Some(ctrl) = weak_ctrl.upgrade() {
                        ctrl.sync_snapshot_from_sessions().await;
                    } else {
                        break;
                    }
                }
            });
            *session.stats_task.lock().await = Some(task);
        }

        info!(
            mount_id = %mount_id,
            target = %target_str,
            mount_point = %host_mp.display(),
            finder_root = %finder_root,
            engine = "native",
            volumes = mounted_volumes.len(),
            snapshot = ?mount_cfg.snapshot,
            "原生只读挂载完成（免虚拟机）"
        );
        Ok(Some(()))
    }

    async fn unmount_one_session(
        &self,
        session: Arc<ManagedDiskSession>,
        force: bool,
    ) -> (bool, Vec<String>) {
        let initial_phase = session.entry.read().unwrap_or_else(|e| e.into_inner()).phase;
        if initial_phase == SessionPhase::Error {
            drop(session.target_lock.lock().await.take());
            if let Some(subdir) = session.auto_created_subdir.lock().await.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = fs::remove_dir(&subdir);
                })
                .await;
            }
            self.sessions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.mount_id);
            self.sync_snapshot_from_sessions().await;
            return (true, Vec::new());
        }

        if matches!(initial_phase, SessionPhase::Booting | SessionPhase::Locked)
            || session.cancel_flag.load(Ordering::SeqCst)
        {
            session.cancel_flag.store(true, Ordering::SeqCst);
            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.phase = SessionPhase::Unmounting;
                e.stage = Some("cancelling".to_string());
                e.stage_detail = Some("正在取消挂载并释放设备...".to_string());
                e.stage_pct = Some(50);
                e.locked_devices.clear();
            }
            self.sync_snapshot_from_sessions().await;
            session.unlock_notify.notify_waiters();
            if !session.cleaned_up.load(Ordering::SeqCst) {
                let _ = tokio::time::timeout(Duration::from_secs(45), async {
                    loop {
                        let notified = session.cleanup_done.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if session.cleaned_up.load(Ordering::SeqCst) {
                            break;
                        }
                        notified.await;
                    }
                })
                .await;
            }
            self.sessions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session.mount_id);
            self.sync_snapshot_from_sessions().await;
            return (true, Vec::new());
        }

        let _um_guard = session.unmount_lock.lock().await;
        if !self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&session.mount_id)
        {
            return (true, Vec::new());
        }

        let mut warnings = Vec::new();
        let mp = {
            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
            e.phase = SessionPhase::Unmounting;
            e.stage = Some("syncing_cache".to_string());
            e.stage_detail = Some("正在将缓存数据安全刷入硬盘...".to_string());
            e.stage_pct = Some(25);
            e.mount_point.clone()
        };
        self.sync_snapshot_from_sessions().await;

        let vol_ids = session
            .vol_ids
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let disk_id = session
            .disk_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (vm_arc, pool_arc) = {
            let guard = self.shared_vm.lock().await;
            (
                guard.as_ref().map(|rt| Arc::clone(&rt.vm)),
                guard.as_ref().map(|rt| Arc::clone(&rt.pool)),
            )
        };

        // 1. Freeze new FUSE writes & flush guest page cache strictly for this disk's vol_ids.
        if let Some(ref fh) = *session.fuse_handle.lock().await {
            fh.set_shutting_down(true);
        }
        if !vol_ids.is_empty() {
            if let Some(ref pool) = pool_arc {
                match tokio::time::timeout(GUEST_SYNC_TIMEOUT, pool.sync_volumes(&vol_ids)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warnings.push(format!("刷新卷缓存警告: {e}")),
                    Err(_) => warnings.push("刷新卷缓存超时 (10s)".to_string()),
                }
            }
        }

        // 2. Unmount this disk's Linux FUSE mountpoint.
        self.set_session_stage(&session, "unmounting_fuse", "正在卸载本地挂载目录...", 50)
            .await;
        if let Some(mut fh) = session.fuse_handle.lock().await.take() {
            if let Err(e) = fh.unmount().await {
                warnings.push(format!("FUSE 卸载警告: {e}"));
                let _ = unmount_fuse_mountpoint(&mp).await;
            }
        } else {
            let _ = unmount_fuse_mountpoint(&mp).await;
        }

        // 3. Unmount / eject ONLY this disk inside macOS Recovery.
        self.set_session_stage(&session, "ejecting_apfs", "正在安全弹出 macOS 卷...", 75)
            .await;
        if let (Some(did), Some(ref pool)) = (disk_id, pool_arc.as_ref()) {
            let req = UnmountDiskRequest {
                disk_id: did.clone(),
                vol_ids: vol_ids.clone(),
                force,
                eject: true,
            };
            match tokio::time::timeout(GUEST_UNMOUNT_TIMEOUT, pool.unmount_disk(&req)).await {
                Ok(Ok(resp)) => {
                    warnings.extend(resp.warnings);
                }
                Ok(Err(e)) if !force => {
                    warn!(mount_id = %session.mount_id, error = %e, "普通卸载卷失败，重试 force=true");
                    let force_req = UnmountDiskRequest {
                        disk_id: did,
                        vol_ids,
                        force: true,
                        eject: true,
                    };
                    match tokio::time::timeout(
                        GUEST_UNMOUNT_TIMEOUT,
                        pool.unmount_disk(&force_req),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => warnings.extend(resp.warnings),
                        Ok(Err(fe)) => warnings.push(format!("强制弹出 macOS 卷失败: {fe}")),
                        Err(_) => warnings.push("强制弹出 macOS 卷超时".to_string()),
                    }
                }
                Ok(Err(e)) => warnings.push(format!("弹出 macOS 卷失败: {e}")),
                Err(_) if !force => {
                    let force_req = UnmountDiskRequest {
                        disk_id: did,
                        vol_ids,
                        force: true,
                        eject: true,
                    };
                    let _ = tokio::time::timeout(
                        GUEST_UNMOUNT_TIMEOUT,
                        pool.unmount_disk(&force_req),
                    )
                    .await;
                    warnings.push("弹出 macOS 卷超时，已尝试强制卸载".to_string());
                }
                Err(_) => warnings.push("弹出 macOS 卷超时".to_string()),
            }
        }

        // 4. Detach QEMU slot & clear stale XNU slices for virtio-blk fast slots.
        self.set_session_stage(&session, "detaching_disk", "正在分离虚拟硬盘通道...", 88)
            .await;
        if let Some(slot) = session.slot.lock().await.take() {
            if let Some(w) = self
                .detach_and_clear_slot(slot, vm_arc.as_ref(), pool_arc.as_ref())
                .await
            {
                warnings.push(w);
            }
        }

        // 5. Release native RO session, target flock, and auto-created empty mount subdir.
        *session.ro_session.write().unwrap_or_else(|e| e.into_inner()) = None;
        drop(session.target_lock.lock().await.take());
        if let Some(subdir) = session.auto_created_subdir.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_dir(&subdir);
            })
            .await;
        }

        // 6. Stop per-disk stats task and remove from active map.
        if let Some(task) = session.stats_task.lock().await.take() {
            task.abort();
        }
        session.cleaned_up.store(true, Ordering::SeqCst);
        session.cleanup_done.notify_waiters();
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session.mount_id);
        self.sync_snapshot_from_sessions().await;

        (true, warnings)
    }

    async fn shutdown_active_on_exit(&self) {
        let coord = self
            .coordinator
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(c) = coord {
            c.request_shutdown("Web 服务进程收到退出信号");
            let _ = c.wait_shutdown_completed(Duration::from_secs(45)).await;
        }
        let _ = self
            .unmount(UnmountParams {
                mount_id: None,
                target: None,
                all: true,
                force: false,
                stop_vm: true,
            })
            .await;
    }
}

struct WebLifecycleObserver {
    base_cfg: RuntimeConfig,
    web_mode: bool,
    web_state: Option<WebAppState>,
    coordinator: Arc<RwLock<Option<Arc<ShutdownCoordinator>>>>,
    pool: Arc<RwLock<Option<Arc<AgentPool>>>>,
    ro_session: Arc<RwLock<Option<Arc<anymacfs_ro::RoDiskSession>>>>,
    session_gen: Arc<AtomicU64>,
    expected_gen: u64,
}

impl LifecycleObserver for WebLifecycleObserver {
    fn on_coordinator(&self, coordinator: Arc<ShutdownCoordinator>) {
        *self
            .coordinator
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(coordinator);
    }

    fn on_status_changed(&self, status: CtrlStatusResponse) {
        if self.session_gen.load(Ordering::SeqCst) != self.expected_gen {
            return;
        }
        let Some(ref state) = self.web_state else {
            return;
        };
        let is_idle = status.phase == SessionPhase::Idle;
        let updated = if let Ok(mut snap) = state.snapshot.try_write() {
            if is_idle && self.web_mode {
                snap.reset_to_idle(&self.base_cfg);
            } else {
                snap.apply_ctrl_status(status.clone());
            }
            true
        } else {
            false
        };
        if !updated {
            let state = state.clone();
            let base_cfg = self.base_cfg.clone();
            let web_mode = self.web_mode;
            let session_gen = Arc::clone(&self.session_gen);
            let expected_gen = self.expected_gen;
            tokio::spawn(async move {
                let mut snap = state.snapshot.write().await;
                if session_gen.load(Ordering::SeqCst) != expected_gen {
                    return;
                }
                if is_idle && web_mode {
                    snap.reset_to_idle(&base_cfg);
                } else {
                    snap.apply_ctrl_status(status);
                }
            });
        }
    }

    fn on_agent_pool_ready(&self, pool: Arc<AgentPool>) {
        if self.session_gen.load(Ordering::SeqCst) != self.expected_gen {
            return;
        }
        *self.pool.write().unwrap_or_else(|e| e.into_inner()) = Some(pool);
    }

    fn on_agent_pool_closed(&self) {
        *self.pool.write().unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .coordinator
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn on_ro_session_ready(&self, session: Arc<anymacfs_ro::RoDiskSession>) {
        if self.session_gen.load(Ordering::SeqCst) != self.expected_gen {
            return;
        }
        *self.ro_session.write().unwrap_or_else(|e| e.into_inner()) = Some(session);
    }

    fn on_ro_session_closed(&self) {
        *self.ro_session.write().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(unix)]
fn ensure_peer_mount_base_dir(base: &Path, uid: u32, gid: u32) {
    if unsafe { libc::geteuid() } != 0 || uid == 0 {
        return;
    }
    let existed = base.exists();
    if !existed && fs::create_dir_all(base).is_ok() {
        if let Ok(c_path) = std::ffi::CString::new(base.as_os_str().as_encoded_bytes()) {
            unsafe {
                let _ = libc::lchown(c_path.as_ptr(), uid as libc::uid_t, gid as libc::gid_t);
            }
        }
    }
}

pub(crate) fn collect_scan_extra_paths(base_cfg: &RuntimeConfig) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut scan_dirs: Vec<PathBuf> = vec![PathBuf::from("/disks")];
    if let Ok(extra_dirs) = std::env::var("ANYMACFS_SCAN_DIRS") {
        for part in extra_dirs.split(':').map(str::trim).filter(|s| !s.is_empty()) {
            scan_dirs.push(PathBuf::from(part));
        }
    }
    if let Some(ref target) = base_cfg.target {
        let tp = PathBuf::from(target);
        if tp.is_file() {
            paths.push(tp);
        }
    }
    for dir in scan_dirs {
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut dir_files = Vec::new();
            for entry in entries.filter_map(|e| e.ok()) {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(
                    ext.as_str(),
                    "img" | "raw" | "qcow2" | "dmg" | "vmdk" | "vhdx" | "vhd" | "iso" | "cdr" | "bin" | "dd"
                ) {
                    dir_files.push(p);
                }
            }
            dir_files.sort();
            paths.extend(dir_files);
        }
    }
    paths
}

fn resolve_auto_apple_disk() -> Result<String> {
    let disks = list_disks(&[]).context("自动扫描外置 Mac 硬盘失败")?;
    let candidates: Vec<&DiscoveredDisk> = disks
        .iter()
        .filter(|d| d.has_apple_fs && !disk::is_host_system_disk(&d.path))
        .collect();
    match candidates.as_slice() {
        [] => bail!("未检测到外置 Mac (APFS/HFS+) 硬盘，请先插入硬盘或运行 `anymacfs` 打开图形控制台"),
        [single] => {
            info!(target = %single.path, "自动匹配到唯一外置 Mac 硬盘");
            Ok(single.path.clone())
        }
        many => {
            let list = many
                .iter()
                .map(|d| format!("{} ({})", d.path, d.model.as_deref().unwrap_or(&d.name)))
                .collect::<Vec<_>>()
                .join(", ");
            bail!("检测到多块外置 Mac 硬盘 ({list})，请指定目标路径或运行 `anymacfs` 在网页中选择");
        }
    }
}

fn format_disk_vendor_model(
    vendor: Option<&str>,
    model: Option<&str>,
    fallback_name: &str,
) -> String {
    let v = vendor.map(str::trim).filter(|s| !s.is_empty());
    let m = model.map(str::trim).filter(|s| !s.is_empty());
    let v_clean = v.filter(|vendor_str| {
        if m.is_none() {
            return true;
        }
        !matches!(
            vendor_str.to_ascii_uppercase().as_str(),
            "ATA" | "SCSI" | "GENERIC" | "UNKNOWN"
        )
    });
    match (v_clean, m) {
        (Some(vs), Some(ms)) => {
            if ms.len() >= vs.len() && ms[..vs.len()].eq_ignore_ascii_case(vs) {
                ms.to_string()
            } else {
                format!("{vs} {ms}")
            }
        }
        (None, Some(ms)) => ms.to_string(),
        (Some(vs), None) => vs.to_string(),
        (None, None) => fallback_name.to_string(),
    }
}

fn map_discovered_to_host_disk(d: DiscoveredDisk) -> HostDiskInfo {
    let mounted_on_host = check_host_mount_conflicts(&d.path, false, false).is_err();
    let is_system_disk = disk::is_host_system_disk(&d.path);
    let kind = d.kind.kind_str().to_string();

    let model = format_disk_vendor_model(d.vendor.as_deref(), d.model.as_deref(), &d.name);

    let partitions = d
        .partitions
        .into_iter()
        .map(|p| {
            let encrypted = p.encrypted.unwrap_or_else(|| {
                p.apfs_info
                    .as_ref()
                    .is_some_and(|a| (a.nx_flags & 0x4) != 0)
            });
            HostPartitionInfo {
                index: p.index,
                name: p.name.unwrap_or_default(),
                type_guid: p.type_guid.unwrap_or_default(),
                fs_type: p.fs_label,
                start_lba: p.start_lba,
                size_bytes: p.size_bytes,
                encrypted,
            }
        })
        .collect();

    let effective_ro = d.read_only || d.format_read_only;
    let recommended_mount_cmd = if d.unsupported_reason.is_some() {
        String::new()
    } else {
        d.mount_command.unwrap_or_else(|| {
            if effective_ro {
                format!("anymacfs mount --read-only {} /mnt/apfs", d.path)
            } else {
                format!("anymacfs mount {} /mnt/apfs", d.path)
            }
        })
    };

    let logical_sector_size = d.sector_size;
    let physical_sector_size = d.physical_sector_size.max(d.sector_size);
    let is_4kn = d.is_4kn;
    let usb_external = d.usb_external;

    HostDiskInfo {
        path: d.path,
        kind,
        size_bytes: d.size_bytes,
        model,
        removable: d.removable,
        read_only: effective_ro,
        mounted_on_host,
        is_system_disk,
        has_apple_fs: d.has_apple_fs,
        is_4kn,
        usb_external,
        access_denied: d.access_denied,
        logical_sector_size,
        physical_sector_size,
        partitions,
        recommended_mount_cmd,
        format_label: d.format_label,
        format_detail: d.format_detail,
        format_read_only: d.format_read_only,
        unsupported_reason: d.unsupported_reason,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetExistence {
    Exists,
    NotFound,
    PermissionDenied,
    OtherError,
}

/// Classifies `try_exists` results without collapsing `PermissionDenied` into `NotFound`,
/// so Windows `\\.\PhysicalDriveN` and restricted block devices reach the actionable permission path.
pub(crate) fn classify_try_exists_result(res: std::io::Result<bool>) -> TargetExistence {
    match res {
        Ok(true) => TargetExistence::Exists,
        Ok(false) => TargetExistence::NotFound,
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => TargetExistence::NotFound,
        Err(ref e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            TargetExistence::PermissionDenied
        }
        Err(_) => TargetExistence::OtherError,
    }
}

impl MountController for LiveWebController {
    fn list_disks(&self) -> BoxFuture<'_, Result<DiskListResult, WebControllerError>> {
        Box::pin(async move {
            let extra_paths = collect_scan_extra_paths(&self.base_cfg);
            let discovered = tokio::task::spawn_blocking(move || list_disks(&extra_paths))
                .await
                .map_err(|e| WebControllerError::Internal(format!("磁盘扫描任务失败: {e}")))?
                .map_err(|e| WebControllerError::Internal(format!("扫描磁盘失败: {e}")))?;

            let disks = discovered
                .into_iter()
                .map(map_discovered_to_host_disk)
                .collect();

            let pool_opt = self.current_pool();
            let guest_disks = if let Some(pool) = pool_opt {
                pool.list_disks().await.ok()
            } else {
                None
            };

            Ok(DiskListResult { disks, guest_disks })
        })
    }

    fn mount(&self, params: MountParams) -> BoxFuture<'_, Result<(), WebControllerError>> {
        let mount_id = format!(
            "m-{}",
            self.next_mount_seq.fetch_add(1, Ordering::Relaxed)
        );
        self.mount_with_id(mount_id, params)
    }

    fn mount_with_id(
        &self,
        mount_id: String,
        params: MountParams,
    ) -> BoxFuture<'_, Result<(), WebControllerError>> {
        Box::pin(async move {
            let explicit_mp_opt = params.mount_point.clone();
            let explicit_mount_point = explicit_mp_opt
                .as_ref()
                .is_some_and(|mp| mp != &self.base_cfg.mount_point);
            let auto_unmount_host = params.auto_unmount_host_conflicts;
            let mount_cfg = self.build_mount_cfg(params)?;
            let read_only_partitions = mount_cfg.read_only_partitions.clone();
            let read_only_volumes = mount_cfg.read_only_volumes.clone();
            let target_str = mount_cfg
                .target
                .clone()
                .ok_or_else(|| WebControllerError::BadRequest("请求参数 target 不能为空".to_string()))?;
            let target_path = PathBuf::from(&target_str);
            let canon_target = canonical_target_string(&target_str).await;

            if classify_try_exists_result(tokio::fs::try_exists(&target_path).await)
                == TargetExistence::NotFound
            {
                return Err(WebControllerError::BadRequest(format!(
                    "目标磁盘或镜像不存在: {}",
                    target_path.display()
                )));
            }

            let detected_fmt = match tokio::task::spawn_blocking({
                let p = target_path.clone();
                move || crate::disk::format::probe_image_format(&p)
            })
            .await
            {
                Ok(Ok(fmt)) => fmt,
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(WebControllerError::Forbidden(format!(
                        "无权访问 {}（权限不足）。请确保 AnyMacFS 后台服务正在运行，或以管理员权限启动。",
                        target_path.display()
                    )));
                }
                Ok(Err(e)) => {
                    return Err(WebControllerError::BadRequest(format!(
                        "无法读取目标磁盘或镜像 {}: {e}",
                        target_path.display()
                    )));
                }
                Err(e) => {
                    return Err(WebControllerError::Internal(format!(
                        "镜像格式探测任务异常: {e}"
                    )));
                }
            };
            if !detected_fmt.supported {
                let reason = detected_fmt
                    .unsupported_reason
                    .unwrap_or_else(|| format!("不支持的镜像格式: {}", target_path.display()));
                return Err(WebControllerError::BadRequest(reason));
            }
            let effective_ro = mount_cfg.read_only
                || mount_cfg.snapshot.is_some()
                || detected_fmt.force_read_only;

            // Pre-flight permission check before registering session state or booting QEMU.
            let preflight_path = target_path.clone();
            let preflight_ro = effective_ro;
            let preflight_res = tokio::task::spawn_blocking(move || {
                match std::fs::OpenOptions::new()
                    .read(true)
                    .write(!preflight_ro)
                    .open(&preflight_path)
                {
                    Ok(_) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        Err(format!(
                            "无权访问 {}（权限不足）。请确保 AnyMacFS 后台服务正在运行，或以管理员权限启动。",
                            preflight_path.display()
                        ))
                    }
                    Err(e) if !preflight_ro && is_rofs_io_error(&e) => {
                        // Hardware read-only device: verify read access succeeds.
                        match std::fs::OpenOptions::new().read(true).open(&preflight_path) {
                            Ok(_) => Ok(()),
                            Err(re) if re.kind() == std::io::ErrorKind::PermissionDenied => {
                                Err(format!(
                                    "无权读取 {}（权限不足）。请确保 AnyMacFS 后台服务正在运行，或以管理员权限启动。",
                                    preflight_path.display()
                                ))
                            }
                            Err(_) => Ok(()),
                        }
                    }
                    Err(_) => Ok(()),
                }
            })
            .await
            .map_err(|e| WebControllerError::Internal(format!("权限预检任务异常: {e}")))?;
            if let Err(msg) = preflight_res {
                return Err(WebControllerError::Forbidden(msg));
            }

            // Defense-in-depth duplicate target check inside controller.
            let initial_display = resolve_host_block_display_name(&target_str)
                .unwrap_or_else(|| derive_target_display_name(&target_str));
            let runtime_mode = self.runtime_mode_label();
            let session = Arc::new(ManagedDiskSession {
                mount_id: mount_id.clone(),
                canon_target: canon_target.clone(),
                explicit_mount_point,
                slot: AsyncMutex::new(None),
                disk_id: RwLock::new(None),
                vol_ids: RwLock::new(Vec::new()),
                ro_session: RwLock::new(None),
                fuse_handle: AsyncMutex::new(None),
                target_lock: AsyncMutex::new(None),
                auto_created_subdir: AsyncMutex::new(None),
                unlock_notify: Arc::new(Notify::new()),
                cancel_flag: Arc::new(AtomicBool::new(false)),
                skip_locked_flag: Arc::new(AtomicBool::new(false)),
                cleanup_done: Arc::new(Notify::new()),
                cleaned_up: AtomicBool::new(false),
                unmount_lock: AsyncMutex::new(()),
                stats_task: AsyncMutex::new(None),
                entry: RwLock::new(MountedDiskEntry {
                    mount_id: mount_id.clone(),
                    canon_target: canon_target.clone(),
                    slot_serial: None,
                    engine: None,
                    disk_bus: Some(mount_cfg.disk_bus.resolve_effective().as_str().to_string()),
                    phase: SessionPhase::Booting,
                    target: target_str.clone(),
                    display_name: initial_display.clone(),
                    mount_point: mount_cfg.mount_point.clone(),
                    finder_root: format!("/{initial_display}"),
                    host_usage_hint: Some(format_host_usage_hint_for_mode(
                        runtime_mode,
                        &mount_cfg.mount_point,
                        effective_ro,
                    )),
                    read_only: effective_ro,
                    ignore_permissions: mount_cfg.ignore_permissions,
                    active_snapshot: mount_cfg.snapshot.clone(),
                    locked_devices: Vec::new(),
                    stage: Some("checking_safety".to_string()),
                    stage_detail: Some("正在检查磁盘锁与安全状态...".to_string()),
                    stage_pct: Some(5),
                    volumes: Vec::new(),
                    stats: IoStatsSnapshot::default(),
                    error: None,
                }),
            });

            {
                let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
                let duplicate = map.values().any(|s| {
                    if s.mount_id == mount_id {
                        return false;
                    }
                    let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                    e.phase != SessionPhase::Error
                        && (s.canon_target == canon_target || e.target == target_str)
                });
                if duplicate {
                    return Err(WebControllerError::Conflict(
                        "该硬盘或镜像已在挂载列表中".to_string(),
                    ));
                }
                map.retain(|_, s| {
                    let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                    !(e.phase == SessionPhase::Error
                        && (s.canon_target == canon_target || e.target == target_str))
                });
                map.insert(mount_id.clone(), Arc::clone(&session));
            }
            self.sync_snapshot_from_sessions().await;

            // Step 1: Acquire target flock & host mount conflict check (off Tokio workers).
            let cache_dir_lk = mount_cfg.cache_dir.clone();
            let target_lk = target_str.clone();
            let allow_shared_ro = mount_cfg.allow_shared_ro;
            let lock_res = tokio::task::spawn_blocking(move || {
                let guard = crate::disk::acquire_target_lock(
                    &cache_dir_lk,
                    &target_lk,
                    effective_ro,
                    allow_shared_ro,
                )?;
                let auto_unmounted = if auto_unmount_host {
                    crate::disk::resolve_host_mount_conflicts(
                        &target_lk,
                        effective_ro,
                        allow_shared_ro,
                    )?
                } else {
                    crate::disk::check_host_mount_conflicts(
                        &target_lk,
                        effective_ro,
                        allow_shared_ro,
                    )?;
                    Vec::new()
                };
                Ok::<_, crate::disk::DiskSafetyError>((guard, auto_unmounted))
            })
            .await
            .map_err(|e| WebControllerError::Internal(format!("安全锁检查任务异常: {e}")));

            let (mut lock_guard, auto_unmounted) = match lock_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(crate::disk::DiskSafetyError::HostMountBusy {
                    detail,
                    busy_processes,
                    ..
                })) => {
                    self.rollback_session(&session, Some(detail.clone()), false)
                        .await;
                    return Err(WebControllerError::MountBusy {
                        message: detail,
                        busy_processes,
                    });
                }
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    self.rollback_session(&session, Some(msg.clone()), false)
                        .await;
                    return Err(WebControllerError::Conflict(msg));
                }
                Err(e) => {
                    self.rollback_session(&session, Some(e.to_string()), false)
                        .await;
                    return Err(e);
                }
            };
            if !auto_unmounted.is_empty() {
                let summary: Vec<String> = auto_unmounted
                    .iter()
                    .map(|u| format!("{} ({}, {})", u.source, u.mount_point, u.fstype))
                    .collect();
                let msg = format!("已自动安全卸载宿主机冲突分区: {}", summary.join(", "));
                info!(mount_id = %mount_id, target = %target_str, "{msg}");
                if let Some(state) = self.web_state.get() {
                    state.push_log(msg).await;
                }
                lock_guard.attach_host_volume_locks(auto_unmounted);
            }
            *session.target_lock.lock().await = Some(lock_guard);

            if session.cancel_flag.load(Ordering::SeqCst) {
                self.rollback_session(&session, None, true).await;
                return Ok(());
            }

            // Route between pure-Rust VM-free read-only engine and macOS microVM.
            let engine_route = decide_engine_route(mount_cfg.engine, effective_ro);
            if matches!(
                engine_route,
                EffectiveEngineChoice::NativeOnly | EffectiveEngineChoice::AutoNativeThenVm
            ) {
                let allow_fallback = engine_route == EffectiveEngineChoice::AutoNativeThenVm;
                match self
                    .try_mount_native_ro(
                        &session,
                        &mount_cfg,
                        &target_str,
                        &target_path,
                        allow_fallback,
                    )
                    .await
                {
                    Ok(Some(())) => return Ok(()),
                    Ok(None) => {
                        // Seamless fallback to VM requested by `auto` mode.
                    }
                    Err(e) => {
                        self.rollback_session(&session, Some(e.to_string()), false)
                            .await;
                        return Err(e);
                    }
                }
            }

            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.engine = Some("vm".to_string());
                e.disk_bus = Some(mount_cfg.disk_bus.resolve_effective().as_str().to_string());
            }
            self.sync_snapshot_from_sessions().await;

            // Step 2: Ensure shared QEMU VM is running (0ms reuse if already booted).
            let (vm_arc, pool, _net_label, _net_mtu) =
                match self.ensure_shared_vm(&mount_cfg, &session).await {
                    Ok(v) => v,
                    Err(e) => {
                        self.rollback_session(&session, Some(e.to_string()), false)
                            .await;
                        return Err(e);
                    }
                };

            if session.cancel_flag.load(Ordering::SeqCst) {
                self.rollback_session(&session, None, true).await;
                return Ok(());
            }

            // Step 3: Attach target disk to a free virtio-blk fast slot (or USB hub overflow).
            self.set_session_stage(&session, "attaching_disk", "正在接入硬盘到存储引擎...", 55)
                .await;
            let slot = {
                let vmg = vm_arc.lock().await;
                let Some(ref vm) = *vmg else {
                    let msg = "共享虚拟机已关闭，无法接入硬盘".to_string();
                    drop(vmg);
                    self.rollback_session(&session, Some(msg.clone()), false)
                        .await;
                    return Err(WebControllerError::Internal(msg));
                };
                match vm.attach_target_disk(&target_path, effective_ro).await {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("接入硬盘到虚拟机失败: {e}");
                        drop(vmg);
                        self.rollback_session(&session, Some(msg.clone()), false)
                            .await;
                        return Err(WebControllerError::Internal(msg));
                    }
                }
            };

            let slot_serial = slot.serial_tag.clone();
            let slot_bus = slot.bus.as_str().to_string();
            let fast_disk_bus = slot.fast_disk_bus;
            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.slot_serial = Some(slot_serial.clone());
                e.disk_bus = Some(slot_bus.clone());
            }
            *session.slot.lock().await = Some(slot);
            self.sync_snapshot_from_sessions().await;

            if session.cancel_flag.load(Ordering::SeqCst) {
                self.rollback_session(&session, None, true).await;
                return Ok(());
            }

            // Step 4: Probe disk by exact serial tag inside macOS Recovery.
            self.set_session_stage(
                &session,
                "probing_disk",
                "正在识别 APFS / HFS+ 分区与卷...",
                65,
            )
            .await;
            let probe_req = ProbeDiskSlotRequest {
                serial_tag: slot_serial.clone(),
                clear_after_detach: false,
            };
            let probe_resp = match pool.probe_disk_slot(&probe_req).await {
                Ok(r) => r,
                Err(e) => {
                    let msg = format!("识别硬盘分区失败 ({slot_serial}): {e}");
                    self.rollback_session(&session, Some(msg.clone()), false)
                        .await;
                    return Err(WebControllerError::Internal(msg));
                }
            };

            if probe_resp.has_corestorage
                && probe_resp.containers.is_empty()
                && probe_resp.hfs_volumes.is_empty()
            {
                let msg = LifecycleError::CoreStorageUnsupported.to_string();
                self.rollback_session(&session, Some(msg.clone()), false)
                    .await;
                return Err(WebControllerError::Internal(msg));
            }

            let Some(disk_info) = probe_resp.disk else {
                let msg = format!(
                    "在虚拟机内未发现匹配的 APFS/HFS+ 目标磁盘 (slot={slot_serial})"
                );
                self.rollback_session(&session, Some(msg.clone()), false)
                    .await;
                return Err(WebControllerError::Internal(msg));
            };

            *session.disk_id.write().unwrap_or_else(|e| e.into_inner()) =
                Some(disk_info.dev_id.clone());
            let mut selection = TargetDiskSelection {
                disk: disk_info,
                containers: probe_resp.containers,
                hfs_volumes: probe_resp.hfs_volumes,
            };
            selection =
                lifecycle::await_all_apfs_containers_synthesized(&pool, selection, Duration::from_secs(5))
                    .await;

            if session.cancel_flag.load(Ordering::SeqCst) {
                self.rollback_session(&session, None, true).await;
                return Ok(());
            }

            // Step 5: Handle FileVault locked encrypted volumes per-disk (never blocks other disks).
            let mut skip_locked_volumes = false;
            let locked_vols =
                collect_locked_target_volumes(&selection, mount_cfg.volume.as_deref());
            if !locked_vols.is_empty() {
                let has_inline_secret =
                    mount_cfg.key_file.is_some() || mount_cfg.passphrase.is_some();
                if has_inline_secret {
                    if let Err(e) = lifecycle::unlock_locked_volumes(
                        &pool,
                        &selection,
                        &mount_cfg,
                        &session.cancel_flag,
                    )
                    .await
                    {
                        let msg = format_lifecycle_error(&e);
                        self.rollback_session(&session, Some(msg.clone()), false)
                            .await;
                        return Err(WebControllerError::Internal(msg));
                    }
                } else {
                    {
                        let locked_devs: Vec<String> =
                            locked_vols.iter().map(|v| v.dev_id.clone()).collect();
                        let unlocked_vols = collect_unlocked_target_volumes(
                            &selection,
                            mount_cfg.volume.as_deref(),
                        );
                        let mut preview_statuses: Vec<MountedVolumeStatus> = locked_vols
                            .iter()
                            .chain(unlocked_vols.iter())
                            .map(|v| MountedVolumeStatus {
                                vol_id: 0,
                                mount_id: Some(mount_id.clone()),
                                target: Some(target_str.clone()),
                                mount_point: Some(mount_cfg.mount_point.clone()),
                                finder_path: None,
                                read_only: effective_ro,
                                can_toggle_read_only: false,
                                name: v.name.clone(),
                                uuid: v.uuid.clone(),
                                dev: v.dev_id.clone(),
                                fs_type: v.fs_type.clone(),
                                role: v.role.clone(),
                                encrypted: v.encrypted,
                                locked: v.locked,
                                mount_subpath: "/".to_string(),
                                capacity_bytes: v.capacity_bytes,
                                free_bytes: v.free_bytes,
                            })
                            .collect();
                        preview_statuses.sort_by_key(|v| (!v.locked, v.dev.clone()));
                        let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                        e.phase = SessionPhase::Locked;
                        e.locked_devices = locked_devs;
                        e.volumes = preview_statuses;
                        e.stage = Some("waiting_unlock".to_string());
                        e.stage_detail =
                            Some("这块硬盘已加密，请输入密码解锁".to_string());
                        e.stage_pct = Some(72);
                    }
                    self.sync_snapshot_from_sessions().await;

                    loop {
                        let notified = session.unlock_notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if session.cancel_flag.load(Ordering::SeqCst) {
                            self.rollback_session(&session, None, true).await;
                            return Ok(());
                        }
                        if session.skip_locked_flag.load(Ordering::SeqCst) {
                            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                            e.phase = SessionPhase::Booting;
                            e.locked_devices.clear();
                            e.volumes.clear();
                            skip_locked_volumes = true;
                            break;
                        }
                        notified.await;
                        if session.cancel_flag.load(Ordering::SeqCst) {
                            self.rollback_session(&session, None, true).await;
                            return Ok(());
                        }
                        if session.skip_locked_flag.load(Ordering::SeqCst) {
                            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                            e.phase = SessionPhase::Booting;
                            e.locked_devices.clear();
                            e.volumes.clear();
                            skip_locked_volumes = true;
                            break;
                        }
                        let known_disk_id = selection.disk.dev_id.clone();
                        // Use non-destructive list_disks() after unlock so we NEVER trigger
                        // probe_disk_slot()'s reprobe_raw_disk(), which re-locks the APFS container.
                        match pool.list_disks().await {
                            Ok(list) => {
                                if let Some(sel) = selection_for_disk_id(&list, &known_disk_id) {
                                    selection = sel;
                                } else {
                                    warn!(
                                        mount_id = %mount_id,
                                        disk_id = %known_disk_id,
                                        "解锁后刷新磁盘列表未找到目标 disk_id，保留原选择继续检查"
                                    );
                                }
                            }
                            Err(e) => {
                                let msg = format_lifecycle_error(&LifecycleError::Rpc(e));
                                self.rollback_session(&session, Some(msg.clone()), false)
                                    .await;
                                return Err(WebControllerError::Internal(msg));
                            }
                        }
                        let remaining = collect_locked_target_volumes(
                            &selection,
                            mount_cfg.volume.as_deref(),
                        );
                        if remaining.is_empty() {
                            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                            e.phase = SessionPhase::Booting;
                            e.locked_devices.clear();
                            e.volumes.clear();
                            break;
                        }
                        {
                            let unlocked_now = collect_unlocked_target_volumes(
                                &selection,
                                mount_cfg.volume.as_deref(),
                            );
                            let mut preview_statuses: Vec<MountedVolumeStatus> = remaining
                                .iter()
                                .chain(unlocked_now.iter())
                                .map(|v| MountedVolumeStatus {
                                    vol_id: 0,
                                    mount_id: Some(mount_id.clone()),
                                    target: Some(target_str.clone()),
                                    mount_point: Some(mount_cfg.mount_point.clone()),
                                    finder_path: None,
                                    read_only: effective_ro,
                                    can_toggle_read_only: false,
                                    name: v.name.clone(),
                                    uuid: v.uuid.clone(),
                                    dev: v.dev_id.clone(),
                                    fs_type: v.fs_type.clone(),
                                    role: v.role.clone(),
                                    encrypted: v.encrypted,
                                    locked: v.locked,
                                    mount_subpath: "/".to_string(),
                                    capacity_bytes: v.capacity_bytes,
                                    free_bytes: v.free_bytes,
                                })
                                .collect();
                            preview_statuses.sort_by_key(|v| (!v.locked, v.dev.clone()));
                            let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                            e.locked_devices =
                                remaining.iter().map(|v| v.dev_id.clone()).collect();
                            e.volumes = preview_statuses;
                        }
                        self.sync_snapshot_from_sessions().await;
                    }
                }
            }

            if session.cancel_flag.load(Ordering::SeqCst) {
                self.rollback_session(&session, None, true).await;
                return Ok(());
            }

            // Step 6: Mount volumes inside macOS Recovery.
            self.set_session_stage(
                &session,
                "mounting_volumes",
                if skip_locked_volumes {
                    "正在挂载未加密的 macOS 文件系统卷..."
                } else {
                    "正在挂载 macOS 文件系统卷..."
                },
                80,
            )
            .await;
            let mounted_volumes = if skip_locked_volumes {
                let unlocked_devs: Vec<String> =
                    collect_unlocked_target_volumes(&selection, mount_cfg.volume.as_deref())
                        .into_iter()
                        .map(|v| v.dev_id.clone())
                        .collect();
                if unlocked_devs.is_empty() {
                    let msg = "这块硬盘全部内容均已加密，请输入密码解锁，或取消连接".to_string();
                    self.rollback_session(&session, Some(msg.clone()), false)
                        .await;
                    return Err(WebControllerError::BadRequest(msg));
                }
                let mut acc = Vec::with_capacity(unlocked_devs.len());
                let mut mount_err = None;
                for dev_id in unlocked_devs {
                    let mut vol_cfg = mount_cfg.clone();
                    vol_cfg.volume = Some(dev_id);
                    match mount_target_volumes(&pool, &selection.disk.dev_id, &vol_cfg).await {
                        Ok(vs) => acc.extend(vs),
                        Err(e) => {
                            mount_err = Some(e);
                            break;
                        }
                    }
                }
                match mount_err {
                    Some(e) => Err(e),
                    None => Ok(acc),
                }
            } else if let Some(ref snap_name) = mount_cfg.snapshot {
                mount_target_snapshot(&pool, &selection, snap_name, &mount_cfg).await
            } else {
                mount_target_volumes(&pool, &selection.disk.dev_id, &mount_cfg).await
            };
            let mounted_volumes = match mounted_volumes {
                Ok(v) => v,
                Err(e) => {
                    let msg = format_lifecycle_error(&e);
                    self.rollback_session(&session, Some(msg.clone()), false)
                        .await;
                    return Err(WebControllerError::Internal(msg));
                }
            };
            *session.vol_ids.write().unwrap_or_else(|e| e.into_inner()) =
                mounted_volumes.iter().map(|v| v.vol_id).collect();

            if session.cancel_flag.load(Ordering::SeqCst) {
                self.rollback_session(&session, None, true).await;
                return Ok(());
            }

            // Step 7: Allocate unique host FUSE mount subdirectory & Finder virtual root.
            let (host_mp, finder_root, display_name, created_subdir) = match self
                .allocate_unique_mount_point_and_root(
                    &session,
                    &target_str,
                    &mount_cfg.mount_point,
                    &selection,
                    &mounted_volumes,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    self.rollback_session(&session, Some(e.to_string()), false)
                        .await;
                    return Err(e);
                }
            };
            *session.auto_created_subdir.lock().await = created_subdir;

            // Step 8: Start Linux FUSE3 server strictly for this disk's volumes.
            self.set_session_stage(&session, "starting_fuse", "正在接入本地文件目录...", 92)
                .await;
            let initial_ro_vol_ids: HashSet<u32> = if !effective_ro {
                mounted_volumes
                    .iter()
                    .filter(|v| {
                        let matched_part = resolve_guest_volume_partition_index(
                            &selection.disk.dev_id,
                            &selection.containers,
                            &v.dev_id,
                        )
                        .is_some_and(|idx| read_only_partitions.contains(&idx));
                        matched_part || volume_matches_ro_selector(v, &read_only_volumes)
                    })
                    .map(|v| v.vol_id)
                    .collect()
            } else {
                HashSet::new()
            };
            let mut effective_fuse_cfg = mount_cfg.clone();
            effective_fuse_cfg.mount_point = host_mp.clone();
            effective_fuse_cfg.read_only = effective_ro;
            let fuse_cfg = FuseMountConfig::from_runtime_config(&effective_fuse_cfg)
                .with_fast_disk_bus(fast_disk_bus)
                .with_initial_ro_vol_ids(initial_ro_vol_ids.clone());
            let handle = match mount_and_serve(fuse_cfg, Arc::clone(&pool), &mounted_volumes).await
            {
                Ok(h) => h,
                Err(e) => {
                    let msg = format!("挂载 Linux FUSE 失败: {e}");
                    self.rollback_session(&session, Some(msg.clone()), false)
                        .await;
                    return Err(WebControllerError::Internal(msg));
                }
            };

            let adapter = FuseSessionAdapter {
                handle,
                ctx_shutting_down: Arc::new(AtomicBool::new(false)),
            };
            let stats_reader = adapter.stats_reader();
            let routed = adapter.routed_subpaths();
            let vol_statuses: Vec<MountedVolumeStatus> = mounted_volumes
                .iter()
                .map(|v| {
                    let subpath = routed
                        .iter()
                        .find(|(id, _)| *id == v.vol_id)
                        .map(|(_, p)| p.clone())
                        .unwrap_or_else(|| {
                            if mounted_volumes.len() == 1 {
                                "/".to_string()
                            } else {
                                format!("/{}", v.name)
                            }
                        });
                    let finder_path = if mounted_volumes.len() == 1 || subpath == "/" {
                        finder_root.clone()
                    } else {
                        format!("{finder_root}/{}", subpath.trim_start_matches('/'))
                    };
                    let vol_mount_point = if mounted_volumes.len() == 1 || subpath == "/" {
                        host_mp.clone()
                    } else {
                        join_mount_subpath(&host_mp, &subpath)
                    };
                    let forced_ro =
                        effective_ro || v.read_only || is_read_only_volume_fs(&v.fs_type);
                    let vol_ro = forced_ro || initial_ro_vol_ids.contains(&v.vol_id);
                    let can_toggle_read_only = !forced_ro;
                    MountedVolumeStatus {
                        vol_id: v.vol_id,
                        mount_id: Some(mount_id.clone()),
                        target: Some(target_str.clone()),
                        mount_point: Some(vol_mount_point),
                        finder_path: Some(finder_path),
                        read_only: vol_ro,
                        can_toggle_read_only,
                        name: v.name.clone(),
                        uuid: v.uuid.clone(),
                        dev: v.dev_id.clone(),
                        fs_type: v.fs_type.clone(),
                        role: v.role.clone(),
                        encrypted: false,
                        locked: false,
                        mount_subpath: subpath,
                        capacity_bytes: v.capacity_bytes,
                        free_bytes: v.free_bytes,
                    }
                })
                .collect();

            *session.fuse_handle.lock().await = Some(Box::new(adapter));

            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.phase = SessionPhase::Mounted;
                e.display_name = display_name;
                e.mount_point = host_mp.clone();
                e.finder_root = finder_root.clone();
                e.host_usage_hint = Some(format_host_usage_hint_for_mode(
                    runtime_mode,
                    &host_mp,
                    effective_ro,
                ));
                e.read_only = effective_ro;
                e.locked_devices.clear();
                e.stage = None;
                e.stage_detail = None;
                e.stage_pct = None;
                e.error = None;
                e.volumes = vol_statuses;
            }
            self.sync_snapshot_from_sessions().await;

            // Step 9: Spawn per-disk 1s I/O stats sync task.
            if let Some(reader) = stats_reader {
                let weak_ctrl = self.self_weak.get().cloned().unwrap_or_default();
                let sess_bg = Arc::clone(&session);
                let task = tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(1));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        ticker.tick().await;
                        if sess_bg.cleaned_up.load(Ordering::SeqCst) {
                            break;
                        }
                        let st = reader();
                        {
                            let mut e = sess_bg.entry.write().unwrap_or_else(|e| e.into_inner());
                            if e.phase != SessionPhase::Mounted {
                                break;
                            }
                            e.stats = st;
                        }
                        if let Some(ctrl) = weak_ctrl.upgrade() {
                            ctrl.sync_snapshot_from_sessions().await;
                        } else {
                            break;
                        }
                    }
                });
                *session.stats_task.lock().await = Some(task);
            }

            info!(
                mount_id = %mount_id,
                target = %target_str,
                slot = %slot_serial,
                mount_point = %host_mp.display(),
                finder_root = %finder_root,
                volumes = mounted_volumes.len(),
                read_only = effective_ro,
                "多盘挂载完成"
            );
            Ok(())
        })
    }

    fn unlock(
        &self,
        mut params: UnlockParams,
    ) -> BoxFuture<'_, Result<UnlockVolumeResponse, WebControllerError>> {
        Box::pin(async move {
            let legacy_pool = self
                .pool
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let cli_ro = self
                .cli_ro_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            let target_session = if legacy_pool.is_none() && cli_ro.is_none() {
                let sessions: Vec<Arc<ManagedDiskSession>> = self
                    .sessions
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .cloned()
                    .collect();
                if let Some(mid) = params
                    .mount_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    sessions.into_iter().find(|s| s.mount_id == mid)
                } else {
                    sessions
                        .iter()
                        .find(|s| {
                            let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                            e.phase == SessionPhase::Locked
                                && (params.skip_locked
                                    || e.locked_devices
                                        .iter()
                                        .any(|d| d.eq_ignore_ascii_case(params.device.trim())))
                        })
                        .cloned()
                        .or_else(|| {
                            let locked: Vec<_> = sessions
                                .into_iter()
                                .filter(|s| {
                                    s.entry.read().unwrap_or_else(|e| e.into_inner()).phase
                                        == SessionPhase::Locked
                                })
                                .collect();
                            if locked.len() == 1 {
                                locked.into_iter().next()
                            } else {
                                None
                            }
                        })
                }
            } else {
                None
            };

            let target_ro = target_session
                .as_ref()
                .and_then(|s| s.ro_session.read().unwrap_or_else(|e| e.into_inner()).clone())
                .or(cli_ro);

            if let Some(ro_sess) = target_ro {
                if params.skip_locked {
                    let sess = target_session.ok_or_else(|| {
                        WebControllerError::BadRequest("当前没有等待解锁的磁盘会话".to_string())
                    })?;
                    let has_unlocked = {
                        let e = sess.entry.read().unwrap_or_else(|e| e.into_inner());
                        e.phase == SessionPhase::Locked && e.volumes.iter().any(|v| !v.locked)
                    };
                    if !has_unlocked {
                        return Err(WebControllerError::BadRequest(
                            "该硬盘没有可直接挂载的未加密卷，请输入密码解锁或取消挂载".to_string(),
                        ));
                    }
                    sess.skip_locked_flag.store(true, Ordering::SeqCst);
                    sess.unlock_notify.notify_waiters();
                    return Ok(UnlockVolumeResponse {
                        dev_id: String::new(),
                        unlocked: true,
                        message: Some("已跳过加密卷，正在挂载未加密卷".to_string()),
                    });
                }

                let secret = params.take_passphrase_zeroizing();
                let dev_id = params.device.clone();
                let dev_bg = dev_id.clone();
                let res = tokio::task::spawn_blocking(move || {
                    ro_sess.unlock(&dev_bg, secret.as_str())
                })
                .await
                .map_err(|e| WebControllerError::Internal(format!("解锁任务异常: {e}")))?;

                return match res {
                    Ok(info) => {
                        if let Some(sess) = target_session {
                            sess.unlock_notify.notify_waiters();
                        } else {
                            self.unlock_notify.notify_waiters();
                        }
                        Ok(UnlockVolumeResponse {
                            dev_id: info.dev_id,
                            unlocked: true,
                            message: Some("密码正确，正在挂载只读文件系统...".to_string()),
                        })
                    }
                    Err(anymacfs_ro::RoError::WrongPassword) => Ok(UnlockVolumeResponse {
                        dev_id,
                        unlocked: false,
                        message: Some("密码错误，加密卷解锁失败".to_string()),
                    }),
                    Err(e) => Err(WebControllerError::BadRequest(map_ro_error(e).to_string())),
                };
            }

            let pool = if let Some(p) = legacy_pool.clone() {
                p
            } else {
                self.shared_pool
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .ok_or_else(|| {
                        WebControllerError::ServiceUnavailable(
                            "当前没有等待解锁的运行中会话".to_string(),
                        )
                    })?
            };

            if params.skip_locked {
                let sess = target_session.ok_or_else(|| {
                    WebControllerError::BadRequest("当前没有等待解锁的磁盘会话".to_string())
                })?;
                let has_unlocked = {
                    let e = sess.entry.read().unwrap_or_else(|e| e.into_inner());
                    e.phase == SessionPhase::Locked && e.volumes.iter().any(|v| !v.locked)
                };
                if !has_unlocked {
                    return Err(WebControllerError::BadRequest(
                        "该硬盘没有可直接挂载的未加密卷，请输入密码解锁或取消挂载".to_string(),
                    ));
                }
                sess.skip_locked_flag.store(true, Ordering::SeqCst);
                sess.unlock_notify.notify_waiters();
                return Ok(UnlockVolumeResponse {
                    dev_id: String::new(),
                    unlocked: true,
                    message: Some("已跳过加密卷，正在挂载未加密卷".to_string()),
                });
            }

            let mut secret = params.take_passphrase_zeroizing();
            let req = UnlockVolumeRequest::new(params.device.clone(), secret.as_bytes().to_vec());
            secret.zeroize();

            let res = pool.unlock_volume(&req).await;
            drop(req);

            match res {
                Ok(resp) => {
                    if resp.unlocked {
                        if let Some(sess) = target_session {
                            sess.unlock_notify.notify_waiters();
                        } else {
                            self.unlock_notify.notify_waiters();
                        }
                    }
                    Ok(resp)
                }
                Err(RpcError::RemoteErrno { errno, message, .. })
                    if errno == WIRE_EACCES || errno == WIRE_EINVAL =>
                {
                    Ok(UnlockVolumeResponse {
                        dev_id: params.device.clone(),
                        unlocked: false,
                        message: Some(
                            message.unwrap_or_else(|| format!("密码错误或被拒绝 (errno={errno})")),
                        ),
                    })
                }
                Err(e) => Err(WebControllerError::Internal(format!(
                    "发送解锁指令失败: {e}"
                ))),
            }
        })
    }

    fn unmount(
        &self,
        params: UnmountParams,
    ) -> BoxFuture<'_, Result<UnmountResult, WebControllerError>> {
        Box::pin(async move {
            // Legacy CLI companion WebUI path.
            let legacy_coord = self
                .coordinator
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(coord) = legacy_coord {
                coord.request_shutdown("收到 Web API 安全卸载/弹出请求");
                let resp = coord
                    .wait_shutdown_completed(Duration::from_secs(45))
                    .await
                    .ok_or_else(|| {
                        WebControllerError::Internal("等待安全卸载完成超时".to_string())
                    })?;
                return Ok(UnmountResult {
                    ok: resp.ok,
                    message: resp.message,
                    warnings: resp.warnings,
                });
            }

            let canon_target = match params
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(t) => Some(canonical_target_string(t).await),
                None => None,
            };

            let targets: Vec<Arc<ManagedDiskSession>> = {
                let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
                if params.all {
                    map.values().cloned().collect()
                } else if let Some(mid) = params
                    .mount_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    map.get(mid).cloned().into_iter().collect()
                } else if let Some(t) = params
                    .target
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    map.values()
                        .filter(|s| {
                            let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                            e.target == t
                                || canon_target
                                    .as_deref()
                                    .is_some_and(|ct| s.canon_target == ct)
                        })
                        .cloned()
                        .collect()
                } else {
                    map.values().cloned().collect()
                }
            };

            if targets.is_empty() {
                self.maybe_shutdown_shared_vm_if_empty(params.stop_vm).await;
                return Ok(UnmountResult {
                    ok: true,
                    message: "当前未找到匹配的已挂载磁盘".to_string(),
                    warnings: Vec::new(),
                });
            }

            let count = targets.len();
            let all_pending_cancel = targets.iter().all(|s| {
                let phase = s.entry.read().unwrap_or_else(|e| e.into_inner()).phase;
                matches!(
                    phase,
                    SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Error
                )
            });
            let mut all_ok = true;
            let mut warnings = Vec::new();
            for sess in targets {
                let (ok, w) = self.unmount_one_session(sess, params.force).await;
                if !ok {
                    all_ok = false;
                }
                warnings.extend(w);
            }

            self.maybe_shutdown_shared_vm_if_empty(params.stop_vm).await;

            let message = if all_pending_cancel {
                "已取消挂载".to_string()
            } else if count == 1 {
                "安全弹出完成，可安全拔出硬盘".to_string()
            } else {
                format!("已安全弹出 {count} 块硬盘")
            };
            Ok(UnmountResult {
                ok: all_ok,
                message,
                warnings,
            })
        })
    }

    fn list_snapshots(
        &self,
        dev_id: String,
    ) -> BoxFuture<'_, Result<ListSnapshotsResponse, WebControllerError>> {
        Box::pin(async move {
            if let Some(ro_sess) = self.find_native_ro_session_for_device(&dev_id) {
                let dev_bg = dev_id.clone();
                let snaps = tokio::task::spawn_blocking(move || ro_sess.list_snapshots(&dev_bg))
                    .await
                    .map_err(|e| WebControllerError::Internal(format!("查询快照任务异常: {e}")))?
                    .map_err(|e| WebControllerError::BadRequest(map_ro_error(e).to_string()))?;
                let snapshots = snaps
                    .into_iter()
                    .map(|s| anymacfs_proto::control::ApfsSnapshotInfo {
                        name: s.name,
                        uuid: String::new(),
                        xid: (s.id > 0).then_some(s.id),
                        purgeable: None,
                    })
                    .collect();
                return Ok(ListSnapshotsResponse { dev_id, snapshots });
            }

            let pool = self.current_pool().ok_or_else(|| {
                WebControllerError::ServiceUnavailable(
                    "macOS Recovery 虚拟机未运行，无法查询 APFS 快照".to_string(),
                )
            })?;

            let req = ListSnapshotsRequest { dev_id };
            pool.list_snapshots(&req).await.map_err(|e| match e {
                RpcError::RemoteErrno { errno, message, .. }
                    if matches!(errno, WIRE_EINVAL | WIRE_ENOENT | WIRE_ENOTSUP) =>
                {
                    WebControllerError::BadRequest(
                        message.unwrap_or_else(|| format!("查询快照失败 (errno={errno})")),
                    )
                }
                other => WebControllerError::Internal(format!("查询 APFS 快照失败: {other}")),
            })
        })
    }

    fn create_snapshot(
        &self,
        dev_id: String,
        snapshot_name: String,
    ) -> BoxFuture<'_, Result<CreateSnapshotResponse, WebControllerError>> {
        Box::pin(async move {
            if self.find_native_ro_session_for_device(&dev_id).is_some() {
                return Err(WebControllerError::BadRequest(
                    "当前挂载使用原生只读引擎，不支持创建快照；如需创建快照请切换至 macOS 虚拟机读写模式".to_string(),
                ));
            }
            let pool = self.current_pool().ok_or_else(|| {
                WebControllerError::ServiceUnavailable(
                    "macOS Recovery 虚拟机未运行，无法创建 APFS 快照".to_string(),
                )
            })?;

            // Best-effort flush guest UBC before snapping.
            let _ = pool.sync_all().await;

            let req = CreateSnapshotRequest {
                dev_id,
                snapshot_name,
            };
            pool.create_snapshot(&req).await.map_err(|e| match e {
                RpcError::RemoteErrno { errno, message, .. } if errno == WIRE_EEXIST => {
                    WebControllerError::Conflict(
                        message.unwrap_or_else(|| "同名 APFS 快照已存在".to_string()),
                    )
                }
                RpcError::RemoteErrno { errno, message, .. }
                    if matches!(
                        errno,
                        WIRE_EINVAL | WIRE_ENOENT | WIRE_EROFS | WIRE_ENOTSUP
                    ) =>
                {
                    WebControllerError::BadRequest(
                        message.unwrap_or_else(|| format!("创建快照失败 (errno={errno})")),
                    )
                }
                other => WebControllerError::Internal(format!("创建 APFS 快照失败: {other}")),
            })
        })
    }

    fn sleep_now(&self) -> BoxFuture<'_, Result<usize, WebControllerError>> {
        Box::pin(async move {
            let (has_pending, mounted_sessions) = {
                let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
                let mut pending = false;
                let mut mounted = Vec::new();
                for (id, sess) in map.iter() {
                    let entry = sess.entry.read().unwrap_or_else(|e| e.into_inner()).clone();
                    match entry.phase {
                        SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Unmounting => {
                            pending = true;
                        }
                        SessionPhase::Mounted => {
                            mounted.push((id.clone(), entry.mount_point.clone(), entry));
                        }
                        _ => {}
                    }
                }
                (pending, mounted)
            };

            if has_pending {
                return Err(WebControllerError::Conflict(
                    "存在正在启动、解锁或弹出中的硬盘，请稍后再休眠".to_string(),
                ));
            }

            let mps: Vec<PathBuf> = mounted_sessions.iter().map(|(_, mp, _)| mp.clone()).collect();
            let busy_procs = web::detect_busy_processes_for_mountpoints(mps).await;
            if !busy_procs.is_empty() {
                return Err(WebControllerError::MountBusy {
                    message: "有程序正在使用已挂载硬盘中的文件，为防止数据损坏已暂停休眠。"
                        .to_string(),
                    busy_processes: busy_procs,
                });
            }

            let slept_count = mounted_sessions.len();
            if slept_count > 0 {
                if let Some(state) = self.web_state.get() {
                    let by_id = state.mount_params_by_id.read().await.clone();
                    let snap = state.snapshot.read().await.clone();
                    let mut saved = Vec::with_capacity(slept_count);
                    for (id, mp, entry) in &mounted_sessions {
                        if let Some(p) = by_id.get(id) {
                            saved.push(web::sanitize_mount_params(p));
                        } else {
                            let mut p = MountParams::default();
                            p.target = entry.target.clone();
                            p.mount_point = Some(mp.clone());
                            p.read_only = Some(entry.read_only);
                            p.ignore_permissions = Some(entry.ignore_permissions);
                            p.puid = Some(snap.puid);
                            p.pgid = Some(snap.pgid);
                            p.volume = self.base_cfg.volume.clone();
                            p.snapshot = entry.active_snapshot.clone();
                            p.key_file = self.base_cfg.key_file.clone();
                            p.fast_boot = Some(snap.fast_boot);
                            p.macos_version = Some(snap.macos_version.clone());
                            p.engine = entry.engine.clone().or_else(|| snap.default_engine.clone());
                            p.disk_bus = entry
                                .disk_bus
                                .clone()
                                .or_else(|| Some(snap.disk_bus.clone()));
                            p.read_only_volumes = collect_ro_volume_selectors(&entry.volumes);
                            saved.push(p);
                        }
                    }
                    state.save_sleep_mounts(saved).await;
                }
            }

            self.unmount(UnmountParams {
                mount_id: None,
                target: None,
                all: true,
                force: false,
                stop_vm: true,
            })
            .await?;
            self.maybe_shutdown_shared_vm_if_empty(true).await;

            if slept_count > 0 {
                if let Some(state) = self.web_state.get() {
                    let mut snap = state.snapshot.write().await;
                    let last_target = snap.last_target.clone();
                    let recent_hotplug = snap.recent_hotplug.clone();
                    let hotplug_seq = snap.hotplug_seq;
                    let recent_hotplug_event = snap.recent_hotplug_event.clone();
                    let disk_topology_seq = snap.disk_topology_seq;
                    let idle_timeout_secs = snap.idle_timeout_secs;
                    snap.reset_to_idle(&self.base_cfg);
                    snap.auto_slept = true;
                    snap.last_target = last_target;
                    snap.recent_hotplug = recent_hotplug;
                    snap.hotplug_seq = hotplug_seq;
                    snap.recent_hotplug_event = recent_hotplug_event;
                    snap.disk_topology_seq = disk_topology_seq;
                    snap.idle_timeout_secs = idle_timeout_secs;
                }
            }

            Ok(slept_count)
        })
    }

    fn set_volume_access(
        &self,
        params: SetVolumeAccessParams,
    ) -> BoxFuture<'_, Result<SetVolumeAccessResult, WebControllerError>> {
        Box::pin(async move {
            let req_mount_id = params
                .mount_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let req_dev = params
                .device
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let session = {
                let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mid) = req_mount_id {
                    map.get(mid).cloned().ok_or_else(|| {
                        WebControllerError::NotFound(format!("未找到对应的挂载会话: {mid}"))
                    })?
                } else if let Some(ref dev) = req_dev {
                    map.values()
                        .find(|s| {
                            let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                            e.phase == SessionPhase::Mounted
                                && e.volumes
                                    .iter()
                                    .any(|v| volume_status_matches_selector(v, dev))
                        })
                        .cloned()
                        .ok_or_else(|| {
                            WebControllerError::NotFound(format!(
                                "未找到包含分区 {dev} 的已挂载会话"
                            ))
                        })?
                } else {
                    let mounted: Vec<Arc<ManagedDiskSession>> = map
                        .values()
                        .filter(|s| {
                            s.entry.read().unwrap_or_else(|e| e.into_inner()).phase
                                == SessionPhase::Mounted
                        })
                        .cloned()
                        .collect();
                    let mut it = mounted.into_iter();
                    match (it.next(), it.next()) {
                        (Some(only), None) => only,
                        (None, _) => {
                            return Err(WebControllerError::NotFound(
                                "当前没有已挂载的硬盘会话".to_string(),
                            ));
                        }
                        (Some(_), Some(_)) => {
                            return Err(WebControllerError::BadRequest(
                                "当前挂载了多块硬盘，请指定 mount_id 或 device".to_string(),
                            ));
                        }
                    }
                }
            };

            let is_native_ro = session
                .ro_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            let (mount_id, target_vol, vol_locked) = {
                let e = session.entry.read().unwrap_or_else(|e| e.into_inner());
                if e.phase != SessionPhase::Mounted {
                    return Err(WebControllerError::Conflict(format!(
                        "当前硬盘处于 {:?} 状态，仅已挂载状态支持切换分区读写权限",
                        e.phase
                    )));
                }
                let target_idx = if let Some(vid) = params.vol_id {
                    e.volumes.iter().position(|v| v.vol_id == vid)
                } else if let Some(ref dev) = req_dev {
                    e.volumes
                        .iter()
                        .position(|v| volume_status_matches_selector(v, dev))
                } else if e.volumes.len() == 1 {
                    Some(0)
                } else {
                    return Err(WebControllerError::BadRequest(
                        "请指定要切换的分区 vol_id 或 device".to_string(),
                    ));
                };
                let Some(idx) = target_idx else {
                    return Err(WebControllerError::NotFound(
                        "未找到匹配的目标分区".to_string(),
                    ));
                };
                let vol = e.volumes[idx].clone();
                let session_ro_locked = is_native_ro || e.read_only || e.active_snapshot.is_some();
                let locked = session_ro_locked || !vol.can_toggle_read_only;
                (e.mount_id.clone(), vol, locked)
            };

            if vol_locked {
                if !params.read_only {
                    return Err(WebControllerError::Conflict(
                        "当前处于只读模式或该分区格式仅支持只读，固定为只读状态".to_string(),
                    ));
                }
                return Ok(SetVolumeAccessResult {
                    ok: true,
                    mount_id,
                    vol_id: target_vol.vol_id,
                    device: target_vol.dev,
                    name: target_vol.name,
                    read_only: true,
                    can_toggle_read_only: false,
                    message: "当前处于只读模式或该分区格式仅支持只读，固定为只读状态".to_string(),
                });
            }

            let applied_ro = {
                let fh_guard = session.fuse_handle.lock().await;
                let Some(ref fh) = *fh_guard else {
                    return Err(WebControllerError::Conflict(
                        "当前挂载引擎不支持动态切换分区读写状态".to_string(),
                    ));
                };
                fh.set_volume_read_only(target_vol.vol_id, params.read_only)
                    .await
                    .map_err(|e| {
                        let msg = e.to_string();
                        let lower = msg.to_ascii_lowercase();
                        if msg.contains("只读")
                            || msg.contains("不支持")
                            || msg.contains("固定")
                            || lower.contains("read-only")
                            || lower.contains("read_only")
                            || lower.contains("locked")
                            || lower.contains("unsupported")
                        {
                            WebControllerError::Conflict(msg)
                        } else {
                            WebControllerError::Internal(msg)
                        }
                    })?
            };

            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                if let Some(v) = e.volumes.iter_mut().find(|v| v.vol_id == target_vol.vol_id) {
                    v.read_only = applied_ro;
                }
            }
            self.sync_snapshot_from_sessions().await;

            let message = if applied_ro {
                format!("分区 {} 已切换为只读", target_vol.name)
            } else {
                format!("分区 {} 已切换为读写", target_vol.name)
            };
            Ok(SetVolumeAccessResult {
                ok: true,
                mount_id,
                vol_id: target_vol.vol_id,
                device: target_vol.dev,
                name: target_vol.name,
                read_only: applied_ro,
                can_toggle_read_only: true,
                message,
            })
        })
    }

    fn fsck_volume(
        &self,
        params: FsckVolumeParams,
    ) -> BoxFuture<'_, Result<FsckVolumeResult, WebControllerError>> {
        Box::pin(async move {
            let req_mount_id = params
                .mount_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let req_dev = params
                .device
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            // 1. Locate mounted target session without holding sessions lock across `.await`.
            let session = {
                let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mid) = req_mount_id {
                    map.get(mid).cloned().ok_or_else(|| {
                        WebControllerError::NotFound(format!("未找到对应的挂载会话: {mid}"))
                    })?
                } else if let Some(ref dev) = req_dev {
                    map.values()
                        .find(|s| {
                            let e = s.entry.read().unwrap_or_else(|e| e.into_inner());
                            e.phase == SessionPhase::Mounted
                                && e.volumes
                                    .iter()
                                    .any(|v| volume_status_matches_selector(v, dev))
                        })
                        .cloned()
                        .ok_or_else(|| {
                            WebControllerError::NotFound(format!(
                                "未找到包含分区 {dev} 的已挂载会话"
                            ))
                        })?
                } else {
                    let mounted: Vec<Arc<ManagedDiskSession>> = map
                        .values()
                        .filter(|s| {
                            s.entry.read().unwrap_or_else(|e| e.into_inner()).phase
                                == SessionPhase::Mounted
                        })
                        .cloned()
                        .collect();
                    let mut it = mounted.into_iter();
                    match (it.next(), it.next()) {
                        (Some(only), None) => only,
                        (None, _) => {
                            return Err(WebControllerError::NotFound(
                                "当前没有已挂载的硬盘会话".to_string(),
                            ));
                        }
                        (Some(_), Some(_)) => {
                            return Err(WebControllerError::BadRequest(
                                "当前挂载了多块硬盘，请指定 mount_id 或 device".to_string(),
                            ));
                        }
                    }
                }
            };

            let is_native_ro = session
                .ro_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();

            // 2. Snapshot entry metadata & locate target APFS/HFS+ volume (no lock held across await).
            let (entry_snap, target_vol) = {
                let e = session.entry.read().unwrap_or_else(|e| e.into_inner());
                if e.phase != SessionPhase::Mounted {
                    return Err(WebControllerError::Conflict(format!(
                        "当前硬盘处于 {:?} 状态，仅已挂载状态支持文件系统体检或修复",
                        e.phase
                    )));
                }
                let vol = if let Some(ref dev) = req_dev {
                    e.volumes
                        .iter()
                        .find(|v| volume_status_matches_selector(v, dev))
                        .cloned()
                } else {
                    e.volumes
                        .iter()
                        .find(|v| is_fsck_supported_fs_type(&v.fs_type))
                        .or_else(|| e.volumes.first())
                        .cloned()
                };
                let Some(vol) = vol else {
                    return Err(WebControllerError::NotFound(
                        "未找到匹配的目标分区".to_string(),
                    ));
                };
                (e.clone(), vol)
            };

            let fs_type_wire = normalize_fsck_fs_type(&target_vol.fs_type).ok_or_else(|| {
                WebControllerError::BadRequest(format!(
                    "当前卷格式 ({}) 不支持 fsck_apfs / fsck_hfs，仅支持 APFS 与 HFS+ 卷",
                    target_vol.fs_type
                ))
            })?;

            let mount_id = entry_snap.mount_id.clone();
            let target_dev = target_vol.dev.trim().to_string();
            let volume_name = (!target_vol.name.trim().is_empty()).then(|| target_vol.name.clone());

            // 3. Check engine & obtain AgentPool.
            let is_native_engine = is_native_ro
                || entry_snap
                    .engine
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case("native"));
            if is_native_engine {
                return Err(WebControllerError::BadRequest(
                    "原生只读引擎不支持 fsck_apfs/fsck_hfs，请以 macOS 虚拟机模式挂载后再执行体检或修复"
                        .to_string(),
                ));
            }
            let pool = self.current_pool().ok_or_else(|| {
                WebControllerError::ServiceUnavailable(
                    "macOS Recovery 虚拟机未运行，无法执行文件系统体检或修复".to_string(),
                )
            })?;

            // 4. Online verify path (`!params.repair`).
            if !params.repair {
                let req = FsckCheckRequest {
                    target_dev: target_dev.clone(),
                    fs_type: fs_type_wire.clone(),
                    live: true,
                    repair: false,
                };
                let started = std::time::Instant::now();
                let resp = tokio::time::timeout(Duration::from_secs(210), pool.fsck_check(&req))
                    .await
                    .map_err(|_| {
                        WebControllerError::Internal("在线文件系统体检超时 (210s)".to_string())
                    })?
                    .map_err(map_fsck_rpc_error)?;
                let duration_ms = if resp.duration_ms > 0 {
                    resp.duration_ms
                } else {
                    started.elapsed().as_millis() as u64
                };
                let (mode, clean, repaired, summary) =
                    normalize_fsck_response_fields(&resp, false);

                if let Some(state) = self.web_state.get() {
                    state
                        .push_log(format!(
                            "在线文件系统体检完成 [{} / {} ({})]: exit={} clean={} ({}ms) - {}",
                            mount_id,
                            volume_name.as_deref().unwrap_or(&target_dev),
                            target_dev,
                            resp.exit_code,
                            clean,
                            duration_ms,
                            summary
                        ))
                        .await;
                }

                return Ok(FsckVolumeResult {
                    ok: true,
                    mount_id,
                    device: target_dev,
                    volume_name,
                    fs_type: fs_type_wire,
                    mode,
                    clean,
                    repaired,
                    remounted: false,
                    exit_code: resp.exit_code,
                    duration_ms,
                    summary,
                    output: resp.output,
                    warning: None,
                });
            }

            // 5. Offline repair safety preconditions.
            if !params.confirm {
                return Err(WebControllerError::BadRequest(
                    "离线修复需先卸载卷并写入磁盘，请显式确认 confirm=true".to_string(),
                ));
            }
            if entry_snap.read_only || entry_snap.active_snapshot.is_some() || target_vol.read_only {
                return Err(WebControllerError::Conflict(
                    "只读挂载或快照会话不支持离线修复，请先以读写模式挂载实时卷".to_string(),
                ));
            }

            // Acquire per-session unmount lock to serialize offline repair with unmount/sleep.
            let um_guard = session.unmount_lock.lock().await;
            {
                let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
                let Some(live_sess) = map.get(&mount_id) else {
                    return Err(WebControllerError::NotFound(format!(
                        "挂载会话 {mount_id} 已结束"
                    )));
                };
                let phase = live_sess.entry.read().unwrap_or_else(|e| e.into_inner()).phase;
                if phase != SessionPhase::Mounted {
                    return Err(WebControllerError::Conflict(format!(
                        "当前硬盘处于 {phase:?} 状态，无法执行离线修复"
                    )));
                }
            }

            // 5.1 Check host busy processes before unmounting.
            let busy_procs =
                web::detect_busy_processes_for_mountpoints(vec![entry_snap.mount_point.clone()])
                    .await;
            if !busy_procs.is_empty() {
                return Err(WebControllerError::MountBusy {
                    message:
                        "有程序正在使用已挂载硬盘中的文件，为防止数据损坏已阻止离线修复，请先关闭相关程序后再试。"
                            .to_string(),
                    busy_processes: busy_procs,
                });
            }

            // 5.2 Snapshot MountParams for automatic remount after repair.
            let mut remount_params = if let Some(state) = self.web_state.get() {
                let saved_opt = state
                    .mount_params_by_id
                    .read()
                    .await
                    .get(&mount_id)
                    .cloned();
                if let Some(mut saved) = saved_opt {
                    saved.read_only_volumes = collect_ro_volume_selectors(&entry_snap.volumes);
                    saved
                } else {
                    let snap = state.snapshot.read().await.clone();
                    build_fallback_remount_params(&self.base_cfg, &entry_snap, Some(&snap))
                }
            } else {
                build_fallback_remount_params(&self.base_cfg, &entry_snap, None)
            };
            if remount_params.peer_mount_base.is_none() {
                remount_params.peer_mount_base = current_peer_mount_base();
            }

            // 5.3 Safely flush & unmount host FUSE and guest disk WITHOUT ejecting the QEMU slot.
            let mut warnings = Vec::new();
            {
                let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                e.phase = SessionPhase::Unmounting;
                e.stage = Some("fsck_repairing".to_string());
                e.stage_detail = Some("正在刷盘并卸载卷以准备离线修复...".to_string());
                e.stage_pct = Some(25);
            }
            self.sync_snapshot_from_sessions().await;

            let vol_ids = session
                .vol_ids
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let disk_id = session
                .disk_id
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let vm_arc = {
                let guard = self.shared_vm.lock().await;
                guard.as_ref().map(|rt| Arc::clone(&rt.vm))
            };

            if let Some(ref fh) = *session.fuse_handle.lock().await {
                fh.set_shutting_down(true);
            }
            if !vol_ids.is_empty() {
                match tokio::time::timeout(GUEST_SYNC_TIMEOUT, pool.sync_volumes(&vol_ids)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warnings.push(format!("刷新卷缓存警告: {e}")),
                    Err(_) => warnings.push("刷新卷缓存超时 (10s)".to_string()),
                }
            }

            self.set_session_stage(
                &session,
                "fsck_repairing",
                "正在卸载本地挂载目录...",
                40,
            )
            .await;
            if let Some(mut fh) = session.fuse_handle.lock().await.take() {
                if let Err(e) = fh.unmount().await {
                    warnings.push(format!("FUSE 卸载警告: {e}"));
                    let _ = unmount_fuse_mountpoint(&entry_snap.mount_point).await;
                }
            } else {
                let _ = unmount_fuse_mountpoint(&entry_snap.mount_point).await;
            }

            self.set_session_stage(
                &session,
                "fsck_repairing",
                "正在卸载 macOS 卷以执行离线修复（保持磁盘连接）...",
                55,
            )
            .await;
            let mut guest_unmount_err: Option<String> = None;
            if let Some(ref did) = disk_id {
                let um_req = UnmountDiskRequest {
                    disk_id: did.clone(),
                    vol_ids: vol_ids.clone(),
                    force: false,
                    eject: false,
                };
                match tokio::time::timeout(GUEST_UNMOUNT_TIMEOUT, pool.unmount_disk(&um_req)).await
                {
                    Ok(Ok(resp)) => {
                        warnings.extend(resp.warnings);
                    }
                    Ok(Err(e)) => {
                        guest_unmount_err = Some(format!("macOS 卸载卷失败，已中止离线修复: {e}"));
                    }
                    Err(_) => {
                        guest_unmount_err =
                            Some("macOS 卸载卷超时，已中止离线修复".to_string());
                    }
                }
            } else {
                guest_unmount_err = Some("缺少虚拟机磁盘标识 disk_id，无法安全卸载卷".to_string());
            }

            // 5.4 Run offline fsck repair while QEMU slot stays attached & guest volumes are unmounted.
            let started = std::time::Instant::now();
            let fsck_outcome: Result<anymacfs_proto::control::FsckCheckResponse, WebControllerError> =
                if let Some(ref um_err) = guest_unmount_err {
                    Err(WebControllerError::Conflict(um_err.clone()))
                } else {
                    self.set_session_stage(
                        &session,
                        "fsck_repairing",
                        "正在执行离线文件系统修复 (fsck)...",
                        70,
                    )
                    .await;
                    let req = FsckCheckRequest {
                        target_dev: target_dev.clone(),
                        fs_type: fs_type_wire.clone(),
                        live: false,
                        repair: true,
                    };
                    match tokio::time::timeout(Duration::from_secs(330), pool.fsck_check(&req))
                        .await
                    {
                        Ok(Ok(resp)) => Ok(resp),
                        Ok(Err(e)) => Err(map_fsck_rpc_error(e)),
                        Err(_) => Err(WebControllerError::Internal(
                            "离线文件系统修复超时 (330s)".to_string(),
                        )),
                    }
                };

            // 5.5 Clean up old session resources (keeping shared VM alive) and remount automatically.
            // Safety guard: if guest unmount failed above, never hot-unplug a still-mounted macOS
            // volume via `detach_and_clear_slot`. Retry forced guest unmount first; if it still
            // fails, keep the slot attached and surface the error clearly instead of yanking disk.
            if let Some(ref um_err) = guest_unmount_err {
                let mut forced_ok = false;
                if let Some(ref did) = disk_id {
                    if !vol_ids.is_empty() {
                        let _ = tokio::time::timeout(
                            GUEST_SYNC_TIMEOUT,
                            pool.sync_volumes(&vol_ids),
                        )
                        .await;
                    }
                    let force_req = UnmountDiskRequest {
                        disk_id: did.clone(),
                        vol_ids: vol_ids.clone(),
                        force: true,
                        eject: false,
                    };
                    if let Ok(Ok(resp)) =
                        tokio::time::timeout(GUEST_UNMOUNT_TIMEOUT, pool.unmount_disk(&force_req))
                            .await
                    {
                        warnings.extend(resp.warnings);
                        forced_ok = true;
                    }
                }
                if !forced_ok {
                    let msg = format!(
                        "{um_err}；强制卸载也未成功，为防止元数据损坏已保留虚拟磁盘连接，请手动安全弹出或重启服务后重试"
                    );
                    {
                        let mut e = session.entry.write().unwrap_or_else(|e| e.into_inner());
                        e.phase = SessionPhase::Error;
                        e.stage = None;
                        e.stage_detail = None;
                        e.stage_pct = None;
                        e.error = Some(msg.clone());
                    }
                    self.sync_snapshot_from_sessions().await;
                    drop(um_guard);
                    return Err(WebControllerError::Conflict(msg));
                }
            }

            self.set_session_stage(
                &session,
                "fsck_remounting",
                "修复阶段完成，正在自动重新挂载硬盘...",
                88,
            )
            .await;
            if let Some(slot) = session.slot.lock().await.take() {
                if let Some(w) = self
                    .detach_and_clear_slot(slot, vm_arc.as_ref(), Some(&pool))
                    .await
                {
                    warnings.push(w);
                }
            }
            *session.ro_session.write().unwrap_or_else(|e| e.into_inner()) = None;
            drop(session.target_lock.lock().await.take());
            if let Some(subdir) = session.auto_created_subdir.lock().await.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = fs::remove_dir(&subdir);
                })
                .await;
            }
            if let Some(task) = session.stats_task.lock().await.take() {
                task.abort();
            }
            session.cleaned_up.store(true, Ordering::SeqCst);
            session.cleanup_done.notify_waiters();
            self.sessions
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&mount_id);
            self.sync_snapshot_from_sessions().await;
            drop(um_guard);

            let remount_res = self
                .mount_with_id(mount_id.clone(), remount_params.clone())
                .await;
            let remounted = match remount_res {
                Ok(()) => {
                    if let Some(state) = self.web_state.get() {
                        state
                            .mount_params_by_id
                            .write()
                            .await
                            .insert(mount_id.clone(), remount_params);
                    }
                    true
                }
                Err(ref err) => {
                    warnings.push(format!(
                        "离线修复流程已完成，但自动重新挂载失败: {err}；请手动重新挂载硬盘"
                    ));
                    false
                }
            };

            match fsck_outcome {
                Ok(resp) => {
                    let duration_ms = if resp.duration_ms > 0 {
                        resp.duration_ms
                    } else {
                        started.elapsed().as_millis() as u64
                    };
                    let (mode, clean, repaired, summary) = if resp.mode != "repair" {
                        warnings.push(
                            "当前虚拟机内的 anymacfs-agent 版本过旧，不支持离线修复模式（仅执行了只读检测），未对磁盘执行修复写入，请重建最新 anymacfs-agent"
                                .to_string(),
                        );
                        (
                            if resp.mode.is_empty() {
                                "verify".to_string()
                            } else {
                                resp.mode.clone()
                            },
                            false,
                            false,
                            "Guest Agent 未执行离线修复模式，请升级 anymacfs-agent 后重试"
                                .to_string(),
                        )
                    } else {
                        normalize_fsck_response_fields(&resp, true)
                    };
                    let warning = (!warnings.is_empty()).then(|| warnings.join("；"));

                    if let Some(state) = self.web_state.get() {
                        state
                            .push_log(format!(
                                "离线文件系统修复完成 [{} / {} ({})]: mode={} exit={} clean={} repaired={} remounted={} ({}ms) - {}",
                                mount_id,
                                volume_name.as_deref().unwrap_or(&target_dev),
                                target_dev,
                                mode,
                                resp.exit_code,
                                clean,
                                repaired,
                                remounted,
                                duration_ms,
                                summary
                            ))
                            .await;
                    }

                    Ok(FsckVolumeResult {
                        ok: true,
                        mount_id,
                        device: target_dev,
                        volume_name,
                        fs_type: fs_type_wire,
                        mode,
                        clean,
                        repaired,
                        remounted,
                        exit_code: resp.exit_code,
                        duration_ms,
                        summary,
                        output: resp.output,
                        warning,
                    })
                }
                Err(err) => {
                    if let Some(state) = self.web_state.get() {
                        state
                            .push_log(format!(
                                "离线文件系统修复失败 [{} / {} ({})]: {} (自动重挂={})",
                                mount_id,
                                volume_name.as_deref().unwrap_or(&target_dev),
                                target_dev,
                                err,
                                remounted
                            ))
                            .await;
                    }
                    Err(err)
                }
            }
        })
    }
}

fn is_fsck_supported_fs_type(fs_type: &str) -> bool {
    normalize_fsck_fs_type(fs_type).is_some()
}

fn normalize_fsck_fs_type(fs_type: &str) -> Option<String> {
    match fs_type.trim().to_ascii_lowercase().as_str() {
        "apfs" => Some("apfs".to_string()),
        "hfs" | "hfs+" | "hfsplus" | "hfsx" => Some("hfs+".to_string()),
        _ => None,
    }
}

fn map_fsck_rpc_error(err: RpcError) -> WebControllerError {
    match err {
        RpcError::RemoteErrno { errno, message, .. } if errno == WIRE_EBUSY => {
            WebControllerError::Conflict(
                message.unwrap_or_else(|| "目标卷当前仍处于已挂载状态，拒绝执行离线修复".to_string()),
            )
        }
        RpcError::RemoteErrno { errno, message, .. }
            if matches!(errno, WIRE_EINVAL | WIRE_ENOENT | WIRE_ENOTSUP) =>
        {
            WebControllerError::BadRequest(
                message.unwrap_or_else(|| format!("文件系统检查参数错误 (errno={errno})")),
            )
        }
        RpcError::RemoteErrno { errno, message, .. } if errno == WIRE_ETIMEDOUT => {
            WebControllerError::Internal(
                message.unwrap_or_else(|| "文件系统检查在虚拟机中执行超时".to_string()),
            )
        }
        other => WebControllerError::Internal(format!("执行 fsck 失败: {other}")),
    }
}

fn normalize_fsck_response_fields(
    resp: &anymacfs_proto::control::FsckCheckResponse,
    repair: bool,
) -> (String, bool, bool, String) {
    let mode = if !resp.mode.trim().is_empty() {
        resp.mode.clone()
    } else if repair {
        "repair".to_string()
    } else {
        "verify".to_string()
    };
    if !resp.summary.trim().is_empty() {
        return (mode, resp.clean, resp.repaired, resp.summary.clone());
    }
    let lower = resp.output.to_ascii_lowercase();
    let has_incomplete = lower.contains("could not be verified completely")
        || lower.contains("could not be repaired");
    let repaired = repair
        && resp.exit_code == 0
        && (lower.contains("was repaired successfully") || lower.contains("repaired successfully"));
    let clean = resp.exit_code == 0 && !has_incomplete;
    let summary = if repaired {
        "文件系统已成功修复，卷状态恢复正常".to_string()
    } else if clean {
        if repair {
            "文件系统状态正常，无需修复".to_string()
        } else {
            "文件系统体检通过，卷状态正常".to_string()
        }
    } else if repair {
        format!("文件系统修复未完成（退出码 {}），请查看详细日志", resp.exit_code)
    } else {
        format!("文件系统体检发现异常（退出码 {}），建议执行离线修复", resp.exit_code)
    };
    (mode, clean, repaired, summary)
}

fn build_fallback_remount_params(
    base_cfg: &RuntimeConfig,
    entry: &MountedDiskEntry,
    snap: Option<&web::WebSessionSnapshot>,
) -> MountParams {
    let mut p = MountParams::default();
    p.target = entry.target.clone();
    p.mount_point = Some(entry.mount_point.clone());
    p.read_only = Some(entry.read_only);
    p.ignore_permissions = Some(entry.ignore_permissions);
    p.puid = Some(snap.map_or(base_cfg.puid, |s| s.puid));
    p.pgid = Some(snap.map_or(base_cfg.pgid, |s| s.pgid));
    p.volume = base_cfg.volume.clone();
    p.snapshot = entry.active_snapshot.clone();
    p.key_file = base_cfg.key_file.clone();
    p.fast_boot = Some(snap.map_or(base_cfg.fast_boot, |s| s.fast_boot));
    p.macos_version = Some(snap.map_or_else(
        || base_cfg.macos_version.to_string(),
        |s| s.macos_version.clone(),
    ));
    p.engine = entry
        .engine
        .clone()
        .or_else(|| snap.and_then(|s| s.default_engine.clone()));
    p.disk_bus = entry
        .disk_bus
        .clone()
        .or_else(|| snap.map(|s| s.disk_bus.clone()));
    p.read_only_volumes = collect_ro_volume_selectors(&entry.volumes);
    p
}

async fn handle_web(cfg: &mut RuntimeConfig, args: &WebArgs) -> Result<()> {
    let explicit_port = args.port.is_some()
        || std::env::var("WEB_PORT")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
    if let Some(bind) = args.bind {
        cfg.web_bind = bind;
    }
    if let Some(port) = args.port {
        if port == 0 {
            bail!("--port 不能为 0");
        }
        cfg.web_port = port;
    }
    if args.no_auth {
        cfg.web_no_auth = true;
    }
    if args.no_open {
        cfg.web_no_open = true;
    }

    cfg.ensure_runtime_ready()
        .context("准备内置运行时组件失败")?;
    let kvm_available = probe_kvm_rw();
    let mode_label = if is_container_env() {
        "container"
    } else {
        "native"
    };

    let (listener, addr) = {
        let initial_addr = SocketAddr::new(cfg.web_bind, cfg.web_port);
        match TcpListener::bind(initial_addr).await {
            Ok(l) => (l, initial_addr),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && !explicit_port => {
                let mut bound = None;
                for p in cfg.web_port.saturating_add(1)..=cfg.web_port.saturating_add(10) {
                    let try_addr = SocketAddr::new(cfg.web_bind, p);
                    if let Ok(l) = TcpListener::bind(try_addr).await {
                        cfg.web_port = p;
                        bound = Some((l, try_addr));
                        break;
                    }
                }
                bound.with_context(|| {
                    format!(
                        "端口 {} 及后续 10 个端口均已被占用，请通过 --port 指定空闲端口",
                        initial_addr.port()
                    )
                })?
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("绑定 WebUI 监听地址 {initial_addr} 失败"));
            }
        }
    };

    let controller = LiveWebController::new(cfg.clone(), true);
    let state = WebAppState::new(
        cfg.clone(),
        SessionPhase::Idle,
        true,
        Arc::clone(&controller) as Arc<dyn MountController>,
    );
    controller.bind_web_state(state.clone());

    let display_host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        addr.ip().to_string()
    };
    let base_url = format!("http://{display_host}:{}", addr.port());
    let launch_url = if let Some(ref tok) = state.auth.expected_token {
        if state.auth.auto_generated {
            format!("{base_url}/?token={}", tok.as_str())
        } else {
            base_url.clone()
        }
    } else {
        base_url.clone()
    };

    println!("=== anymacfs 控制台已就绪 ===");
    println!("  运行平台: {mode_label}");
    println!("  打开控制台: {launch_url}");
    println!("  默认挂载目录: {}", cfg.mount_point.display());
    println!("  极速启动 (FAST_BOOT): {}", if cfg.fast_boot { "已开启" } else { "已关闭" });
    #[cfg(target_os = "windows")]
    {
        let wf = winfsp::detect_winfsp();
        if wf.installed {
            println!(
                "  WinFsp 驱动: 已安装 ({})",
                wf.version.as_deref().unwrap_or("ready")
            );
        } else {
            println!("  WinFsp 驱动: 未安装（请运行 `winget install WinFsp.WinFsp` 或访问 https://winfsp.dev 安装）");
        }
        if kvm_available {
            println!("  WHPX 硬件加速: 可用 (Windows Hypervisor Platform 正常)");
        } else {
            println!("  WHPX 硬件加速: 不可用（只读模式无需 WHPX；如需读写请在“启用或关闭 Windows 功能”中开启 Windows 虚拟机监控程序平台并重启）");
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if kvm_available {
            println!("  KVM 硬件加速: 可用 (/dev/kvm 读写正常)");
        } else {
            println!("  KVM 硬件加速: 不可用 (/dev/kvm 无读写权限或未启用；请检查 `ls -l /dev/kvm` 或执行 `sudo usermod -aG kvm $USER` / `sudo chmod 666 /dev/kvm`)");
        }
    }

    if config::has_desktop_gui_session() && !cfg.web_no_open {
        let force_browser = std::env::var("ANYMACFS_OPEN_BROWSER")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .is_some_and(|s| matches!(s.as_str(), "1" | "true" | "yes" | "on" | "y"));
        let _ = desktop::launch_desktop_ui_or_browser(
            &base_url,
            state.auth.expected_token.as_ref().map(|s| s.as_str()),
            force_browser,
        );
    }

    let mut web_task = tokio::spawn(async move { serve_web_with_listener(listener, state).await });

    tokio::select! {
        res = &mut web_task => {
            res.context("WebUI 服务任务异常退出")??;
        }
        _ = wait_shutdown_signal() => {
            info!("收到退出信号，正在安全关闭 Web 管理服务与活动挂载");
            controller.shutdown_active_on_exit().await;
            web_task.abort();
        }
    }

    Ok(())
}

// ============================================================================
// Mount / Unmount / Status Commands
// ============================================================================

struct FuseSessionAdapter {
    handle: FuseSessionHandle,
    ctx_shutting_down: Arc<AtomicBool>,
}

impl FuseHandleLike for FuseSessionAdapter {
    fn set_shutting_down(&self, val: bool) {
        self.ctx_shutting_down.store(val, Ordering::SeqCst);
        self.handle.set_shutting_down(val);
    }

    fn unmount(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), LifecycleError>> + Send + '_>> {
        Box::pin(async move {
            self.handle
                .unmount()
                .await
                .map_err(|e| LifecycleError::FuseUnmount(e.to_string()))
        })
    }

    fn stats(&self) -> IoStatsSnapshot {
        let s = self.handle.stats();
        IoStatsSnapshot {
            read_bytes: s.read_bytes,
            write_bytes: s.write_bytes,
            ops_total: s.ops_total,
        }
    }

    fn stats_reader(&self) -> Option<Arc<dyn Fn() -> IoStatsSnapshot + Send + Sync>> {
        let counters = Arc::clone(self.handle.counters());
        Some(Arc::new(move || {
            let s = counters.snapshot();
            IoStatsSnapshot {
                read_bytes: s.read_bytes,
                write_bytes: s.write_bytes,
                ops_total: s.ops_total,
            }
        }))
    }

    fn routed_subpaths(&self) -> Vec<(u32, String)> {
        self.handle
            .routed_volumes
            .iter()
            .map(|v| (v.vol_id, v.mount_subpath.clone()))
            .collect()
    }

    fn set_volume_read_only(
        &self,
        vol_id: u32,
        read_only: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<bool, LifecycleError>> + Send + '_>> {
        Box::pin(async move {
            self.handle
                .set_volume_read_only(vol_id, read_only)
                .await
                .map_err(|e| LifecycleError::FuseMount(e.to_string()))
        })
    }
}

async fn start_fuse_adapter(
    ctx: lifecycle::MountFuseContext,
) -> Result<FuseSessionAdapter, LifecycleError> {
    let fuse_cfg = FuseMountConfig::from_runtime_config(&ctx.cfg)
        .with_fast_disk_bus(ctx.fast_disk_bus)
        .with_initial_ro_vol_ids(ctx.initial_ro_vol_ids);
    let ctx_shutting_down = Arc::clone(&ctx.shutting_down);
    let handle = mount_and_serve(fuse_cfg, ctx.pool, &ctx.volumes)
        .await
        .map_err(|e| LifecycleError::FuseMount(e.to_string()))?;
    Ok(FuseSessionAdapter {
        handle,
        ctx_shutting_down,
    })
}

async fn handle_mount(cfg: &RuntimeConfig) -> Result<()> {
    let Some(ref target) = cfg.target else {
        bail!("未指定 TARGET。请传入目标块设备或镜像路径（或使用 `anymacfs web` 启动管理面板，或 `anymacfs probe` 进行无盘引导探测）。");
    };
    let target_path = Path::new(target);
    if crate::disk::format::is_windows_raw_device_path(target_path) {
        if let Err(err) = std::fs::OpenOptions::new().read(true).open(target_path) {
            match err.kind() {
                std::io::ErrorKind::NotFound => bail!("目标设备或镜像不存在: {target}"),
                std::io::ErrorKind::PermissionDenied => {
                    bail!(
                        "无权直接访问物理磁盘 {target}（请打开 AnyMacFS 桌面客户端挂载，或以管理员身份运行终端）"
                    )
                }
                _ => {}
            }
        }
    } else if classify_try_exists_result(target_path.try_exists())
        == TargetExistence::NotFound
    {
        bail!("目标设备或镜像不存在: {target}");
    }

    let mut web_task = None;
    let mut companion_ctrl = None;
    let mut opts = MountFlowOptions::default();

    if cfg.web_enable {
        let addr = SocketAddr::new(cfg.web_bind, cfg.web_port);
        match TcpListener::bind(addr).await {
            Ok(listener) => {
                let controller = LiveWebController::new(cfg.clone(), false);
                let state = WebAppState::new(
                    cfg.clone(),
                    SessionPhase::Booting,
                    false,
                    Arc::clone(&controller) as Arc<dyn MountController>,
                );
                controller.bind_web_state(state.clone());
                opts.observer = Some(controller.build_observer());
                opts.unlock_notify = Some(Arc::clone(&controller.unlock_notify));
                companion_ctrl = Some(controller);
                web_task = Some(tokio::spawn(async move {
                    if let Err(e) = serve_web_with_listener(listener, state).await {
                        warn!(error = %e, "伴随 WebUI 服务异常结束");
                    }
                }));
            }
            Err(e) => {
                warn!(
                    addr = %addr,
                    error = %e,
                    "伴随 WebUI 端口绑定失败，将继续运行 CLI 挂载"
                );
            }
        }
    }

    let format_force_ro = disk::format::probe_image_format(Path::new(target))
        .ok()
        .is_some_and(|f| f.force_read_only);
    let effective_ro = cfg.read_only || cfg.snapshot.is_some() || format_force_ro;
    let route = decide_engine_route(cfg.engine, effective_ro);

    let res = match route {
        EffectiveEngineChoice::NativeOnly => run_native_ro_mount_flow(cfg, opts).await,
        EffectiveEngineChoice::AutoNativeThenVm => {
            match run_native_ro_mount_flow(cfg, opts).await {
                Ok(()) => Ok(()),
                Err(LifecycleError::RoUnsupported(reason)) => {
                    warn!(
                        target = %target,
                        reason = %reason,
                        "原生只读引擎不支持当前镜像/特性，自动回退到 macOS 虚拟机"
                    );
                    eprintln!(
                        "原生只读引擎不支持当前镜像/特性 ({reason})，正在自动回退到 macOS 虚拟机..."
                    );
                    let mut vm_opts = MountFlowOptions::default();
                    if let Some(ref ctrl) = companion_ctrl {
                        vm_opts.observer = Some(ctrl.build_observer());
                        vm_opts.unlock_notify = Some(Arc::clone(&ctrl.unlock_notify));
                    }
                    run_mount_flow_with_options(cfg, vm_opts, start_fuse_adapter).await
                }
                Err(other) => Err(other),
            }
        }
        EffectiveEngineChoice::VmOnly => {
            run_mount_flow_with_options(cfg, opts, start_fuse_adapter).await
        }
    };
    if let Some(task) = web_task {
        task.abort();
    }

    res.map_err(anyhow::Error::from)
}

fn web_snapshot_to_ctrl_status(snap: web::WebSessionSnapshot) -> CtrlStatusResponse {
    CtrlStatusResponse {
        phase: snap.phase,
        pid: snap.pid,
        target: snap.target,
        mount_point: snap.mount_point,
        read_only: snap.read_only,
        ignore_permissions: snap.ignore_permissions,
        puid: snap.puid,
        pgid: snap.pgid,
        macos_version: snap.macos_version,
        engine: snap.engine,
        disk_bus: snap.disk_bus,
        network_mode: snap.network_mode,
        mtu: snap.mtu,
        fast_boot: snap.fast_boot,
        active_snapshot: snap.active_snapshot,
        stage: snap.stage,
        stage_detail: snap.stage_detail,
        stage_pct: snap.stage_pct,
        volumes: snap.volumes,
        mounts: snap.mounts,
        stats: snap.stats,
        error: snap.error,
    }
}

pub(crate) fn daemon_mount_entry_matches_query(
    entry: &MountedDiskEntry,
    query: &str,
    is_windows: bool,
) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return false;
    }
    if entry.mount_id == q
        || entry.target == q
        || (!entry.canon_target.is_empty() && entry.canon_target == q)
    {
        return true;
    }

    let norm_q = lifecycle::normalize_cli_mount_query(q, is_windows);
    if norm_q.is_empty() {
        return false;
    }

    if lifecycle::normalize_cli_mount_query(&entry.target, is_windows) == norm_q {
        return true;
    }
    if !entry.canon_target.is_empty()
        && lifecycle::normalize_cli_mount_query(&entry.canon_target, is_windows) == norm_q
    {
        return true;
    }
    let mp_str = entry.mount_point.to_string_lossy();
    if mp_str == q || lifecycle::normalize_cli_mount_query(&mp_str, is_windows) == norm_q {
        return true;
    }

    if let Ok(canon_q) = fs::canonicalize(q) {
        if let Ok(canon_t) = fs::canonicalize(&entry.target) {
            if canon_q == canon_t {
                return true;
            }
        }
        if let Ok(canon_mp) = fs::canonicalize(&entry.mount_point) {
            if canon_q == canon_mp {
                return true;
            }
        }
    }

    false
}

fn query_status_via_daemon_endpoint(endpoint: &str) -> Result<Option<CtrlStatusResponse>> {
    let Ok(client) = DaemonIpcClient::connect_endpoint(endpoint) else {
        return Ok(None);
    };
    let reply = client
        .call_sync(InProcessRequest {
            method: "GET".to_string(),
            path_and_query: "/api/v1/status".to_string(),
            body: Vec::new(),
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if reply.status != 200 {
        bail!(
            "后台服务状态查询返回 HTTP {}: {}",
            reply.status,
            String::from_utf8_lossy(&reply.body)
        );
    }
    let snap: web::WebSessionSnapshot =
        serde_json::from_slice(&reply.body).context("解析后台服务状态 JSON 失败")?;
    Ok(Some(web_snapshot_to_ctrl_status(snap)))
}

fn extract_daemon_error_message(body: &[u8], status: u16) -> String {
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return msg.to_string();
        }
    }
    let raw = String::from_utf8_lossy(body).trim().to_string();
    if raw.is_empty() {
        format!("后台服务请求失败 (status={status})")
    } else {
        raw
    }
}

fn trigger_unmount_via_daemon_endpoint(
    endpoint: &str,
    target_or_mount: Option<&str>,
) -> Result<Option<CtrlUnmountResponse>> {
    let Ok(client) = DaemonIpcClient::connect_endpoint(endpoint) else {
        return Ok(None);
    };

    let filter_opt = target_or_mount.map(str::trim).filter(|s| !s.is_empty());
    let unmount_requests: Vec<UnmountParams> = if let Some(filter) = filter_opt {
        let st_reply = client
            .call_sync(InProcessRequest {
                method: "GET".to_string(),
                path_and_query: "/api/v1/status".to_string(),
                body: Vec::new(),
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if st_reply.status != 200 {
            bail!(
                "{}",
                extract_daemon_error_message(&st_reply.body, st_reply.status)
            );
        }
        let snap: web::WebSessionSnapshot =
            serde_json::from_slice(&st_reply.body).context("解析后台服务状态 JSON 失败")?;
        let is_windows = cfg!(target_os = "windows");
        let matched_ids: Vec<String> = snap
            .mounts
            .iter()
            .filter(|m| daemon_mount_entry_matches_query(m, filter, is_windows))
            .map(|m| m.mount_id.clone())
            .collect();

        // CRITICAL SAFETY GUARD: Never send an empty `/api/v1/unmount` request when a specific
        // target/mountpoint was requested and did not match, otherwise all mounted disks would be ejected!
        if matched_ids.is_empty() {
            if snap.mounts.is_empty() {
                bail!("当前没有已挂载的磁盘（未找到匹配 '{filter}' 的挂载项）");
            }
            let active_desc: Vec<String> = snap
                .mounts
                .iter()
                .map(|m| format!("{} -> {}", m.target, m.mount_point.display()))
                .collect();
            bail!(
                "未找到匹配 '{filter}' 的已挂载磁盘（当前已挂载: {}）",
                active_desc.join(", ")
            );
        }

        matched_ids
            .into_iter()
            .map(|mid| UnmountParams {
                mount_id: Some(mid),
                target: None,
                all: false,
                force: false,
                stop_vm: true,
            })
            .collect()
    } else {
        vec![UnmountParams {
            mount_id: None,
            target: None,
            all: true,
            force: false,
            stop_vm: true,
        }]
    };

    let mut warnings = Vec::new();
    let mut last_msg = "安全弹出完成".to_string();
    for params in unmount_requests {
        let body = serde_json::to_vec(&params).context("序列化后台服务卸载请求失败")?;
        let reply = client
            .call_sync(InProcessRequest {
                method: "POST".to_string(),
                path_and_query: "/api/v1/unmount".to_string(),
                body,
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if reply.status != 200 {
            return Ok(Some(CtrlUnmountResponse {
                ok: false,
                message: extract_daemon_error_message(&reply.body, reply.status),
                warnings,
            }));
        }
        let val: serde_json::Value =
            serde_json::from_slice(&reply.body).context("解析后台服务卸载响应失败")?;
        if let Some(arr) = val.get("warnings").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    warnings.push(s.to_string());
                }
            }
        }
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            last_msg = msg.to_string();
        }
        if val.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            return Ok(Some(CtrlUnmountResponse {
                ok: false,
                message: last_msg,
                warnings,
            }));
        }
    }

    Ok(Some(CtrlUnmountResponse {
        ok: true,
        message: last_msg,
        warnings,
    }))
}

async fn resolve_cli_status_with(
    cfg: &RuntimeConfig,
    explicit_run_dir: bool,
    daemon_endpoint: Option<String>,
) -> Result<CtrlStatusResponse> {
    let sock_path = if explicit_run_dir {
        ctrl_sock_path(cfg)
    } else {
        resolve_existing_ctrl_sock(cfg)
    };
    match query_status_via_sock(&sock_path).await {
        Ok(st) => Ok(st),
        Err(sock_err) => {
            if explicit_run_dir {
                return Err(anyhow::Error::from(sock_err));
            }
            if let Some(ep) = daemon_endpoint {
                if let Some(st) =
                    tokio::task::spawn_blocking(move || query_status_via_daemon_endpoint(&ep))
                        .await
                        .context("查询后台守护服务状态任务异常")??
                {
                    return Ok(st);
                }
            }
            Err(anyhow::Error::from(sock_err))
        }
    }
}

async fn resolve_cli_unmount_with(
    cfg: &RuntimeConfig,
    target_or_mount: Option<&str>,
    explicit_run_dir: bool,
    daemon_endpoint: Option<String>,
) -> Result<CtrlUnmountResponse> {
    let sock_path = if explicit_run_dir {
        ctrl_sock_path(cfg)
    } else {
        resolve_existing_ctrl_sock(cfg)
    };
    let has_specific_filter = target_or_mount
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    match trigger_unmount_via_sock(&sock_path, target_or_mount, false).await {
        Ok(resp) if resp.ok => Ok(resp),
        Ok(local_resp) => {
            // Only fall through to the background daemon when the local foreground instance
            // explicitly reported a target/mountpoint mismatch and RUN_DIR was not overridden.
            if !explicit_run_dir
                && has_specific_filter
                && local_resp.message.starts_with("未找到匹配")
            {
                if let Some(ep) = daemon_endpoint {
                    let filter_owned = target_or_mount.map(str::to_string);
                    if let Some(daemon_resp) = tokio::task::spawn_blocking(move || {
                        trigger_unmount_via_daemon_endpoint(&ep, filter_owned.as_deref())
                    })
                    .await
                    .context("请求后台守护服务卸载任务异常")??
                    {
                        return Ok(daemon_resp);
                    }
                }
            }
            Ok(local_resp)
        }
        Err(sock_err) => {
            if explicit_run_dir {
                return Err(anyhow::Error::from(sock_err));
            }
            if let Some(ep) = daemon_endpoint {
                let filter_owned = target_or_mount.map(str::to_string);
                if let Some(daemon_resp) = tokio::task::spawn_blocking(move || {
                    trigger_unmount_via_daemon_endpoint(&ep, filter_owned.as_deref())
                })
                .await
                .context("请求后台守护服务卸载任务异常")??
                {
                    return Ok(daemon_resp);
                }
            }
            Err(anyhow::Error::from(sock_err))
        }
    }
}

async fn handle_unmount(cfg: &RuntimeConfig, args: &UnmountArgs) -> Result<()> {
    let explicit_run_dir = lifecycle::has_explicit_run_dir();
    let resp = resolve_cli_unmount_with(
        cfg,
        args.target_or_mount.as_deref(),
        explicit_run_dir,
        Some(default_daemon_endpoint()),
    )
    .await?;

    for w in &resp.warnings {
        warn!(warning = %w, "卸载警告");
    }
    if resp.ok {
        println!("{}", resp.message);
        Ok(())
    } else {
        bail!("{}", resp.message);
    }
}

fn request_volume_access_via_daemon_endpoint(
    endpoint: &str,
    params: &SetVolumeAccessParams,
) -> Result<Option<SetVolumeAccessResult>> {
    let Ok(client) = DaemonIpcClient::connect_endpoint(endpoint) else {
        return Ok(None);
    };
    let body = serde_json::to_vec(params).context("序列化分区访问模式切换请求失败")?;
    let reply = client
        .call_sync(InProcessRequest {
            method: "POST".to_string(),
            path_and_query: "/api/v1/volumes/access".to_string(),
            body,
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if reply.status != 200 {
        bail!(
            "{}",
            extract_daemon_error_message(&reply.body, reply.status)
        );
    }
    let res: SetVolumeAccessResult =
        serde_json::from_slice(&reply.body).context("解析后台服务分区访问模式响应失败")?;
    Ok(Some(res))
}

fn decode_chunked_http_body(raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            bail!("无效的 chunked HTTP 响应（缺少块长度换行）");
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_end])
            .context("无效的 chunked 长度行")?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("无效的 chunked 块大小: {size_hex}"))?;
        pos += rel_end + 2;
        if chunk_len == 0 {
            break;
        }
        if pos + chunk_len > raw.len() {
            bail!("chunked HTTP 响应体不完整");
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

fn parse_http_api_url_with_path(api_url: &str, endpoint_path: &str) -> Result<(String, String, String)> {
    let trimmed = api_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("无效的 --api-url 地址");
    }
    if trimmed.starts_with("https://") {
        bail!("--api-url 暂仅支持 http:// 地址，或省略 --api-url 通过本地守护服务 IPC 连接");
    }
    let rest = trimmed
        .strip_prefix("http://")
        .unwrap_or(trimmed);
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        bail!("无效的 --api-url 地址: {api_url}");
    }
    let connect_addr = if authority.starts_with('[') {
        if authority.contains("]:") {
            authority.to_string()
        } else {
            format!("{authority}:80")
        }
    } else if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let req_path = format!("{base_path}{endpoint_path}");
    Ok((connect_addr, authority.to_string(), req_path))
}

fn parse_http_api_url(api_url: &str) -> Result<(String, String, String)> {
    parse_http_api_url_with_path(api_url, "/api/v1/volumes/access")
}

async fn request_volume_access_via_http(
    api_url: &str,
    token: Option<&str>,
    params: &SetVolumeAccessParams,
) -> Result<SetVolumeAccessResult> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (connect_addr, host_header, req_path) = parse_http_api_url(api_url)?;
    let payload = serde_json::to_vec(params).context("序列化分区访问模式切换请求失败")?;

    let mut raw_req = format!(
        "POST {req_path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        raw_req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    raw_req.push_str("\r\n");

    let raw_resp = tokio::time::timeout(Duration::from_secs(30), async {
        let mut stream = tokio::net::TcpStream::connect(&connect_addr)
            .await
            .with_context(|| format!("连接 HTTP API {connect_addr} 失败"))?;
        stream
            .write_all(raw_req.as_bytes())
            .await
            .context("发送 HTTP 请求头失败")?;
        stream
            .write_all(&payload)
            .await
            .context("发送 HTTP 请求体失败")?;
        stream.flush().await.context("刷新 HTTP 请求失败")?;

        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .context("读取 HTTP 响应失败")?;
        Ok::<Vec<u8>, anyhow::Error>(buf)
    })
    .await
    .context("请求 HTTP API 超时 (30s)")??;

    let Some(header_end) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        bail!("HTTP API 返回了格式无效的响应");
    };
    let header_str = std::str::from_utf8(&raw_resp[..header_end])
        .context("HTTP 响应头不是有效 UTF-8")?;
    let mut lines = header_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("无法解析 HTTP 响应状态行: {status_line}"))?;
    let is_chunked = lines.any(|line| {
        if let Some((k, v)) = line.split_once(':') {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        } else {
            false
        }
    });
    let raw_body = &raw_resp[header_end + 4..];
    let body = if is_chunked {
        decode_chunked_http_body(raw_body)?
    } else {
        raw_body.to_vec()
    };

    if status != 200 {
        bail!("{}", extract_daemon_error_message(&body, status));
    }
    let res: SetVolumeAccessResult =
        serde_json::from_slice(&body).context("解析分区访问模式切换响应失败")?;
    Ok(res)
}

async fn handle_volume_access(cfg: &RuntimeConfig, args: &VolumeAccessArgs) -> Result<()> {
    let params = SetVolumeAccessParams {
        mount_id: args
            .mount_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        vol_id: args.vol_id,
        device: args
            .volume
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        read_only: args.read_only,
    };

    let token = args
        .token
        .as_ref()
        .map(|s| s.expose().to_string())
        .or_else(|| cfg.web_token.as_ref().map(|s| s.expose().to_string()));

    let res = if let Some(ref api_url) = args.api_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        request_volume_access_via_http(api_url, token.as_deref(), &params).await?
    } else {
        let ep = default_daemon_endpoint();
        let params_bg = params.clone();
        let ep_bg = ep.clone();
        match tokio::task::spawn_blocking(move || {
            request_volume_access_via_daemon_endpoint(&ep_bg, &params_bg)
        })
        .await
        .context("请求后台守护服务切换分区访问模式任务异常")??
        {
            Some(r) => r,
            None => {
                if let Ok(env_url) = std::env::var("ANYMACFS_API_URL") {
                    let trimmed = env_url.trim();
                    if !trimmed.is_empty() {
                        request_volume_access_via_http(trimmed, token.as_deref(), &params).await?
                    } else {
                        bail!(
                            "无法连接到 AnyMacFS 后台守护服务（{ep}），请先启动守护服务或通过 --api-url 指定 Web API 地址"
                        );
                    }
                } else {
                    bail!(
                        "无法连接到 AnyMacFS 后台守护服务（{ep}），请先启动守护服务或通过 --api-url 指定 Web API 地址"
                    );
                }
            }
        }
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&res)?);
        return Ok(());
    }

    let mode_zh = if res.read_only {
        "只读 (RO)"
    } else {
        "读写 (RW)"
    };
    println!(
        "分区访问模式已切换: [{}] {} ({}, vol_id={}) -> {}",
        res.mount_id, res.name, res.device, res.vol_id, mode_zh
    );
    if !res.message.trim().is_empty() {
        println!("  说明: {}", res.message);
    }
    Ok(())
}

fn request_fsck_via_daemon_endpoint(
    endpoint: &str,
    params: &FsckVolumeParams,
) -> Result<Option<FsckVolumeResult>> {
    let Ok(client) = DaemonIpcClient::connect_endpoint(endpoint) else {
        return Ok(None);
    };
    let body = serde_json::to_vec(params).context("序列化文件系统体检/修复请求失败")?;
    let reply = client
        .call_sync(InProcessRequest {
            method: "POST".to_string(),
            path_and_query: "/api/v1/fsck".to_string(),
            body,
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if reply.status != 200 {
        bail!(
            "{}",
            extract_daemon_error_message(&reply.body, reply.status)
        );
    }
    let res: FsckVolumeResult =
        serde_json::from_slice(&reply.body).context("解析后台服务文件系统体检/修复响应失败")?;
    Ok(Some(res))
}

async fn request_fsck_via_http(
    api_url: &str,
    token: Option<&str>,
    params: &FsckVolumeParams,
) -> Result<FsckVolumeResult> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (connect_addr, host_header, req_path) =
        parse_http_api_url_with_path(api_url, "/api/v1/fsck")?;
    let payload = serde_json::to_vec(params).context("序列化文件系统体检/修复请求失败")?;

    let mut raw_req = format!(
        "POST {req_path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        raw_req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    raw_req.push_str("\r\n");

    let raw_resp = tokio::time::timeout(Duration::from_secs(360), async {
        let mut stream = tokio::net::TcpStream::connect(&connect_addr)
            .await
            .with_context(|| format!("连接 HTTP API {connect_addr} 失败"))?;
        stream
            .write_all(raw_req.as_bytes())
            .await
            .context("发送 HTTP 请求头失败")?;
        stream
            .write_all(&payload)
            .await
            .context("发送 HTTP 请求体失败")?;
        stream.flush().await.context("刷新 HTTP 请求失败")?;

        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .context("读取 HTTP 响应失败")?;
        Ok::<Vec<u8>, anyhow::Error>(buf)
    })
    .await
    .context("请求 HTTP API 超时 (360s)")??;

    let Some(header_end) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        bail!("HTTP API 返回了格式无效的响应");
    };
    let header_str = std::str::from_utf8(&raw_resp[..header_end])
        .context("HTTP 响应头不是有效 UTF-8")?;
    let mut lines = header_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("无法解析 HTTP 响应状态行: {status_line}"))?;
    let is_chunked = lines.any(|line| {
        if let Some((k, v)) = line.split_once(':') {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        } else {
            false
        }
    });
    let raw_body = &raw_resp[header_end + 4..];
    let body = if is_chunked {
        decode_chunked_http_body(raw_body)?
    } else {
        raw_body.to_vec()
    };

    if status != 200 {
        bail!("{}", extract_daemon_error_message(&body, status));
    }
    let res: FsckVolumeResult =
        serde_json::from_slice(&body).context("解析文件系统体检/修复响应失败")?;
    Ok(res)
}

async fn handle_fsck(cfg: &RuntimeConfig, args: &FsckArgs) -> Result<()> {
    if let Err(msg) = args.validate() {
        bail!("{msg}");
    }

    let params = FsckVolumeParams {
        mount_id: args
            .mount_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        device: args
            .device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        repair: args.repair,
        confirm: args.repair && args.yes,
    };

    let token = args
        .token
        .as_ref()
        .map(|s| s.expose().to_string())
        .or_else(|| cfg.web_token.as_ref().map(|s| s.expose().to_string()));

    let res = if let Some(ref api_url) =
        args.api_url.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        request_fsck_via_http(api_url, token.as_deref(), &params).await?
    } else {
        let ep = default_daemon_endpoint();
        let params_bg = params.clone();
        let ep_bg = ep.clone();
        match tokio::task::spawn_blocking(move || {
            request_fsck_via_daemon_endpoint(&ep_bg, &params_bg)
        })
        .await
        .context("请求后台守护服务执行文件系统体检/修复任务异常")??
        {
            Some(r) => r,
            None => {
                if let Ok(env_url) = std::env::var("ANYMACFS_API_URL") {
                    let trimmed = env_url.trim();
                    if !trimmed.is_empty() {
                        request_fsck_via_http(trimmed, token.as_deref(), &params).await?
                    } else {
                        bail!(
                            "无法连接到 AnyMacFS 后台守护服务（{ep}），请先启动守护服务或通过 --api-url 指定 Web API 地址"
                        );
                    }
                } else {
                    bail!(
                        "无法连接到 AnyMacFS 后台守护服务（{ep}），请先启动守护服务或通过 --api-url 指定 Web API 地址"
                    );
                }
            }
        }
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&res)?);
        return Ok(());
    }

    let mode_zh = if res.mode == "repair" {
        "离线修复 (repair)"
    } else {
        "在线体检 (verify)"
    };
    let status_zh = if res.repaired {
        "已修复"
    } else if res.clean {
        "健康正常"
    } else {
        "发现异常"
    };
    let vol_display = res
        .volume_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|n| format!("{n} (/dev/{})", res.device))
        .unwrap_or_else(|| format!("/dev/{}", res.device));

    println!("文件系统检查报告 [{}]: {}", res.mount_id, vol_display);
    println!("  文件系统: {}", res.fs_type.to_uppercase());
    println!("  执行模式: {mode_zh}");
    println!("  检查结论: {status_zh} (exit_code={})", res.exit_code);
    println!("  执行耗时: {:.2}s ({} ms)", res.duration_ms as f64 / 1000.0, res.duration_ms);
    if res.mode == "repair" {
        println!(
            "  自动重挂: {}",
            if res.remounted { "已重新挂载" } else { "未重新挂载" }
        );
    }
    println!("  摘要说明: {}", res.summary);
    if let Some(ref w) = res.warning {
        println!("  注意事项: {w}");
    }
    if !res.output.trim().is_empty() {
        println!("  详细输出:\n{}", res.output);
    }
    Ok(())
}

async fn handle_status(cfg: &RuntimeConfig, args: &StatusArgs) -> Result<()> {
    let explicit_run_dir = lifecycle::has_explicit_run_dir();
    let st = resolve_cli_status_with(cfg, explicit_run_dir, Some(default_daemon_endpoint())).await?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(());
    }

    let phase_label = match st.phase {
        SessionPhase::Idle => "空闲 (idle)",
        SessionPhase::Booting => "启动中 (booting)",
        SessionPhase::Locked => "等待解锁 (locked)",
        SessionPhase::Mounted => "已挂载 (mounted)",
        SessionPhase::Unmounting => "卸载中 (unmounting)",
        SessionPhase::Error => "错误 (error)",
    };

    println!("anymacfs 运行状态: {phase_label}");
    println!("  进程 PID: {}", st.pid);
    println!("  目标设备: {}", st.target.as_deref().unwrap_or("-"));
    println!("  挂载路径: {}", st.mount_point.display());
    println!(
        "  挂载模式: {} | 忽略权限: {} (PUID={}, PGID={})",
        if st.read_only { "只读 (RO)" } else { "读写 (RW)" },
        st.ignore_permissions,
        st.puid,
        st.pgid
    );
    println!(
        "  挂载引擎: {} | 虚拟机: macOS {} | 磁盘总线: {} | 网络: {} (MTU={}) | FAST_BOOT={}",
        st.engine.as_deref().unwrap_or("-"),
        st.macos_version,
        st.disk_bus,
        st.network_mode,
        st.mtu,
        st.fast_boot
    );
    if let Some(ref snap) = st.active_snapshot {
        println!("  当前快照: {snap} (只读)");
    }
    if let Some(ref err) = st.error {
        println!("  最近错误: {err}");
    }
    if st.mounts.len() > 1 {
        println!("  已挂载磁盘 ({} 个):", st.mounts.len());
        for m in &st.mounts {
            println!(
                "    - [{}] {} -> {} ({}, engine={}, phase={:?})",
                m.mount_id,
                m.target,
                m.mount_point.display(),
                if m.read_only { "RO" } else { "RW" },
                m.engine.as_deref().unwrap_or("-"),
                m.phase,
            );
        }
    }
    println!("  已挂载卷 ({} 个):", st.volumes.len());
    for v in &st.volumes {
        println!(
            "    - [vol_id={}] {} (/dev/{}, {}, 子路径={}) 总容量={} MiB, 可用={} MiB",
            v.vol_id,
            v.name,
            v.dev,
            v.fs_type,
            v.mount_subpath,
            v.capacity_bytes / (1024 * 1024),
            v.free_bytes / (1024 * 1024),
        );
    }
    println!(
        "  I/O 统计: ops={}, 读取={} 字节, 写入={} 字节",
        st.stats.ops_total, st.stats.read_bytes, st.stats.write_bytes
    );
    Ok(())
}

// ============================================================================
// Cache & M1 Probe Commands
// ============================================================================

async fn handle_cache(cfg: &RuntimeConfig, action: CacheAction) -> Result<()> {
    match action {
        CacheAction::Status => {
            println!("缓存目录: {}", cfg.cache_dir.display());
            for ver in [
                MacOsVersion::Sequoia,
                MacOsVersion::Sonoma,
                MacOsVersion::Ventura,
            ] {
                let ver_dir = cfg.cache_dir.join(ver.as_str());
                let dmg = ver_dir.join("BaseSystem.dmg");
                let meta = ver_dir.join(".patch-meta.json");
                if dmg.is_file() {
                    let size_mb = fs::metadata(&dmg)
                        .map(|m| m.len() / (1024 * 1024))
                        .unwrap_or(0);
                    let patched = if meta.is_file() { "已打补丁" } else { "未校验元数据" };
                    println!(
                        "  - {ver}: 已缓存 ({size_mb} MiB, {patched}, {})",
                        dmg.display()
                    );
                } else {
                    println!("  - {ver}: 未缓存");
                }
            }

            let boot_img = cfg.cache_dir.join("boot.img");
            if boot_img.is_file() {
                let size_mb = fs::metadata(&boot_img)
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                println!("  - OpenCore boot.img: 已缓存 ({size_mb} MiB)");
            } else {
                println!("  - OpenCore boot.img: 未构建");
            }

            let snapshots = qemu::snapshot::list_snapshots(&cfg.cache_dir)
                .context("扫描 FAST_BOOT 快照目录失败")?;
            if snapshots.is_empty() {
                println!("  - FAST_BOOT 快照: 暂无");
            } else {
                println!("  - FAST_BOOT 快照 ({} 项):", snapshots.len());
                for snap in snapshots {
                    let state_mb = snap.vmstate_bytes / (1024 * 1024);
                    let status = if snap.complete_files {
                        "完整"
                    } else {
                        "不完整"
                    };
                    let detail = match snap.meta {
                        Some(m) => format!(
                            "{} / {} vCPU / {} MiB RAM / 创建于 {}",
                            m.macos_version, m.cpu_cores, m.ram_mib, m.created_at
                        ),
                        None => snap.dir_name.clone(),
                    };
                    println!("    * [{}] {} ({} MiB)", status, detail, state_mb);
                }
            }
            Ok(())
        }
        CacheAction::Clear { all } => {
            if all {
                let removed_snaps = qemu::snapshot::clear_snapshots(&cfg.cache_dir, None)
                    .context("清理全部快照片段失败")?;
                if cfg.cache_dir.exists() {
                    for entry in fs::read_dir(&cfg.cache_dir)? {
                        let entry = entry?;
                        let path = entry.path();
                        if path.is_dir() {
                            fs::remove_dir_all(&path)?;
                        } else {
                            fs::remove_file(&path)?;
                        }
                    }
                    println!(
                        "已清空缓存目录 (含 {} 个 FAST_BOOT 快照): {}",
                        removed_snaps,
                        cfg.cache_dir.display()
                    );
                }
            } else {
                let removed_snaps = qemu::snapshot::clear_snapshots(&cfg.cache_dir, None)
                    .context("清理 FAST_BOOT 快照失败")?;
                for name in ["boot.img", "boot.sig", ".tmp"] {
                    let p = cfg.cache_dir.join(name);
                    if p.is_dir() {
                        fs::remove_dir_all(&p)?;
                    } else if p.is_file() {
                        fs::remove_file(&p)?;
                    }
                }
                println!(
                    "已清理 boot.img、{} 个 FAST_BOOT 快照与临时缓存（如需清空 Recovery DMG 请加 --all）",
                    removed_snaps
                );
            }
            Ok(())
        }
    }
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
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

    #[test]
    fn selection_for_disk_id_isolates_exact_disk_and_formats_remote_errno_message() {
        use anymacfs_proto::control::{ApfsContainerInfo, DiskInfo, ListDisksResponse, VolumeInfo};

        let make_disk = |id: &str| DiskInfo {
            dev_id: id.into(),
            size_bytes: 1024 * 1024,
            sector_size: 512,
            protocol: "PCI".into(),
            media_name: format!("Disk-{id}"),
            removable: false,
            internal: true,
            ejectable: false,
            partitions: vec![],
        };
        let make_cont = |cdev: &str, pstore: &str, locked: bool| ApfsContainerInfo {
            container_dev: cdev.into(),
            uuid: format!("UUID-{cdev}"),
            physical_store: pstore.into(),
            capacity_bytes: 1024 * 1024,
            free_bytes: 512 * 1024,
            volumes: vec![VolumeInfo {
                dev_id: format!("{cdev}s1"),
                name: format!("Vol-{cdev}"),
                uuid: format!("VUUID-{cdev}"),
                fs_type: "apfs".into(),
                role: "Data".into(),
                encrypted: true,
                locked,
                mount_point: None,
                capacity_bytes: 1024 * 1024,
                free_bytes: 512 * 1024,
            }],
        };

        let list = ListDisksResponse {
            disks: vec![make_disk("disk4"), make_disk("disk40")],
            containers: vec![
                make_cont("disk37", "disk4s2", false),
                make_cont("disk38", "disk40s2", true),
            ],
        };

        let sel = selection_for_disk_id(&list, "disk4").expect("must find disk4");
        assert_eq!(sel.disk.dev_id, "disk4");
        assert_eq!(sel.containers.len(), 1);
        assert_eq!(sel.containers[0].container_dev, "disk37");
        assert!(collect_locked_target_volumes(&sel, None).is_empty());

        let optical_list = ListDisksResponse {
            disks: vec![DiskInfo {
                dev_id: "disk5".into(),
                size_bytes: 16 * 1024 * 1024,
                sector_size: 2048,
                protocol: "PCI".into(),
                media_name: "Optical".into(),
                removable: true,
                internal: false,
                ejectable: true,
                partitions: vec![
                    VolumeInfo {
                        dev_id: "disk5".into(),
                        name: "ISO".into(),
                        uuid: String::new(),
                        fs_type: "cd9660".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 8 * 1024 * 1024,
                        free_bytes: 0,
                    },
                    VolumeInfo {
                        dev_id: "disk5s1".into(),
                        name: "ISO9660".into(),
                        uuid: String::new(),
                        fs_type: "iso9660".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 4 * 1024 * 1024,
                        free_bytes: 0,
                    },
                    VolumeInfo {
                        dev_id: "disk5s2".into(),
                        name: "UDF".into(),
                        uuid: String::new(),
                        fs_type: "UDF".into(),
                        role: "None".into(),
                        encrypted: false,
                        locked: false,
                        mount_point: None,
                        capacity_bytes: 4 * 1024 * 1024,
                        free_bytes: 0,
                    },
                ],
            }],
            containers: vec![],
        };
        let optical_sel = selection_for_disk_id(&optical_list, "disk5").expect("must find disk5");
        assert_eq!(optical_sel.hfs_volumes.len(), 3);
        assert!(is_read_only_volume_fs("ntfs"));
        assert!(is_read_only_volume_fs("cd9660"));
        assert!(is_read_only_volume_fs("iso9660"));
        assert!(is_read_only_volume_fs("UDF"));
        assert!(!is_read_only_volume_fs("apfs"));
        assert!(!is_read_only_volume_fs("exfat"));

        let err = LifecycleError::Rpc(RpcError::RemoteErrno {
            opcode: anymacfs_proto::Opcode::MountVolumes,
            errno: 13,
            message: Some("APFS volume locked".into()),
        });
        let msg = format_lifecycle_error(&err);
        assert!(msg.contains("APFS volume locked"));
        assert!(msg.contains("errno=13"));
    }

    #[test]
    fn map_discovered_to_host_disk_preserves_4kn_and_usb_external() {
        let usb_512e = DiscoveredDisk {
            path: "/dev/nonexistent_usb_test".to_string(),
            name: "sdb".to_string(),
            kind: disk::DiskKind::BlockDevice,
            size_bytes: 256 * 1024 * 1024 * 1024,
            sector_size: 512,
            physical_sector_size: 4096,
            is_4kn: false,
            model: Some("ASM246X".to_string()),
            vendor: Some("ASMT".to_string()),
            removable: false,
            usb_external: true,
            access_denied: false,
            read_only: false,
            partition_table: disk::PartitionTableKind::Gpt,
            has_apple_fs: true,
            partitions: Vec::new(),
            mount_command: Some("anymacfs mount /dev/sdb /mnt/apfs".to_string()),
            note: None,
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };
        let mapped_usb = map_discovered_to_host_disk(usb_512e);
        assert!(mapped_usb.usb_external);
        assert!(!mapped_usb.removable);
        assert!(!mapped_usb.is_4kn);
        assert_eq!(mapped_usb.logical_sector_size, 512);
        assert_eq!(mapped_usb.physical_sector_size, 4096);

        let native_4kn = DiscoveredDisk {
            path: "/dev/nonexistent_4kn_test".to_string(),
            name: "nvme1n1".to_string(),
            kind: disk::DiskKind::BlockDevice,
            size_bytes: 1024 * 1024 * 1024 * 1024,
            sector_size: 4096,
            physical_sector_size: 4096,
            is_4kn: true,
            model: Some("NVMe 4Kn".to_string()),
            vendor: None,
            removable: false,
            usb_external: false,
            access_denied: false,
            read_only: false,
            partition_table: disk::PartitionTableKind::Gpt,
            has_apple_fs: true,
            partitions: Vec::new(),
            mount_command: None,
            note: None,
            format_label: None,
            format_detail: None,
            format_read_only: false,
            unsupported_reason: None,
        };
        let mapped_4kn = map_discovered_to_host_disk(native_4kn);
        assert!(!mapped_4kn.usb_external);
        assert!(mapped_4kn.is_4kn);
        assert_eq!(mapped_4kn.logical_sector_size, 4096);
        assert_eq!(mapped_4kn.physical_sector_size, 4096);

        let vdi_disk = DiscoveredDisk {
            path: "/disks/test.vdi".to_string(),
            name: "test.vdi".to_string(),
            kind: disk::DiskKind::VdiImage,
            size_bytes: 1024,
            sector_size: 512,
            physical_sector_size: 512,
            is_4kn: false,
            model: Some("VirtualBox VDI".to_string()),
            vendor: None,
            removable: false,
            usb_external: false,
            access_denied: false,
            read_only: false,
            partition_table: disk::PartitionTableKind::Unknown,
            has_apple_fs: false,
            partitions: Vec::new(),
            mount_command: None,
            note: Some("unsupported".to_string()),
            format_label: Some("VDI".to_string()),
            format_detail: Some("VirtualBox VDI".to_string()),
            format_read_only: false,
            unsupported_reason: Some("不支持 VDI".to_string()),
        };
        let mapped_vdi = map_discovered_to_host_disk(vdi_disk);
        assert_eq!(mapped_vdi.kind, "vdi");
        assert_eq!(mapped_vdi.format_label.as_deref(), Some("VDI"));
        assert_eq!(mapped_vdi.format_detail.as_deref(), Some("VirtualBox VDI"));
        assert!(!mapped_vdi.format_read_only);
        assert_eq!(mapped_vdi.unsupported_reason.as_deref(), Some("不支持 VDI"));
        assert!(mapped_vdi.recommended_mount_cmd.is_empty());
    }

    #[test]
    fn format_disk_vendor_model_cleans_ata_and_duplicates_while_preserving_usb_vendor() {
        assert_eq!(
            format_disk_vendor_model(Some("ATA"), Some("TOSHIBA MQ04ABB4"), "sda"),
            "TOSHIBA MQ04ABB4"
        );
        assert_eq!(
            format_disk_vendor_model(Some("SanDisk"), Some("SanDisk Extreme"), "sdc"),
            "SanDisk Extreme"
        );
        assert_eq!(
            format_disk_vendor_model(Some("NVME USB"), Some("3.2"), "sdb"),
            "NVME USB 3.2"
        );
        assert_eq!(
            format_disk_vendor_model(Some("scsi"), Some("Generic Disk"), "sdd"),
            "Generic Disk"
        );
        assert_eq!(format_disk_vendor_model(None, None, "nvme0n1"), "nvme0n1");
    }

    #[test]
    fn derive_mount_slug_prefers_host_model_and_hides_synthetic_slot_name() {
        let sel = TargetDiskSelection {
            disk: anymacfs_proto::control::DiskInfo {
                dev_id: "disk4".into(),
                media_name: "Apple Inc. ANYMACFS-S00 Media".into(),
                size_bytes: 200_000_000_000,
                sector_size: 512,
                protocol: "PCI".into(),
                removable: false,
                internal: false,
                ejectable: false,
                partitions: vec![],
            },
            containers: vec![],
            hfs_volumes: vec![],
        };
        let multi = vec![
            anymacfs_proto::control::MountedVolume {
                vol_id: 1,
                name: "APFS_PLAIN".into(),
                uuid: "1".into(),
                fs_type: "apfs".into(),
                role: "None".into(),
                dev_id: "disk5s1".into(),
                guest_mount_path: "/Volumes/anymacfs_mnt/vol_1".into(),
                capacity_bytes: 100,
                free_bytes: 50,
                block_size: 4096,
                read_only: false,
            },
            anymacfs_proto::control::MountedVolume {
                vol_id: 2,
                name: "UNIXNU_XFER".into(),
                uuid: "2".into(),
                fs_type: "exfat".into(),
                role: "None".into(),
                dev_id: "disk4s2".into(),
                guest_mount_path: "/Volumes/anymacfs_mnt/vol_2".into(),
                capacity_bytes: 100,
                free_bytes: 50,
                block_size: 4096,
                read_only: false,
            },
        ];
        assert_eq!(
            derive_mount_slug("/dev/sdb", Some("NVME USB 3.2"), &sel, &multi),
            "NVME USB 3.2"
        );
        assert_eq!(derive_mount_slug("/dev/sdb", None, &sel, &multi), "sdb");
        assert_eq!(
            derive_mount_slug("/tmp/MyMac.img", Some("Ignored"), &sel, &multi),
            "MyMac"
        );
        assert_eq!(
            derive_mount_slug("/dev/sdb", Some("NVME USB 3.2"), &sel, &multi[..1]),
            "APFS_PLAIN"
        );
        assert_eq!(derive_target_display_name(r"\\.\PhysicalDrive2"), "PhysicalDrive2");
        assert_eq!(derive_target_display_name(r"\\?\PhysicalDrive0"), "PhysicalDrive0");
        assert_eq!(
            derive_mount_slug(r"\\.\PhysicalDrive2", None, &sel, &multi),
            "PhysicalDrive2"
        );
        assert!(
            format_host_usage_hint_for_mode("native", Path::new("M:"), true).contains("只读访问")
        );
        assert!(
            format_host_usage_hint_for_mode("native", Path::new("M:"), false).contains("读写")
        );
    }

    #[test]
    fn run_cli_from_iter_handles_version_and_invalid_flag() {
        assert!(run_cli_from_iter(["anymacfs", "--version"]).is_ok());
        assert!(run_cli_from_iter(["anymacfs", "--definitely-unknown-flag"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ipc_stream_roundtrip_over_anonymous_socketpair() {
        let handle = NativeEngineHandle::start().expect("start engine for ipc");
        let (server_stream, client_stream) = UnixStream::pair().expect("socketpair");

        let server_thread = std::thread::spawn(move || serve_ipc_stream(handle, server_stream));
        let client = IpcEngineClient::from_stream(client_stream).expect("create ipc client");

        let reply = client
            .call_sync(InProcessRequest {
                method: "GET".into(),
                path_and_query: "/api/v1/health".into(),
                body: Vec::new(),
            })
            .expect("ipc health");
        assert_eq!(reply.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["ok"], true);

        client.shutdown().expect("ipc shutdown");
        let server_res = server_thread.join().expect("server thread join");
        assert!(server_res.is_ok());
    }

    #[tokio::test]
    async fn live_web_controller_native_ro_never_boots_vm_and_supports_unlock_and_snapshots() {
        let test_dir = PathBuf::from(format!(".tmp/integrator-ro-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&test_dir);
        fs::create_dir_all(&test_dir).unwrap();

        let cli = Cli::try_parse_from(["anymacfs", "web"]).unwrap();
        let mut cfg = RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = test_dir.join("cache");
        cfg.run_dir = test_dir.join("run");
        cfg.mount_point = test_dir.join("mnt");
        cfg.engine = MountEngine::Native;
        cfg.read_only = true;
        let ctrl = LiveWebController::new(cfg.clone(), true);

        // 1. Unsupported blank image with engine=native returns BadRequest and never starts VM.
        let blank = test_dir.join("blank.img");
        fs::write(&blank, vec![0u8; 1024 * 1024]).unwrap();
        let mut mp = MountParams::default();
        mp.target = blank.to_string_lossy().into_owned();
        mp.engine = Some("native".into());
        mp.read_only = Some(false);
        let res = ctrl.mount(mp).await;
        assert!(
            matches!(res, Err(WebControllerError::BadRequest(_))),
            "expected BadRequest for unsupported blank image in native mode, got {res:?}"
        );
        assert!(ctrl.shared_vm.lock().await.is_none());
        assert!(ctrl.shared_pool.read().unwrap().is_none());

        // 2. Native RO snapshots list without VM & create_snapshot rejected clearly.
        let snap_img = Path::new(".tmp/verify-r3/disk_r3.img");
        if snap_img.is_file() {
            let ro_snap = Arc::new(
                anymacfs_ro::RoDiskSession::open(snap_img, &anymacfs_ro::RoOpenOptions::default())
                    .expect("open disk_r3.img"),
            );
            let vol = ro_snap
                .volumes()
                .into_iter()
                .find(|v| !v.locked && v.fs_type == "apfs")
                .expect("ready apfs volume in disk_r3.img");
            *ctrl.cli_ro_session.write().unwrap() = Some(ro_snap);

            let listed = ctrl
                .list_snapshots(vol.dev_id.clone())
                .await
                .expect("list_snapshots via native ro");
            assert!(listed.snapshots.iter().any(|s| s.name == "r3_snap_1"));
            assert!(ctrl.find_native_ro_session_for_device(&vol.dev_id).is_some());
            assert!(ctrl.find_native_ro_session_for_device("").is_some());
            // Non-matching device (e.g. a VM-mounted disk in mixed mode) must NOT fall back to native RO.
            assert!(ctrl.find_native_ro_session_for_device("disk4s1").is_none());
            let miss_err = ctrl
                .list_snapshots("disk4s1".into())
                .await
                .expect_err("non-matching dev_id must fall through to VM pool check");
            assert!(matches!(miss_err, WebControllerError::ServiceUnavailable(_)));

            let create_err = ctrl
                .create_snapshot(vol.dev_id, "nope".into())
                .await
                .expect_err("native ro must reject create_snapshot");
            assert!(matches!(create_err, WebControllerError::BadRequest(_)));
            assert!(ctrl.shared_vm.lock().await.is_none());
            *ctrl.cli_ro_session.write().unwrap() = None;
        }

        // 3. Native RO unlock rejects wrong passphrase and accepts valid keyfile passphrase.
        let fv_img = Path::new(".tmp/ro-smoke-test/fixtures/rich_apfs_fv.img");
        let kf = Path::new(".tmp/test-disks/fv.keyfile");
        if fv_img.is_file() && kf.is_file() {
            let ro_fv = Arc::new(
                anymacfs_ro::RoDiskSession::open(fv_img, &anymacfs_ro::RoOpenOptions::default())
                    .expect("open rich_apfs_fv.img"),
            );
            let locked_vol = ro_fv
                .volumes()
                .into_iter()
                .find(|v| v.locked)
                .expect("locked volume in rich_apfs_fv.img");
            *ctrl.cli_ro_session.write().unwrap() = Some(ro_fv);

            let wrong = ctrl
                .unlock(UnlockParams {
                    mount_id: None,
                    device: locked_vol.dev_id.clone(),
                    passphrase: "definitely-wrong-passphrase".into(),
                    skip_locked: false,
                })
                .await
                .expect("wrong unlock call should return Ok(unlocked=false)");
            assert!(!wrong.unlocked);

            let key_bytes = lifecycle::load_key_file_secret(kf).expect("read fv keyfile");
            let key_str = std::str::from_utf8(&key_bytes).expect("utf8 keyfile");
            let ok = ctrl
                .unlock(UnlockParams {
                    mount_id: None,
                    device: locked_vol.dev_id,
                    passphrase: key_str.to_string(),
                    skip_locked: false,
                })
                .await
                .expect("valid unlock call");
            assert!(ok.unlocked);
            assert!(ctrl.shared_vm.lock().await.is_none());
            *ctrl.cli_ro_session.write().unwrap() = None;
        }

        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn classify_try_exists_distinguishes_not_found_and_permission_denied() {
        assert_eq!(classify_try_exists_result(Ok(true)), TargetExistence::Exists);
        assert_eq!(
            classify_try_exists_result(Ok(false)),
            TargetExistence::NotFound
        );
        assert_eq!(
            classify_try_exists_result(Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing"
            ))),
            TargetExistence::NotFound
        );
        assert_eq!(
            classify_try_exists_result(Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "access denied"
            ))),
            TargetExistence::PermissionDenied
        );
        assert_ne!(
            classify_try_exists_result(Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                r"\\.\PhysicalDrive0"
            ))),
            TargetExistence::NotFound
        );
        assert_eq!(
            classify_try_exists_result(Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "sharing violation"
            ))),
            TargetExistence::OtherError
        );

        let dir = PathBuf::from(format!(".tmp/test-target-exists-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let present = dir.join("disk.img");
        fs::write(&present, b"x").unwrap();
        let absent = dir.join("does-not-exist.img");

        assert_eq!(
            classify_try_exists_result(present.try_exists()),
            TargetExistence::Exists
        );
        assert_eq!(
            classify_try_exists_result(absent.try_exists()),
            TargetExistence::NotFound
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked_dir = dir.join("no-exec");
            fs::create_dir_all(&locked_dir).unwrap();
            let hidden = locked_dir.join("raw.img");
            fs::write(&hidden, b"x").unwrap();
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
            // Root ignores DAC permissions; only assert PermissionDenied when running non-root.
            if unsafe { libc::geteuid() } != 0 {
                assert_eq!(
                    classify_try_exists_result(hidden.try_exists()),
                    TargetExistence::PermissionDenied
                );
            }
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_guest_volume_partition_index_and_ro_selector_match_accurately() {
        let containers = vec![
            anymacfs_proto::control::ApfsContainerInfo {
                container_dev: "disk3".into(),
                uuid: "CONT-3".into(),
                physical_store: "disk2s3".into(),
                capacity_bytes: 100,
                free_bytes: 50,
                volumes: vec![],
            },
            anymacfs_proto::control::ApfsContainerInfo {
                container_dev: "disk10".into(),
                uuid: "CONT-10".into(),
                physical_store: "disk10s2".into(),
                capacity_bytes: 100,
                free_bytes: 50,
                volumes: vec![],
            },
        ];

        assert_eq!(
            resolve_guest_volume_partition_index("disk2", &containers, "disk2s4"),
            Some(4)
        );
        assert_eq!(
            resolve_guest_volume_partition_index("disk2", &containers, "/dev/rdisk2s2"),
            Some(2)
        );
        assert_eq!(
            resolve_guest_volume_partition_index("disk2", &containers, "disk3s1"),
            Some(3)
        );
        assert_eq!(
            resolve_guest_volume_partition_index("disk2", &containers, "disk3"),
            Some(3)
        );
        // Prevent prefix collision: disk1 must not match disk10s1/disk10s2.
        assert_eq!(
            resolve_guest_volume_partition_index("disk1", &containers, "disk10s1"),
            None
        );
        assert_eq!(
            resolve_guest_volume_partition_index("disk2", &containers, "disk2s2a"),
            None
        );
        assert_eq!(
            resolve_guest_volume_partition_index("disk2", &containers, "disk9s1"),
            None
        );

        let vol = anymacfs_proto::control::MountedVolume {
            vol_id: 7,
            name: "WorkData".into(),
            uuid: "ABCD-1234".into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            dev_id: "disk3s2".into(),
            guest_mount_path: "/Volumes/WorkData".into(),
            capacity_bytes: 1000,
            free_bytes: 500,
            block_size: 4096,
            read_only: false,
        };
        assert!(volume_matches_ro_selector(&vol, &["  DISK3S2  ".into()]));
        assert!(volume_matches_ro_selector(&vol, &["/dev/rdisk3s2".into()]));
        assert!(volume_matches_ro_selector(&vol, &["abcd-1234".into()]));
        assert!(volume_matches_ro_selector(&vol, &["WorkData".into()]));
        assert!(!volume_matches_ro_selector(&vol, &["workdata".into()]));
        assert!(!volume_matches_ro_selector(&vol, &["   ".into(), "disk3s1".into()]));
    }

    #[test]
    fn daemon_mount_entry_query_matching_handles_windows_drives_dirs_and_devices() {
        let drive_entry = MountedDiskEntry {
            mount_id: "m-drive".into(),
            canon_target: String::new(),
            slot_serial: None,
            engine: Some("vm".into()),
            disk_bus: Some("virtio-blk".into()),
            phase: SessionPhase::Mounted,
            target: r"\\.\PhysicalDrive2".into(),
            display_name: "PhysicalDrive2".into(),
            mount_point: PathBuf::from(r"M:\"),
            finder_root: "/PhysicalDrive2".into(),
            host_usage_hint: None,
            read_only: false,
            ignore_permissions: true,
            active_snapshot: None,
            locked_devices: Vec::new(),
            stage: None,
            stage_detail: None,
            stage_pct: None,
            volumes: Vec::new(),
            stats: IoStatsSnapshot::default(),
            error: None,
        };

        for matching in [
            "m-drive",
            "M:",
            r"M:\",
            "m:/",
            r"\\?\M:\",
            r"\\.\PhysicalDrive2",
            r"\\?\physicaldrive2",
        ] {
            assert!(
                daemon_mount_entry_matches_query(&drive_entry, matching, true),
                "expected Windows drive entry to match '{matching}'"
            );
        }
        for non_matching in ["", "   ", "W:", r"M:\SubDir", r"\\.\PhysicalDrive20"] {
            assert!(
                !daemon_mount_entry_matches_query(&drive_entry, non_matching, true),
                "expected Windows drive entry NOT to match '{non_matching}'"
            );
        }

        let dir_entry = MountedDiskEntry {
            mount_point: PathBuf::from(r"C:\Users\alice\MacDrives\MyDisk"),
            target: r"C:\Images\test.img".into(),
            ..drive_entry.clone()
        };
        assert!(daemon_mount_entry_matches_query(
            &dir_entry,
            r"c:\users\alice\macdrives\mydisk\",
            true
        ));
        assert!(daemon_mount_entry_matches_query(
            &dir_entry,
            "C:/Images/TEST.img",
            true
        ));
        assert!(!daemon_mount_entry_matches_query(
            &dir_entry,
            r"C:\Users\alice\MacDrives\MyDisk2",
            true
        ));

        let unix_entry = MountedDiskEntry {
            mount_point: PathBuf::from("/mnt/apfs"),
            target: "/dev/sdb".into(),
            ..drive_entry
        };
        assert!(daemon_mount_entry_matches_query(&unix_entry, "/mnt/apfs/", false));
        assert!(daemon_mount_entry_matches_query(&unix_entry, "/dev/sdb", false));
        assert!(!daemon_mount_entry_matches_query(&unix_entry, "/mnt/apfs2", false));
    }

    #[test]
    fn cli_status_and_unmount_isolate_explicit_run_dir_and_prevent_accidental_eject_all() {
        // Keep relative paths short under `.tmp/` so AF_UNIX `ctrl.sock` and `d.sock` stay well below SUN_LEN (108 bytes).
        let sandbox = PathBuf::from(format!(".tmp/cfb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&sandbox);
        let d_cache = sandbox.join("dc");
        let d_run = sandbox.join("dr");
        let d_mnt = sandbox.join("dm");
        let local_run = sandbox.join("lr");
        let empty_run = sandbox.join("er");
        for d in [&d_cache, &d_run, &d_mnt, &local_run, &empty_run] {
            fs::create_dir_all(d).unwrap();
        }

        #[cfg(unix)]
        let daemon_ep = sandbox.join("d.sock").to_string_lossy().into_owned();
        #[cfg(target_os = "windows")]
        let daemon_ep = format!(r"\\.\pipe\io.anymacfs.clifb.{}", std::process::id());

        let engine = NativeEngineHandle::start_daemon_with_options(NativeEngineOptions {
            cache_dir: Some(d_cache),
            run_dir: Some(d_run),
            mount_point: Some(d_mnt.clone()),
            assets_dir: None,
            idle_timeout_secs: Some(0),
        })
        .expect("start test daemon engine");

        let mp_one = d_mnt.join("DiskOne");
        let mp_two = d_mnt.join("DiskTwo");
        // Populate two active mount entries in the daemon snapshot to verify status schema
        // mapping, exact target/mountpoint matching, and protection against accidental eject-all.
        {
            let state = engine.state.clone();
            let guard = engine.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let rt = guard.runtime.as_ref().unwrap();
            rt.block_on(async {
                let mut snap = state.snapshot.write().await;
                for (mid, tgt, mp) in [
                    ("m-1", "/disks/one.img", mp_one.clone()),
                    ("m-2", "/disks/two.img", mp_two.clone()),
                ] {
                    snap.mounts.push(MountedDiskEntry {
                        mount_id: mid.into(),
                        canon_target: tgt.into(),
                        slot_serial: None,
                        engine: Some("native".into()),
                        disk_bus: Some("virtio-blk".into()),
                        phase: SessionPhase::Mounted,
                        target: tgt.into(),
                        display_name: mid.into(),
                        mount_point: mp,
                        finder_root: format!("/{mid}"),
                        host_usage_hint: None,
                        read_only: true,
                        ignore_permissions: true,
                        active_snapshot: None,
                        locked_devices: Vec::new(),
                        stage: None,
                        stage_detail: None,
                        stage_pct: None,
                        volumes: Vec::new(),
                        stats: IoStatsSnapshot::default(),
                        error: None,
                    });
                }
                snap.recompute_aggregate_from_mounts(&state.config);
            });
        }

        let mut server =
            RunningDaemonServer::start_with_engine(daemon_ep.clone(), engine).expect("start daemon");

        let test_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        test_rt.block_on(async {
            let cli = Cli::try_parse_from(["anymacfs"]).unwrap();
            let mut cfg_empty = RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
            cfg_empty.run_dir = empty_run.clone();

            // 1. Iron Rule 1: Explicit RUN_DIR MUST NEVER fall back to the background daemon.
            assert!(
                resolve_cli_status_with(&cfg_empty, true, Some(daemon_ep.clone()))
                    .await
                    .is_err(),
                "explicit RUN_DIR status must not leak to background daemon"
            );
            assert!(
                resolve_cli_unmount_with(&cfg_empty, None, true, Some(daemon_ep.clone()))
                    .await
                    .is_err(),
                "explicit RUN_DIR unmount must not leak to background daemon"
            );

            // 2. Iron Rule 2: Without explicit RUN_DIR and without local ctrl.sock,
            // status falls back to daemon and maps cleanly to CtrlStatusResponse.
            let st = resolve_cli_status_with(&cfg_empty, false, Some(daemon_ep.clone()))
                .await
                .expect("status via daemon fallback");
            assert_eq!(st.phase, SessionPhase::Mounted);
            assert_eq!(st.mounts.len(), 2);

            // 3. Local active ctrl.sock takes priority over background daemon.
            let mut cfg_local = cfg_empty.clone();
            cfg_local.run_dir = local_run.clone();
            cfg_local.target = Some("/disks/local-fg.img".into());
            cfg_local.mount_point = sandbox.join("local-fg-mp");
            let coord = ShutdownCoordinator::new(&cfg_local);
            let mut local_sock =
                CtrlSockServer::bind(ctrl_sock_path(&cfg_local), Arc::clone(&coord))
                    .expect("bind local ctrl.sock");

            let local_st = resolve_cli_status_with(&cfg_local, false, Some(daemon_ep.clone()))
                .await
                .expect("status prefers local ctrl.sock");
            assert_eq!(local_st.target.as_deref(), Some("/disks/local-fg.img"));

            // 4. Iron Rule 3: Non-matching target_or_mount MUST fail with error and NEVER
            // eject m-1 or m-2 on the background daemon!
            let miss_err = resolve_cli_unmount_with(
                &cfg_empty,
                Some("/definitely/unmounted/target"),
                false,
                Some(daemon_ep.clone()),
            )
            .await;
            assert!(miss_err.is_err(), "non-matching unmount target must fail");
            let st_after_miss =
                resolve_cli_status_with(&cfg_empty, false, Some(daemon_ep.clone()))
                    .await
                    .unwrap();
            assert_eq!(
                st_after_miss.mounts.len(),
                2,
                "non-matching unmount must not eject any daemon mount"
            );

            // 5. When local foreground ctrl.sock has a different target, specifying a daemon
            // mount point falls through to the daemon and unmounts ONLY that matched mount_id.
            let um_one = resolve_cli_unmount_with(
                &cfg_local,
                Some(&mp_one.to_string_lossy()),
                false,
                Some(daemon_ep.clone()),
            )
            .await
            .expect("unmount specific daemon mount point");
            assert!(um_one.ok);
            assert!(
                !coord.is_shutdown_requested(),
                "local foreground mount must remain untouched"
            );

            let st_remaining =
                resolve_cli_status_with(&cfg_empty, false, Some(daemon_ep.clone()))
                    .await
                    .unwrap();
            assert_eq!(st_remaining.mounts.len(), 1);
            assert_eq!(st_remaining.mounts[0].mount_id, "m-2");

            local_sock.shutdown();
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&sandbox);
        let _ = fs::remove_dir(".tmp");
    }

    #[test]
    fn build_mount_cfg_consumes_peer_mount_base_and_ro_selectors() {
        let cli = Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut base = RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        base.mount_point = PathBuf::from(".tmp/daemon-default-mnt");
        let ctrl = LiveWebController::new(base, true);

        let user_base = PathBuf::from(".tmp/user-peer-MacDrives");
        let mut params = MountParams::default();
        params.target = ".tmp/fake.img".into();
        params.peer_mount_base = Some(user_base.clone());
        params.read_only_partitions = vec![2, 4];
        params.read_only_volumes = vec!["UUID-RO".into()];

        // Even outside PEER_MOUNT_BASE task-local scope, build_mount_cfg must consume params.peer_mount_base.
        let cfg = ctrl.build_mount_cfg(params).expect("build_mount_cfg");
        assert_eq!(cfg.mount_point, user_base);
        assert_eq!(cfg.read_only_partitions, vec![2, 4]);
        assert_eq!(cfg.read_only_volumes, vec!["UUID-RO"]);
    }

    #[tokio::test]
    async fn volume_access_http_client_parses_success_and_error_responses() {
        use axum::routing::post;
        use axum::Json;

        let app = axum::Router::new().route(
            "/api/v1/volumes/access",
            post(|headers: axum::http::HeaderMap, Json(p): Json<SetVolumeAccessParams>| async move {
                if headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    != Some("Bearer secret-tok")
                {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        Json(serde_json::json!({
                            "ok": false,
                            "error": "unauthorized",
                            "message": "需要有效访问令牌"
                        })),
                    );
                }
                (
                    axum::http::StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "mount_id": p.mount_id.unwrap_or_else(|| "m-1".into()),
                        "vol_id": p.vol_id.unwrap_or(1),
                        "device": p.device.unwrap_or_else(|| "disk3s1".into()),
                        "name": "DataA",
                        "read_only": p.read_only,
                        "can_toggle_read_only": true,
                        "message": "已切换"
                    })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let params = SetVolumeAccessParams {
            mount_id: Some("m-9".into()),
            vol_id: None,
            device: Some("UUID-A".into()),
            read_only: true,
        };
        let err = request_volume_access_via_http(&base, None, &params)
            .await
            .expect_err("missing token should fail");
        assert!(err.to_string().contains("需要有效访问令牌"));

        let res = request_volume_access_via_http(&base, Some("secret-tok"), &params)
            .await
            .expect("authorized volume access");
        assert!(res.ok);
        assert_eq!(res.mount_id, "m-9");
        assert_eq!(res.device, "UUID-A");
        assert!(res.read_only);

        server.abort();
    }
}
