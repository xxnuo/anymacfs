pub mod args;
pub mod qmp;
pub mod snapshot;

use std::collections::{HashSet, VecDeque};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
use crate::config::is_container_env;
use crate::config::{DiskBus, RuntimeConfig};
use crate::disk::try_set_nocow;
use crate::net::{AgentEndpoint, AgentPool, NetMode, RpcError, TapHandle};
#[cfg(test)]
use args::build_qemu_args;
use args::{
    build_blockdev_add_for_node, build_hotplug_blockdev_add, build_hotplug_device_adds,
    build_qemu_args_with_whpx_migration, build_ro_overlay_blockdev_add, build_slot_reopen_option,
    create_ephemeral_ro_qcow2_overlay, fast_slot_null_node, fast_slot_raw_node,
    fast_slot_serial, is_block_device, normalize_cpu_cores, probe_block_sector_sizes,
    probe_host, resolve_recovery_raw_path, select_target_aio_and_cache_with_probes, HostProbes,
    HotplugBus, QemuArgsError, QemuLaunchSpec, RamBackendSpec, SectorSizes, TargetDiskSpec,
    FAST_BOOT_PLACEHOLDER_BYTES, FAST_SLOT_512_COUNT, FAST_SLOT_TOTAL_COUNT,
    HOTPLUG_BLOCKDEV_NODE, HOTPLUG_USB_BUS,
};
use qmp::{QmpClient, QmpError};
#[cfg(target_os = "linux")]
use snapshot::{
    copy_staged_ram_to_readonly, finalize_ram_file_readonly, probe_dir_avail_bytes,
    validate_x_ignore_shared_vmstate_size,
};
use snapshot::{
    build_file_migrate_uri, build_restore_incoming_uri, build_save_migrate_uri,
    check_zstd_available, copy_file_atomic, net_vsock_cid, normalize_snapshot_sector_size,
    peek_snapshot_vsock_cid, probe_qemu_version, read_snapshot_token, set_dir_nocow,
    snapshot_dir_for_hotplug_bus, snapshots_root, validate_snapshot, write_snapshot_meta_atomic,
    write_snapshot_token_atomic, SnapshotError, SnapshotExpectation, SnapshotMode, SnapshotPaths,
    RAM_FILENAME, VMSTATE_BIN_FILENAME, VMSTATE_FILENAME,
};

fn tap_mode_ref(tap: &TapHandle) -> &NetMode {
    #[cfg(target_os = "linux")]
    {
        &tap.mode
    }
    #[cfg(not(target_os = "linux"))]
    {
        tap.mode()
    }
}

fn tap_teardown(tap: &mut TapHandle) {
    tap.teardown();
}

