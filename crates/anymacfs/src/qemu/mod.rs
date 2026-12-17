pub mod args;
pub mod qmp;
pub mod snapshot;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anymacfs_dmg::bootimg::BootImgArtifacts;
use anymacfs_dmg::RecoveryArtifacts;
use anymacfs_proto::control::PingResponse;
use rand::RngCore;
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{is_container_env, RuntimeConfig};
use crate::net::{AgentEndpoint, AgentPool, NetMode, RpcError, TapHandle};
use args::{
    build_hotplug_blockdev_add, build_hotplug_device_adds, build_qemu_args, detect_disk_format,
    is_block_device, normalize_cpu_cores, probe_block_sector_sizes, probe_host,
    select_aio_and_cache, HostProbes, QemuArgsError, QemuLaunchSpec, TargetDiskSpec,
    HOTPLUG_BLOCKDEV_NODE,
};
use qmp::{QmpClient, QmpError};
use snapshot::{
    build_restore_incoming_uri, build_save_migrate_uri, check_zstd_available, copy_file_atomic,
    peek_snapshot_vsock_cid, probe_qemu_version, read_snapshot_token, snapshot_dir,
    validate_snapshot, write_snapshot_meta_atomic, write_snapshot_token_atomic, SnapshotError,
    SnapshotExpectation, SnapshotPaths, VMSTATE_FILENAME,
};

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum QemuError {
    #[error("QEMU configuration error: {0}")]
    Args(#[from] QemuArgsError),

    #[error("failed spawning or managing QEMU process: {0}")]
    Io(#[from] std::io::Error),

    #[error("missing required runtime asset: {0}")]
    MissingAsset(String),

    #[error("QEMU exited prematurely ({status}): {detail}")]
    PrematureExit { status: String, detail: String },

    #[error("agent RPC failure during VM boot: {0}")]
    AgentRpc(#[from] RpcError),

    #[error("QMP error: {0}")]
    Qmp(#[from] QmpError),

    #[error("snapshot error: {0}")]
    Snapshot(#[from] SnapshotError),
}

static VM_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct QemuVm {
    run_dir: PathBuf,
    qmp_sock: PathBuf,
    serial_log: PathBuf,
    stderr_log: PathBuf,
    token: [u8; 32],
    probes: HostProbes,
    tap: TapHandle,
    agent_port: u16,
    child: Option<Child>,
    serial_tail_stop: Arc<AtomicBool>,
    serial_tail_task: Option<JoinHandle<()>>,
    target_hotplugged: Arc<tokio::sync::Mutex<bool>>,
    cleaned_up: bool,
}

impl std::fmt::Debug for QemuVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QemuVm")
            .field("run_dir", &self.run_dir)
            .field("net_mode", &self.tap.mode)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[allow(dead_code)]
impl QemuVm {
    /// Stages per-run 9p assets (`launch.sh`, `anymacfs-agent`, `env.sh` with CSPRNG `AGENT_TOKEN`),
    /// copies `OVMF_VARS.fd`, sets up `tap0` (with SLIRP fallback), and spawns `qemu-system-x86_64`.
    pub async fn launch(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
    ) -> Result<Self, QemuError> {
        Self::launch_internal(cfg, recovery, boot_img, false, cfg.fast_boot, None).await
    }

    /// Launches a `FAST_BOOT=1` VM:
    /// - If a matching snapshot (`vmstate.zst` + `OVMF_VARS.fd` + `0600` `snapshot.token` + `snapshot.meta.json`)
    ///   exists, restores RAM/device state via `-incoming "exec:zstd -dc ..."`, hotplugs `cfg.target`
    ///   onto `xhci.0` via QMP `blockdev-add` + `device_add`, resumes with `cont`, and returns `(vm, true)`.
    /// - Otherwise cold-boots once without `target` (`STAGE_TO_RAM=1` unmounts 9p in guest), waits for
    ///   `wait_for_agent`, pauses VM via `stop`, migrates state to `vmstate.zst`, atomically persists
    ///   snapshot artifacts, hotplugs `cfg.target` (if any), resumes with `cont`, and returns `(vm, false)`.
    pub async fn launch_fast_boot(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
    ) -> Result<(Self, bool), QemuError> {
        check_zstd_available()?;

        let norm_cores = normalize_cpu_cores(cfg.cpu_cores);
        let snap_dir = snapshot_dir(&cfg.cache_dir, cfg.macos_version, norm_cores, cfg.ram_mib);
        let qemu_bin = cfg.resolve_qemu_bin();
        let qemu_ver = probe_qemu_version(&qemu_bin);

        let preferred_cid = peek_snapshot_vsock_cid(&snap_dir);
        let tap = TapHandle::setup_for_env_with_cid(
            is_container_env(),
            cfg.agent_mtu,
            cfg.agent_port,
            preferred_cid,
        );
        let expected = SnapshotExpectation::new(
            cfg.macos_version,
            norm_cores,
            cfg.ram_mib,
            boot_img.identity.mac.clone(),
            boot_img.signature.clone(),
            &tap.mode,
            cfg.agent_port,
            cfg.recovery_bus,
            qemu_ver.clone(),
            hotplug_tag(cfg),
        );

        match validate_snapshot(&snap_dir, &expected) {
            Ok(_meta) => {
                info!(
                    dir = %snap_dir.display(),
                    net = tap.mode.label(),
                    "matched valid FAST_BOOT snapshot; restoring VM state via zstd"
                );
                match Self::try_restore_snapshot(cfg, recovery, boot_img, tap, &snap_dir).await {
                    Ok(vm) => return Ok((vm, true)),
                    Err(err) => {
                        warn!(
                            error = %err,
                            dir = %snap_dir.display(),
                            "FAST_BOOT snapshot restore failed; removing stale snapshot and rebuilding via cold boot"
                        );
                        let _ = fs::remove_dir_all(&snap_dir);
                    }
                }
            }
            Err(reason) => {
                drop(tap);
                info!(
                    dir = %snap_dir.display(),
                    reason = %reason,
                    "no reusable FAST_BOOT snapshot; cold-booting to create snapshot"
                );
            }
        }

        // Snapshot miss or invalidated: cold-boot without target disk (STAGE_TO_RAM=1),
        // wait for agent, freeze and save vmstate.zst, then hotplug target and resume.
        let mut vm = Self::launch_internal(cfg, recovery, boot_img, true, true, None).await?;
        let first_wait = vm.wait_for_agent(Duration::from_secs(110)).await;
        let pool_res = match first_wait {
            Ok(ok) => Ok(ok),
            Err(QemuError::AgentRpc(RpcError::Timeout(reason))) => {
                warn!(
                    reason = %reason,
                    "FAST_BOOT cold-boot agent wait timed out (110s); retrying once"
                );
                vm.shutdown(None).await;
                vm = Self::launch_internal(cfg, recovery, boot_img, true, true, None).await?;
                vm.wait_for_agent(Duration::from_secs(150)).await
            }
            Err(e) => Err(e),
        };

        let (pool, _ping) = match pool_res {
            Ok(ok) => ok,
            Err(e) => {
                vm.shutdown(None).await;
                return Err(e);
            }
        };

        // Warm up guest diskarbitrationd/diskutil before freezing VM RAM. Under zero-TCP vsock
        // (no en0 wait), the agent answers Ping ~20s before diskarbitrationd finishes starting;
        // waiting for a non-empty `OP_LIST_DISKS` here bakes a warm diskarbitrationd into
        // vmstate.zst and eliminates the post-restore hotplug stall.
        let da_start = std::time::Instant::now();
        let da_deadline = da_start + Duration::from_secs(60);
        loop {
            let remaining = da_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                warn!("timed out (60s) warming guest diskarbitrationd before FAST_BOOT snapshot; proceeding");
                break;
            }
            match tokio::time::timeout(remaining, pool.list_disks()).await {
                Ok(Ok(resp)) if !resp.disks.is_empty() => {
                    info!(
                        disks = resp.disks.len(),
                        elapsed_ms = da_start.elapsed().as_millis() as u64,
                        "guest diskarbitrationd warmed before FAST_BOOT snapshot"
                    );
                    break;
                }
                Ok(Ok(_)) => {
                    debug!("guest diskarbitrationd returned 0 disks during warmup; retrying");
                }
                Ok(Err(e)) => {
                    debug!(error = %e, "OP_LIST_DISKS warmup failed; retrying");
                }
                Err(_) => {
                    warn!("OP_LIST_DISKS warmup timed out before FAST_BOOT snapshot; proceeding");
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        // Close probe connections before freezing VM RAM so vmstate.zst contains zero stale client sockets.
        drop(pool);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut qmp = match vm.connect_qmp(Duration::from_secs(10)).await {
            Ok(c) => c,
            Err(e) => {
                vm.shutdown(None).await;
                return Err(QemuError::Qmp(e));
            }
        };

        if let Err(e) = save_vm_snapshot(&mut vm, &mut qmp, cfg, boot_img, &snap_dir, qemu_ver).await
        {
            vm.shutdown(None).await;
            return Err(e);
        }

        if cfg.target.is_some() {
            if let Err(e) = hotplug_target_on_qmp(&mut qmp, cfg, &vm.probes).await {
                vm.shutdown(None).await;
                return Err(e);
            }
            *vm.target_hotplugged.lock().await = true;
        }

        if let Err(e) = qmp.cont().await {
            vm.shutdown(None).await;
            return Err(QemuError::Qmp(e));
        }

        Ok((vm, false))
    }

    /// Hotplugs `cfg.target` onto `xhci.0` as `usb-storage` (`target_usb`) backed by QMP
    /// `blockdev-add` (`target_blk`). Idempotent if already attached, and safe both before and
    /// after `wait_for_agent`.
    pub async fn hotplug_target(&self, cfg: &RuntimeConfig) -> Result<(), QemuError> {
        if cfg.target.is_none() {
            return Ok(());
        }
        let mut attached = self.target_hotplugged.lock().await;
        if *attached {
            return Ok(());
        }
        let mut qmp = self.connect_qmp(Duration::from_secs(10)).await?;
        hotplug_target_on_qmp(&mut qmp, cfg, &self.probes).await?;
        *attached = true;
        Ok(())
    }

    async fn try_restore_snapshot(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
        tap: TapHandle,
        snap_dir: &Path,
    ) -> Result<Self, QemuError> {
        let paths = SnapshotPaths::from_dir(snap_dir);
        let token = read_snapshot_token(&paths.token)?;
        let incoming_uri = build_restore_incoming_uri(&paths.vmstate_zst);

        let mut vm = Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            true,
            true,
            Some((tap, &paths.ovmf_vars, *token, incoming_uri)),
        )
        .await?;

        let res: Result<(), QemuError> = async {
            let mut qmp = vm.connect_qmp(Duration::from_secs(15)).await?;
            wait_for_migrate_done(&mut vm, &mut qmp, Duration::from_secs(60), true).await?;

            if cfg.target.is_some() {
                hotplug_target_on_qmp(&mut qmp, cfg, &vm.probes).await?;
                *vm.target_hotplugged.lock().await = true;
            }

            qmp.cont().await?;
            Ok(())
        }
        .await;

        if let Err(e) = res {
            vm.shutdown(None).await;
            return Err(e);
        }

        Ok(vm)
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_internal(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
        omit_target: bool,
        fast_boot: bool,
        restore_ctx: Option<(TapHandle, &Path, [u8; 32], String)>,
    ) -> Result<Self, QemuError> {
        let probes = probe_host(cfg.ram_mib);
        if !probes.kvm_available {
            warn!("/dev/kvm is not accessible; QEMU will fall back to slow TCG emulation");
        }

        let ovmf = cfg.resolve_ovmf_pair()?;
        let qemu_bin = cfg.resolve_qemu_bin();
        let qemu_datadir = cfg.resolve_qemu_datadir();

        let seq = VM_SEQ.fetch_add(1, Ordering::Relaxed);
        let instance_id = format!("vm-{}-{seq}", std::process::id());
        let run_dir = cfg.run_dir.join(&instance_id);
        let share_9p_dir = run_dir.join("9p");
        fs::create_dir_all(&share_9p_dir)?;
        let mut guard = LaunchCleanupGuard::new(run_dir.clone());

        let run_ovmf_vars = run_dir.join("OVMF_VARS.fd");

        let (token, incoming_exec) = match restore_ctx {
            Some((tap, snap_ovmf_vars, snap_token, incoming_uri)) => {
                guard.set_tap(tap);
                // Copy snapshot OVMF_VARS.fd into ephemeral run_dir so original snapshot stays untouched.
                fs::copy(snap_ovmf_vars, &run_ovmf_vars)?;
                (Zeroizing::new(snap_token), Some(incoming_uri))
            }
            None => {
                let launch_src = cfg.resolve_launch_script();
                if !launch_src.is_file() {
                    return Err(QemuError::MissingAsset(format!(
                        "guest launch.sh not found at {} (set ASSETS_DIR or run from repo root)",
                        launch_src.display()
                    )));
                }

                let agent_src = cfg.resolve_agent_binary().ok_or_else(|| {
                    QemuError::MissingAsset(
                        "anymacfs-agent Mach-O binary not found (build via `cargo zigbuild --release -p anymacfs-agent --target x86_64-apple-darwin.13.0` or set ASSETS_DIR)".into(),
                    )
                })?;

                fs::copy(&ovmf.vars, &run_ovmf_vars)?;
                let tap =
                    TapHandle::setup_for_env(is_container_env(), cfg.agent_mtu, cfg.agent_port);
                let tap_mode = tap.mode.clone();
                guard.set_tap(tap);

                let mut token = Zeroizing::new([0u8; 32]);
                rand::rngs::OsRng.fill_bytes(&mut *token);

                stage_9p_dir(
                    &share_9p_dir,
                    &launch_src,
                    &agent_src,
                    &token,
                    &tap_mode,
                    cfg.agent_port,
                    cfg.debug,
                    fast_boot,
                )?;
                (token, None)
            }
        };

        let net_mode = guard
            .tap_mode()
            .expect("tap must be set in LaunchCleanupGuard")
            .clone();

        let qmp_sock = run_dir.join("qmp.sock");
        let serial_log = run_dir.join("serial.log");
        let stderr_log = run_dir.join("qemu-stderr.log");
        let _ = fs::remove_file(&qmp_sock);
        File::create(&serial_log)?;

        let target_spec = if omit_target {
            None
        } else {
            cfg.target.as_ref().map(|t| {
                let p = PathBuf::from(t);
                let format = detect_disk_format(&p).to_string();
                let sector_sizes = probe_block_sector_sizes(&p);
                TargetDiskSpec {
                    path: p,
                    format,
                    bus: cfg.disk_bus,
                    read_only: cfg.read_only,
                    sector_sizes,
                }
            })
        };
        let target_already_attached = target_spec.is_some();

        let launch_spec = QemuLaunchSpec {
            macos_version: cfg.macos_version,
            cpu_cores: cfg.cpu_cores,
            ram_mib: cfg.ram_mib,
            mac_address: boot_img.identity.mac.clone(),
            ovmf_code: ovmf.code,
            ovmf_vars: run_ovmf_vars,
            boot_img: boot_img.boot_img_path.clone(),
            recovery_dmg: recovery.dmg_path.clone(),
            recovery_bus: cfg.recovery_bus,
            share_9p_dir,
            qmp_sock: qmp_sock.clone(),
            serial_log: serial_log.clone(),
            net_mode: net_mode.clone(),
            target: target_spec,
            hotplug_bus: args::HotplugBus::selected(),
            fast_boot,
            incoming_exec: incoming_exec.clone(),
            qemu_datadir,
            debug: cfg.debug,
        };

        let qemu_args = build_qemu_args(&launch_spec, &probes)?;
        debug!(
            bin = %qemu_bin.display(),
            args = %qemu_args.join(" "),
            "spawning headless QEMU VM"
        );

        let stderr_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&stderr_log)?;

        let netns_enter = guard.tap_netns_enter();
        let mut qemu_cmd = Command::new(&qemu_bin);
        qemu_cmd
            .args(&qemu_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true);
        if let Some(enter) = netns_enter {
            // SAFETY: `enter()` only issues raw setns(2) syscalls (async-signal-safe).
            unsafe {
                qemu_cmd.pre_exec(move || enter.enter());
            }
        }
        // Release the /dev/vhost-vsock CID reservation right before QEMU claims the same CID.
        guard.release_vsock_reservation();
        let child = qemu_cmd.spawn()?;

        info!(
            pid = child.id().unwrap_or(0),
            macos = %cfg.macos_version,
            net = net_mode.label(),
            mtu = net_mode.mtu(),
            incoming = incoming_exec.is_some(),
            run_dir = %run_dir.display(),
            "spawned headless QEMU/KVM instance"
        );

        let serial_tail_stop = Arc::new(AtomicBool::new(false));
        let serial_tail_task = if cfg.debug {
            Some(spawn_serial_tailer(
                serial_log.clone(),
                Arc::clone(&serial_tail_stop),
            ))
        } else {
            None
        };

        let tap = guard
            .disarm()
            .expect("tap must be set before constructing QemuVm");
        let raw_token = *token;

        Ok(Self {
            run_dir,
            qmp_sock,
            serial_log,
            stderr_log,
            token: raw_token,
            probes,
            tap,
            agent_port: cfg.agent_port,
            child: Some(child),
            serial_tail_stop,
            serial_tail_task,
            target_hotplugged: Arc::new(tokio::sync::Mutex::new(target_already_attached)),
            cleaned_up: false,
        })
    }

    pub fn agent_token(&self) -> [u8; 32] {
        self.token
    }

    pub fn agent_addr(&self) -> SocketAddr {
        self.tap.mode.agent_addr(self.agent_port)
    }

    /// Returns `Some((cid, port))` when this VM uses `virtio-vsock` transport.
    pub fn vsock_endpoint(&self) -> Option<(u32, u32)> {
        self.tap.mode.vsock_endpoint()
    }

    /// Returns the active [`AgentEndpoint`] (`Vsock` when virtio-vsock is active, else `Tcp`).
    pub fn agent_endpoint(&self) -> AgentEndpoint {
        if let Some((cid, port)) = self.vsock_endpoint() {
            AgentEndpoint::Vsock { cid, port }
        } else {
            AgentEndpoint::Tcp(self.agent_addr())
        }
    }

    pub fn net_mode(&self) -> &NetMode {
        &self.tap.mode
    }

    pub fn qmp_sock(&self) -> &Path {
        &self.qmp_sock
    }

    pub fn serial_log(&self) -> &Path {
        &self.serial_log
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn probes(&self) -> &HostProbes {
        &self.probes
    }

    pub fn check_alive(&mut self) -> Result<(), String> {
        let Some(ref mut child) = self.child else {
            return Err("QEMU child process already terminated".into());
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                let tail = read_log_tail(&self.stderr_log, 2048);
                let serial_tail = read_log_tail(&self.serial_log, 2048);
                let mut msg = format!("QEMU exited with {status}");
                if !tail.is_empty() {
                    msg.push_str(&format!("\n--- qemu stderr ---\n{tail}"));
                }
                if !serial_tail.is_empty() {
                    msg.push_str(&format!("\n--- guest serial tail ---\n{serial_tail}"));
                }
                if self.probes.ignore_msrs == Some(false) {
                    msg.push_str(
                        "\n[hint] /sys/module/kvm/parameters/ignore_msrs is 'N'; if guest panicked on an unhandled MSR, run: echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs",
                    );
                }
                Err(msg)
            }
            Ok(None) => Ok(()),
            Err(e) => Err(format!("failed checking QEMU process status: {e}")),
        }
    }

    /// Waits for `anymacfs-agent` inside macOS Recovery to come online and pass `OP_AUTH` + `OP_PING`.
    pub async fn wait_for_agent(
        &mut self,
        ready_timeout: Duration,
    ) -> Result<(AgentPool, PingResponse), QemuError> {
        let ready_timeout = scale_boot_timeout(ready_timeout);
        let endpoint = self.agent_endpoint();
        let token = self.token;
        let child_ref = &mut self.child;
        let stderr_log = self.stderr_log.clone();
        let serial_log = self.serial_log.clone();
        let ignore_msrs = self.probes.ignore_msrs;

        let res = AgentPool::wait_and_connect(
            endpoint,
            token,
            ready_timeout,
            Duration::from_millis(250),
            || {
                if let Some(ref mut child) = child_ref {
                    if let Ok(Some(status)) = child.try_wait() {
                        let mut detail = read_log_tail(&stderr_log, 2048);
                        let serial_tail = read_log_tail(&serial_log, 2048);
                        if !serial_tail.is_empty() {
                            detail.push_str("\n--- serial ---\n");
                            detail.push_str(&serial_tail);
                        }
                        if ignore_msrs == Some(false) {
                            detail.push_str(
                                "\n[hint] ignore_msrs=N; if MSR fault occurred: echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs",
                            );
                        }
                        return Err(format!("QEMU exited prematurely ({status}): {detail}"));
                    }
                }
                Ok(())
            },
        )
        .await;

        match res {
            Ok(ok) => Ok(ok),
            Err(e) => {
                let serial_tail = read_log_tail(&self.serial_log, 2048);
                let stderr_tail = read_log_tail(&self.stderr_log, 2048);
                warn!(
                    error = %e,
                    ignore_msrs = ?self.probes.ignore_msrs,
                    serial_tail = %if serial_tail.is_empty() { "<empty>" } else { &serial_tail },
                    stderr_tail = %if stderr_tail.is_empty() { "<empty>" } else { &stderr_tail },
                    "wait_for_agent failed; dumping guest serial & qemu stderr tails"
                );
                if self.probes.ignore_msrs == Some(false) {
                    warn!(
                        "agent readiness failed while /sys/module/kvm/parameters/ignore_msrs=N; check {} or enable ignore_msrs=1 (echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs)",
                        self.serial_log.display()
                    );
                }
                Err(QemuError::AgentRpc(e))
            }
        }
    }

    pub async fn connect_qmp(&self, timeout: Duration) -> Result<QmpClient, qmp::QmpError> {
        QmpClient::connect(&self.qmp_sock, timeout).await
    }

    /// Cleanly shuts down the guest VM (`OP_SHUTDOWN` -> QMP `system_powerdown` -> QMP `quit` -> `SIGKILL`),
    /// tears down `tap0`, and removes ephemeral run artifacts (`env.sh`, `OVMF_VARS.fd`, sockets).
    pub async fn shutdown(&mut self, pool: Option<&AgentPool>) {
        self.serial_tail_stop.store(true, Ordering::Relaxed);
        if let Some(task) = self.serial_tail_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(300), task).await;
        }

        if let Some(pool) = pool {
            debug!("sending OP_SHUTDOWN to anymacfs-agent");
            if let Err(e) = pool.shutdown().await {
                warn!(error = %e, "OP_SHUTDOWN returned error; proceeding to wait/QMP fallback");
            }
            if self.wait_child_exit(Duration::from_secs(5)).await {
                self.cleanup_resources();
                return;
            }
            if let Ok(mut qmp) = self.connect_qmp(Duration::from_secs(2)).await {
                debug!("sending QMP system_powerdown");
                let _ = qmp.system_powerdown().await;
                if self.wait_child_exit(Duration::from_secs(5)).await {
                    self.cleanup_resources();
                    return;
                }
                debug!("sending QMP quit");
                let _ = qmp.quit().await;
                if self.wait_child_exit(Duration::from_secs(3)).await {
                    self.cleanup_resources();
                    return;
                }
            }
        } else {
            if self.wait_child_exit(Duration::from_millis(10)).await {
                self.cleanup_resources();
                return;
            }
            if let Ok(mut qmp) = self.connect_qmp(Duration::from_secs(1)).await {
                debug!("sending QMP quit to unresponsive cold-boot QEMU");
                let _ = qmp.quit().await;
                if self.wait_child_exit(Duration::from_secs(2)).await {
                    self.cleanup_resources();
                    return;
                }
            }
        }

        if let Some(ref mut child) = self.child {
            warn!("QEMU did not exit after QMP quit; sending SIGKILL");
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.child = None;
        self.cleanup_resources();
    }

    async fn wait_child_exit(&mut self, timeout: Duration) -> bool {
        let Some(ref mut child) = self.child else {
            return true;
        };
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => {
                debug!(status = %status, "QEMU process exited cleanly");
                self.child = None;
                true
            }
            Ok(Err(e)) => {
                warn!(error = %e, "error waiting for QEMU exit");
                false
            }
            Err(_) => false,
        }
    }

    fn cleanup_resources(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        self.token.zeroize();
        self.tap.teardown();
        // Always remove env.sh / 9p staging directory first so AGENT_TOKEN never lingers on disk.
        let _ = fs::remove_dir_all(self.run_dir.join("9p"));
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl Drop for QemuVm {
    fn drop(&mut self) {
        self.serial_tail_stop.store(true, Ordering::Relaxed);
        if let Some(ref mut child) = self.child {
            if let Ok(None) = child.try_wait() {
                let _ = child.start_kill();
            }
        }
        self.cleanup_resources();
    }
}

#[allow(clippy::too_many_arguments)]
async fn save_vm_snapshot(
    vm: &mut QemuVm,
    qmp: &mut QmpClient,
    cfg: &RuntimeConfig,
    boot_img: &BootImgArtifacts,
    snap_dir: &Path,
    qemu_version: Option<String>,
) -> Result<(), QemuError> {
    fs::create_dir_all(snap_dir)?;
    let paths = SnapshotPaths::from_dir(snap_dir);

    // Ensure no stale vmstate.zst remains valid if we fail mid-save.
    let _ = fs::remove_file(&paths.vmstate_zst);

    let tmp_vmstate = snap_dir.join(format!("{VMSTATE_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_vmstate);

    info!(dir = %snap_dir.display(), "pausing VM and saving FAST_BOOT snapshot via QMP migrate");
    qmp.stop().await?;

    let migrate_uri = build_save_migrate_uri(&tmp_vmstate);
    if let Err(e) = qmp.migrate(&migrate_uri).await {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Qmp(e));
    }

    if let Err(e) = wait_for_migrate_done(vm, qmp, Duration::from_secs(120), false).await {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(e);
    }

    let tmp_len = fs::metadata(&tmp_vmstate).map(|m| m.len()).unwrap_or(0);
    if tmp_len == 0 {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Snapshot(SnapshotError::MigrationFailed(
            "zstd snapshot stream produced an empty vmstate file".into(),
        )));
    }

    let run_ovmf_vars = vm.run_dir.join("OVMF_VARS.fd");
    if let Err(e) = copy_file_atomic(&run_ovmf_vars, &paths.ovmf_vars) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Snapshot(e));
    }

    if let Err(e) = write_snapshot_token_atomic(snap_dir, &vm.token) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Snapshot(e));
    }

    let norm_cores = normalize_cpu_cores(cfg.cpu_cores);
    let meta = SnapshotExpectation::new(
        cfg.macos_version,
        norm_cores,
        cfg.ram_mib,
        boot_img.identity.mac.clone(),
        boot_img.signature.clone(),
        &vm.tap.mode,
        cfg.agent_port,
        cfg.recovery_bus,
        qemu_version,
        hotplug_tag(cfg),
    )
    .to_meta();
    if let Err(e) = write_snapshot_meta_atomic(snap_dir, &meta) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Snapshot(e));
    }

    fs::rename(&tmp_vmstate, &paths.vmstate_zst)?;

    info!(
        dir = %snap_dir.display(),
        vmstate_mib = tmp_len / (1024 * 1024),
        "saved FAST_BOOT snapshot successfully"
    );
    Ok(())
}

