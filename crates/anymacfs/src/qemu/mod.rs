pub mod args;
pub mod qmp;
pub mod snapshot;

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anymacfs_dmg::bootimg::BootImgArtifacts;
use anymacfs_dmg::RecoveryArtifacts;
use anymacfs_proto::control::{decode_json, PingResponse, PrepareSnapshotResponse};
use anymacfs_proto::Opcode;
use rand::RngCore;
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{is_container_env, DiskBus, RuntimeConfig};
use crate::disk::try_set_nocow;
use crate::net::{AgentEndpoint, AgentPool, NetMode, RpcError, TapHandle};
use args::{
    build_hotplug_blockdev_add, build_hotplug_device_adds, build_qemu_args, detect_disk_format,
    is_block_device, normalize_cpu_cores, probe_block_sector_sizes, probe_host,
    probe_target_size_bytes, resolve_recovery_raw_path, select_aio_and_cache, HostProbes,
    HotplugBus, QemuArgsError, QemuLaunchSpec, RamBackendSpec, SectorSizes, TargetDiskSpec,
    FAST_BOOT_PLACEHOLDER_BYTES, HOTPLUG_BLOCKDEV_NODE,
};
use qmp::{QmpClient, QmpError};
use snapshot::{
    build_file_migrate_uri, build_restore_incoming_uri, build_save_migrate_uri,
    check_zstd_available, copy_file_atomic, copy_staged_ram_to_readonly,
    finalize_ram_file_readonly, net_vsock_cid, peek_snapshot_vsock_cid, probe_dir_avail_bytes,
    probe_qemu_version, read_snapshot_token, set_dir_nocow, snapshot_dir, snapshots_root,
    validate_snapshot, validate_x_ignore_shared_vmstate_size, write_snapshot_meta_atomic,
    write_snapshot_token_atomic, SnapshotError, SnapshotExpectation, SnapshotMode, SnapshotPaths,
    RAM_FILENAME, VMSTATE_BIN_FILENAME, VMSTATE_FILENAME,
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
    hotplug_bus: HotplugBus,
    effective_target_bus: DiskBus,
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
        let hotplug_bus = effective_hotplug_bus(cfg);
        let bypass_4kn = cfg.target.as_deref().is_some_and(|t| {
            should_bypass_fast_boot_for_sector_sizes(probe_block_sector_sizes(Path::new(t)))
        });
        Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            false,
            cfg.fast_boot && !bypass_4kn,
            hotplug_bus,
            None,
            None,
        )
        .await
    }

    /// Launches a `FAST_BOOT=1` VM:
    /// - Default (`SnapshotMode::SharedRam` + `HotplugBus::VirtioBlkSwap`):
    ///   restores guest RAM in <0.1s via read-only (`0444`) `ram.bin` (`MAP_PRIVATE` CoW
    ///   `share=off,readonly=on,rom=off`) + QMP `x-ignore-shared` (`vmstate.bin`), swapping the
    ///   pre-attached 64 TiB `null-co` `virtio-blk-pci` (`serial=ANYMACFS-TGT`) directly to the
    ///   real target `-drive id=target` at launch time.
    /// - Native 4Kn (`logical_block_size == 4096`) physical block devices transparently bypass
    ///   512B snapshot restore/save and cold-boot directly with `logical_block_size=4096,physical_block_size=4096`
    ///   on `virtio-blk-pci`.
    /// - Safe fallbacks: `ANYMACFS_SNAPSHOT_MODE=zstd` (streaming `vmstate.zst`) and
    ///   `ANYMACFS_HOTPLUG_BUS=usb` (`nec-usb-xhci` + `usb-storage` QMP hotplug).
    pub async fn launch_fast_boot(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
    ) -> Result<(Self, bool), QemuError> {
        if let Some(ref target_str) = cfg.target {
            let sector_sizes = probe_block_sector_sizes(Path::new(target_str));
            if should_bypass_fast_boot_for_sector_sizes(sector_sizes) {
                info!(
                    target = %target_str,
                    sector_sizes = ?sector_sizes,
                    "检测到原生 4Kn (4096B 逻辑扇区) 块设备，自动跳过 512B 快照切换直通扇区冷启动"
                );
                let vm = Self::launch_cold_boot_and_wait(cfg, recovery, boot_img).await?;
                return Ok((vm, false));
            }
        }

        let snap_mode = SnapshotMode::selected();
        if snap_mode == SnapshotMode::Zstd {
            check_zstd_available()?;
        }
        let hotplug_bus = effective_hotplug_bus(cfg);

        let norm_cores = normalize_cpu_cores(cfg.cpu_cores);
        let snaps_root = snapshots_root(&cfg.cache_dir);
        if fs::create_dir_all(&snaps_root).is_ok() {
            try_set_nocow(&snaps_root);
        }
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
            hotplug_bus.tag(),
        )
        .with_snapshot_mode(snap_mode);

        match validate_snapshot(&snap_dir, &expected) {
            Ok(_meta) => {
                info!(
                    dir = %snap_dir.display(),
                    net = tap.mode.label(),
                    mode = snap_mode.as_str(),
                    bus = hotplug_bus.tag(),
                    "matched valid FAST_BOOT snapshot; restoring VM state"
                );
                match Self::try_restore_snapshot(
                    cfg,
                    recovery,
                    boot_img,
                    tap,
                    &snap_dir,
                    snap_mode,
                    hotplug_bus,
                )
                .await
                {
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
                    mode = snap_mode.as_str(),
                    bus = hotplug_bus.tag(),
                    reason = %reason,
                    "no reusable FAST_BOOT snapshot; cold-booting to create snapshot"
                );
            }
        }

        // Snapshot miss or invalidated: cold-boot without real target disk (STAGE_TO_RAM=1),
        // wait for agent + diskarbitrationd warmup, freeze and save snapshot.
        // For `SharedRam`, stage `memory-backend-file,share=on` on in-RAM `tmpfs` (`/dev/shm`
        // or a private root-mounted `tmpfs`) so QEMU sets `RAM_NAMED_FILE` (required for
        // `x-ignore-shared` ~2.4 MiB `vmstate.bin`) with ZERO btrfs mmap writeback during boot.
        let mut ram_stage = if snap_mode == SnapshotMode::SharedRam {
            Some(RamStageGuard::prepare(&cfg.run_dir, &snap_dir, cfg.ram_mib)?)
        } else {
            None
        };
        let save_ram_backend = ram_stage
            .as_ref()
            .map(|s| RamBackendSpec::FileShare(s.ram_path().to_path_buf()));

        let mut vm = Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            true,
            true,
            hotplug_bus,
            save_ram_backend.clone(),
            None,
        )
        .await?;
        let first_wait = vm.wait_for_agent(Duration::from_secs(110)).await;
        let pool_res = match first_wait {
            Ok(ok) => Ok(ok),
            Err(QemuError::AgentRpc(RpcError::Timeout(reason))) => {
                warn!(
                    reason = %reason,
                    "FAST_BOOT cold-boot agent wait timed out (110s); retrying once"
                );
                vm.shutdown(None).await;
                if let Some(ref stage) = ram_stage {
                    stage.reset_file()?;
                }
                vm = Self::launch_internal(
                    cfg,
                    recovery,
                    boot_img,
                    true,
                    true,
                    hotplug_bus,
                    save_ram_backend.clone(),
                    None,
                )
                .await?;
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
        // waiting for a non-empty `OP_LIST_DISKS` here bakes a warm diskarbitrationd into the
        // snapshot and eliminates the post-restore hotplug stall.
        warm_diskarbitrationd(&pool).await;

        // Best-effort guest cache purge (`sync()` + `/usr/sbin/purge`) right before QMP `stop`
        // so `ram.bin` sparse dump excludes clean UBC cache pages.
        prepare_guest_snapshot_best_effort(&pool).await;

        // Close probe connections before freezing VM RAM so the snapshot contains zero stale client sockets.
        drop(pool);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut qmp = match vm.connect_qmp(Duration::from_secs(10)).await {
            Ok(c) => c,
            Err(e) => {
                vm.shutdown(None).await;
                return Err(QemuError::Qmp(e));
            }
        };

        match snap_mode {
            SnapshotMode::SharedRam => {
                let stage = ram_stage
                    .take()
                    .expect("ram_stage must be prepared for SharedRam");
                let saved_cid = match save_vm_snapshot_shared_ram(
                    &mut vm,
                    qmp,
                    cfg,
                    boot_img,
                    &snap_dir,
                    stage,
                    qemu_ver,
                    hotplug_bus,
                )
                .await
                {
                    Ok(cid) => cid,
                    Err(e) => {
                        vm.shutdown(None).await;
                        return Err(e);
                    }
                };

                // Immediately restore from the read-only (`0444`) `ram.bin` via `MAP_PRIVATE` CoW
                // (~60-90 ms) so cached `ram.bin` is NEVER mutated and `VirtioBlkSwap` attaches the
                // real target disk on `-drive id=target`.
                let restore_tap = TapHandle::setup_for_env_with_cid(
                    is_container_env(),
                    cfg.agent_mtu,
                    cfg.agent_port,
                    saved_cid,
                );
                let restored = Self::try_restore_snapshot(
                    cfg,
                    recovery,
                    boot_img,
                    restore_tap,
                    &snap_dir,
                    snap_mode,
                    hotplug_bus,
                )
                .await?;
                Ok((restored, false))
            }
            SnapshotMode::Zstd => {
                if let Err(e) = save_vm_snapshot_zstd(
                    &mut vm,
                    &mut qmp,
                    cfg,
                    boot_img,
                    &snap_dir,
                    qemu_ver,
                    hotplug_bus,
                )
                .await
                {
                    vm.shutdown(None).await;
                    return Err(e);
                }

                if hotplug_bus.is_preattached_swap() && cfg.target.is_some() {
                    let saved_cid = net_vsock_cid(&vm.tap.mode);
                    let _ = qmp.quit().await;
                    drop(qmp);
                    vm.shutdown(None).await;

                    let restore_tap = TapHandle::setup_for_env_with_cid(
                        is_container_env(),
                        cfg.agent_mtu,
                        cfg.agent_port,
                        saved_cid,
                    );
                    let restored = Self::try_restore_snapshot(
                        cfg,
                        recovery,
                        boot_img,
                        restore_tap,
                        &snap_dir,
                        snap_mode,
                        hotplug_bus,
                    )
                    .await?;
                    return Ok((restored, false));
                }

                if cfg.target.is_some() {
                    if let Err(e) =
                        hotplug_target_on_qmp(&mut qmp, cfg, &vm.probes, hotplug_bus).await
                    {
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
        }
    }

    /// Cold-boots the VM directly with the target attached (no snapshot save/restore) and waits
    /// until `anymacfs-agent` and `diskarbitrationd` are ready, so callers expecting the
    /// `launch_fast_boot` contract can connect immediately with a short timeout.
    async fn launch_cold_boot_and_wait(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
    ) -> Result<Self, QemuError> {
        let hotplug_bus = HotplugBus::selected();
        let mut vm = Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            false,
            false,
            hotplug_bus,
            None,
            None,
        )
        .await?;

        let first_wait = vm.wait_for_agent(Duration::from_secs(110)).await;
        let pool_res = match first_wait {
            Ok(ok) => Ok(ok),
            Err(QemuError::AgentRpc(RpcError::Timeout(reason))) => {
                warn!(
                    reason = %reason,
                    "native 4Kn cold-boot agent wait timed out (110s); retrying once"
                );
                vm.shutdown(None).await;
                vm = Self::launch_internal(
                    cfg,
                    recovery,
                    boot_img,
                    false,
                    false,
                    hotplug_bus,
                    None,
                    None,
                )
                .await?;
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

        warm_diskarbitrationd(&pool).await;
        drop(pool);
        Ok(vm)
    }

    /// Hotplugs `cfg.target` via QMP when using a QMP-hotplug bus (e.g. `usb-storage`).
    /// Idempotent / no-op when `VirtioBlkSwap` already attached the target at restore time.
    pub async fn hotplug_target(&self, cfg: &RuntimeConfig) -> Result<(), QemuError> {
        if cfg.target.is_none() || self.hotplug_bus.is_preattached_swap() {
            return Ok(());
        }
        let mut attached = self.target_hotplugged.lock().await;
        if *attached {
            return Ok(());
        }
        let mut qmp = self.connect_qmp(Duration::from_secs(10)).await?;
        hotplug_target_on_qmp(&mut qmp, cfg, &self.probes, self.hotplug_bus).await?;
        *attached = true;
        Ok(())
    }

    async fn try_restore_snapshot(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
        tap: TapHandle,
        snap_dir: &Path,
        snap_mode: SnapshotMode,
        hotplug_bus: HotplugBus,
    ) -> Result<Self, QemuError> {
        let paths = SnapshotPaths::from_dir(snap_dir);
        let token = read_snapshot_token(&paths.token)?;
        let (incoming_uri, ram_file) = match snap_mode {
            SnapshotMode::SharedRam => (
                "defer".to_string(),
                Some(RamBackendSpec::FileCow(paths.ram_bin.clone())),
            ),
            SnapshotMode::Zstd => (build_restore_incoming_uri(&paths.vmstate_zst), None),
        };
        let omit_target = !hotplug_bus.is_preattached_swap();

        let mut vm = Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            omit_target,
            true,
            hotplug_bus,
            ram_file,
            Some((tap, &paths.ovmf_vars, *token, incoming_uri)),
        )
        .await?;

        let res: Result<(), QemuError> = async {
            let mut qmp = vm.connect_qmp(Duration::from_secs(15)).await?;
            match snap_mode {
                SnapshotMode::SharedRam => {
                    qmp.migrate_set_capabilities(&[("x-ignore-shared", true)])
                        .await?;
                    let uri = build_file_migrate_uri(&paths.vmstate_bin);
                    qmp.migrate_incoming(&uri).await?;
                    wait_for_migrate_done(&mut vm, &mut qmp, Duration::from_secs(30), false)
                        .await?;
                }
                SnapshotMode::Zstd => {
                    wait_for_migrate_done(&mut vm, &mut qmp, Duration::from_secs(60), true).await?;
                }
            }

            if !hotplug_bus.is_preattached_swap() && cfg.target.is_some() {
                hotplug_target_on_qmp(&mut qmp, cfg, &vm.probes, hotplug_bus).await?;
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
        hotplug_bus: HotplugBus,
        ram_file: Option<RamBackendSpec>,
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
        fs::create_dir_all(&cfg.run_dir)?;
        try_set_nocow(&cfg.run_dir);
        let run_dir = cfg.run_dir.join(&instance_id);
        let share_9p_dir = run_dir.join("9p");
        fs::create_dir_all(&share_9p_dir)?;
        try_set_nocow(&run_dir);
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
        let effective_target_bus = if fast_boot || incoming_exec.is_some() {
            hotplug_bus.to_disk_bus()
        } else {
            cfg.disk_bus.resolve_effective()
        };

        let recovery_raw =
            resolve_recovery_raw_path(&recovery.dmg_path, recovery.raw_path.as_deref());
        if let Some(ref raw_path) = recovery_raw {
            info!(
                raw = %raw_path.display(),
                "attaching sparse raw Recovery image (bypassing QEMU DMG decompression)"
            );
        }

        let launch_spec = QemuLaunchSpec {
            macos_version: cfg.macos_version,
            cpu_cores: cfg.cpu_cores,
            ram_mib: cfg.ram_mib,
            mac_address: boot_img.identity.mac.clone(),
            ovmf_code: ovmf.code,
            ovmf_vars: run_ovmf_vars,
            boot_img: boot_img.boot_img_path.clone(),
            recovery_dmg: recovery.dmg_path.clone(),
            recovery_raw,
            recovery_bus: cfg.recovery_bus,
            share_9p_dir,
            qmp_sock: qmp_sock.clone(),
            serial_log: serial_log.clone(),
            net_mode: net_mode.clone(),
            target: target_spec,
            hotplug_bus,
            fast_boot,
            incoming_exec: incoming_exec.clone(),
            ram_file,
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
            hotplug_bus,
            effective_target_bus,
            cleaned_up: false,
        })
    }

    /// Returns the effective virtual disk bus used to attach the target disk
    /// (cold boot resolves `DiskBus::Auto -> VirtioBlk`; `FAST_BOOT` reflects the active hotplug bus).
    pub fn effective_target_bus(&self) -> DiskBus {
        self.effective_target_bus
    }

    /// Returns the OS PID of the running QEMU child process, if alive.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|c| c.id())
    }

    /// Best-effort cools (`MADV_COLD`) or pages out (`MADV_PAGEOUT`) QEMU's `MAP_PRIVATE`
    /// `ram.bin` VMA when the VM is idle, using `pidfd_open` + `process_madvise` in 1 GiB chunks.
    /// Silently returns `Ok(0)` on `EPERM` (non-root without `CAP_SYS_NICE`) or `ENOSYS`.
    pub fn advise_idle_ram(&self, pageout: bool) -> Result<usize, std::io::Error> {
        let Some(pid) = self.pid() else {
            return Ok(0);
        };
        advise_qemu_ram_vma(pid, pageout)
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
async fn save_vm_snapshot_shared_ram(
    vm: &mut QemuVm,
    mut qmp: QmpClient,
    cfg: &RuntimeConfig,
    boot_img: &BootImgArtifacts,
    snap_dir: &Path,
    mut ram_stage: RamStageGuard,
    qemu_version: Option<String>,
    hotplug_bus: HotplugBus,
) -> Result<Option<u32>, QemuError> {
    fs::create_dir_all(snap_dir)?;
    set_dir_nocow(snap_dir);
    let paths = SnapshotPaths::from_dir(snap_dir);

    // Ensure no stale vmstate remains valid if we fail mid-save.
    let _ = fs::remove_file(&paths.vmstate_bin);
    let _ = fs::remove_file(&paths.meta);

    let tmp_vmstate = snap_dir.join(format!("{VMSTATE_BIN_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_vmstate);

    info!(
        dir = %snap_dir.display(),
        stage = ram_stage.kind_label(),
        "pausing VM and saving FAST_BOOT snapshot via x-ignore-shared memory-backend-file"
    );
    qmp.stop().await?;
    qmp.migrate_set_capabilities(&[("x-ignore-shared", true)])
        .await?;

    let migrate_uri = build_file_migrate_uri(&tmp_vmstate);
    if let Err(e) = qmp.migrate(&migrate_uri).await {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Qmp(e));
    }

    if let Err(e) = wait_for_migrate_done(vm, &mut qmp, Duration::from_secs(120), false).await {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(e);
    }

    let tmp_len = fs::metadata(&tmp_vmstate).map(|m| m.len()).unwrap_or(0);
    let saved_vsock_cid = net_vsock_cid(&vm.tap.mode);
    let norm_cores = normalize_cpu_cores(cfg.cpu_cores);
    let expectation = SnapshotExpectation::new(
        cfg.macos_version,
        norm_cores,
        cfg.ram_mib,
        boot_img.identity.mac.clone(),
        boot_img.signature.clone(),
        &vm.tap.mode,
        cfg.agent_port,
        cfg.recovery_bus,
        qemu_version,
        hotplug_bus.tag(),
    )
    .with_snapshot_mode(SnapshotMode::SharedRam);
    let expected_ram_bytes = expectation.expected_ram_bytes();
    let meta = expectation.to_meta();

    if let Err(e) = validate_x_ignore_shared_vmstate_size(tmp_len, expected_ram_bytes) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Snapshot(e));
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

    // Quit the `share=on` QEMU process BEFORE finalizing/copying RAM so zero writable mappings
    // remain (instant when staged on tmpfs).
    let _ = qmp.quit().await;
    drop(qmp);
    vm.shutdown(None).await;

    let (written_bytes, sparse_zero_bytes) = if ram_stage.is_in_snap_dir() {
        // Fallback path: stage file is already inside `snap_dir`; lock `0444` and rename in place.
        if let Err(e) =
            finalize_ram_file_readonly(ram_stage.ram_path(), &paths.ram_bin, expected_ram_bytes)
        {
            let _ = fs::remove_file(&tmp_vmstate);
            return Err(QemuError::Snapshot(e));
        }
        ram_stage.disarm_file();
        (expected_ram_bytes, 0)
    } else {
        // Tmpfs stage (`/dev/shm` or private mounted `tmpfs`): copy sparsely to `snap_dir/ram.bin`
        // (`0444`) and let `ram_stage` drop immediately afterwards to free tmpfs RAM & unmount.
        let tmp_ram = snap_dir.join(format!("{RAM_FILENAME}.tmp.{}", std::process::id()));
        let mut tmp_ram_guard = TempFileGuard::new(tmp_ram.clone());
        let src_ram = ram_stage.ram_path().to_path_buf();
        let dst_ram = paths.ram_bin.clone();
        let copy_res = tokio::task::spawn_blocking(move || {
            copy_staged_ram_to_readonly(&src_ram, &tmp_ram, &dst_ram, expected_ram_bytes)
        })
        .await
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_vmstate);
            QemuError::Snapshot(SnapshotError::MigrationFailed(format!(
                "staged RAM sparse copy task panicked: {e}"
            )))
        })?;
        match copy_res {
            Ok(stats) => {
                tmp_ram_guard.disarm();
                stats
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_vmstate);
                return Err(QemuError::Snapshot(e));
            }
        }
    };

    // Explicitly drop `ram_stage` now to free tmpfs RAM (and unmount private tmpfs if mounted)
    // before spawning the restored CoW VM.
    drop(ram_stage);

    if let Err(e) = fs::rename(&tmp_vmstate, &paths.vmstate_bin) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Io(e));
    }
    let _ = fs::remove_file(&paths.vmstate_zst);

    write_snapshot_meta_atomic(snap_dir, &meta)?;

    info!(
        dir = %snap_dir.display(),
        vmstate_kib = tmp_len / 1024,
        ram_mib = cfg.ram_mib,
        written_mib = written_bytes / (1024 * 1024),
        sparse_skipped_mib = sparse_zero_bytes / (1024 * 1024),
        "saved FAST_BOOT x-ignore-shared snapshot (ram.bin locked 0444)"
    );
    Ok(saved_vsock_cid)
}

