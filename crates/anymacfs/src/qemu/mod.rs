pub mod args;
pub mod qmp;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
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

use crate::config::RuntimeConfig;
use crate::net::{AgentPool, NetMode, RpcError, TapHandle, DEFAULT_TAP_IFACE};
use args::{
    build_qemu_args, detect_disk_format, find_ovmf_pair, probe_block_sector_sizes, probe_host,
    HostProbes, QemuArgsError, QemuLaunchSpec, TargetDiskSpec,
};
use qmp::QmpClient;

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
        let probes = probe_host(cfg.ram_mib);
        if !probes.kvm_available {
            warn!("/dev/kvm is not accessible; QEMU will fall back to slow TCG emulation");
        }

        let ovmf = find_ovmf_pair(&cfg.assets_dir)?;

        let launch_src = cfg.launch_script_path();
        if !launch_src.is_file() {
            return Err(QemuError::MissingAsset(format!(
                "guest launch.sh not found at {} (set ASSETS_DIR or run from repo root)",
                launch_src.display()
            )));
        }

        let agent_src = cfg.agent_binary_path().ok_or_else(|| {
            QemuError::MissingAsset(
                "anymacfs-agent Mach-O binary not found (build via `cargo zigbuild --release -p anymacfs-agent --target x86_64-apple-darwin.13.0` or set ASSETS_DIR)".into(),
            )
        })?;

        let seq = VM_SEQ.fetch_add(1, Ordering::Relaxed);
        let instance_id = format!("vm-{}-{seq}", std::process::id());
        let run_dir = cfg.run_dir.join(&instance_id);
        let share_9p_dir = run_dir.join("9p");
        fs::create_dir_all(&share_9p_dir)?;

        let run_ovmf_vars = run_dir.join("OVMF_VARS.fd");
        fs::copy(&ovmf.vars, &run_ovmf_vars)?;

        let tap = TapHandle::setup(DEFAULT_TAP_IFACE, cfg.agent_mtu, cfg.agent_port);

        let mut token = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut token);

        stage_9p_dir(
            &share_9p_dir,
            &launch_src,
            &agent_src,
            &token,
            &tap.mode,
            cfg.agent_port,
            cfg.debug,
            cfg.fast_boot,
        )?;

        let qmp_sock = run_dir.join("qmp.sock");
        let serial_log = run_dir.join("serial.log");
        let stderr_log = run_dir.join("qemu-stderr.log");
        let _ = fs::remove_file(&qmp_sock);
        File::create(&serial_log)?;

        let target_spec = cfg.target.as_ref().map(|t| {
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
        });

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
            net_mode: tap.mode.clone(),
            target: target_spec,
            fast_boot: cfg.fast_boot,
            incoming_exec: None,
            debug: cfg.debug,
        };

        let qemu_args = build_qemu_args(&launch_spec, &probes)?;
        debug!(
            bin = "qemu-system-x86_64",
            args = %qemu_args.join(" "),
            "spawning headless QEMU VM"
        );

        let stderr_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&stderr_log)?;

        let child = Command::new("qemu-system-x86_64")
            .args(&qemu_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true)
            .spawn()?;

        info!(
            pid = child.id().unwrap_or(0),
            macos = %cfg.macos_version,
            net = tap.mode.label(),
            mtu = tap.mode.mtu(),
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

        Ok(Self {
            run_dir,
            qmp_sock,
            serial_log,
            stderr_log,
            token,
            probes,
            tap,
            agent_port: cfg.agent_port,
            child: Some(child),
            serial_tail_stop,
            serial_tail_task,
            cleaned_up: false,
        })
    }

    pub fn agent_token(&self) -> [u8; 32] {
        self.token
    }

    pub fn agent_addr(&self) -> SocketAddr {
        self.tap.mode.agent_addr(self.agent_port)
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
        let addr = self.agent_addr();
        let token = self.token;
        let child_ref = &mut self.child;
        let stderr_log = self.stderr_log.clone();
        let serial_log = self.serial_log.clone();
        let ignore_msrs = self.probes.ignore_msrs;

        let res = AgentPool::wait_and_connect(
            addr,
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
    let env_content = Zeroizing::new(format!(
        "AGENT_IP=\"{}\"\n\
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
    let mut env_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&env_dst)?;
    env_file.write_all(env_content.as_bytes())?;
    env_file.sync_all()?;
    fs::set_permissions(&env_dst, fs::Permissions::from_mode(0o600))?;

    Ok(())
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

        let _ = fs::remove_dir_all(&dir);
    }
}
