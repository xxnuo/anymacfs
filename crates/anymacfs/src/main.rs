mod bench;
mod config;
mod desktop;
mod disk;
mod embedded;
mod fuse;
mod lifecycle;
mod net;
mod qemu;
mod web;

use std::fs;
use std::io::{BufReader, BufWriter, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anymacfs_dmg::bootimg::{ensure_boot_img, BootImgOptions};
use anymacfs_dmg::{ensure_recovery_dmg, MacOsVersion};
use anymacfs_proto::control::{
    ChannelRole, CreateSnapshotRequest, CreateSnapshotResponse, ListSnapshotsRequest,
    ListSnapshotsResponse, UnlockVolumeRequest, UnlockVolumeResponse,
};
use anyhow::{bail, Context, Result};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use zeroize::Zeroize;

use config::{
    is_container_env, probe_kvm_rw, BenchArgs, CacheAction, Cli, Command, DiskBus,
    InternalZstdArgs, MountArgs, RuntimeConfig, SecretString, StatusArgs, UnmountArgs, WebArgs,
};
use disk::{check_host_mount_conflicts, format_disk_table, list_disks, DiscoveredDisk};
use fuse::{mount_and_serve, FuseMountConfig, FuseSessionHandle};
use lifecycle::{
    query_guest_agent_info_via_sock, query_status_via_sock, resolve_existing_ctrl_sock,
    run_mount_flow_with_options, trigger_unmount_via_sock, CtrlStatusResponse, FuseHandleLike,
    IoStatsSnapshot, LifecycleError, LifecycleObserver, MountFlowOptions, SessionPhase,
    ShutdownCoordinator,
};
use net::{AgentPool, PooledConn, RpcError};
use qemu::QemuVm;
use web::{
    serve_web_with_listener, BoxFuture, DiskListResult, HostDiskInfo, HostPartitionInfo,
    MountController, MountParams, UnlockParams, UnmountParams, UnmountResult, WebAppState,
    WebControllerError,
};

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(Command::InternalZstd(ref args)) = cli.command {
        return run_internal_zstd(args);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 Tokio 运行时失败")?;
    rt.block_on(async_main(cli))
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
    let (mount_args_override, is_probe_cmd) = match &cli.command {
        Some(Command::Mount(m)) => (Some(m.clone()), false),
        Some(Command::Probe(p)) => {
            let m = MountArgs {
                target: p.target.clone(),
                macos_version: p.macos_version,
                disk_bus: p.disk_bus,
                recovery_bus: p.recovery_bus,
                read_only: p.read_only,
                probe_only: true,
                ..Default::default()
            };
            (Some(m), true)
        }
        _ => (None, false),
    };

    let mut cfg = RuntimeConfig::from_env_and_cli(&cli, mount_args_override.as_ref())
        .context("解析配置失败")?;
    if is_probe_cmd {
        cfg.probe_only = true;
    }

    init_tracing(cfg.debug);

    match cli.command {
        Some(Command::Cache(cache_args)) => handle_cache(&cfg, cache_args.action).await,
        Some(Command::Probe(_)) => run_m1_probe(&cfg).await,
        Some(Command::Mount(ref mount_args)) => {
            if cfg.probe_only {
                run_m1_probe(&cfg).await
            } else {
                if cfg.target.is_none() && mount_args.auto {
                    cfg.target = Some(resolve_auto_apple_disk()?);
                }
                handle_mount(&cfg).await
            }
        }
        None => {
            if cfg.probe_only {
                run_m1_probe(&cfg).await
            } else if cfg.target.is_some() {
                handle_mount(&cfg).await
            } else if cli.default_mount.auto {
                cfg.target = Some(resolve_auto_apple_disk()?);
                handle_mount(&cfg).await
            } else {
                handle_web(&mut cfg, &WebArgs::default()).await
            }
        }
        Some(Command::List(args)) => handle_list(&args),
        Some(Command::Unmount(args)) => handle_unmount(&cfg, &args).await,
        Some(Command::Status(args)) => handle_status(&cfg, &args).await,
        Some(Command::Shell(args)) => handle_shell(&cfg, &args).await,
        Some(Command::Web(args)) => handle_web(&mut cfg, &args).await,
        Some(Command::Bench(args)) => handle_bench(&cfg, &args),
        Some(Command::InternalZstd(_)) => unreachable!("__internal-zstd handled synchronously"),
    }
}

fn init_tracing(debug: bool) {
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
        .try_init();
}

fn handle_list(args: &config::ListArgs) -> Result<()> {
    let disks = list_disks(&args.paths)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&disks)?);
    } else {
        println!("{}", format_disk_table(&disks));
    }
    Ok(())
}