#[allow(clippy::too_many_arguments)]
async fn save_vm_snapshot_zstd(
    vm: &mut QemuVm,
    qmp: &mut QmpClient,
    cfg: &RuntimeConfig,
    boot_img: &BootImgArtifacts,
    snap_dir: &Path,
    qemu_version: Option<String>,
    hotplug_bus: HotplugBus,
) -> Result<(), QemuError> {
    fs::create_dir_all(snap_dir)?;
    set_dir_nocow(snap_dir);
    let paths = SnapshotPaths::from_dir(snap_dir);

    // Ensure no stale vmstate.zst remains valid if we fail mid-save.
    let _ = fs::remove_file(&paths.vmstate_zst);

    let tmp_vmstate = snap_dir.join(format!("{VMSTATE_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_vmstate);

    info!(dir = %snap_dir.display(), "pausing VM and saving FAST_BOOT snapshot via QMP migrate (zstd)");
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
        hotplug_bus.tag(),
    )
    .with_snapshot_mode(SnapshotMode::Zstd)
    .to_meta();
    if let Err(e) = write_snapshot_meta_atomic(snap_dir, &meta) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Snapshot(e));
    }

    fs::rename(&tmp_vmstate, &paths.vmstate_zst)?;
    let _ = fs::remove_file(&paths.vmstate_bin);
    let _ = fs::remove_file(&paths.ram_bin);

    info!(
        dir = %snap_dir.display(),
        vmstate_mib = tmp_len / (1024 * 1024),
        "saved FAST_BOOT zstd snapshot successfully"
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

        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn hotplug_target_on_qmp(
    qmp: &mut QmpClient,
    cfg: &RuntimeConfig,
    probes: &HostProbes,
    bus: HotplugBus,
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
    let device_opts = build_hotplug_device_adds(bus, sector_sizes.as_ref());

    qmp.blockdev_add(blockdev_opts).await?;
    for dev in device_opts {
        if let Err(e) = qmp.device_add(dev).await {
            let _ = qmp.blockdev_del(HOTPLUG_BLOCKDEV_NODE).await;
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

/// Returns `true` when `FAST_BOOT` snapshot save/restore must be bypassed in favor of a
/// direct cold boot with passthrough sector geometry.
///
/// Only native 4Kn (`logical == 4096`) block devices require bypass, because `VirtioBlkSwap`
/// snapshots bake a 512B logical sector size on `vblk_target`. Regular image files (`None`),
/// 512n (`512/512`), and 512e (`512/4096`) drives keep full `FAST_BOOT` active.
pub fn should_bypass_fast_boot_for_sector_sizes(sector_sizes: Option<SectorSizes>) -> bool {
    matches!(sector_sizes, Some(SectorSizes { logical: 4096, .. }))
}

async fn warm_diskarbitrationd(pool: &AgentPool) {
    let da_start = std::time::Instant::now();
    let da_deadline = da_start + Duration::from_secs(60);
    loop {
        let remaining = da_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            warn!("timed out (60s) warming guest diskarbitrationd; proceeding");
            break;
        }
        match tokio::time::timeout(remaining, pool.list_disks()).await {
            Ok(Ok(resp)) if !resp.disks.is_empty() => {
                info!(
                    disks = resp.disks.len(),
                    elapsed_ms = da_start.elapsed().as_millis() as u64,
                    "guest diskarbitrationd warmed"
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
                warn!("OP_LIST_DISKS warmup timed out; proceeding");
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn prepare_guest_snapshot_best_effort(pool: &AgentPool) {
    match tokio::time::timeout(
        Duration::from_secs(2),
        pool.ctrl().call(Opcode::PrepareSnapshot, 0, &[]),
    )
    .await
    {
        Ok(Ok((_, payload))) => {
            let parsed = if payload.is_empty() {
                None
            } else {
                decode_json::<PrepareSnapshotResponse>(&payload).ok()
            };
            info!(
                synced = parsed.as_ref().map(|r| r.synced),
                note = parsed.as_ref().and_then(|r| r.note.as_deref()),
                "guest PrepareSnapshot completed before FAST_BOOT snapshot save"
            );
        }
        Ok(Err(RpcError::RemoteErrno { errno, .. })) if errno == libc::ENOSYS => {
            debug!("guest agent does not support OP_PREPARE_SNAPSHOT (ENOSYS); continuing");
        }
        Ok(Err(e)) => {
            debug!(error = %e, "guest OP_PREPARE_SNAPSHOT failed (best-effort ignored)");
        }
        Err(_) => {
            debug!("guest OP_PREPARE_SNAPSHOT timed out after 2s (best-effort ignored)");
        }
    }
}

/// Resolves the effective FAST_BOOT hotplug bus, automatically falling back from `VirtioBlkSwap`
/// to `UsbStorage` if the target is a native 4Kn physical drive (`logical_block_size != 512`) or
/// exceeds the 64 TiB placeholder capacity.
fn effective_hotplug_bus(cfg: &RuntimeConfig) -> HotplugBus {
    let selected = HotplugBus::selected();
    if !selected.is_preattached_swap() {
        return selected;
    }
    if let Some(ref target_str) = cfg.target {
        let target_path = Path::new(target_str);
        if let Some(sz) = probe_block_sector_sizes(target_path) {
            if sz.logical != 512 {
                warn!(
                    target = %target_str,
                    logical_block_size = sz.logical,
                    "target has non-512B logical sector size; falling back from virtio-blk-swap to usb-storage hotplug"
                );
                return HotplugBus::UsbStorage;
            }
        }
        if let Some(bytes) = probe_target_size_bytes(target_path) {
            if bytes > FAST_BOOT_PLACEHOLDER_BYTES {
                warn!(
                    target = %target_str,
                    size_bytes = bytes,
                    max_bytes = FAST_BOOT_PLACEHOLDER_BYTES,
                    "target exceeds 64 TiB placeholder limit; falling back from virtio-blk-swap to usb-storage hotplug"
                );
                return HotplugBus::UsbStorage;
            }
        }
    }
    selected
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.path {
            let _ = fs::remove_file(path);
        }
    }
}

/// RAII staging area for `memory-backend-file,share=on` during `FAST_BOOT` snapshot save.
///
/// Prefers in-RAM `tmpfs` so QEMU sets `RAM_NAMED_FILE` (required for `x-ignore-shared`) with
/// zero disk/btrfs mmap writeback during cold boot:
/// 1. `/dev/shm/anymacfs-ram-save-<pid>-<seq>.bin` (`0600`) when `/dev/shm` has >= `ram_mib + 256 MiB` free.
/// 2. Private `tmpfs` mounted at `<run_dir>/ram-stage-<pid>-<seq>` when `euid == 0` (e.g. Docker default 64 MiB `/dev/shm`).
/// 3. Fallback `<snap_dir>/ram.bin.tmp.<pid>` (with `set_dir_nocow`) if both are unavailable.
struct RamStageGuard {
    ram_path: PathBuf,
    unlink_file_on_drop: bool,
    mounted_tmpfs_dir: Option<PathBuf>,
    in_snap_dir: bool,
    kind_label: &'static str,
}

impl RamStageGuard {
    fn prepare(run_dir: &Path, snap_dir: &Path, ram_mib: u64) -> Result<Self, QemuError> {
        let required_bytes = ram_mib.saturating_add(256).saturating_mul(1024 * 1024);
        let pid = std::process::id();
        let seq = VM_SEQ.fetch_add(1, Ordering::Relaxed);

        // 1. Prefer `/dev/shm` when it has sufficient free tmpfs space (native host default).
        let dev_shm = Path::new("/dev/shm");
        if probe_dir_avail_bytes(dev_shm).is_some_and(|avail| avail >= required_bytes) {
            let shm_path = dev_shm.join(format!("anymacfs-ram-save-{pid}-{seq}.bin"));
            let _ = fs::remove_file(&shm_path);
            if OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&shm_path)
                .is_ok()
            {
                info!(
                    path = %shm_path.display(),
                    ram_mib,
                    "staging FAST_BOOT snapshot save RAM on /dev/shm tmpfs"
                );
                return Ok(Self {
                    ram_path: shm_path,
                    unlink_file_on_drop: true,
                    mounted_tmpfs_dir: None,
                    in_snap_dir: false,
                    kind_label: "dev-shm-tmpfs",
                });
            }
        }

        // 2. When running as root (e.g. Docker container with 64 MiB `/dev/shm`), mount a private
        //    tmpfs under `run_dir` sized `ram_mib + 256 MiB`.
        if unsafe { libc::geteuid() } == 0 {
            let stage_dir = run_dir.join(format!("ram-stage-{pid}-{seq}"));
            if fs::create_dir_all(&stage_dir).is_ok() {
                let mount_ok = (|| -> bool {
                    let Ok(src) = CString::new("tmpfs") else {
                        return false;
                    };
                    let Ok(tgt) = CString::new(stage_dir.as_os_str().as_bytes()) else {
                        return false;
                    };
                    let Ok(fstype) = CString::new("tmpfs") else {
                        return false;
                    };
                    let Ok(opts) =
                        CString::new(format!("size={}M,mode=0700", ram_mib.saturating_add(256)))
                    else {
                        return false;
                    };
                    unsafe {
                        libc::mount(
                            src.as_ptr(),
                            tgt.as_ptr(),
                            fstype.as_ptr(),
                            0,
                            opts.as_ptr().cast::<libc::c_void>(),
                        ) == 0
                    }
                })();
                if mount_ok {
                    let ram_path = stage_dir.join("ram.bin");
                    if OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&ram_path)
                        .is_ok()
                    {
                        info!(
                            dir = %stage_dir.display(),
                            ram_mib,
                            "mounted private tmpfs for FAST_BOOT snapshot save RAM"
                        );
                        return Ok(Self {
                            ram_path,
                            unlink_file_on_drop: true,
                            mounted_tmpfs_dir: Some(stage_dir),
                            in_snap_dir: false,
                            kind_label: "private-tmpfs",
                        });
                    }
                    // Cleanup mount if creating ram.bin somehow failed.
                    if let Ok(tgt) = CString::new(stage_dir.as_os_str().as_bytes()) {
                        unsafe {
                            libc::umount2(tgt.as_ptr(), libc::MNT_DETACH);
                        }
                    }
                }
                let _ = fs::remove_dir(&stage_dir);
            }
        }

        // 3. Fallback: stage directly inside `snap_dir` (with best-effort btrfs NOCOW).
        fs::create_dir_all(snap_dir)?;
        set_dir_nocow(snap_dir);
        let fallback_path = snap_dir.join(format!("{RAM_FILENAME}.tmp.{pid}"));
        let _ = fs::remove_file(&fallback_path);
        warn!(
            path = %fallback_path.display(),
            ram_mib,
            "insufficient /dev/shm and unable to mount private tmpfs; falling back to disk-backed FAST_BOOT save RAM"
        );
        Ok(Self {
            ram_path: fallback_path,
            unlink_file_on_drop: true,
            mounted_tmpfs_dir: None,
            in_snap_dir: true,
            kind_label: "snap-dir-fallback",
        })
    }

    fn ram_path(&self) -> &Path {
        &self.ram_path
    }

    fn is_in_snap_dir(&self) -> bool {
        self.in_snap_dir
    }

    fn kind_label(&self) -> &'static str {
        self.kind_label
    }

    fn reset_file(&self) -> Result<(), QemuError> {
        let _ = fs::remove_file(&self.ram_path);
        if !self.in_snap_dir {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&self.ram_path)?;
        }
        Ok(())
    }

    fn disarm_file(&mut self) {
        self.unlink_file_on_drop = false;
    }
}

impl Drop for RamStageGuard {
    fn drop(&mut self) {
        if self.unlink_file_on_drop {
            let _ = fs::remove_file(&self.ram_path);
        }
        if let Some(ref mount_dir) = self.mounted_tmpfs_dir {
            if let Ok(c_dir) = CString::new(mount_dir.as_os_str().as_bytes()) {
                unsafe {
                    libc::umount2(c_dir.as_ptr(), libc::MNT_DETACH);
                }
            }
            let _ = fs::remove_dir(mount_dir);
        }
    }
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

/// Returns `true` when optional deep-idle `MADV_PAGEOUT` is explicitly enabled via
/// `ANYMACFS_IDLE_PAGEOUT=1` (default is `false`: only zero-swap `MADV_COLD` is used on idle).
#[allow(dead_code)]
pub fn idle_pageout_enabled() -> bool {
    std::env::var("ANYMACFS_IDLE_PAGEOUT")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Parses `/proc/<pid>/maps` and returns `(start_addr, len)` pairs for every `rw-p` VMA backed
/// by a `ram.bin` snapshot file.
pub fn find_ram_bin_vmas(maps_text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for line in maps_text.lines() {
        let mut fields = line.split_whitespace();
        let Some(range) = fields.next() else {
            continue;
        };
        let Some(perms) = fields.next() else {
            continue;
        };
        if perms != "rw-p" {
            continue;
        }
        // Skip offset, dev, inode (3 fields) to reach the optional pathname column.
        let Some(_) = fields.next() else { continue };
        let Some(_) = fields.next() else { continue };
        let Some(_) = fields.next() else { continue };
        let rest: String = fields.collect::<Vec<_>>().join(" ");
        let trimmed = rest.trim_end_matches(" (deleted)");
        if !trimmed.ends_with("/ram.bin") && trimmed != "ram.bin" {
            continue;
        }
        let Some((start_hex, end_hex)) = range.split_once('-') else {
            continue;
        };
        if let (Ok(start), Ok(end)) = (
            usize::from_str_radix(start_hex, 16),
            usize::from_str_radix(end_hex, 16),
        ) {
            if end > start {
                out.push((start, end - start));
            }
        }
    }
    out
}

/// Best-effort applies `process_madvise(MADV_COLD | MADV_PAGEOUT)` to every `rw-p` `ram.bin` VMA
/// of QEMU process `pid`, iterating in 1 GiB chunks (safely under Linux `MAX_RW_COUNT` ~2 GiB).
///
/// Silently returns `Ok(0)` when unprivileged (`EPERM`), unsupported (`ENOSYS`), or when QEMU
/// is not using a `ram.bin` `memory-backend-file`.
pub fn advise_qemu_ram_vma(pid: u32, pageout: bool) -> Result<usize, std::io::Error> {
    // Linux UAPI <asm-generic/mman-common.h> (kernel >= 5.4)
    const MADV_COLD: libc::c_int = 20;
    const MADV_PAGEOUT: libc::c_int = 21;
    // Stay strictly under Linux `MAX_RW_COUNT` (2,147,479,552 bytes) per `process_madvise` call.
    const CHUNK_BYTES: usize = 1024 * 1024 * 1024;

    let maps_path = format!("/proc/{pid}/maps");
    let maps = match fs::read_to_string(&maps_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let vmas = find_ram_bin_vmas(&maps);
    if vmas.is_empty() {
        return Ok(0);
    }

    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0 as libc::c_uint) };
    if pidfd < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::EPERM) | Some(libc::ENOSYS) | Some(libc::ESRCH)
        ) {
            return Ok(0);
        }
        return Err(err);
    }

    let advice = if pageout { MADV_PAGEOUT } else { MADV_COLD };
    let mut total_advised: usize = 0;
    let mut result: Result<usize, std::io::Error> = Ok(0);

    'outer: for (base, len) in vmas {
        let mut offset = 0usize;
        while offset < len {
            let chunk = (len - offset).min(CHUNK_BYTES);
            let iov = libc::iovec {
                iov_base: (base + offset) as *mut libc::c_void,
                iov_len: chunk,
            };
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_process_madvise,
                    pidfd as libc::c_int,
                    &iov as *const libc::iovec,
                    1 as libc::size_t,
                    advice,
                    0 as libc::c_uint,
                )
            };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EPERM) | Some(libc::ENOSYS) | Some(libc::ESRCH) | Some(libc::EINVAL)
                ) {
                    debug!(
                        pid,
                        errno = ?err.raw_os_error(),
                        "process_madvise skipped (unprivileged or unsupported)"
                    );
                    result = Ok(total_advised);
                    break 'outer;
                }
                result = Err(err);
                break 'outer;
            }
            total_advised = total_advised.saturating_add(rc as usize);
            offset += chunk;
        }
    }

    unsafe {
        libc::close(pidfd as libc::c_int);
    }
    result.map(|_| total_advised)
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

    #[test]
    fn find_ram_bin_vmas_matches_only_private_writable_ram_mappings() {
        let sample = "\
55aa00000000-55aa00100000 r-xp 00000000 00:1a 123 /usr/local/bin/qemu-system-x86_64
7f1000000000-7f1100000000 rw-p 00000000 00:1a 456 /cache/snapshots/sequoia-4c-4096m/ram.bin
7f1200000000-7f1200004000 r--p 00000000 00:1a 456 /cache/snapshots/sequoia-4c-4096m/ram.bin
7f1300000000-7f1300004000 rw-s 00000000 00:1a 456 /cache/snapshots/sequoia-4c-4096m/ram.bin
7f1400000000-7f1410000000 rw-p 00000000 00:1a 789 /cache/snapshots/other/ram.bin (deleted)
7f1500000000-7f1500010000 rw-p 00000000 00:00 0
";
        let vmas = find_ram_bin_vmas(sample);
        assert_eq!(
            vmas,
            vec![
                (0x7f10_0000_0000, 0x1_0000_0000),
                (0x7f14_0000_0000, 0x1000_0000),
            ]
        );
    }

    #[test]
    fn ram_stage_guard_stages_0600_on_dev_shm_and_cleans_up_on_drop() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-ram-stage")
            .join(format!("{}", std::process::id()));
        let run_dir = base.join("run");
        let snap_dir = base.join("snap");
        fs::create_dir_all(&run_dir).unwrap();

        let staged_path = {
            let guard = RamStageGuard::prepare(&run_dir, &snap_dir, 1).unwrap();
            let p = guard.ram_path().to_path_buf();
            if guard.kind_label() == "dev-shm-tmpfs" {
                assert!(p.starts_with("/dev/shm"));
                assert_eq!(
                    fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert!(!guard.is_in_snap_dir());
            }
            p
        };
        assert!(!staged_path.exists(), "RamStageGuard must unlink staged file on drop");

        // Requesting huge RAM exceeds /dev/shm and falls back to snap_dir cleanly
        let fb = RamStageGuard::prepare(&run_dir, &snap_dir, 1_000_000_000).unwrap();
        assert!(fb.is_in_snap_dir());
        assert_eq!(fb.kind_label(), "snap-dir-fallback");
        assert!(fb.ram_path().starts_with(&snap_dir));
        drop(fb);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn should_bypass_fast_boot_only_for_native_4kn_logical_sectors() {
        // Image files (None) keep full FAST_BOOT active.
        assert!(!should_bypass_fast_boot_for_sector_sizes(None));
        // 512n (512/512) physical block devices keep full FAST_BOOT active.
        assert!(!should_bypass_fast_boot_for_sector_sizes(Some(
            SectorSizes {
                logical: 512,
                physical: 512,
            }
        )));
        // 512e (512/4096) drives (e.g. modern NVMe/SATA/USB4 enclosures) keep full FAST_BOOT active.
        assert!(!should_bypass_fast_boot_for_sector_sizes(Some(
            SectorSizes {
                logical: 512,
                physical: 4096,
            }
        )));
        // Native 4Kn (4096/4096) drives MUST bypass 512B snapshot restore for passthrough cold boot.
        assert!(should_bypass_fast_boot_for_sector_sizes(Some(
            SectorSizes {
                logical: 4096,
                physical: 4096,
            }
        )));
    }
}