async fn wait_for_migrate_done(
    vm: &mut QemuVm,
    qmp: &mut QmpClient,
    timeout: Duration,
    allow_empty_paused: bool,
) -> Result<(), QemuError> {
    let start = std::time::Instant::now();
    loop {
        if let Err(detail) = vm.check_alive() {
            return Err(QemuError::PrematureExit {
                status: "exited".into(),
                detail,
            });
        }

        let mig = qmp.query_migrate().await?;
        let status = mig.get("status").and_then(|v| v.as_str());
        match status {
            Some("completed") => return Ok(()),
            Some("failed") | Some("cancelled") => {
                let desc = mig
                    .get("error-desc")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown migration error")
                    .to_string();
                return Err(QemuError::Snapshot(SnapshotError::MigrationFailed(desc)));
            }
            None if allow_empty_paused => {
                let qs = qmp.query_status().await?;
                if !qs.running && (qs.status == "paused" || qs.status == "prelaunch") {
                    return Ok(());
                }
            }
            _ => {}
        }

        if start.elapsed() >= timeout {
            return Err(QemuError::Snapshot(SnapshotError::MigrationFailed(format!(
                "query-migrate timed out after {timeout:?} (last status={status:?})"
            ))));
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn hotplug_target_on_qmp(
    qmp: &mut QmpClient,
    cfg: &RuntimeConfig,
    probes: &HostProbes,
) -> Result<(), QemuError> {
    let Some(ref target_str) = cfg.target else {
        return Ok(());
    };
    let target_path = PathBuf::from(target_str);
    let format = detect_disk_format(&target_path).to_string();
    let sector_sizes = probe_block_sector_sizes(&target_path);
    let (aio, cache_mode) = select_aio_and_cache(&target_path, probes.io_uring_allowed);
    let is_blk = is_block_device(&target_path);
    let cache_direct = cache_mode == "none";

    let blockdev_opts =
        build_hotplug_blockdev_add(&target_path, &format, cfg.read_only, aio, cache_direct, is_blk);
    let bus = args::HotplugBus::selected();
    let device_opts = build_hotplug_device_adds(bus, sector_sizes.as_ref());

    qmp.blockdev_add(blockdev_opts).await?;
    for dev in device_opts {
        if let Err(e) = qmp.device_add(dev).await {
            let _ = qmp
                .execute(
                    "blockdev-del",
                    Some(serde_json::json!({ "node-name": HOTPLUG_BLOCKDEV_NODE })),
                )
                .await;
            return Err(QemuError::Qmp(e));
        }
    }

    info!(
        target = %target_str,
        format = %format,
        read_only = cfg.read_only,
        aio = aio.as_str(),
        is_block_device = is_blk,
        bus = bus.tag(),
        "hotplugged target disk via QMP"
    );
    Ok(())
}

struct LaunchCleanupGuard {
    run_dir: Option<PathBuf>,
    tap: Option<TapHandle>,
}

impl LaunchCleanupGuard {
    fn new(run_dir: PathBuf) -> Self {
        Self {
            run_dir: Some(run_dir),
            tap: None,
        }
    }

    fn set_tap(&mut self, tap: TapHandle) {
        self.tap = Some(tap);
    }

    fn tap_netns_enter(&self) -> Option<crate::net::netns::NetnsEnter> {
        self.tap.as_ref().and_then(|t| t.netns_enter())
    }

    fn release_vsock_reservation(&mut self) {
        if let Some(ref mut tap) = self.tap {
            tap.release_vsock_reservation();
        }
    }

    fn tap_mode(&self) -> Option<&NetMode> {
        self.tap.as_ref().map(|t| &t.mode)
    }

    fn disarm(mut self) -> Option<TapHandle> {
        self.run_dir = None;
        self.tap.take()
    }
}

impl Drop for LaunchCleanupGuard {
    fn drop(&mut self) {
        if let Some(mut tap) = self.tap.take() {
            tap.teardown();
        }
        if let Some(ref dir) = self.run_dir {
            let _ = fs::remove_dir_all(dir.join("9p"));
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_9p_dir(
    share_9p_dir: &Path,
    launch_src: &Path,
    agent_src: &Path,
    token: &[u8; 32],
    net_mode: &NetMode,
    agent_port: u16,
    debug_flag: bool,
    stage_to_ram: bool,
) -> Result<(), QemuError> {
    let launch_dst = share_9p_dir.join("launch.sh");
    fs::copy(launch_src, &launch_dst)?;
    fs::set_permissions(&launch_dst, fs::Permissions::from_mode(0o755))?;

    let agent_dst = share_9p_dir.join("anymacfs-agent");
    fs::copy(agent_src, &agent_dst)?;
    fs::set_permissions(&agent_dst, fs::Permissions::from_mode(0o755))?;

    let token_hex = Zeroizing::new(hex::encode(token));
    let transport = if net_mode.is_vsock() { "vsock" } else { "tcp" };
    let vsock_line = if net_mode.is_vsock() {
        format!("ANYMACFS_LISTEN_VSOCK=\"{agent_port}\"\n")
    } else {
        String::new()
    };
    let env_content = Zeroizing::new(format!(
        "TRANSPORT=\"{transport}\"\n\
         {vsock_line}\
         AGENT_IP=\"{}\"\n\
         AGENT_NETMASK=\"{}\"\n\
         AGENT_PORT=\"{agent_port}\"\n\
         AGENT_TOKEN=\"{}\"\n\
         MTU=\"{}\"\n\
         DEBUG=\"{}\"\n\
         STAGE_TO_RAM=\"{}\"\n",
        net_mode.guest_ip(),
        net_mode.netmask(),
        &*token_hex,
        net_mode.mtu(),
        if debug_flag { "1" } else { "0" },
        if stage_to_ram { "1" } else { "0" },
    ));

    let env_dst = share_9p_dir.join("env.sh");
    let _ = fs::remove_file(&env_dst);
    let mut env_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&env_dst)?;
    env_file.write_all(env_content.as_bytes())?;
    env_file.sync_all()?;
    fs::set_permissions(&env_dst, fs::Permissions::from_mode(0o600))?;

    Ok(())
}

/// `ANYMACFS_BOOT_TIMEOUT_SCALE=2.5` stretches agent-ready timeouts on overloaded hosts.
fn scale_boot_timeout(base: Duration) -> Duration {
    std::env::var("ANYMACFS_BOOT_TIMEOUT_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|f| f.is_finite() && *f > 0.0 && *f <= 100.0)
        .map_or(base, |f| base.mul_f64(f))
}

/// Short tag of the hotplug disk topology (part of the snapshot `device_layout` fingerprint).
fn hotplug_tag(_cfg: &RuntimeConfig) -> &'static str {
    args::HotplugBus::selected().tag()
}

fn spawn_serial_tailer(serial_log: PathBuf, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let mut offset = 0u64;
        let mut buf = [0u8; 4096];
        while !stop.load(Ordering::Relaxed) {
            if let Ok(mut f) = File::open(&serial_log) {
                if f.seek(SeekFrom::Start(offset)).is_ok() {
                    if let Ok(n) = f.read(&mut buf) {
                        if n > 0 {
                            offset += n as u64;
                            let text = String::from_utf8_lossy(&buf[..n]);
                            for line in text.lines() {
                                if !line.trim().is_empty() {
                                    eprintln!("[guest-serial] {line}");
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    })
}

fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let Ok(len) = f.seek(SeekFrom::End(0)) else {
        return String::new();
    };
    let start = len.saturating_sub(max_bytes as u64);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_9p_creates_restricted_env_and_executable_files() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-9p-stage")
            .join(format!("{}", std::process::id()));
        let share = dir.join("9p");
        fs::create_dir_all(&share).unwrap();

        let launch_src = dir.join("launch.sh.src");
        let agent_src = dir.join("agent.src");
        fs::write(&launch_src, b"#!/bin/bash\necho ok\n").unwrap();
        fs::write(&agent_src, b"ELF_OR_MACHO").unwrap();

        let token = [0xABu8; 32];
        let net = TapHandle::slirp_fallback(19999, 9000);
        stage_9p_dir(
            &share,
            &launch_src,
            &agent_src,
            &token,
            &net.mode,
            19999,
            true,
            false,
        )
        .unwrap();

        let env_txt = fs::read_to_string(share.join("env.sh")).unwrap();
        assert!(env_txt.contains("TRANSPORT=\"tcp\""));
        assert!(env_txt.contains("AGENT_IP=\"10.99.0.2\""));
        assert!(env_txt.contains("AGENT_PORT=\"19999\""));
        assert!(env_txt.contains(&format!("AGENT_TOKEN=\"{}\"", "ab".repeat(32))));
        assert!(env_txt.contains("DEBUG=\"1\""));

        let mode = fs::metadata(share.join("env.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let vsock_mode = NetMode::Vsock {
            cid: 100,
            port: 19999,
        };
        stage_9p_dir(
            &share,
            &launch_src,
            &agent_src,
            &token,
            &vsock_mode,
            19999,
            false,
            true,
        )
        .unwrap();
        let vsock_env = fs::read_to_string(share.join("env.sh")).unwrap();
        assert!(vsock_env.contains("TRANSPORT=\"vsock\""));
        assert!(vsock_env.contains("ANYMACFS_LISTEN_VSOCK=\"19999\""));
        assert!(vsock_env.contains("STAGE_TO_RAM=\"1\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_cleanup_guard_removes_run_dir_unless_disarmed() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-launch-guard")
            .join(format!("{}", std::process::id()));
        let run_err = base.join("err-run");
        fs::create_dir_all(run_err.join("9p")).unwrap();
        fs::write(run_err.join("9p/env.sh"), b"AGENT_TOKEN=secret").unwrap();

        {
            let mut guard = LaunchCleanupGuard::new(run_err.clone());
            guard.set_tap(TapHandle::slirp_fallback(19999, 1500));
            // Drop without disarm -> simulates early error return
        }
        assert!(!run_err.exists());

        let run_ok = base.join("ok-run");
        fs::create_dir_all(run_ok.join("9p")).unwrap();
        fs::write(run_ok.join("9p/env.sh"), b"AGENT_TOKEN=secret").unwrap();
        let tap = {
            let mut guard = LaunchCleanupGuard::new(run_ok.clone());
            guard.set_tap(TapHandle::slirp_fallback(19999, 1500));
            guard.disarm()
        };
        assert!(tap.is_some());
        assert!(run_ok.exists());

        let _ = fs::remove_dir_all(&base);
    }
}