fn setup_tap_for_env(
    agent_mtu: u32,
    agent_port: u16,
    preferred_cid: Option<u32>,
) -> Result<TapHandle, QemuError> {
    #[cfg(target_os = "linux")]
    {
        Ok(match preferred_cid {
            Some(cid) => TapHandle::setup_for_env_with_cid(
                is_container_env(),
                agent_mtu,
                agent_port,
                Some(cid),
            ),
            None => TapHandle::setup_for_env(is_container_env(), agent_mtu, agent_port),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = preferred_cid;
        Ok(TapHandle::setup_windows_default(agent_port, agent_mtu)?)
    }
}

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

    #[error("{0}")]
    UnsupportedDiskFormat(String),
}

fn inspect_and_validate_target(
    path: &Path,
    requested_ro: bool,
) -> Result<(&'static str, bool, Option<u64>), QemuError> {
    let detected = crate::disk::format::probe_image_format(path)?;
    if !detected.supported {
        let reason = detected
            .unsupported_reason
            .unwrap_or_else(|| format!("不支持的镜像格式: {}", path.display()));
        return Err(QemuError::UnsupportedDiskFormat(reason));
    }
    let driver = detected.driver.unwrap_or("raw");
    let effective_ro = requested_ro || detected.force_read_only;
    if !requested_ro && detected.force_read_only {
        info!(
            target = %path.display(),
            driver,
            detail = ?detected.detail,
            "镜像格式要求只读，已自动强制 read-only=true"
        );
    }
    Ok((driver, effective_ro, detected.virtual_size_hint))
}

static VM_SEQ: AtomicU64 = AtomicU64::new(1);

const USB_HUB_LEAF_PORTS: usize = 7;
const USB_HUB_CHAIN_PORT: usize = 8;
const USB_HUB_PREFERRED_MAX_DEPTH: usize = 4;
const USB_HUB_ABSOLUTE_MAX_DEPTH: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
struct UsbPortSlot {
    bus: String,
    port: String,
}

#[derive(Debug, Clone)]
struct UsbHubChain {
    root_port: usize,
    next_hub_port: String,
    depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UsbHubCreatePlan {
    hub_id: String,
    bus: String,
    hub_port: String,
    root_port: usize,
    depth: usize,
    is_new_root_chain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UsbAllocPlan {
    Existing(UsbPortSlot),
    CreateHub(UsbHubCreatePlan),
}

#[derive(Debug)]
struct UsbPortTree {
    root_ports: usize,
    direct_free: VecDeque<String>,
    direct_in_use: HashSet<usize>,
    hub_free: VecDeque<String>,
    hub_chains: Vec<UsbHubChain>,
    hub_root_used: HashSet<usize>,
    next_hub_id: u64,
}

impl UsbPortTree {
    fn new(root_ports: usize) -> Self {
        let usable_root_ports = root_ports.max(2);
        let direct_free = (1..usable_root_ports).map(|p| p.to_string()).collect();
        Self {
            root_ports: usable_root_ports,
            direct_free,
            direct_in_use: HashSet::new(),
            hub_free: VecDeque::new(),
            hub_chains: Vec::new(),
            hub_root_used: HashSet::new(),
            next_hub_id: 1,
        }
    }

    fn plan_allocate(&mut self) -> Result<UsbAllocPlan, QemuError> {
        if let Some(port) = self.direct_free.pop_front() {
            if let Ok(idx) = port.parse::<usize>() {
                self.direct_in_use.insert(idx);
            }
            return Ok(UsbAllocPlan::Existing(UsbPortSlot {
                bus: HOTPLUG_USB_BUS.to_string(),
                port,
            }));
        }
        if let Some(port) = self.hub_free.pop_front() {
            return Ok(UsbAllocPlan::Existing(UsbPortSlot {
                bus: HOTPLUG_USB_BUS.to_string(),
                port,
            }));
        }

        // 1. Mount first hub chain on highest root port (port 15 on p2=15,p3=15 xhci).
        if !self.hub_root_used.contains(&self.root_ports) {
            let hub_id = format!("uhub_{}", self.next_hub_id);
            return Ok(UsbAllocPlan::CreateHub(UsbHubCreatePlan {
                hub_id,
                bus: HOTPLUG_USB_BUS.to_string(),
                hub_port: self.root_ports.to_string(),
                root_port: self.root_ports,
                depth: 1,
                is_new_root_chain: true,
            }));
        }

        // 2. Extend an existing chain up to 4 tiers via hub port 8.
        if let Some(chain) = self
            .hub_chains
            .iter()
            .find(|c| c.depth < USB_HUB_PREFERRED_MAX_DEPTH)
        {
            let hub_id = format!("uhub_{}", self.next_hub_id);
            return Ok(UsbAllocPlan::CreateHub(UsbHubCreatePlan {
                hub_id,
                bus: HOTPLUG_USB_BUS.to_string(),
                hub_port: chain.next_hub_port.clone(),
                root_port: chain.root_port,
                depth: chain.depth + 1,
                is_new_root_chain: false,
            }));
        }

        // 3. Promote another free root port (14..=11) into a new hub chain when unoccupied.
        let min_hub_root = self.root_ports.saturating_sub(4).max(1);
        for rp in (min_hub_root..self.root_ports).rev() {
            if !self.hub_root_used.contains(&rp) && !self.direct_in_use.contains(&rp) {
                let hub_id = format!("uhub_{}", self.next_hub_id);
                return Ok(UsbAllocPlan::CreateHub(UsbHubCreatePlan {
                    hub_id,
                    bus: HOTPLUG_USB_BUS.to_string(),
                    hub_port: rp.to_string(),
                    root_port: rp,
                    depth: 1,
                    is_new_root_chain: true,
                }));
            }
        }

        // 4. Fallback: QEMU 10.2.4 allows hub chaining up to depth 5 on port 8.
        if let Some(chain) = self
            .hub_chains
            .iter()
            .find(|c| c.depth < USB_HUB_ABSOLUTE_MAX_DEPTH)
        {
            let hub_id = format!("uhub_{}", self.next_hub_id);
            return Ok(UsbAllocPlan::CreateHub(UsbHubCreatePlan {
                hub_id,
                bus: HOTPLUG_USB_BUS.to_string(),
                hub_port: chain.next_hub_port.clone(),
                root_port: chain.root_port,
                depth: chain.depth + 1,
                is_new_root_chain: false,
            }));
        }

        Err(QemuError::Qmp(QmpError::Protocol(
            "USB hub port tree exhausted (max chain depth reached on all available root ports)"
                .into(),
        )))
    }

    fn commit_hub(&mut self, plan: &UsbHubCreatePlan) -> UsbPortSlot {
        self.next_hub_id = self.next_hub_id.saturating_add(1);
        let next_hub_port = format!("{}.{USB_HUB_CHAIN_PORT}", plan.hub_port);
        if plan.is_new_root_chain {
            self.hub_root_used.insert(plan.root_port);
            let rp_str = plan.root_port.to_string();
            self.direct_free.retain(|p| p != &rp_str);
            self.hub_chains.push(UsbHubChain {
                root_port: plan.root_port,
                next_hub_port,
                depth: plan.depth,
            });
        } else if let Some(chain) = self
            .hub_chains
            .iter_mut()
            .find(|c| c.root_port == plan.root_port)
        {
            chain.next_hub_port = next_hub_port;
            chain.depth = plan.depth;
        }
        // Ports 2..=7 go to hub_free; port 1 is returned directly to the caller.
        for leaf in 2..=USB_HUB_LEAF_PORTS {
            self.hub_free
                .push_back(format!("{}.{leaf}", plan.hub_port));
        }
        UsbPortSlot {
            bus: plan.bus.clone(),
            port: format!("{}.1", plan.hub_port),
        }
    }

    fn release_port(&mut self, slot: UsbPortSlot, to_front: bool) {
        if !slot.port.contains('.') {
            if let Ok(idx) = slot.port.parse::<usize>() {
                self.direct_in_use.remove(&idx);
                if self.hub_root_used.contains(&idx) {
                    return;
                }
            }
            if to_front {
                self.direct_free.push_front(slot.port);
            } else {
                self.direct_free.push_back(slot.port);
            }
        } else if to_front {
            self.hub_free.push_front(slot.port);
        } else {
            self.hub_free.push_back(slot.port);
        }
    }
}

#[derive(Debug)]
struct SlotTable {
    free_512: VecDeque<usize>,
    free_4kn: VecDeque<usize>,
    usb_tree: UsbPortTree,
    next_seq: u64,
}

impl SlotTable {
    fn new(hotplug_bus: HotplugBus) -> Self {
        let usb_root_ports = if hotplug_bus.is_preattached_swap() {
            15
        } else {
            4
        };
        Self {
            free_512: (0..FAST_SLOT_512_COUNT).collect(),
            free_4kn: (FAST_SLOT_512_COUNT..FAST_SLOT_TOTAL_COUNT).collect(),
            usb_tree: UsbPortTree::new(usb_root_ports),
            next_seq: 1,
        }
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    fn alloc_fast_slot(&mut self, logical_block_size: u32) -> Option<usize> {
        match logical_block_size {
            512 => self.free_512.pop_front(),
            4096 => self.free_4kn.pop_front(),
            _ => None,
        }
    }

    fn release_fast_slot(&mut self, idx: usize, to_front: bool) {
        if idx < FAST_SLOT_512_COUNT {
            if to_front {
                self.free_512.push_front(idx);
            } else {
                self.free_512.push_back(idx);
            }
        } else if idx < FAST_SLOT_TOTAL_COUNT {
            if to_front {
                self.free_4kn.push_front(idx);
            } else {
                self.free_4kn.push_back(idx);
            }
        }
    }
}

/// Handle representing a disk currently attached to a running [`QemuVm`] (either via a
/// pre-attached `virtio-blk-pci` fast slot or a dynamically hotplugged `usb-storage` slot).
#[allow(dead_code)]
#[derive(Debug)]
pub struct AttachedDiskSlot {
    pub slot_index: Option<usize>,
    pub serial_tag: String,
    pub bus: DiskBus,
    pub fast_disk_bus: bool,
    fmt_node: String,
    overlay_node: Option<String>,
    ro_overlay_path: Option<PathBuf>,
    usb_dev_id: Option<String>,
    usb_port: Option<UsbPortSlot>,
}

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
    slots: Arc<tokio::sync::Mutex<SlotTable>>,
    qmp_lock: Arc<tokio::sync::Mutex<()>>,
    initial_attached_slot: Arc<tokio::sync::Mutex<Option<AttachedDiskSlot>>>,
    hotplug_bus: HotplugBus,
    effective_target_bus: DiskBus,
    cleaned_up: bool,
}

impl std::fmt::Debug for QemuVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QemuVm")
            .field("run_dir", &self.run_dir)
            .field("net_mode", tap_mode_ref(&self.tap))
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
        let effective_fast_boot = cfg!(target_os = "linux") && cfg.fast_boot;
        let hotplug_bus = effective_hotplug_bus(cfg);
        let target_logical_block_size = cfg
            .target
            .as_deref()
            .map(|t| target_logical_block_size_for_sector_sizes(probe_block_sector_sizes(Path::new(t))))
            .unwrap_or(512);
        Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            false,
            effective_fast_boot,
            hotplug_bus,
            target_logical_block_size,
            None,
            None,
        )
        .await
    }

    /// Launches (or restores from snapshot) an idle shared `FAST_BOOT=1` VM with all 16
    /// `virtio-blk-pci` fast slots left on `null_s*` so callers can attach disks explicitly via
    /// [`QemuVm::attach_target_disk`].
    pub async fn launch_fast_boot_idle(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
    ) -> Result<(Self, bool), QemuError> {
        Self::launch_fast_boot_inner(cfg, recovery, boot_img, false).await
    }

    /// Launches a `FAST_BOOT=1` VM:
    /// - Default (`SnapshotMode::SharedRam` + `HotplugBus::VirtioBlkSwap`):
    ///   restores guest RAM in <0.1s via read-only (`0444`) `ram.bin` (`MAP_PRIVATE` CoW
    ///   `share=off,readonly=on,rom=off`) + QMP `x-ignore-shared` (`vmstate.bin`), using a single
    ///   unified `{ver}-{cores}c-{ram}m` snapshot with 12 x 512B + 4 x 4Kn `virtio-blk-pci` slots
    ///   and `nec-usb-xhci` (`p2=15,p3=15`) for unlimited USB overflow. When `cfg.target` is `Some`,
    ///   attaches it immediately via [`QemuVm::attach_target_disk`].
    /// - Safe fallbacks: `ANYMACFS_SNAPSHOT_MODE=zstd` (streaming `vmstate.zst`) and
    ///   `ANYMACFS_HOTPLUG_BUS=usb` (`nec-usb-xhci` + `usb-storage` QMP hotplug).
    pub async fn launch_fast_boot(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
    ) -> Result<(Self, bool), QemuError> {
        Self::launch_fast_boot_inner(cfg, recovery, boot_img, true).await
    }

    async fn launch_fast_boot_inner(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
        attach_initial_target: bool,
    ) -> Result<(Self, bool), QemuError> {
        let hotplug_bus = effective_hotplug_bus(cfg);
        let raw_target_sector_size = cfg
            .target
            .as_deref()
            .map(|t| target_logical_block_size_for_sector_sizes(probe_block_sector_sizes(Path::new(t))))
            .unwrap_or(512);

        let qemu_bin = cfg.resolve_qemu_bin();
        #[cfg(target_os = "windows")]
        let qemu_datadir = cfg.resolve_qemu_datadir();

        // On Windows, WHPX paused-snapshot migration (`-accel whpx,kernel-irqchip=on,migration=on`)
        // is opt-in via `ANYMACFS_WIN_FAST_BOOT=1` while guest post-restore stability is finalized;
        // default to reliable cold boot + hotplug-ready shared VM on Windows.
        #[cfg(target_os = "windows")]
        let whpx_fast_boot_ready = cfg.fast_boot
            && windows_fast_boot_enabled()
            && probe_whpx_migration_supported(&qemu_bin, qemu_datadir.as_deref());
        #[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
        let whpx_fast_boot_ready = false;

        #[cfg(not(target_os = "linux"))]
        if !whpx_fast_boot_ready {
            let attach_hotplug_bus =
                should_attach_hotplug_bus(attach_initial_target, cfg.target.is_some());
            let vm = Self::launch_internal(
                cfg,
                recovery,
                boot_img,
                !attach_initial_target,
                attach_hotplug_bus,
                hotplug_bus,
                raw_target_sector_size,
                None,
                None,
            )
            .await?;
            return Ok((vm, false));
        }

        let snap_sector_size =
            normalize_snapshot_sector_size(hotplug_bus.tag(), raw_target_sector_size);

        let snap_mode = {
            let selected = SnapshotMode::selected();
            #[cfg(target_os = "windows")]
            {
                if selected == SnapshotMode::SharedRam {
                    SnapshotMode::File
                } else {
                    selected
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                selected
            }
        };
        if snap_mode == SnapshotMode::Zstd {
            check_zstd_available()?;
        }

        let norm_cores = normalize_cpu_cores(cfg.cpu_cores);
        let snaps_root = snapshots_root(&cfg.cache_dir);
        if fs::create_dir_all(&snaps_root).is_ok() {
            try_set_nocow(&snaps_root);
        }
        let snap_dir = snapshot_dir_for_hotplug_bus(
            &cfg.cache_dir,
            cfg.macos_version,
            norm_cores,
            cfg.ram_mib,
            hotplug_bus.tag(),
            raw_target_sector_size,
        );
        let qemu_ver = probe_qemu_version(&qemu_bin);

        let preferred_cid = peek_snapshot_vsock_cid(&snap_dir);
        let tap = setup_tap_for_env(cfg.agent_mtu, cfg.agent_port, preferred_cid)?;
        let expected = SnapshotExpectation::new(
            cfg.macos_version,
            norm_cores,
            cfg.ram_mib,
            boot_img.identity.mac.clone(),
            boot_img.signature.clone(),
            tap_mode_ref(&tap),
            cfg.agent_port,
            cfg.recovery_bus,
            qemu_ver.clone(),
            hotplug_bus.tag(),
        )
        .with_snapshot_mode(snap_mode)
        .with_target_logical_block_size(snap_sector_size);

        match validate_snapshot(&snap_dir, &expected) {
            Ok(_meta) => {
                info!(
                    dir = %snap_dir.display(),
                    net = tap_mode_ref(&tap).label(),
                    mode = snap_mode.as_str(),
                    bus = hotplug_bus.tag(),
                    sector_size = snap_sector_size,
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
                    snap_sector_size,
                    attach_initial_target,
                )
                .await
                {
                    Ok(vm) => {
                        if attach_initial_target && hotplug_bus.is_preattached_swap() {
                            if let Err(e) = vm.attach_initial_target_if_configured(cfg).await {
                                let mut vm = vm;
                                vm.shutdown(None).await;
                                return Err(e);
                            }
                        }
                        return Ok((vm, true));
                    }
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
                    sector_size = snap_sector_size,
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
        #[cfg(target_os = "linux")]
        let mut ram_stage = if snap_mode == SnapshotMode::SharedRam {
            Some(RamStageGuard::prepare(&cfg.run_dir, &snap_dir, cfg.ram_mib)?)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let save_ram_backend = ram_stage
            .as_ref()
            .map(|s| RamBackendSpec::FileShare(s.ram_path().to_path_buf()));
        #[cfg(not(target_os = "linux"))]
        let save_ram_backend: Option<RamBackendSpec> = None;

        let mut vm = Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            true,
            true,
            hotplug_bus,
            snap_sector_size,
            save_ram_backend.clone(),
            None,
        )
        .await?;
        #[cfg(not(target_os = "windows"))]
        let first_wait_timeout = Duration::from_secs(110);
        #[cfg(target_os = "windows")]
        let first_wait_timeout = Duration::from_secs(240);
        let first_wait = vm.wait_for_agent(first_wait_timeout).await;
        let pool_res = match first_wait {
            Ok(ok) => Ok(ok),
            Err(QemuError::AgentRpc(RpcError::Timeout(reason))) => {
                warn!(
                    reason = %reason,
                    "FAST_BOOT cold-boot agent wait timed out; retrying once"
                );
                vm.shutdown(None).await;
                #[cfg(target_os = "linux")]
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
                    snap_sector_size,
                    save_ram_backend.clone(),
                    None,
                )
                .await?;
                vm.wait_for_agent(first_wait_timeout).await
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
        // so `ram.bin` / `vmstate.bin` excludes clean UBC cache pages.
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
                #[cfg(target_os = "linux")]
                {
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
                        snap_sector_size,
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
                    // (~60-90 ms) so cached `ram.bin` is NEVER mutated.
                    let restore_tap = setup_tap_for_env(cfg.agent_mtu, cfg.agent_port, saved_cid)?;
                    let mut restored = Self::try_restore_snapshot(
                        cfg,
                        recovery,
                        boot_img,
                        restore_tap,
                        &snap_dir,
                        snap_mode,
                        hotplug_bus,
                        snap_sector_size,
                        attach_initial_target,
                    )
                    .await?;
                    if attach_initial_target && hotplug_bus.is_preattached_swap() {
                        if let Err(e) = restored.attach_initial_target_if_configured(cfg).await {
                            restored.shutdown(None).await;
                            return Err(e);
                        }
                    }
                    Ok((restored, false))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = qmp.cont().await;
                    Ok((vm, false))
                }
            }
            SnapshotMode::File => {
                if let Err(e) = save_vm_snapshot_file(
                    &mut vm,
                    &mut qmp,
                    cfg,
                    boot_img,
                    &snap_dir,
                    qemu_ver,
                    hotplug_bus,
                    snap_sector_size,
                )
                .await
                {
                    warn!(
                        error = %e,
                        dir = %snap_dir.display(),
                        "FAST_BOOT file snapshot save failed; continuing with live cold-booted VM"
                    );
                }

                if attach_initial_target && !hotplug_bus.is_preattached_swap() && cfg.target.is_some()
                {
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
                drop(qmp);

                if attach_initial_target && hotplug_bus.is_preattached_swap() {
                    if let Err(e) = vm.attach_initial_target_if_configured(cfg).await {
                        vm.shutdown(None).await;
                        return Err(e);
                    }
                }
                Ok((vm, false))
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
                    snap_sector_size,
                )
                .await
                {
                    vm.shutdown(None).await;
                    return Err(e);
                }

                if hotplug_bus.is_preattached_swap() && attach_initial_target && cfg.target.is_some()
                {
                    let saved_cid = net_vsock_cid(tap_mode_ref(&vm.tap));
                    let _ = qmp.quit().await;
                    drop(qmp);
                    vm.shutdown(None).await;

                    let restore_tap =
                        setup_tap_for_env(cfg.agent_mtu, cfg.agent_port, saved_cid)?;
                    let mut restored = Self::try_restore_snapshot(
                        cfg,
                        recovery,
                        boot_img,
                        restore_tap,
                        &snap_dir,
                        snap_mode,
                        hotplug_bus,
                        snap_sector_size,
                        attach_initial_target,
                    )
                    .await?;
                    if let Err(e) = restored.attach_initial_target_if_configured(cfg).await {
                        restored.shutdown(None).await;
                        return Err(e);
                    }
                    return Ok((restored, false));
                }

                if attach_initial_target && !hotplug_bus.is_preattached_swap() && cfg.target.is_some()
                {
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

    async fn attach_initial_target_if_configured(&self, cfg: &RuntimeConfig) -> Result<(), QemuError> {
        let Some(ref target_str) = cfg.target else {
            return Ok(());
        };
        let slot = self
            .attach_target_disk(Path::new(target_str), cfg.read_only)
            .await?;
        *self.initial_attached_slot.lock().await = Some(slot);
        *self.target_hotplugged.lock().await = true;
        Ok(())
    }

    /// Takes ownership of the [`AttachedDiskSlot`] automatically attached during
    /// [`QemuVm::launch_fast_boot`] (returns `None` if already taken or launched idle).
    pub async fn take_initial_attached_slot(&self) -> Option<AttachedDiskSlot> {
        self.initial_attached_slot.lock().await.take()
    }

    /// Attaches a target disk dynamically via QMP:
    /// - Uses a pre-attached `virtio-blk-pci` fast slot (`0..12` for 512B, `12..16` for 4Kn)
    ///   when `VirtioBlkSwap` is active and virtual size is `<= 64 TiB`.
    /// - For read-only disks on fast slots, opens the target strictly `read-only: true` and wraps
    ///   it in an ephemeral sparse QCOW2 v3 overlay inside `self.run_dir` (`ro-ovl-<seq>.qcow2`).
    /// - Overflows cleanly to `usb-storage` on `xhci.0` (dynamically chaining 8-port `usb-hub`
    ///   devices via dotted port paths) when fast slots are full, sector size is exotic, size
    ///   exceeds 64 TiB, or `hotplug_bus` is non-`VirtioBlkSwap`.
    pub async fn attach_target_disk(
        &self,
        target: &Path,
        read_only: bool,
    ) -> Result<AttachedDiskSlot, QemuError> {
        let _qmp_guard = self.qmp_lock.lock().await;
        let mut qmp = self.connect_qmp(Duration::from_secs(10)).await?;
        let mut slots = self.slots.lock().await;
        attach_target_disk_on_qmp(
            &mut qmp,
            &mut slots,
            &self.run_dir,
            &self.probes,
            self.hotplug_bus,
            target,
            read_only,
        )
        .await
    }

    /// Detaches a previously attached disk slot cleanly via QMP and recycles its slot/USB port to
    /// the back of the FIFO free queue.
    pub async fn detach_target_disk(&self, slot: AttachedDiskSlot) -> Result<(), QemuError> {
        let _qmp_guard = self.qmp_lock.lock().await;
        let mut qmp = self.connect_qmp(Duration::from_secs(10)).await?;
        let mut slots = self.slots.lock().await;
        detach_target_disk_on_qmp(&mut qmp, &mut slots, slot).await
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
        let _qmp_guard = self.qmp_lock.lock().await;
        let mut qmp = self.connect_qmp(Duration::from_secs(10)).await?;
        hotplug_target_on_qmp(&mut qmp, cfg, &self.probes, self.hotplug_bus).await?;
        *attached = true;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_restore_snapshot(
        cfg: &RuntimeConfig,
        recovery: &RecoveryArtifacts,
        boot_img: &BootImgArtifacts,
        tap: TapHandle,
        snap_dir: &Path,
        snap_mode: SnapshotMode,
        hotplug_bus: HotplugBus,
        target_logical_block_size: u32,
        attach_initial_target: bool,
    ) -> Result<Self, QemuError> {
        let paths = SnapshotPaths::from_dir(snap_dir);
        let token = read_snapshot_token(&paths.token)?;
        let (incoming_uri, ram_file) = match snap_mode {
            SnapshotMode::SharedRam => (
                "defer".to_string(),
                Some(RamBackendSpec::FileCow(paths.ram_bin.clone())),
            ),
            SnapshotMode::File => ("defer".to_string(), None),
            SnapshotMode::Zstd => (build_restore_incoming_uri(&paths.vmstate_zst), None),
        };
        let omit_target = true;

        let mut vm = Self::launch_internal(
            cfg,
            recovery,
            boot_img,
            omit_target,
            true,
            hotplug_bus,
            target_logical_block_size,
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
                SnapshotMode::File => {
                    let uri = build_file_migrate_uri(&paths.vmstate_bin);
                    qmp.migrate_incoming(&uri).await?;
                    wait_for_migrate_done(&mut vm, &mut qmp, Duration::from_secs(60), false)
                        .await?;
                }
                SnapshotMode::Zstd => {
                    wait_for_migrate_done(&mut vm, &mut qmp, Duration::from_secs(60), true).await?;
                }
            }

            if attach_initial_target && !hotplug_bus.is_preattached_swap() && cfg.target.is_some() {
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
        target_logical_block_size: u32,
        ram_file: Option<RamBackendSpec>,
        restore_ctx: Option<(TapHandle, &Path, [u8; 32], String)>,
    ) -> Result<Self, QemuError> {
        let probes = probe_host(cfg.ram_mib);
        if !probes.kvm_available {
            #[cfg(target_os = "windows")]
            warn!("Windows Hypervisor Platform (WHPX) is not available; QEMU will fall back to slow TCG emulation");
            #[cfg(not(target_os = "windows"))]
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
                #[cfg(target_os = "windows")]
                {
                    // On Windows, `agent.img` (`virtio-blk-pci,drive=agentimg`) is part of the
                    // migrated device tree even though `anymacfs-agent` already runs from `/tmp`
                    // in guest RAM; create a sparse 4 MiB placeholder matching its saved geometry.
                    let placeholder = share_9p_dir.join("agent.img");
                    let f = File::create(&placeholder)?;
                    f.set_len(AGENT_TAR_MIN_BYTES)?;
                }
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
                let tap = setup_tap_for_env(cfg.agent_mtu, cfg.agent_port, None)?;
                let tap_mode = tap_mode_ref(&tap).clone();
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

        let qmp_sock = {
            #[cfg(target_os = "windows")]
            {
                let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
                let qmp_port = listener.local_addr()?.port();
                drop(listener);
                PathBuf::from(format!("tcp:127.0.0.1:{qmp_port}"))
            }
            #[cfg(not(target_os = "windows"))]
            {
                let p = run_dir.join("qmp.sock");
                let _ = fs::remove_file(&p);
                p
            }
        };
        let serial_log = run_dir.join("serial.log");
        let stderr_log = run_dir.join("qemu-stderr.log");
        File::create(&serial_log)?;

        let target_spec = if omit_target {
            None
        } else if let Some(ref t) = cfg.target {
            let p = PathBuf::from(t);
            let (driver, effective_ro, _) = inspect_and_validate_target(&p, cfg.read_only)?;
            let sector_sizes = probe_block_sector_sizes(&p);
            Some(TargetDiskSpec {
                path: p,
                format: driver.to_string(),
                bus: cfg.disk_bus,
                read_only: effective_ro,
                sector_sizes,
            })
        } else {
            None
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
            target_logical_block_size,
            hotplug_bus,
            fast_boot,
            incoming_exec: incoming_exec.clone(),
            ram_file,
            qemu_datadir,
            debug: cfg.debug,
        };

        #[cfg(target_os = "windows")]
        let whpx_migration = windows_fast_boot_enabled()
            && (fast_boot || incoming_exec.is_some())
            && probe_whpx_migration_supported(&qemu_bin, launch_spec.qemu_datadir.as_deref());
        #[cfg(not(target_os = "windows"))]
        let whpx_migration = false;

        let qemu_args = build_qemu_args_with_whpx_migration(&launch_spec, &probes, whpx_migration)?;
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

        let mut qemu_cmd = Command::new(&qemu_bin);
        qemu_cmd
            .args(&qemu_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        {
            // Suppress Windows console window popup (`CREATE_NO_WINDOW`) when the GUI
            // (windows_subsystem = "windows") spawns headless `qemu-system-x86_64.exe`.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            qemu_cmd.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(enter) = guard.tap_netns_enter() {
                // SAFETY: `enter()` only issues raw setns(2) syscalls (async-signal-safe).
                unsafe {
                    qemu_cmd.pre_exec(move || enter.enter());
                }
            }
            // Release the /dev/vhost-vsock CID reservation right before QEMU claims the same CID.
            guard.release_vsock_reservation();
        }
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
            slots: Arc::new(tokio::sync::Mutex::new(SlotTable::new(hotplug_bus))),
            qmp_lock: Arc::new(tokio::sync::Mutex::new(())),
            initial_attached_slot: Arc::new(tokio::sync::Mutex::new(None)),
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
        tap_mode_ref(&self.tap).agent_addr(self.agent_port)
    }

    /// Returns `Some((cid, port))` when this VM uses `virtio-vsock` transport.
    pub fn vsock_endpoint(&self) -> Option<(u32, u32)> {
        tap_mode_ref(&self.tap).vsock_endpoint()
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
        tap_mode_ref(&self.tap)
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
            Ok(ok) => {
                info!(
                    net = self.net_mode().label(),
                    configured_mtu = self.net_mode().mtu(),
                    negotiated_mtu = ok.1.mtu,
                    "anymacfs-agent connected and ready"
                );
                Ok(ok)
            }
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
        tap_teardown(&mut self.tap);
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

#[cfg(target_os = "linux")]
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
    target_logical_block_size: u32,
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
    let saved_vsock_cid = net_vsock_cid(tap_mode_ref(&vm.tap));
    let norm_cores = normalize_cpu_cores(cfg.cpu_cores);
    let expectation = SnapshotExpectation::new(
        cfg.macos_version,
        norm_cores,
        cfg.ram_mib,
        boot_img.identity.mac.clone(),
        boot_img.signature.clone(),
        tap_mode_ref(&vm.tap),
        cfg.agent_port,
        cfg.recovery_bus,
        qemu_version,
        hotplug_bus.tag(),
    )
    .with_snapshot_mode(SnapshotMode::SharedRam)
    .with_target_logical_block_size(target_logical_block_size);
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
async fn save_vm_snapshot_file(
    vm: &mut QemuVm,
    qmp: &mut QmpClient,
    cfg: &RuntimeConfig,
    boot_img: &BootImgArtifacts,
    snap_dir: &Path,
    qemu_version: Option<String>,
    hotplug_bus: HotplugBus,
    target_logical_block_size: u32,
) -> Result<(), QemuError> {
    fs::create_dir_all(snap_dir)?;
    set_dir_nocow(snap_dir);
    let paths = SnapshotPaths::from_dir(snap_dir);

    let _ = fs::remove_file(&paths.vmstate_bin);
    let _ = fs::remove_file(&paths.meta);

    let tmp_vmstate = snap_dir.join(format!("{VMSTATE_BIN_FILENAME}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_vmstate);

    info!(
        dir = %snap_dir.display(),
        "pausing VM and saving FAST_BOOT snapshot via QEMU file: migration"
    );
    qmp.stop().await?;

    let migrate_uri = build_file_migrate_uri(&tmp_vmstate);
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
            "file snapshot stream produced an empty vmstate.bin".into(),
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
        tap_mode_ref(&vm.tap),
        cfg.agent_port,
        cfg.recovery_bus,
        qemu_version,
        hotplug_bus.tag(),
    )
    .with_snapshot_mode(SnapshotMode::File)
    .with_target_logical_block_size(target_logical_block_size)
    .to_meta();

    if let Err(e) = fs::rename(&tmp_vmstate, &paths.vmstate_bin) {
        let _ = fs::remove_file(&tmp_vmstate);
        return Err(QemuError::Io(e));
    }
    let _ = fs::remove_file(&paths.vmstate_zst);
    let _ = fs::remove_file(&paths.ram_bin);

    write_snapshot_meta_atomic(snap_dir, &meta)?;

    info!(
        dir = %snap_dir.display(),
        vmstate_mib = tmp_len / (1024 * 1024),
        "saved FAST_BOOT file snapshot successfully"
    );
    Ok(())
}

/// Whether experimental Windows WHPX paused-snapshot fast boot is explicitly enabled.
///
/// Disabled by default on Windows because `migrate-incoming` currently triggers a macOS
/// Recovery guest reset shortly after `cont`; opt in via `ANYMACFS_WIN_FAST_BOOT=1`.
pub fn windows_fast_boot_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        std::env::var("ANYMACFS_WIN_FAST_BOOT")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Probes whether a Windows QEMU binary supports patched WHPX paused-snapshot migration
/// (`-accel whpx,kernel-irqchip=on,migration=on`). Cached per binary path (~120 ms once).
#[cfg(target_os = "windows")]
fn probe_whpx_migration_supported(qemu_bin: &Path, qemu_datadir: Option<&Path>) -> bool {
    use std::collections::HashMap;
    use std::os::windows::process::CommandExt;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(qemu_bin)
    {
        return cached;
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PROBE_BIOS: &str = "__anymacfs_probe_nonexistent__.bin";
    let mut cmd = std::process::Command::new(qemu_bin);
    if let Some(dir) = qemu_datadir.filter(|d| d.is_dir()) {
        cmd.arg("-L").arg(dir);
    }
    // Instantiates `whpx-accel` with `migration=on` and exits deterministically (~110 ms) at
    // BIOS load without ever waiting on stdin/QMP.
    cmd.args([
        "-machine",
        "q35",
        "-accel",
        "whpx,kernel-irqchip=on,migration=on",
        "-bios",
        PROBE_BIOS,
        "-display",
        "none",
        "-vga",
        "none",
        "-nic",
        "none",
        "-S",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .creation_flags(CREATE_NO_WINDOW);

    let supported = match cmd.output() {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let rejected = stderr.contains("Property 'whpx-accel.migration' not found")
                || stderr.contains("Invalid accelerator")
                || stderr.contains("Unknown accelerator");
            !rejected && stderr.contains(PROBE_BIOS)
        }
        Err(_) => false,
    };
    debug!(
        bin = %qemu_bin.display(),
        supported,
        "probed Windows QEMU WHPX paused-snapshot migration support"
    );
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(qemu_bin.to_path_buf(), supported);
    supported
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
    target_logical_block_size: u32,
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
        tap_mode_ref(&vm.tap),
        cfg.agent_port,
        cfg.recovery_bus,
        qemu_version,
        hotplug_bus.tag(),
    )
    .with_snapshot_mode(SnapshotMode::Zstd)
    .with_target_logical_block_size(target_logical_block_size)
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

async fn attach_target_disk_on_qmp(
    qmp: &mut QmpClient,
    slots: &mut SlotTable,
    run_dir: &Path,
    probes: &HostProbes,
    hotplug_bus: HotplugBus,
    target: &Path,
    read_only: bool,
) -> Result<AttachedDiskSlot, QemuError> {
    let (driver, read_only, virtual_size_hint) = inspect_and_validate_target(target, read_only)?;
    let format = driver.to_string();
    let sector_sizes = probe_block_sector_sizes(target);
    let logical_sector = sector_sizes.map(|s| s.logical).unwrap_or(512);
    let is_blk = is_block_device(target);
    let (aio, cache_mode, cache_direct) =
        select_target_aio_and_cache_with_probes(target, read_only, probes);

    let seq = slots.next_seq();
    let fmt_node = format!("d_fmt_{seq}");

    let fast_slot = if hotplug_bus.is_preattached_swap()
        && matches!(logical_sector, 512 | 4096)
        && virtual_size_hint.is_none_or(|b| b > 0 && b <= FAST_BOOT_PLACEHOLDER_BYTES)
    {
        slots.alloc_fast_slot(logical_sector)
    } else {
        None
    };

    if let Some(slot_idx) = fast_slot {
        let raw_node = fast_slot_raw_node(slot_idx);
        let serial_tag = fast_slot_serial(slot_idx);
        let fmt_opts = build_blockdev_add_for_node(
            &fmt_node,
            target,
            &format,
            read_only,
            aio,
            cache_direct,
            is_blk,
        );

        if let Err(e) = qmp.blockdev_add(fmt_opts).await {
            slots.release_fast_slot(slot_idx, true);
            return Err(QemuError::Qmp(e));
        }

        // Fetch authoritative virtual size from QEMU (`query-named-block-nodes`) after
        // `blockdev-add` so sparse VMDK/VHD/VHDX and compressed DMG overlays never truncate.
        let authoritative_vsize = match qmp.query_block_node_virtual_size(&fmt_node).await {
            Ok(Some(vsize)) => Some(vsize),
            Ok(None) => virtual_size_hint,
            Err(e) => {
                let _ = qmp.blockdev_del(&fmt_node).await;
                slots.release_fast_slot(slot_idx, true);
                return Err(QemuError::Qmp(e));
            }
        };

        let fits_fast_slot =
            authoritative_vsize.is_some_and(|b| b > 0 && b <= FAST_BOOT_PLACEHOLDER_BYTES);
        if !fits_fast_slot {
            if read_only && authoritative_vsize.is_none() {
                let _ = qmp.blockdev_del(&fmt_node).await;
                slots.release_fast_slot(slot_idx, true);
                return Err(QemuError::Qmp(QmpError::Protocol(format!(
                    "无法从 QEMU 获取只读镜像 {fmt_node} ({}) 的真实虚拟大小，拒绝创建可能截断的 overlay",
                    target.display()
                ))));
            }
            warn!(
                target = %target.display(),
                format = %format,
                authoritative_vsize = ?authoritative_vsize,
                "目标镜像虚拟大小超出 fast slot 范围或无法确认，回退 USB 存储槽位"
            );
            let _ = qmp.blockdev_del(&fmt_node).await;
            slots.release_fast_slot(slot_idx, true);
        } else if read_only {
            let vsize = authoritative_vsize.expect("checked Some(>0) above");
            let ovl_node = format!("d_ovl_{seq}");
            let ovl_path = run_dir.join(format!("ro-ovl-{seq}.qcow2"));
            if let Err(e) = create_ephemeral_ro_qcow2_overlay(&ovl_path, vsize) {
                let _ = qmp.blockdev_del(&fmt_node).await;
                let _ = fs::remove_file(&ovl_path);
                slots.release_fast_slot(slot_idx, true);
                return Err(QemuError::Io(e));
            }
            let ovl_opts = build_ro_overlay_blockdev_add(&ovl_node, &ovl_path, &fmt_node);
            if let Err(e) = qmp.blockdev_add(ovl_opts).await {
                let _ = qmp.blockdev_del(&fmt_node).await;
                let _ = fs::remove_file(&ovl_path);
                slots.release_fast_slot(slot_idx, true);
                return Err(QemuError::Qmp(e));
            }
            if let Err(e) = qmp
                .blockdev_reopen(vec![build_slot_reopen_option(&raw_node, &ovl_node)])
                .await
            {
                let _ = qmp.blockdev_del(&ovl_node).await;
                let _ = qmp.blockdev_del(&fmt_node).await;
                let _ = fs::remove_file(&ovl_path);
                slots.release_fast_slot(slot_idx, true);
                return Err(QemuError::Qmp(e));
            }
            info!(
                target = %target.display(),
                slot_idx,
                serial = %serial_tag,
                format = %format,
                virtual_size_bytes = vsize,
                read_only = true,
                aio = aio.as_str(),
                cache = cache_mode,
                overlay = %ovl_path.display(),
                "attached RO target disk to virtio-blk-pci fast slot via ephemeral QCOW2 overlay"
            );
            return Ok(AttachedDiskSlot {
                slot_index: Some(slot_idx),
                serial_tag,
                bus: DiskBus::VirtioBlk,
                fast_disk_bus: true,
                fmt_node,
                overlay_node: Some(ovl_node),
                ro_overlay_path: Some(ovl_path),
                usb_dev_id: None,
                usb_port: None,
            });
        } else {
            if let Err(e) = qmp
                .blockdev_reopen(vec![build_slot_reopen_option(&raw_node, &fmt_node)])
                .await
            {
                let _ = qmp.blockdev_del(&fmt_node).await;
                slots.release_fast_slot(slot_idx, true);
                return Err(QemuError::Qmp(e));
            }

            info!(
                target = %target.display(),
                slot_idx,
                serial = %serial_tag,
                format = %format,
                virtual_size_bytes = ?authoritative_vsize,
                read_only = false,
                aio = aio.as_str(),
                cache = cache_mode,
                "attached RW target disk to virtio-blk-pci fast slot via blockdev-reopen"
            );
            return Ok(AttachedDiskSlot {
                slot_index: Some(slot_idx),
                serial_tag,
                bus: DiskBus::VirtioBlk,
                fast_disk_bus: true,
                fmt_node,
                overlay_node: None,
                ro_overlay_path: None,
                usb_dev_id: None,
                usb_port: None,
            });
        }
    }

    // Overflow / exotic sector size / >64 TiB / non-VirtioBlkSwap -> USB storage on xhci.0.
    let usb_port = match slots.usb_tree.plan_allocate()? {
        UsbAllocPlan::Existing(slot) => slot,
        UsbAllocPlan::CreateHub(plan) => {
            let hub_opts = serde_json::json!({
                "driver": "usb-hub",
                "id": plan.hub_id,
                "bus": plan.bus,
                "port": plan.hub_port
            });
            qmp.device_add(hub_opts).await?;
            info!(
                hub_id = %plan.hub_id,
                bus = %plan.bus,
                port = %plan.hub_port,
                depth = plan.depth,
                "added dynamic 8-port usb-hub for overflow disk capacity"
            );
            slots.usb_tree.commit_hub(&plan)
        }
    };

    let fmt_opts = build_blockdev_add_for_node(
        &fmt_node,
        target,
        &format,
        read_only,
        aio,
        cache_direct,
        is_blk,
    );
    if let Err(e) = qmp.blockdev_add(fmt_opts).await {
        slots.usb_tree.release_port(usb_port, true);
        return Err(QemuError::Qmp(e));
    }

    let usb_dev_id = format!("usb_d{seq}");
    let serial_tag = format!("ANYMACFS-U{seq}");
    let mut dev_opts = serde_json::json!({
        "driver": "usb-storage",
        "id": usb_dev_id,
        "bus": usb_port.bus,
        "port": usb_port.port,
        "drive": fmt_node,
        "serial": serial_tag,
        "removable": true
    });
    if let (Some(sz), Some(map)) = (sector_sizes.as_ref(), dev_opts.as_object_mut()) {
        map.insert("logical_block_size".into(), serde_json::json!(sz.logical));
        map.insert("physical_block_size".into(), serde_json::json!(sz.physical));
    }
    if let Err(e) = qmp.device_add(dev_opts).await {
        let _ = qmp.blockdev_del(&fmt_node).await;
        slots.usb_tree.release_port(usb_port, true);
        return Err(QemuError::Qmp(e));
    }

    info!(
        target = %target.display(),
        usb_dev_id = %usb_dev_id,
        bus = %usb_port.bus,
        port = %usb_port.port,
        serial = %serial_tag,
        format = %format,
        read_only,
        aio = aio.as_str(),
        cache = cache_mode,
        "attached target disk via USB storage overflow"
    );
    Ok(AttachedDiskSlot {
        slot_index: None,
        serial_tag,
        bus: DiskBus::Usb,
        fast_disk_bus: false,
        fmt_node,
        overlay_node: None,
        ro_overlay_path: None,
        usb_dev_id: Some(usb_dev_id),
        usb_port: Some(usb_port),
    })
}

async fn detach_target_disk_on_qmp(
    qmp: &mut QmpClient,
    slots: &mut SlotTable,
    slot: AttachedDiskSlot,
) -> Result<(), QemuError> {
    if let Some(slot_idx) = slot.slot_index {
        let raw_node = fast_slot_raw_node(slot_idx);
        let null_node = fast_slot_null_node(slot_idx);
        qmp.blockdev_reopen(vec![build_slot_reopen_option(&raw_node, &null_node)])
            .await?;

        let mut first_err: Option<QmpError> = None;
        if let Some(ref ovl_node) = slot.overlay_node {
            if let Err(e) = qmp.blockdev_del(ovl_node).await {
                warn!(node = %ovl_node, error = %e, "blockdev-del failed for RO overlay node");
                first_err = Some(e);
            }
        }
        if let Err(e) = qmp.blockdev_del(&slot.fmt_node).await {
            warn!(node = %slot.fmt_node, error = %e, "blockdev-del failed for target format node");
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
        if let Some(ref ovl_path) = slot.ro_overlay_path {
            let _ = fs::remove_file(ovl_path);
        }
        slots.release_fast_slot(slot_idx, false);
        if let Some(err) = first_err {
            return Err(QemuError::Qmp(err));
        }
        info!(
            slot_idx,
            serial = %slot.serial_tag,
            "detached virtio-blk-pci fast slot back to null-co"
        );
        return Ok(());
    }

    if let Some(ref dev_id) = slot.usb_dev_id {
        qmp.device_del(dev_id).await?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut blockdev_err: Option<QmpError> = None;
    loop {
        match qmp.blockdev_del(&slot.fmt_node).await {
            Ok(()) => break,
            Err(e) => {
                if std::time::Instant::now() >= deadline {
                    blockdev_err = Some(e);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    if let Some(err) = blockdev_err {
        warn!(
            serial = %slot.serial_tag,
            usb_dev_id = ?slot.usb_dev_id,
            usb_port = ?slot.usb_port,
            node = %slot.fmt_node,
            error = %err,
            "blockdev-del timed out for USB overflow disk; keeping USB port reserved to prevent QEMU port collision"
        );
        return Err(QemuError::Qmp(err));
    }
    if let Some(usb_port) = slot.usb_port {
        slots.usb_tree.release_port(usb_port, false);
    }
    info!(
        serial = %slot.serial_tag,
        usb_dev_id = ?slot.usb_dev_id,
        "detached USB overflow disk and recycled port"
    );
    Ok(())
}

#[allow(dead_code)]
#[inline]
fn should_attach_hotplug_bus(attach_initial_target: bool, has_target: bool) -> bool {
    !attach_initial_target || !has_target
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
    let (driver, read_only, _) = inspect_and_validate_target(&target_path, cfg.read_only)?;
    let format = driver.to_string();
    let sector_sizes = probe_block_sector_sizes(&target_path);
    let (aio, cache_mode, cache_direct) =
        select_target_aio_and_cache_with_probes(&target_path, read_only, probes);
    let is_blk = is_block_device(&target_path);

    let blockdev_opts =
        build_hotplug_blockdev_add(&target_path, &format, read_only, aio, cache_direct, is_blk);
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
        read_only,
        aio = aio.as_str(),
        cache = cache_mode,
        is_block_device = is_blk,
        bus = bus.tag(),
        "hotplugged target disk via QMP"
    );
    Ok(())
}

/// Resolves the snapshot logical sector size (`4096` for native 4Kn block devices, `512` for
/// image files, 512n, and 512e drives).
pub fn target_logical_block_size_for_sector_sizes(sector_sizes: Option<SectorSizes>) -> u32 {
    match sector_sizes {
        Some(SectorSizes { logical: 4096, .. }) => 4096,
        _ => 512,
    }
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
        Ok(Err(RpcError::RemoteErrno { errno, .. })) if errno == 38 => {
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

/// Resolves the effective FAST_BOOT hotplug bus.
/// Multi-slot `VirtioBlkSwap` includes `nec-usb-xhci` (`p2=15,p3=15`) so exotic sector sizes and
/// `>64 TiB` targets automatically overflow to `usb-storage` inside [`QemuVm::attach_target_disk`].
fn effective_hotplug_bus(_cfg: &RuntimeConfig) -> HotplugBus {
    HotplugBus::selected()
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
#[cfg(target_os = "linux")]
struct RamStageGuard {
    ram_path: PathBuf,
    unlink_file_on_drop: bool,
    mounted_tmpfs_dir: Option<PathBuf>,
    in_snap_dir: bool,
    kind_label: &'static str,
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[cfg(not(target_os = "linux"))]
struct RamStageGuard {
    ram_path: PathBuf,
    unlink_file_on_drop: bool,
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
impl RamStageGuard {
    fn prepare(_run_dir: &Path, snap_dir: &Path, _ram_mib: u64) -> Result<Self, QemuError> {
        fs::create_dir_all(snap_dir)?;
        let fallback_path = snap_dir.join(format!("{RAM_FILENAME}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&fallback_path);
        Ok(Self {
            ram_path: fallback_path,
            unlink_file_on_drop: true,
        })
    }

    fn ram_path(&self) -> &Path {
        &self.ram_path
    }

    fn is_in_snap_dir(&self) -> bool {
        true
    }

    fn kind_label(&self) -> &'static str {
        "noop-fallback"
    }

    fn reset_file(&self) -> Result<(), QemuError> {
        let _ = fs::remove_file(&self.ram_path);
        Ok(())
    }

    fn disarm_file(&mut self) {
        self.unlink_file_on_drop = false;
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for RamStageGuard {
    fn drop(&mut self) {
        if self.unlink_file_on_drop {
            let _ = fs::remove_file(&self.ram_path);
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

    #[cfg(target_os = "linux")]
    fn tap_netns_enter(&self) -> Option<crate::net::netns::NetnsEnter> {
        self.tap.as_ref().and_then(|t| t.netns_enter())
    }

    #[cfg(target_os = "linux")]
    fn release_vsock_reservation(&mut self) {
        if let Some(ref mut tap) = self.tap {
            tap.release_vsock_reservation();
        }
    }

    fn tap_mode(&self) -> Option<&NetMode> {
        self.tap.as_ref().map(tap_mode_ref)
    }

    fn disarm(mut self) -> Option<TapHandle> {
        self.run_dir = None;
        self.tap.take()
    }
}

impl Drop for LaunchCleanupGuard {
    fn drop(&mut self) {
        if let Some(mut tap) = self.tap.take() {
            tap_teardown(&mut tap);
        }
        if let Some(ref dir) = self.run_dir {
            let _ = fs::remove_dir_all(dir.join("9p"));
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[allow(dead_code)]
const USTAR_BLOCK_SIZE: usize = 512;
#[allow(dead_code)]
const AGENT_TAR_MIN_BYTES: u64 = 4 * 1024 * 1024;

#[allow(dead_code)]
fn build_ustar_header(name: &str, mode: u32, size: u64, mtime: u64) -> std::io::Result<[u8; USTAR_BLOCK_SIZE]> {
    let name_bytes = name.as_bytes();
    if name_bytes.len() >= 100 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("USTAR entry name too long ({} bytes): {name}", name_bytes.len()),
        ));
    }

    let mut hdr = [0u8; USTAR_BLOCK_SIZE];
    hdr[..name_bytes.len()].copy_from_slice(name_bytes);

    let mode_field = format!("{mode:07o}\0");
    hdr[100..108].copy_from_slice(mode_field.as_bytes());
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");

    let size_field = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(size_field.as_bytes());

    let mtime_field = format!("{mtime:011o}\0");
    hdr[136..148].copy_from_slice(mtime_field.as_bytes());

    // Checksum field must be 8 ASCII spaces while computing header sum.
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    hdr[265..270].copy_from_slice(b"root\0");
    hdr[297..303].copy_from_slice(b"wheel\0");
    hdr[329..337].copy_from_slice(b"0000000\0");
    hdr[337..345].copy_from_slice(b"0000000\0");

    let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let chksum_field = format!("{chksum:06o}\0 ");
    hdr[148..156].copy_from_slice(chksum_field.as_bytes());

    Ok(hdr)
}

/// Pure-Rust POSIX USTAR tar builder for the read-only raw `agent.img` block device attached on
/// Windows WHPX (where QEMU lacks `virtio-9p`).
///
/// Writes entries in strict order:
/// 1. `anymacfs/launch.sh` (`0o755`)
/// 2. `anymacfs/env.sh` (`0o644`)
/// 3. `anymacfs/anymacfs-agent` (`0o755`)
///
/// Appends a 1024-byte zero EOF trailer and pads with zeros to at least 4 MiB (512-byte aligned).
#[allow(dead_code)]
pub fn build_agent_tar_image(
    out_path: &Path,
    launch_sh: &Path,
    env_sh: &Path,
    agent_bin: &Path,
) -> std::io::Result<()> {
    let mtime = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let entries = [
        ("anymacfs/launch.sh", 0o755u32, launch_sh),
        ("anymacfs/env.sh", 0o644u32, env_sh),
        ("anymacfs/anymacfs-agent", 0o755u32, agent_bin),
    ];

    let _ = fs::remove_file(out_path);
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create(true).truncate(true);
    #[cfg(target_os = "linux")]
    open_opts.mode(0o600);
    let mut out = open_opts.open(out_path)?;

    let mut total_written: u64 = 0;
    let zero_block = [0u8; USTAR_BLOCK_SIZE];

    for (tar_name, mode, src_path) in entries {
        let data = fs::read(src_path)?;
        let hdr = build_ustar_header(tar_name, mode, data.len() as u64, mtime)?;
        out.write_all(&hdr)?;
        total_written = total_written.saturating_add(USTAR_BLOCK_SIZE as u64);

        if !data.is_empty() {
            out.write_all(&data)?;
            total_written = total_written.saturating_add(data.len() as u64);
            let rem = data.len() % USTAR_BLOCK_SIZE;
            if rem != 0 {
                let pad = USTAR_BLOCK_SIZE - rem;
                out.write_all(&zero_block[..pad])?;
                total_written = total_written.saturating_add(pad as u64);
            }
        }
    }

    // Standard 1024-byte (two 512-byte blocks) EOF zero trailer.
    out.write_all(&zero_block)?;
    out.write_all(&zero_block)?;
    total_written = total_written.saturating_add((USTAR_BLOCK_SIZE * 2) as u64);

    // Ensure total size is 512-byte aligned and at least 4 MiB.
    let aligned_total = total_written.next_multiple_of(USTAR_BLOCK_SIZE as u64);
    let final_len = aligned_total.max(AGENT_TAR_MIN_BYTES);
    if final_len > total_written {
        out.set_len(final_len)?;
    }
    out.sync_all()?;
    Ok(())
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
    #[cfg(target_os = "linux")]
    fs::set_permissions(&launch_dst, fs::Permissions::from_mode(0o755))?;

    let agent_dst = share_9p_dir.join("anymacfs-agent");
    fs::copy(agent_src, &agent_dst)?;
    #[cfg(target_os = "linux")]
    fs::set_permissions(&agent_dst, fs::Permissions::from_mode(0o755))?;

    let token_hex = Zeroizing::new(hex::encode(token));
    let transport = if net_mode.is_vsock() { "vsock" } else { "tcp" };
    let vsock_line = if net_mode.is_vsock() {
        format!("ANYMACFS_LISTEN_VSOCK=\"{agent_port}\"\n")
    } else {
        String::new()
    };
    let (env_netmask, env_mtu, env_stage_to_ram) = if cfg!(target_os = "windows") {
        (net_mode.netmask(), net_mode.mtu().max(1500), false)
    } else {
        (net_mode.netmask(), net_mode.mtu(), stage_to_ram)
    };
    let env_content = Zeroizing::new(format!(
        "TRANSPORT=\"{transport}\"\n\
         {vsock_line}\
         AGENT_IP=\"{}\"\n\
         AGENT_NETMASK=\"{env_netmask}\"\n\
         AGENT_PORT=\"{agent_port}\"\n\
         AGENT_TOKEN=\"{}\"\n\
         MTU=\"{env_mtu}\"\n\
         DEBUG=\"{}\"\n\
         STAGE_TO_RAM=\"{}\"\n",
        net_mode.guest_ip(),
        &*token_hex,
        if debug_flag { "1" } else { "0" },
        if env_stage_to_ram { "1" } else { "0" },
    ));

    let env_dst = share_9p_dir.join("env.sh");
    let _ = fs::remove_file(&env_dst);
    let mut env_opts = OpenOptions::new();
    env_opts.write(true).create(true).truncate(true);
    #[cfg(target_os = "linux")]
    env_opts.mode(0o600);
    let mut env_file = env_opts.open(&env_dst)?;
    env_file.write_all(env_content.as_bytes())?;
    env_file.sync_all()?;
    drop(env_file);
    #[cfg(target_os = "linux")]
    fs::set_permissions(&env_dst, fs::Permissions::from_mode(0o600))?;

    #[cfg(target_os = "windows")]
    {
        let agent_img = share_9p_dir.join("agent.img");
        build_agent_tar_image(&agent_img, &launch_dst, &env_dst, &agent_dst)?;
    }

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
/// Silently returns `Ok(0)` when unprivileged (`EPERM`), unsupported (`ENOSYS`), when QEMU
/// is not using a `ram.bin` `memory-backend-file`, or on non-Linux hosts.
pub fn advise_qemu_ram_vma(pid: u32, pageout: bool) -> Result<usize, std::io::Error> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, pageout);
        return Ok(0);
    }

    #[cfg(target_os = "linux")]
    {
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

        let pidfd =
            unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0 as libc::c_uint) };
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
                        Some(libc::EPERM)
                            | Some(libc::ENOSYS)
                            | Some(libc::ESRCH)
                            | Some(libc::EINVAL)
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
        let net = setup_tap_for_env(9000, 19999, None).unwrap();
        let slirp_mode = NetMode::Slirp {
            host_ip: "127.0.0.1".into(),
            host_port: 19999,
            guest_ip: "10.99.0.2".into(),
            guest_port: 19999,
            netmask: "255.255.255.0".into(),
            mtu: 1500,
        };
        drop(net);
        stage_9p_dir(
            &share,
            &launch_src,
            &agent_src,
            &token,
            &slirp_mode,
            19999,
            true,
            false,
        )
        .unwrap();

        let env_txt = fs::read_to_string(share.join("env.sh")).unwrap();
        assert!(env_txt.contains("TRANSPORT=\"tcp\""));
        assert!(env_txt.contains("AGENT_IP=\"10.99.0.2\""));
        assert!(env_txt.contains("AGENT_NETMASK=\"255.255.255.0\""));
        assert!(env_txt.contains("AGENT_PORT=\"19999\""));
        assert!(env_txt.contains(&format!("AGENT_TOKEN=\"{}\"", "ab".repeat(32))));
        assert!(env_txt.contains("MTU=\"1500\""));
        assert!(env_txt.contains("DEBUG=\"1\""));

        #[cfg(target_os = "linux")]
        {
            let mode = fs::metadata(share.join("env.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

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
        #[cfg(target_os = "linux")]
        assert!(vsock_env.contains("STAGE_TO_RAM=\"1\""));
        #[cfg(target_os = "windows")]
        assert!(vsock_env.contains("STAGE_TO_RAM=\"0\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_tar_image_has_valid_ustar_headers_checksums_and_order() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-agent-tar")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let launch_src = dir.join("launch.sh");
        let env_src = dir.join("env.sh");
        let agent_src = dir.join("anymacfs-agent");
        let tar_out = dir.join("agent.img");

        let launch_bytes = b"#!/bin/bash\necho hello-whpx\n".to_vec();
        let env_bytes = b"TRANSPORT=\"tcp\"\nAGENT_NETMASK=\"255.255.255.0\"\nMTU=\"1500\"\nSTAGE_TO_RAM=\"0\"\n".to_vec();
        let agent_bytes = vec![0xCFu8; 4097]; // non-512-aligned Mach-O payload

        fs::write(&launch_src, &launch_bytes).unwrap();
        fs::write(&env_src, &env_bytes).unwrap();
        fs::write(&agent_src, &agent_bytes).unwrap();

        build_agent_tar_image(&tar_out, &launch_src, &env_src, &agent_src).unwrap();

        let raw = fs::read(&tar_out).unwrap();
        assert_eq!(raw.len(), AGENT_TAR_MIN_BYTES as usize);
        assert_eq!(&raw[..18], b"anymacfs/launch.sh");
        assert_eq!(raw[18], 0);

        let expected = [
            ("anymacfs/launch.sh", "0000755\0", launch_bytes.as_slice()),
            ("anymacfs/env.sh", "0000644\0", env_bytes.as_slice()),
            ("anymacfs/anymacfs-agent", "0000755\0", agent_bytes.as_slice()),
        ];

        let mut off = 0usize;
        for (name, mode_str, payload) in expected {
            let hdr = &raw[off..off + USTAR_BLOCK_SIZE];
            assert_eq!(&hdr[..name.len()], name.as_bytes());
            assert_eq!(hdr[name.len()], 0);
            assert_eq!(&hdr[100..108], mode_str.as_bytes());
            assert_eq!(hdr[156], b'0');
            assert_eq!(&hdr[257..263], b"ustar\0");
            assert_eq!(&hdr[263..265], b"00");

            // Verify USTAR header checksum independently.
            let stored_chk_str = std::str::from_utf8(&hdr[148..154]).unwrap();
            assert_eq!(hdr[154], 0);
            assert_eq!(hdr[155], b' ');
            let stored_chk = u32::from_str_radix(stored_chk_str, 8).unwrap();
            let mut computed: u32 = 0;
            for (idx, &b) in hdr.iter().enumerate() {
                computed += if (148..156).contains(&idx) {
                    b' ' as u32
                } else {
                    b as u32
                };
            }
            assert_eq!(stored_chk, computed, "USTAR checksum mismatch for {name}");

            let stored_size_str = std::str::from_utf8(&hdr[124..135]).unwrap();
            assert_eq!(hdr[135], 0);
            let stored_size = usize::from_str_radix(stored_size_str, 8).unwrap();
            assert_eq!(stored_size, payload.len());

            off += USTAR_BLOCK_SIZE;
            assert_eq!(&raw[off..off + payload.len()], payload);
            let padded = payload.len().next_multiple_of(USTAR_BLOCK_SIZE);
            assert!(raw[off + payload.len()..off + padded].iter().all(|&b| b == 0));
            off += padded;
        }

        // Remaining bytes (1024-byte EOF trailer + zero padding to 4 MiB) must all be zero.
        assert!(raw.len() - off >= 1024);
        assert!(raw[off..].iter().all(|&b| b == 0));

        // Payload larger than 4 MiB must never be truncated and remains 512-byte aligned.
        let big_agent = vec![0x5Au8; 4 * 1024 * 1024 + 123];
        fs::write(&agent_src, &big_agent).unwrap();
        build_agent_tar_image(&tar_out, &launch_src, &env_src, &agent_src).unwrap();
        let big_len = fs::metadata(&tar_out).unwrap().len();
        assert!(big_len > AGENT_TAR_MIN_BYTES);
        assert_eq!(big_len % USTAR_BLOCK_SIZE as u64, 0);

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

        let make_tap = || {
            #[cfg(target_os = "linux")]
            {
                TapHandle::slirp_fallback(19999, 1500)
            }
            #[cfg(not(target_os = "linux"))]
            {
                TapHandle::setup_slirp(19999).unwrap()
            }
        };

        {
            let mut guard = LaunchCleanupGuard::new(run_err.clone());
            guard.set_tap(make_tap());
            // Drop without disarm -> simulates early error return
        }
        assert!(!run_err.exists());

        let run_ok = base.join("ok-run");
        fs::create_dir_all(run_ok.join("9p")).unwrap();
        fs::write(run_ok.join("9p/env.sh"), b"AGENT_TOKEN=secret").unwrap();
        let tap = {
            let mut guard = LaunchCleanupGuard::new(run_ok.clone());
            guard.set_tap(make_tap());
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

    #[cfg(target_os = "linux")]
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
    fn target_logical_block_size_selects_dedicated_4kn_template() {
        // Image files (None), 512n, and 512e drives use the standard 512B snapshot template.
        assert_eq!(target_logical_block_size_for_sector_sizes(None), 512);
        assert_eq!(
            target_logical_block_size_for_sector_sizes(Some(SectorSizes {
                logical: 512,
                physical: 512,
            })),
            512
        );
        assert_eq!(
            target_logical_block_size_for_sector_sizes(Some(SectorSizes {
                logical: 512,
                physical: 4096,
            })),
            512
        );
        // Native 4Kn (4096/4096) drives select the dedicated 4096B (-4kn) snapshot template.
        assert_eq!(
            target_logical_block_size_for_sector_sizes(Some(SectorSizes {
                logical: 4096,
                physical: 4096,
            })),
            4096
        );
    }

    #[test]
    fn slot_table_fifo_allocation_and_exhaustion_for_512_and_4kn() {
        let mut table = SlotTable::new(HotplugBus::VirtioBlkSwap);

        let mut allocated_512 = Vec::new();
        for expected in 0..FAST_SLOT_512_COUNT {
            assert_eq!(table.alloc_fast_slot(512), Some(expected));
            allocated_512.push(expected);
        }
        assert_eq!(table.alloc_fast_slot(512), None);

        // Freed slot rests at the back of the FIFO queue.
        let freed_a = 1usize.min(FAST_SLOT_512_COUNT - 1);
        let freed_b = FAST_SLOT_512_COUNT - 1;
        table.release_fast_slot(freed_a, false);
        table.release_fast_slot(freed_b, false);
        assert_eq!(table.alloc_fast_slot(512), Some(freed_a));
        assert_eq!(table.alloc_fast_slot(512), Some(freed_b));
        assert_eq!(table.alloc_fast_slot(512), None);

        for expected in FAST_SLOT_512_COUNT..FAST_SLOT_TOTAL_COUNT {
            assert_eq!(table.alloc_fast_slot(4096), Some(expected));
        }
        assert_eq!(table.alloc_fast_slot(4096), None);
        assert_eq!(table.alloc_fast_slot(2048), None);

        // Rollback pushes back to the front for immediate retry.
        let first_4kn = FAST_SLOT_512_COUNT;
        let last_4kn = FAST_SLOT_TOTAL_COUNT - 1;
        table.release_fast_slot(first_4kn, true);
        table.release_fast_slot(last_4kn, false);
        assert_eq!(table.alloc_fast_slot(4096), Some(first_4kn));
        assert_eq!(table.alloc_fast_slot(4096), Some(last_4kn));
        assert_eq!(allocated_512.len(), FAST_SLOT_512_COUNT);
    }

    #[test]
    fn usb_port_tree_allocates_direct_ports_then_chains_dotted_usb_hubs() {
        let mut tree = UsbPortTree::new(15);

        // First 14 USB disks land directly on xhci.0 ports 1..=14.
        let mut direct_slots = Vec::new();
        for p in 1..=14 {
            match tree.plan_allocate().unwrap() {
                UsbAllocPlan::Existing(slot) => {
                    assert_eq!(slot.bus, "xhci.0");
                    assert_eq!(slot.port, p.to_string());
                    direct_slots.push(slot);
                }
                other => panic!("expected direct port {p}, got {other:?}"),
            }
        }

        // Next 28 USB disks create 4 chained usb-hub tiers on port 15 (7 leaf ports per hub).
        let expected_hub_ports = ["15", "15.8", "15.8.8", "15.8.8.8"];
        for (tier, hub_port) in expected_hub_ports.iter().enumerate() {
            let plan = match tree.plan_allocate().unwrap() {
                UsbAllocPlan::CreateHub(p) => p,
                other => panic!("expected hub creation for tier {tier}, got {other:?}"),
            };
            assert_eq!(plan.hub_id, format!("uhub_{}", tier + 1));
            assert_eq!(plan.bus, "xhci.0");
            assert_eq!(plan.hub_port, *hub_port);
            assert_eq!(plan.depth, tier + 1);
            let first = tree.commit_hub(&plan);
            assert_eq!(first.port, format!("{hub_port}.1"));
            for leaf in 2..=7 {
                match tree.plan_allocate().unwrap() {
                    UsbAllocPlan::Existing(s) => assert_eq!(s.port, format!("{hub_port}.{leaf}")),
                    other => panic!("expected leaf {hub_port}.{leaf}, got {other:?}"),
                }
            }
        }

        // Tier 5 overflow succeeds when direct ports 11..=14 are occupied.
        let tier5 = match tree.plan_allocate().unwrap() {
            UsbAllocPlan::CreateHub(p) => p,
            other => panic!("expected tier 5 hub overflow, got {other:?}"),
        };
        assert_eq!(tier5.hub_port, "15.8.8.8.8");
        assert_eq!(tier5.depth, 5);
        let t5_first = tree.commit_hub(&tier5);
        assert_eq!(t5_first.port, "15.8.8.8.8.1");

        // Releasing direct port 3 returns it to the queue and avoids creating a hub.
        tree.release_port(direct_slots.remove(2), false);
        assert_eq!(
            tree.plan_allocate().unwrap(),
            UsbAllocPlan::Existing(UsbPortSlot {
                bus: "xhci.0".into(),
                port: "3".into(),
            })
        );

        // Releasing a hub leaf port returns it to hub_free FIFO.
        tree.release_port(t5_first, false);
        for leaf in 2..=7 {
            let _ = tree.plan_allocate().unwrap();
            let _ = leaf;
        }
        assert_eq!(
            tree.plan_allocate().unwrap(),
            UsbAllocPlan::Existing(UsbPortSlot {
                bus: "xhci.0".into(),
                port: "15.8.8.8.8.1".into(),
            })
        );

        // 4-port xhci fallback puts direct disks on 1..=3 and hub chain on port 4.
        let mut small = UsbPortTree::new(4);
        for p in 1..=3 {
            assert_eq!(
                small.plan_allocate().unwrap(),
                UsbAllocPlan::Existing(UsbPortSlot {
                    bus: "xhci.0".into(),
                    port: p.to_string(),
                })
            );
        }
        match small.plan_allocate().unwrap() {
            UsbAllocPlan::CreateHub(p) => assert_eq!(p.hub_port, "4"),
            other => panic!("expected hub on port 4, got {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn attach_target_disk_uses_qmp_virtual_size_for_ro_overlay_and_rejects_unsupported() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qemu-attach-fmt")
            .join(format!("{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Unsupported format (VDI) rejected before QMP calls.
        let vdi = dir.join("disk.vdi");
        let mut vdi_buf = vec![0u8; 128];
        vdi_buf[0x40..0x44].copy_from_slice(&0xbeda_107fu32.to_le_bytes());
        fs::write(&vdi, &vdi_buf).unwrap();
        let err = inspect_and_validate_target(&vdi, false).unwrap_err();
        assert!(matches!(err, QemuError::UnsupportedDiskFormat(_)));

        // 2. streamOptimized VMDK (small file, large backing virtual size) forces RO and builds
        //    ro-ovl with QMP `query-named-block-nodes` virtual-size (NOT meta.len()).
        let vmdk = dir.join("so.vmdk");
        let mut vmdk_buf = vec![0u8; 64];
        vmdk_buf[0..4].copy_from_slice(b"KDMV");
        vmdk_buf[4..8].copy_from_slice(&3u32.to_le_bytes());
        vmdk_buf[12..20].copy_from_slice(&32768u64.to_le_bytes()); // 16 MiB hint
        fs::write(&vmdk, &vmdk_buf).unwrap();

        let dir_fd = fs::File::open(&dir).unwrap();
        let sock = PathBuf::from(format!(
            "/proc/self/fd/{}/qmp.sock",
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd)
        ));
        let listener = UnixListener::bind(&sock).unwrap();
        let expected_qmp_vsize = 16_781_312u64; // cylinder-rounded size distinct from file len (64) & hint (16 MiB)
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n")
                .await
                .unwrap();
            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            // qmp_capabilities
            reader.read_line(&mut line).await.unwrap();
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
            // blockdev-add d_fmt_1 (must have read-only: true)
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "blockdev-add");
            assert_eq!(v["arguments"]["driver"], "vmdk");
            assert_eq!(v["arguments"]["read-only"], true);
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
            // query-named-block-nodes
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "query-named-block-nodes");
            let reply = format!(
                "{{\"return\":[{{\"node-name\":\"d_fmt_1\",\"image\":{{\"virtual-size\":{expected_qmp_vsize}}}}}]}}\n"
            );
            wr.write_all(reply.as_bytes()).await.unwrap();
            // blockdev-add d_ovl_1
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "blockdev-add");
            assert_eq!(v["arguments"]["node-name"], "d_ovl_1");
            assert_eq!(v["arguments"]["backing"], "d_fmt_1");
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
            // blockdev-reopen
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "blockdev-reopen");
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
        });

        let mut qmp = QmpClient::connect(&sock, Duration::from_secs(2))
            .await
            .unwrap();
        let mut slots = SlotTable::new(HotplugBus::VirtioBlkSwap);
        let probes = HostProbes {
            kvm_available: false,
            ignore_msrs: None,
            clocksource: None,
            io_uring_allowed: false,
            linux_aio_allowed: false,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: args::HostCpuInfo {
                vendor: args::CpuVendor::Intel,
                flags: HashSet::new(),
            },
        };
        let attached = attach_target_disk_on_qmp(
            &mut qmp,
            &mut slots,
            &dir,
            &probes,
            HotplugBus::VirtioBlkSwap,
            &vmdk,
            false,
        )
        .await
        .unwrap();
        let ovl_path = attached.ro_overlay_path.expect("expected ro overlay");
        let ovl_bytes = fs::read(&ovl_path).unwrap();
        let ovl_vsize = u64::from_be_bytes(ovl_bytes[24..32].try_into().unwrap());
        assert_eq!(
            ovl_vsize,
            expected_qmp_vsize.next_multiple_of(4096)
        );
        server.await.unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn detach_target_disk_on_qmp_keeps_usb_port_reserved_when_blockdev_del_times_out() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(
                b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n",
            )
            .await
            .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            let mut saw_device_del = false;
            let mut blockdev_del_attempts = 0usize;

            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                match v["execute"].as_str() {
                    Some("qmp_capabilities") => {
                        wr.write_all(b"{\"return\":{}}\n").await.unwrap();
                    }
                    Some("device_del") => {
                        assert_eq!(v["arguments"]["id"], "usb_d_1");
                        saw_device_del = true;
                        wr.write_all(b"{\"return\":{}}\n").await.unwrap();
                    }
                    Some("blockdev-del") => {
                        assert_eq!(v["arguments"]["node-name"], "d_fmt_1");
                        blockdev_del_attempts += 1;
                        wr.write_all(
                            b"{\"error\":{\"class\":\"GenericError\",\"desc\":\"Node 'd_fmt_1' is in use\"}}\n",
                        )
                        .await
                        .unwrap();
                    }
                    other => panic!("unexpected QMP command: {other:?}"),
                }
            }
            assert!(saw_device_del, "expected device_del to be sent");
            assert!(
                blockdev_del_attempts >= 2,
                "expected blockdev-del retries before timeout, got {blockdev_del_attempts}"
            );
        });

        let mut qmp = QmpClient::connect_tcp(addr, Duration::from_secs(2))
            .await
            .unwrap();
        let mut slots = SlotTable::new(HotplugBus::VirtioBlkSwap);
        let allocated_port = match slots.usb_tree.plan_allocate().unwrap() {
            UsbAllocPlan::Existing(p) => p,
            other => panic!("expected direct USB port 1, got {other:?}"),
        };
        assert_eq!(allocated_port.bus, "xhci.0");
        assert_eq!(allocated_port.port, "1");

        // Drain the remaining 13 direct ports (2..=14) so port 1 would only be returned if wrongly released.
        for expected in 2..=14 {
            match slots.usb_tree.plan_allocate().unwrap() {
                UsbAllocPlan::Existing(p) => assert_eq!(p.port, expected.to_string()),
                other => panic!("expected direct port {expected}, got {other:?}"),
            }
        }

        let slot = AttachedDiskSlot {
            slot_index: None,
            serial_tag: "ANYMACFS-U01".into(),
            bus: DiskBus::Usb,
            fast_disk_bus: false,
            fmt_node: "d_fmt_1".into(),
            overlay_node: None,
            ro_overlay_path: None,
            usb_dev_id: Some("usb_d_1".into()),
            usb_port: Some(allocated_port.clone()),
        };

        let err = detach_target_disk_on_qmp(&mut qmp, &mut slots, slot)
            .await
            .expect_err("blockdev-del failure must propagate");
        assert!(
            matches!(err, QemuError::Qmp(QmpError::Command { .. })),
            "expected QMP command error, got {err:?}"
        );

        // Critical invariant: USB port 1 must NOT be recycled while QEMU still holds the device/node.
        match slots.usb_tree.plan_allocate().unwrap() {
            UsbAllocPlan::CreateHub(plan) => {
                assert_eq!(plan.root_port, 15);
            }
            other => panic!(
                "expected USB port 1 to stay reserved and allocate hub on port 15, got {other:?}"
            ),
        }

        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn detach_target_disk_on_qmp_recycles_usb_port_when_blockdev_del_succeeds() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(
                b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n",
            )
            .await
            .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            let mut blockdev_del_attempts = 0usize;

            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                match v["execute"].as_str() {
                    Some("qmp_capabilities") => {
                        wr.write_all(b"{\"return\":{}}\n").await.unwrap();
                    }
                    Some("device_del") => {
                        wr.write_all(b"{\"return\":{}}\n").await.unwrap();
                    }
                    Some("blockdev-del") => {
                        blockdev_del_attempts += 1;
                        if blockdev_del_attempts == 1 {
                            wr.write_all(
                                b"{\"error\":{\"class\":\"GenericError\",\"desc\":\"Node 'd_fmt_1' is in use\"}}\n",
                            )
                            .await
                            .unwrap();
                        } else {
                            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
                        }
                    }
                    other => panic!("unexpected QMP command: {other:?}"),
                }
            }
            assert_eq!(blockdev_del_attempts, 2);
        });

        let mut qmp = QmpClient::connect_tcp(addr, Duration::from_secs(2))
            .await
            .unwrap();
        let mut slots = SlotTable::new(HotplugBus::VirtioBlkSwap);
        let allocated_port = match slots.usb_tree.plan_allocate().unwrap() {
            UsbAllocPlan::Existing(p) => p,
            other => panic!("expected direct USB port 1, got {other:?}"),
        };
        for expected in 2..=14 {
            match slots.usb_tree.plan_allocate().unwrap() {
                UsbAllocPlan::Existing(p) => assert_eq!(p.port, expected.to_string()),
                other => panic!("expected direct port {expected}, got {other:?}"),
            }
        }

        let slot = AttachedDiskSlot {
            slot_index: None,
            serial_tag: "ANYMACFS-U01".into(),
            bus: DiskBus::Usb,
            fast_disk_bus: false,
            fmt_node: "d_fmt_1".into(),
            overlay_node: None,
            ro_overlay_path: None,
            usb_dev_id: Some("usb_d_1".into()),
            usb_port: Some(allocated_port.clone()),
        };

        detach_target_disk_on_qmp(&mut qmp, &mut slots, slot)
            .await
            .expect("second blockdev-del attempt should succeed");
        assert_eq!(
            slots.usb_tree.plan_allocate().unwrap(),
            UsbAllocPlan::Existing(allocated_port)
        );

        drop(qmp);
        server.await.unwrap();
    }

    #[test]
    fn hotplug_boot_args_generated_when_omit_target_and_fast_boot_enabled() {
        assert!(should_attach_hotplug_bus(false, true));
        assert!(should_attach_hotplug_bus(true, false));
        assert!(should_attach_hotplug_bus(false, false));
        assert!(!should_attach_hotplug_bus(true, true));

        let probes = HostProbes {
            kvm_available: false,
            ignore_msrs: None,
            clocksource: None,
            io_uring_allowed: false,
            linux_aio_allowed: false,
            hugepages_available: false,
            hugepages_free_mib: 0,
            cpu: args::HostCpuInfo {
                vendor: args::CpuVendor::Intel,
                flags: HashSet::new(),
            },
        };

        let tmp_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".tmp")
            .join(format!("test-qemu-hotplug-args-{}", std::process::id()));
        let share_9p = tmp_dir.join("9p");
        fs::create_dir_all(&share_9p).unwrap();
        let ovmf_code = tmp_dir.join("OVMF_CODE.fd");
        let ovmf_vars = tmp_dir.join("OVMF_VARS.fd");
        let boot_img = tmp_dir.join("boot.img");
        let recovery_dmg = tmp_dir.join("recovery.dmg");
        for p in [&ovmf_code, &ovmf_vars, &boot_img, &recovery_dmg] {
            fs::write(p, b"test").unwrap();
        }

        let make_spec = |fast_boot: bool, hotplug_bus: HotplugBus| QemuLaunchSpec {
            macos_version: anymacfs_dmg::MacOsVersion::Sequoia,
            cpu_cores: 4,
            ram_mib: 4096,
            mac_address: "52:54:00:aa:bb:cc".into(),
            ovmf_code: ovmf_code.clone(),
            ovmf_vars: ovmf_vars.clone(),
            boot_img: boot_img.clone(),
            recovery_dmg: recovery_dmg.clone(),
            recovery_raw: None,
            recovery_bus: crate::config::RecoveryBus::VirtioBlk,
            share_9p_dir: share_9p.clone(),
            qmp_sock: PathBuf::from("tcp:127.0.0.1:4444"),
            serial_log: tmp_dir.join("serial.log"),
            net_mode: NetMode::Slirp {
                host_ip: "10.0.2.2".into(),
                host_port: 19999,
                guest_ip: "10.0.2.15".into(),
                guest_port: 19999,
                netmask: "255.255.255.0".into(),
                mtu: 1500,
            },
            target: None, // omit_target = true (idle shared VM)
            target_logical_block_size: 512,
            hotplug_bus,
            fast_boot,
            incoming_exec: None,
            ram_file: None,
            qemu_datadir: None,
            debug: false,
        };

        // Idle shared VM with VirtioBlkSwap hotplug bus attaches all platform fast slots + xHCI.
        let swap_args = build_qemu_args(&make_spec(true, HotplugBus::VirtioBlkSwap), &probes)
            .unwrap()
            .join(" ");
        let last_slot = format!("slot_s{}", FAST_SLOT_TOTAL_COUNT - 1);
        assert!(swap_args.contains("slot_s0"), "expected slot_s0 in {swap_args}");
        assert!(swap_args.contains(&last_slot), "expected {last_slot} in {swap_args}");
        assert!(
            swap_args.contains("nec-usb-xhci,id=xhci,p2=15,p3=15"),
            "expected xhci controller in {swap_args}"
        );

        // Idle shared VM with USB hotplug bus attaches nec-usb-xhci.
        let usb_args = build_qemu_args(&make_spec(true, HotplugBus::UsbStorage), &probes)
            .unwrap()
            .join(" ");
        assert!(
            usb_args.contains("nec-usb-xhci,id=xhci"),
            "expected xhci controller in {usb_args}"
        );

        // Without fast_boot and with target=None, neither fast slots nor xHCI are attached.
        let cold_no_target = build_qemu_args(&make_spec(false, HotplugBus::VirtioBlkSwap), &probes)
            .unwrap()
            .join(" ");
        assert!(!cold_no_target.contains("slot_s0"));
        assert!(!cold_no_target.contains("nec-usb-xhci"));
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