async fn handle_shell(cfg: &RuntimeConfig, args: &config::ShellArgs) -> Result<()> {
    let code = if args.container {
        web::terminal::run_cli_container_shell(args.cmd.as_deref()).await?
    } else {
        let sock_path = resolve_existing_ctrl_sock(cfg);
        let (addr, mut token) = query_guest_agent_info_via_sock(&sock_path)
            .await
            .map_err(anyhow::Error::from)?;
        let conn_res =
            PooledConn::connect_and_auth(addr, token, ChannelRole::Shell, Duration::from_secs(10))
                .await;
        token.zeroize();
        let conn = conn_res.context("连接 Guest Recovery Shell 失败")?;
        web::terminal::run_cli_guest_shell_with_conn(conn, args.cmd.as_deref()).await?
    };

    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

// ============================================================================
// Live Web Controller & Lifecycle Observer Bridge
// ============================================================================

struct LiveWebController {
    base_cfg: RuntimeConfig,
    web_mode: bool,
    web_state: OnceLock<WebAppState>,
    coordinator: Arc<RwLock<Option<Arc<ShutdownCoordinator>>>>,
    pool: Arc<RwLock<Option<Arc<AgentPool>>>>,
    unlock_notify: Arc<Notify>,
    op_lock: Arc<AsyncMutex<()>>,
    session_gen: Arc<AtomicU64>,
}

impl LiveWebController {
    fn new(base_cfg: RuntimeConfig, web_mode: bool) -> Arc<Self> {
        Arc::new(Self {
            base_cfg,
            web_mode,
            web_state: OnceLock::new(),
            coordinator: Arc::new(RwLock::new(None)),
            pool: Arc::new(RwLock::new(None)),
            unlock_notify: Arc::new(Notify::new()),
            op_lock: Arc::new(AsyncMutex::new(())),
            session_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    fn bind_web_state(&self, state: WebAppState) {
        let _ = self.web_state.set(state);
    }

    fn build_observer(&self) -> Arc<dyn LifecycleObserver> {
        let gen = self.session_gen.load(Ordering::SeqCst);
        Arc::new(WebLifecycleObserver {
            base_cfg: self.base_cfg.clone(),
            web_mode: self.web_mode,
            web_state: self.web_state.get().cloned(),
            coordinator: Arc::clone(&self.coordinator),
            pool: Arc::clone(&self.pool),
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
        if let Some(mp) = params.mount_point.take() {
            cfg.mount_point = mp;
        }
        if let Some(ro) = params.read_only {
            cfg.read_only = ro;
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
                cfg.macos_version = MacOsVersion::from_str(trimmed)
                    .map_err(|e| WebControllerError::BadRequest(format!("无效的 macOS 版本 '{trimmed}': {e}")))?;
            }
        }
        if let Some(ref bus) = params.disk_bus {
            let trimmed = bus.trim();
            if !trimmed.is_empty() {
                cfg.disk_bus = <DiskBus as FromStr>::from_str(trimmed)
                    .map_err(|e| WebControllerError::BadRequest(format!("无效的磁盘总线 '{trimmed}': {e}")))?;
            }
        }

        Ok(cfg)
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
        let _ = self.op_lock.lock().await;
    }
}

struct WebLifecycleObserver {
    base_cfg: RuntimeConfig,
    web_mode: bool,
    web_state: Option<WebAppState>,
    coordinator: Arc<RwLock<Option<Arc<ShutdownCoordinator>>>>,
    pool: Arc<RwLock<Option<Arc<AgentPool>>>>,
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
}

fn collect_scan_extra_paths(base_cfg: &RuntimeConfig) -> Vec<PathBuf> {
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
                if matches!(ext.as_str(), "img" | "raw" | "qcow2" | "dmg" | "bin" | "dd") {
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

fn map_discovered_to_host_disk(d: DiscoveredDisk) -> HostDiskInfo {
    let mounted_on_host = check_host_mount_conflicts(&d.path, false, false).is_err();
    let is_system_disk = disk::is_host_system_disk(&d.path);
    let kind = match d.kind {
        disk::DiskKind::BlockDevice => "block",
        disk::DiskKind::RawImage => "raw",
        disk::DiskKind::Qcow2Image => "qcow2",
        disk::DiskKind::DmgImage => "dmg",
        disk::DiskKind::ImageFile => "image",
    }
    .to_string();

    let model = match (&d.vendor, &d.model) {
        (Some(v), Some(m)) => format!("{v} {m}"),
        (None, Some(m)) => m.clone(),
        (Some(v), None) => v.clone(),
        (None, None) => d.name.clone(),
    };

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

    let recommended_mount_cmd = d
        .mount_command
        .unwrap_or_else(|| format!("anymacfs mount {} /mnt/apfs", d.path));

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
        read_only: d.read_only,
        mounted_on_host,
        is_system_disk,
        has_apple_fs: d.has_apple_fs,
        is_4kn,
        usb_external,
        logical_sector_size,
        physical_sector_size,
        partitions,
        recommended_mount_cmd,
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

            let pool_opt = self
                .pool
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let guest_disks = if let Some(pool) = pool_opt {
                pool.list_disks().await.ok()
            } else {
                None
            };

            Ok(DiskListResult { disks, guest_disks })
        })
    }

    fn mount(&self, params: MountParams) -> BoxFuture<'_, Result<(), WebControllerError>> {
        Box::pin(async move {
            let _op_guard = self.op_lock.try_lock().map_err(|_| {
                WebControllerError::Conflict(
                    "当前已有运行中或正在清理的挂载会话，请先安全卸载".to_string(),
                )
            })?;

            if self
                .coordinator
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
            {
                return Err(WebControllerError::Conflict(
                    "当前已有运行中的挂载会话，请先安全卸载".to_string(),
                ));
            }

            let mount_cfg = self.build_mount_cfg(params)?;
            self.session_gen.fetch_add(1, Ordering::SeqCst);
            let opts = MountFlowOptions {
                observer: Some(self.build_observer()),
                unlock_notify: Some(Arc::clone(&self.unlock_notify)),
                wait_for_web_unlock: true,
                install_signal_handlers: !self.web_mode,
            };

            let res = run_mount_flow_with_options(&mount_cfg, opts, start_fuse_adapter).await;

            // Advance session generation and clear all controller handles strictly before releasing op_lock.
            self.session_gen.fetch_add(1, Ordering::SeqCst);
            *self.pool.write().unwrap_or_else(|e| e.into_inner()) = None;
            *self.coordinator.write().unwrap_or_else(|e| e.into_inner()) = None;

            if let Some(state) = self.web_state.get() {
                if self.web_mode && matches!(res, Ok(()) | Err(LifecycleError::Interrupted)) {
                    state.snapshot.write().await.reset_to_idle(&self.base_cfg);
                }
            }

            match res {
                Ok(()) | Err(LifecycleError::Interrupted) => Ok(()),
                Err(LifecycleError::DiskSafety(e)) => {
                    Err(WebControllerError::Conflict(e.to_string()))
                }
                Err(LifecycleError::MissingTarget | LifecycleError::TargetNotFound(_)) => {
                    Err(WebControllerError::BadRequest(res.unwrap_err().to_string()))
                }
                Err(e) => Err(WebControllerError::Internal(e.to_string())),
            }
        })
    }

    fn unlock(
        &self,
        mut params: UnlockParams,
    ) -> BoxFuture<'_, Result<UnlockVolumeResponse, WebControllerError>> {
        Box::pin(async move {
            let pool = self
                .pool
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| {
                    WebControllerError::ServiceUnavailable(
                        "当前没有等待解锁的运行中虚拟机".to_string(),
                    )
                })?;

            let mut secret = params.take_passphrase_zeroizing();
            let req = UnlockVolumeRequest::new(params.device.clone(), secret.as_bytes().to_vec());
            secret.zeroize();

            let res = pool.unlock_volume(&req).await;
            drop(req);

            match res {
                Ok(resp) => {
                    if resp.unlocked {
                        self.unlock_notify.notify_waiters();
                    }
                    Ok(resp)
                }
                Err(RpcError::RemoteErrno { errno, message, .. })
                    if errno == libc::EACCES || errno == libc::EINVAL =>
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
        _params: UnmountParams,
    ) -> BoxFuture<'_, Result<UnmountResult, WebControllerError>> {
        Box::pin(async move {
            let coord = self
                .coordinator
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let Some(coord) = coord else {
                // Ensure any trailing mount cleanup has completed before reporting idle.
                let _ = self.op_lock.lock().await;
                return Ok(UnmountResult {
                    ok: true,
                    message: "当前未挂载任何磁盘".to_string(),
                    warnings: Vec::new(),
                });
            };

            coord.request_shutdown("收到 Web API 安全卸载/弹出请求");
            let resp = coord
                .wait_shutdown_completed(Duration::from_secs(45))
                .await
                .ok_or_else(|| {
                    WebControllerError::Internal("等待安全卸载完成超时".to_string())
                })?;

            // Serialize behind LiveWebController::mount's final cleanup & Idle transition.
            let _ = self.op_lock.lock().await;

            Ok(UnmountResult {
                ok: resp.ok,
                message: resp.message,
                warnings: resp.warnings,
            })
        })
    }

    fn open_guest_shell(&self) -> BoxFuture<'_, Result<PooledConn, WebControllerError>> {
        Box::pin(async move {
            let pool = self
                .pool
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| {
                    WebControllerError::ServiceUnavailable(
                        "macOS Recovery 虚拟机未运行，请先挂载磁盘或启动会话".to_string(),
                    )
                })?;

            pool.open_shell_conn(Duration::from_secs(10))
                .await
                .map_err(|e| WebControllerError::ServiceUnavailable(format!(
                    "打开 Guest Recovery 终端通道失败: {e}"
                )))
        })
    }

    fn list_snapshots(
        &self,
        dev_id: String,
    ) -> BoxFuture<'_, Result<ListSnapshotsResponse, WebControllerError>> {
        Box::pin(async move {
            let pool = self
                .pool
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| {
                    WebControllerError::ServiceUnavailable(
                        "macOS Recovery 虚拟机未运行，无法查询 APFS 快照".to_string(),
                    )
                })?;

            let req = ListSnapshotsRequest { dev_id };
            pool.list_snapshots(&req).await.map_err(|e| match e {
                RpcError::RemoteErrno { errno, message, .. }
                    if matches!(errno, libc::EINVAL | libc::ENOENT | libc::ENOTSUP) =>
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
            let pool = self
                .pool
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| {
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
                RpcError::RemoteErrno { errno, message, .. } if errno == libc::EEXIST => {
                    WebControllerError::Conflict(
                        message.unwrap_or_else(|| "同名 APFS 快照已存在".to_string()),
                    )
                }
                RpcError::RemoteErrno { errno, message, .. }
                    if matches!(
                        errno,
                        libc::EINVAL | libc::ENOENT | libc::EROFS | libc::ENOTSUP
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
            bail!("--web-port 不能为 0");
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
    if kvm_available {
        println!("  KVM 硬件加速: 可用 (/dev/kvm 读写正常)");
    } else {
        println!("  KVM 硬件加速: 不可用 (/dev/kvm 无读写权限或未启用；请检查 `ls -l /dev/kvm` 或执行 `sudo usermod -aG kvm $USER` / `sudo chmod 666 /dev/kvm`)");
    }

    if config::has_desktop_gui_session() && !cfg.web_no_open {
        let url_to_open = launch_url.clone();
        let _ = desktop::open_in_desktop_session(&url_to_open);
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
}

async fn start_fuse_adapter(
    ctx: lifecycle::MountFuseContext,
) -> Result<FuseSessionAdapter, LifecycleError> {
    let fuse_cfg = FuseMountConfig::from_runtime_config(&ctx.cfg)
        .with_fast_disk_bus(ctx.fast_disk_bus);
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
    if !Path::new(target).exists() {
        bail!("目标设备或镜像不存在: {target}");
    }

    let mut web_task = None;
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

    let res = run_mount_flow_with_options(cfg, opts, start_fuse_adapter).await;
    if let Some(task) = web_task {
        task.abort();
    }

    res.map_err(anyhow::Error::from)
}

async fn handle_unmount(cfg: &RuntimeConfig, args: &UnmountArgs) -> Result<()> {
    let sock_path = resolve_existing_ctrl_sock(cfg);
    let resp = trigger_unmount_via_sock(&sock_path, args.target_or_mount.as_deref(), false)
        .await
        .map_err(anyhow::Error::from)?;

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

async fn handle_status(cfg: &RuntimeConfig, args: &StatusArgs) -> Result<()> {
    let sock_path = resolve_existing_ctrl_sock(cfg);
    let st = query_status_via_sock(&sock_path)
        .await
        .map_err(anyhow::Error::from)?;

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
        "  虚拟机: macOS {} | 磁盘总线: {} | 网络: {} (MTU={}) | FAST_BOOT={}",
        st.macos_version, st.disk_bus, st.network_mode, st.mtu, st.fast_boot
    );
    if let Some(ref snap) = st.active_snapshot {
        println!("  当前快照: {snap} (只读)");
    }
    if let Some(ref err) = st.error {
        println!("  最近错误: {err}");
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
        CacheAction::Pull {
            macos_version,
            probe_only,
        } => {
            let mut pull_cfg = cfg.clone();
            if let Some(v) = macos_version {
                pull_cfg.macos_version = v.into();
            }

            info!(
                version = %pull_cfg.macos_version,
                cache_dir = %pull_cfg.cache_dir.display(),
                "拉取并校验 Apple Recovery 镜像"
            );
            let recovery = ensure_recovery_dmg(&pull_cfg.cache_dir, pull_cfg.macos_version)
                .await
                .context("拉取或修补 Recovery BaseSystem.dmg 失败")?;

            let boot_img = ensure_boot_img(&BootImgOptions {
                cache_dir: pull_cfg.cache_dir.clone(),
                opencore_dir: pull_cfg.opencore_dir(),
                config_tmpl_path: pull_cfg.resolve_config_plist_tmpl(),
                model: Some(pull_cfg.macos_version.default_model().to_string()),
                debug: pull_cfg.debug,
            })
            .context("构建 OpenCore boot.img 失败")?;

            println!(
                "缓存准备完成: version={}, dmg={}, boot_img={} (rebuilt={})",
                recovery.version,
                recovery.dmg_path.display(),
                boot_img.boot_img_path.display(),
                boot_img.rebuilt
            );

            if probe_only {
                run_m1_probe(&pull_cfg).await?;
            }
            Ok(())
        }
        CacheAction::Clear { macos_version, all } => {
            if let Some(v) = macos_version {
                let ver: MacOsVersion = v.into();
                let removed_snaps = qemu::snapshot::clear_snapshots(&cfg.cache_dir, Some(ver))
                    .context("清理指定版本快照片段失败")?;
                let dir = cfg.cache_dir.join(ver.as_str());
                if dir.exists() {
                    fs::remove_dir_all(&dir)?;
                    println!(
                        "已清理 {} 缓存及 {} 个关联快照: {}",
                        ver,
                        removed_snaps,
                        dir.display()
                    );
                } else {
                    println!(
                        "{} 缓存不存在 (已清理 {} 个关联快照): {}",
                        ver,
                        removed_snaps,
                        dir.display()
                    );
                }
            } else if all {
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
                    "已清理 boot.img、{} 个 FAST_BOOT 快照与临时缓存（如需清空 Recovery DMG 请加 --all 或 --macos-version）",
                    removed_snaps
                );
            }
            Ok(())
        }
    }
}

async fn run_m1_probe(cfg: &RuntimeConfig) -> Result<()> {
    let total_start = Instant::now();
    info!(
        macos = %cfg.macos_version,
        cache_dir = %cfg.cache_dir.display(),
        assets_dir = %cfg.assets_dir.display(),
        "开始 M1 无头恢复环境引导探测"
    );

    let recovery = ensure_recovery_dmg(&cfg.cache_dir, cfg.macos_version)
        .await
        .context("准备 Recovery BaseSystem.dmg 失败")?;

    let boot_img = ensure_boot_img(&BootImgOptions {
        cache_dir: cfg.cache_dir.clone(),
        opencore_dir: cfg.opencore_dir(),
        config_tmpl_path: cfg.resolve_config_plist_tmpl(),
        model: Some(cfg.macos_version.default_model().to_string()),
        debug: cfg.debug,
    })
    .context("准备 OpenCore boot.img 失败")?;

    let boot_start = Instant::now();
    let mut vm = QemuVm::launch(cfg, &recovery, &boot_img)
        .await
        .context("启动无头 QEMU/KVM 失败")?;

    let ready_timeout = Duration::from_secs(150);
    let wait_res = tokio::select! {
        res = vm.wait_for_agent(ready_timeout) => Some(res),
        _ = wait_shutdown_signal() => {
            warn!("收到中断信号，正在清理 QEMU 实例");
            None
        }
    };

    let Some(wait_res) = wait_res else {
        vm.shutdown(None).await;
        bail!("引导探测被信号中断");
    };

    let (pool, ping) = match wait_res {
        Ok(ok) => ok,
        Err(err) => {
            error!(error = %err, serial_log = %vm.serial_log().display(), "等待 anymacfs-agent 就绪失败");
            vm.shutdown(None).await;
            return Err(err.into());
        }
    };

    let boot_elapsed = boot_start.elapsed();
    info!(
        boot_secs = format!("{:.2}", boot_elapsed.as_secs_f64()),
        net_mode = vm.net_mode().label(),
        mtu = ping.mtu,
        cpu_cores = ping.cpu_cores,
        kernel = %ping.kernel_release,
        agent_version = %ping.agent_version,
        "OP_AUTH + OP_PING 验证通过"
    );

    let disks = match pool.list_disks().await {
        Ok(d) => d,
        Err(err) => {
            vm.shutdown(Some(&pool)).await;
            return Err(err).context("OP_LIST_DISKS 失败");
        }
    };

    println!("=== M1 Probe 成功 ===");
    println!(
        "macOS 版本: {} | 启动耗时: {:.2}s (总耗时: {:.2}s)",
        cfg.macos_version,
        boot_elapsed.as_secs_f64(),
        total_start.elapsed().as_secs_f64()
    );
    println!(
        "网络模式: {} | Guest IP: {} | 协商 MTU: {}",
        vm.net_mode().label(),
        ping.en0_ip.as_deref().unwrap_or("unknown"),
        ping.mtu
    );
    println!(
        "Guest 信息: cpu_cores={}, ram={} MiB, kernel={}, agent={}",
        ping.cpu_cores,
        ping.ram_bytes / (1024 * 1024),
        ping.kernel_release,
        ping.agent_version
    );
    println!(
        "磁盘列表: {} 个物理盘, {} 个 APFS 容器",
        disks.disks.len(),
        disks.containers.len()
    );
    for d in &disks.disks {
        println!(
            "  - /dev/{} [{}] {} MiB ({})",
            d.dev_id,
            d.protocol,
            d.size_bytes / (1024 * 1024),
            d.media_name
        );
    }

    vm.shutdown(Some(&pool)).await;
    info!("安全关闭虚拟机完成");
    Ok(())
}

fn handle_bench(cfg: &RuntimeConfig, args: &BenchArgs) -> Result<()> {
    let target_dir = match args.target.as_deref() {
        Some(raw) if !raw.trim().is_empty() => PathBuf::from(raw),
        _ => cfg.mount_point.clone(),
    };

    if target_dir.is_dir() {
        let opts = bench::BenchOptions {
            mount_point: target_dir,
            seq_mb: args.seq_mb,
            rand_ios: args.rand_ios,
            meta_files: args.meta_files,
            json: args.json,
        };
        let report = bench::run_local_bench(&opts)?;
        bench::print_bench_report(&report, opts.json)?;
        return Ok(());
    }

    if target_dir.exists() {
        bail!(
            "'{}' 是镜像或块设备而非已挂载目录；请先使用 `anymacfs mount` 挂载后再对挂载点运行 `anymacfs bench`，或执行 `tests/bench.sh` 进行全链路性能测试",
            target_dir.display()
        );
    }

    bail!(
        "基准测试目录不存在: {}；请先挂载目标磁盘或传入已挂载目录路径",
        target_dir.display()
    );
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
            read_only: false,
            partition_table: disk::PartitionTableKind::Gpt,
            has_apple_fs: true,
            partitions: Vec::new(),
            mount_command: Some("anymacfs mount /dev/sdb /mnt/apfs".to_string()),
            note: None,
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
            read_only: false,
            partition_table: disk::PartitionTableKind::Gpt,
            has_apple_fs: true,
            partitions: Vec::new(),
            mount_command: None,
            note: None,
        };
        let mapped_4kn = map_discovered_to_host_disk(native_4kn);
        assert!(!mapped_4kn.usb_external);
        assert!(mapped_4kn.is_4kn);
        assert_eq!(mapped_4kn.logical_sector_size, 4096);
        assert_eq!(mapped_4kn.physical_sector_size, 4096);
    }
}
