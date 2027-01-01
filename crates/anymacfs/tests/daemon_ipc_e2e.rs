#![cfg(unix)]
//! End-to-end integration tests for the Linux/Unix privileged background daemon IPC
//! over real Unix domain sockets (`UnixListener` + `SO_PEERCRED` + `DaemonIpcClient`).
//!
//! Every test runs completely isolated inside `.tmp/scratch/` with a temporary Unix socket
//! and temporary `config.json`, never touching `/run/anymacfs/daemon.sock` or host config.

use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anymacfs::config_store;
use anymacfs::{
    current_peer_mount_base, BoxFuture, DaemonIpcClient, DiskListResult, InProcessRequest,
    IoStatsSnapshot, MountController, MountParams, MountedVolumeStatus, NativeEngineHandle,
    NativeEngineOptions, RunningDaemonServer, SessionPhase, SetVolumeAccessParams,
    SetVolumeAccessResult, UnlockParams, UnmountParams, UnmountResult, WebAppState,
    WebControllerError,
};
use anymacfs_proto::control::{
    CreateSnapshotResponse, ListSnapshotsResponse, UnlockVolumeResponse,
};
use tokio::sync::Mutex as AsyncMutex;

static SANDBOX_SEQ: AtomicU64 = AtomicU64::new(1);

struct SandboxGuard {
    root: PathBuf,
}

impl SandboxGuard {
    fn new(tag: &str) -> Self {
        let scratch_base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/scratch");
        fs::create_dir_all(&scratch_base).expect("create .tmp/scratch");
        let canonical_base = fs::canonicalize(&scratch_base).unwrap_or(scratch_base);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let seq = SANDBOX_SEQ.fetch_add(1, Ordering::Relaxed);
        // Keep the directory name short so `<root>/d.sock` stays well below the 108-byte sun_path limit.
        let root = canonical_base.join(format!("dipc-{tag}-{}-{seq}-{}", std::process::id(), nanos % 100_000));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create sandbox dir");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for SandboxGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug, Clone)]
struct CapturedMountCall {
    mount_id: String,
    params: MountParams,
    scoped_peer_base: Option<PathBuf>,
}

struct StubDaemonController {
    state: OnceLock<WebAppState>,
    mount_calls: AsyncMutex<Vec<CapturedMountCall>>,
    unmount_calls: AsyncMutex<Vec<UnmountParams>>,
}

impl StubDaemonController {
    fn new() -> Self {
        Self {
            state: OnceLock::new(),
            mount_calls: AsyncMutex::new(Vec::new()),
            unmount_calls: AsyncMutex::new(Vec::new()),
        }
    }

    fn bind_state(&self, state: WebAppState) {
        let _ = self.state.set(state);
    }

    async fn take_last_mount_call(&self, timeout: Duration) -> CapturedMountCall {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let mut calls = self.mount_calls.lock().await;
                if let Some(call) = calls.pop() {
                    return call;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for mount_with_id call"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn make_vol(
    mount_id: &str,
    vol_id: u32,
    dev: &str,
    name: &str,
    uuid: &str,
    read_only: bool,
    can_toggle: bool,
) -> MountedVolumeStatus {
    MountedVolumeStatus {
        vol_id,
        mount_id: Some(mount_id.to_string()),
        target: None,
        mount_point: None,
        finder_path: None,
        dev: dev.to_string(),
        name: name.to_string(),
        fs_type: "apfs".to_string(),
        role: "Data".to_string(),
        uuid: uuid.to_string(),
        mount_subpath: name.to_string(),
        read_only,
        can_toggle_read_only: can_toggle,
        encrypted: false,
        locked: false,
        capacity_bytes: 10 * 1024 * 1024 * 1024,
        free_bytes: 6 * 1024 * 1024 * 1024,
    }
}

impl MountController for StubDaemonController {
    fn list_disks(&self) -> BoxFuture<'_, Result<DiskListResult, WebControllerError>> {
        Box::pin(async { Ok(DiskListResult::default()) })
    }

    fn mount(&self, params: MountParams) -> BoxFuture<'_, Result<(), WebControllerError>> {
        self.mount_with_id("m-default".to_string(), params)
    }

    fn mount_with_id(
        &self,
        mount_id: String,
        params: MountParams,
    ) -> BoxFuture<'_, Result<(), WebControllerError>> {
        Box::pin(async move {
            let scoped_peer_base = current_peer_mount_base();
            let is_snap = params
                .snapshot
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let disk_ro = params.read_only.unwrap_or(false) || is_snap;
            let ro_a = disk_ro
                || params.read_only_partitions.contains(&1)
                || params
                    .read_only_volumes
                    .iter()
                    .any(|s| s == "UUID-A" || s == "disk3s1" || s == "DataA");
            let ro_b = disk_ro
                || params.read_only_partitions.contains(&2)
                || params
                    .read_only_volumes
                    .iter()
                    .any(|s| s == "UUID-B" || s == "disk3s2" || s == "DataB");

            if let Some(state) = self.state.get() {
                let mut snap = state.snapshot.write().await;
                if let Some(entry) = snap.mounts.iter_mut().find(|m| m.mount_id == mount_id) {
                    entry.phase = SessionPhase::Mounted;
                    entry.engine = Some("vm".to_string());
                    entry.read_only = disk_ro;
                    entry.active_snapshot = params.snapshot.clone();
                    entry.volumes = vec![
                        make_vol(&mount_id, 1, "disk3s1", "DataA", "UUID-A", ro_a, !disk_ro),
                        make_vol(&mount_id, 2, "disk3s2", "DataB", "UUID-B", ro_b, !disk_ro),
                    ];
                    entry.stats = IoStatsSnapshot::default();
                    entry.stage = None;
                    entry.stage_detail = None;
                    entry.stage_pct = None;
                    snap.recompute_aggregate_from_mounts(&state.config);
                }
            }

            self.mount_calls.lock().await.push(CapturedMountCall {
                mount_id,
                params,
                scoped_peer_base,
            });
            Ok(())
        })
    }

    fn unlock(
        &self,
        _params: UnlockParams,
    ) -> BoxFuture<'_, Result<UnlockVolumeResponse, WebControllerError>> {
        Box::pin(async {
            Err(WebControllerError::ServiceUnavailable(
                "stub unlock unused".into(),
            ))
        })
    }

    fn unmount(
        &self,
        params: UnmountParams,
    ) -> BoxFuture<'_, Result<UnmountResult, WebControllerError>> {
        Box::pin(async move {
            self.unmount_calls.lock().await.push(params.clone());
            if let Some(state) = self.state.get() {
                let mut snap = state.snapshot.write().await;
                if params.all {
                    snap.mounts.clear();
                } else if let Some(ref mid) = params.mount_id {
                    snap.mounts.retain(|m| m.mount_id != *mid);
                }
                snap.recompute_aggregate_from_mounts(&state.config);
            }
            Ok(UnmountResult {
                ok: true,
                message: "已安全卸载".into(),
                warnings: Vec::new(),
            })
        })
    }

    fn list_snapshots(
        &self,
        dev_id: String,
    ) -> BoxFuture<'_, Result<ListSnapshotsResponse, WebControllerError>> {
        Box::pin(async move {
            Ok(ListSnapshotsResponse {
                dev_id,
                snapshots: Vec::new(),
            })
        })
    }

    fn create_snapshot(
        &self,
        dev_id: String,
        snapshot_name: String,
    ) -> BoxFuture<'_, Result<CreateSnapshotResponse, WebControllerError>> {
        Box::pin(async move {
            Ok(CreateSnapshotResponse {
                created: true,
                dev_id,
                snapshot_name,
            })
        })
    }

    fn set_volume_access(
        &self,
        params: SetVolumeAccessParams,
    ) -> BoxFuture<'_, Result<SetVolumeAccessResult, WebControllerError>> {
        Box::pin(async move {
            let state = self.state.get().ok_or_else(|| {
                WebControllerError::ServiceUnavailable("stub state not bound".into())
            })?;
            let snap = state.snapshot.read().await;
            let entry = if let Some(ref mid) = params.mount_id {
                snap.mounts.iter().find(|m| m.mount_id == *mid)
            } else {
                snap.mounts.first()
            }
            .ok_or_else(|| WebControllerError::NotFound("未找到目标挂载会话".into()))?;

            let vol = entry
                .volumes
                .iter()
                .find(|v| {
                    if let Some(vid) = params.vol_id {
                        if v.vol_id == vid {
                            return true;
                        }
                    }
                    if let Some(ref sel) = params.device {
                        let s = sel.trim();
                        if !s.is_empty()
                            && (v.dev.eq_ignore_ascii_case(s)
                                || v.uuid.eq_ignore_ascii_case(s)
                                || v.name.eq_ignore_ascii_case(s))
                        {
                            return true;
                        }
                    }
                    false
                })
                .ok_or_else(|| WebControllerError::NotFound("未找到匹配的卷".into()))?;

            if !vol.can_toggle_read_only {
                return Err(WebControllerError::Conflict(
                    "该分区当前为只读锁定状态，无法切换".into(),
                ));
            }

            Ok(SetVolumeAccessResult {
                ok: true,
                mount_id: entry.mount_id.clone(),
                vol_id: vol.vol_id,
                device: vol.dev.clone(),
                name: vol.name.clone(),
                read_only: params.read_only,
                can_toggle_read_only: true,
                message: if params.read_only {
                    "已切换为只读 (RO)".into()
                } else {
                    "已切换为读写 (RW)".into()
                },
            })
        })
    }

    fn sleep_now(&self) -> BoxFuture<'_, Result<usize, WebControllerError>> {
        Box::pin(async move {
            let mut count = 0usize;
            if let Some(state) = self.state.get() {
                let mut snap = state.snapshot.write().await;
                count = snap.mounts.len();
                snap.mounts.clear();
            }
            Ok(count)
        })
    }
}

fn current_expected_peer_context() -> (u32, u32, Option<PathBuf>) {
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let default_mount_base = if uid != 0 {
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
        if rc == 0 && !result.is_null() && !pwd.pw_dir.is_null() {
            let home = unsafe { CStr::from_ptr(pwd.pw_dir) }
                .to_string_lossy()
                .into_owned();
            if !home.is_empty() {
                Some(PathBuf::from(home).join("MacDrives"))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    (uid, gid, default_mount_base)
}

fn start_isolated_unix_daemon(
    sandbox: &Path,
    sock_name: &str,
    config_path: PathBuf,
    idle_override: Option<u64>,
) -> (
    String,
    RunningDaemonServer,
    WebAppState,
    Arc<StubDaemonController>,
) {
    let cache_dir = sandbox.join("cache");
    let run_dir = sandbox.join("run");
    let mnt_dir = sandbox.join("daemon-default-mnt");
    for d in [&cache_dir, &run_dir, &mnt_dir] {
        fs::create_dir_all(d).expect("create engine dir");
    }
    let ctrl = Arc::new(StubDaemonController::new());
    let engine = NativeEngineHandle::start_with_controller(
        NativeEngineOptions {
            cache_dir: Some(cache_dir),
            run_dir: Some(run_dir),
            mount_point: Some(mnt_dir),
            assets_dir: None,
            idle_timeout_secs: idle_override,
        },
        Some(config_path),
        Arc::clone(&ctrl) as Arc<dyn MountController>,
    )
    .expect("start NativeEngineHandle with stub controller");
    let state = engine.web_state().clone();
    ctrl.bind_state(state.clone());

    let sock_path = sandbox.join(sock_name).to_string_lossy().into_owned();
    let server =
        RunningDaemonServer::start_with_engine(sock_path.clone(), engine).expect("start unix daemon");
    (sock_path, server, state, ctrl)
}

fn ipc_json(
    client: &DaemonIpcClient,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let bytes = body
        .map(|v| serde_json::to_vec(&v).expect("serialize request json"))
        .unwrap_or_default();
    let rep = client
        .call_sync(InProcessRequest {
            method: method.to_string(),
            path_and_query: path.to_string(),
            body: bytes,
        })
        .expect("daemon IPC call_sync");
    let json = serde_json::from_slice(&rep.body).unwrap_or_else(|e| {
        panic!(
            "invalid JSON reply (status={}): {e}; raw={}",
            rep.status,
            String::from_utf8_lossy(&rep.body)
        )
    });
    (rep.status, json)
}

#[test]
fn unix_daemon_ipc_health_status_and_preferences_restart_persistence() {
    let sandbox = SandboxGuard::new("prefs");
    let cfg_path = sandbox.path().join("config.json");
    let target = ".tmp/nonexistent-daemon-prefs.img";

    // --- Instance 1: verify health, status, and atomic preferences persistence ---
    {
        let (sock_path, mut server, _state, _ctrl) =
            start_isolated_unix_daemon(sandbox.path(), "d1.sock", cfg_path.clone(), None);
        let client = DaemonIpcClient::connect_endpoint(&sock_path).expect("connect daemon #1");

        let (st_health, health) = ipc_json(&client, "GET", "/api/v1/health", None);
        assert_eq!(st_health, 200);
        assert_eq!(health["ok"], true);
        assert_eq!(health["auth_required"], false);

        let (st_status, status) = ipc_json(&client, "GET", "/api/v1/status", None);
        assert_eq!(st_status, 200);
        assert_eq!(status["phase"], "idle");
        assert_eq!(status["idle_timeout_secs"], 300);

        let (st_pref0, pref0) = ipc_json(&client, "GET", "/api/v1/settings/preferences", None);
        assert_eq!(st_pref0, 200);
        assert_eq!(pref0["ok"], true);
        assert_eq!(pref0["idle_timeout_secs"], 300);
        assert!(pref0["default_read_only"].is_null());
        assert_eq!(pref0["read_only_volumes_by_target"], serde_json::json!({}));

        let (st_save, saved) = ipc_json(
            &client,
            "POST",
            "/api/v1/settings/preferences",
            Some(serde_json::json!({
                "idle_timeout_secs": 900,
                "default_read_only": false,
                "read_only_volumes_by_target": {
                    target: ["UUID-A", "disk3s2"]
                }
            })),
        );
        assert_eq!(st_save, 200, "save prefs body={saved}");
        assert_eq!(saved["idle_timeout_secs"], 900);
        assert_eq!(saved["default_read_only"], false);
        assert_eq!(
            saved["read_only_volumes_by_target"][target],
            serde_json::json!(["UUID-A", "disk3s2"])
        );

        // Verify atomic write on disk without leftover temp files.
        let on_disk = config_store::load_config(&cfg_path);
        assert_eq!(on_disk.idle_timeout_secs, Some(900));
        assert_eq!(on_disk.default_read_only, Some(false));
        assert_eq!(
            on_disk.read_only_volumes_for_target(target, None),
            Some(&["UUID-A".to_string(), "disk3s2".to_string()][..])
        );
        let stray_tmps: Vec<_> = fs::read_dir(sandbox.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(stray_tmps.is_empty(), "leftover tmp files: {stray_tmps:?}");

        drop(client);
        server.shutdown();
        assert!(!Path::new(&sock_path).exists());
    }

    // --- Instance 2: restart with fresh WebAppState on same config.json ---
    {
        let (sock_path2, mut server2, _state2, ctrl2) =
            start_isolated_unix_daemon(sandbox.path(), "d2.sock", cfg_path.clone(), None);
        let client2 = DaemonIpcClient::connect_endpoint(&sock_path2).expect("connect daemon #2");

        let (st_status, status) = ipc_json(&client2, "GET", "/api/v1/status", None);
        assert_eq!(st_status, 200);
        assert_eq!(
            status["idle_timeout_secs"], 900,
            "restarted daemon must restore persisted idle_timeout_secs"
        );

        let (st_pref, pref) = ipc_json(&client2, "GET", "/api/v1/settings/preferences", None);
        assert_eq!(st_pref, 200);
        assert_eq!(pref["idle_timeout_secs"], 900);
        assert_eq!(pref["default_read_only"], false);
        assert_eq!(
            pref["read_only_volumes_by_target"][target],
            serde_json::json!(["UUID-A", "disk3s2"])
        );

        // Mounting the saved target without explicit read_only_volumes must inherit persisted selectors.
        let (st_mnt, body_mnt) = ipc_json(
            &client2,
            "POST",
            "/api/v1/mount",
            Some(serde_json::json!({
                "target": target,
                "mount_point": "",
                "engine": "vm",
                "read_only": false
            })),
        );
        assert_eq!(st_mnt, 202, "mount body={body_mnt}");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let captured = rt.block_on(ctrl2.take_last_mount_call(Duration::from_secs(3)));
        assert_eq!(captured.params.read_only_volumes, vec!["UUID-A", "disk3s2"]);

        drop(client2);
        server2.shutdown();
    }
}

#[test]
fn unix_daemon_ipc_full_mount_access_sleep_wake_snapshot_preserves_peer_mount_base() {
    let sandbox = SandboxGuard::new("flow");
    let cfg_path = sandbox.path().join("config.json");
    let (sock_path, mut server, state, ctrl) =
        start_isolated_unix_daemon(sandbox.path(), "d.sock", cfg_path.clone(), Some(0));

    let (expected_uid, expected_gid, expected_peer_base) = current_expected_peer_context();
    let expected_effective_mp = expected_peer_base
        .clone()
        .unwrap_or_else(|| sandbox.path().join("daemon-default-mnt"));

    let client = DaemonIpcClient::connect_endpoint(&sock_path).expect("connect unix daemon");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. POST /api/v1/mount with empty mount_point -> SO_PEERCRED injects uid/gid/default_mount_base.
    let target = ".tmp/nonexistent-daemon-flow.img";
    let (st_mnt, body_mnt) = ipc_json(
        &client,
        "POST",
        "/api/v1/mount",
        Some(serde_json::json!({
            "target": target,
            "mount_point": "",
            "engine": "vm",
            "read_only": false
        })),
    );
    assert_eq!(st_mnt, 202, "mount body={body_mnt}");
    let mid1 = body_mnt["mount_id"].as_str().unwrap().to_string();

    let call1 = rt.block_on(ctrl.take_last_mount_call(Duration::from_secs(3)));
    assert_eq!(call1.mount_id, mid1);
    assert_eq!(call1.params.mount_point, None);
    assert_eq!(call1.params.puid, Some(expected_uid));
    assert_eq!(call1.params.pgid, Some(expected_gid));
    assert_eq!(call1.params.peer_mount_base, expected_peer_base);
    assert_eq!(call1.scoped_peer_base, expected_peer_base);

    // 2. POST /api/v1/volumes/access -> switch DataA (vol_id=1) to read-only.
    let (st_acc, body_acc) = ipc_json(
        &client,
        "POST",
        "/api/v1/volumes/access",
        Some(serde_json::json!({
            "mount_id": mid1,
            "vol_id": 1,
            "device": "disk3s1",
            "read_only": true
        })),
    );
    assert_eq!(st_acc, 200, "access body={body_acc}");
    assert_eq!(body_acc["ok"], true);
    assert_eq!(body_acc["read_only"], true);

    let persisted_after_ro = config_store::load_config(&cfg_path);
    assert_eq!(
        persisted_after_ro.read_only_volumes_for_target(target, None),
        Some(&["UUID-A".to_string()][..])
    );

    // 3. POST /api/v1/idle/sleep -> saves peer_mount_base and read_only_volumes.
    let (st_sleep, body_sleep) = ipc_json(&client, "POST", "/api/v1/idle/sleep", None);
    assert_eq!(st_sleep, 200, "sleep body={body_sleep}");
    rt.block_on(async {
        let saved = state.saved_sleep_mounts.read().await;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].mount_point, None);
        assert_eq!(saved[0].peer_mount_base, expected_peer_base);
        assert_eq!(saved[0].read_only_volumes, vec!["UUID-A"]);
    });

    let (st_idle, idle_status) = ipc_json(&client, "GET", "/api/v1/status", None);
    assert_eq!(st_idle, 200);
    assert_eq!(idle_status["phase"], "idle");
    assert_eq!(idle_status["auto_slept"], true);

    // 4. POST /api/v1/wake -> preserves peer_mount_base and read_only_volumes.
    let (st_wake, body_wake) = ipc_json(&client, "POST", "/api/v1/wake", None);
    assert_eq!(st_wake, 202, "wake body={body_wake}");
    let mid_wake = body_wake["mount_id"].as_str().unwrap().to_string();

    let call_wake = rt.block_on(ctrl.take_last_mount_call(Duration::from_secs(3)));
    assert_eq!(call_wake.mount_id, mid_wake);
    assert_eq!(call_wake.params.mount_point, None);
    assert_eq!(call_wake.params.peer_mount_base, expected_peer_base);
    assert_eq!(call_wake.scoped_peer_base, expected_peer_base);
    assert_eq!(call_wake.params.read_only_volumes, vec!["UUID-A"]);

    let (st_after_wake, wake_status) = ipc_json(&client, "GET", "/api/v1/status", None);
    assert_eq!(st_after_wake, 200);
    assert_eq!(wake_status["phase"], "mounted");
    assert_eq!(
        PathBuf::from(wake_status["mounts"][0]["mount_point"].as_str().unwrap()),
        expected_effective_mp
    );
    assert_eq!(wake_status["mounts"][0]["volumes"][0]["read_only"], true);
    assert_eq!(wake_status["mounts"][0]["volumes"][1]["read_only"], false);

    // 5. POST /api/v1/snapshots/mount -> keeps VM warm (stop_vm=false) and preserves peer_mount_base + RO volumes.
    let (st_snap, body_snap) = ipc_json(
        &client,
        "POST",
        "/api/v1/snapshots/mount",
        Some(serde_json::json!({
            "device": "disk3s1",
            "snapshot_name": "com.apple.TimeMachine.2027-01-01"
        })),
    );
    assert_eq!(st_snap, 202, "snapshot mount body={body_snap}");
    let mid_snap = body_snap["mount_id"].as_str().unwrap().to_string();

    let call_snap = rt.block_on(ctrl.take_last_mount_call(Duration::from_secs(3)));
    assert_eq!(call_snap.mount_id, mid_snap);
    assert_eq!(call_snap.params.mount_point, None);
    assert_eq!(call_snap.params.peer_mount_base, expected_peer_base);
    assert_eq!(call_snap.scoped_peer_base, expected_peer_base);
    assert_eq!(call_snap.params.read_only_volumes, vec!["UUID-A"]);
    assert_eq!(
        call_snap.params.snapshot.as_deref(),
        Some("com.apple.TimeMachine.2027-01-01")
    );

    rt.block_on(async {
        let um_calls = ctrl.unmount_calls.lock().await;
        assert_eq!(um_calls.len(), 1);
        assert!(
            !um_calls[0].stop_vm,
            "snapshot switch must keep shared VM warm (stop_vm=false)"
        );
    });

    let (st_after_snap, snap_status) = ipc_json(&client, "GET", "/api/v1/status", None);
    assert_eq!(st_after_snap, 200);
    assert_eq!(
        snap_status["active_snapshot"],
        "com.apple.TimeMachine.2027-01-01"
    );
    assert_eq!(
        PathBuf::from(snap_status["mounts"][0]["mount_point"].as_str().unwrap()),
        expected_effective_mp
    );

    drop(client);
    server.shutdown();
}

#[test]
fn unix_daemon_ipc_volume_access_matches_cli_contract() {
    let sandbox = SandboxGuard::new("cli");
    let cfg_path = sandbox.path().join("config.json");
    let (sock_path, mut server, _state, ctrl) =
        start_isolated_unix_daemon(sandbox.path(), "d.sock", cfg_path, Some(0));

    let client = DaemonIpcClient::connect_endpoint(&sock_path).expect("connect unix daemon");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (st_mnt, body_mnt) = ipc_json(
        &client,
        "POST",
        "/api/v1/mount",
        Some(serde_json::json!({
            "target": ".tmp/nonexistent-cli-va.img",
            "mount_point": "",
            "engine": "vm",
            "read_only": false
        })),
    );
    assert_eq!(st_mnt, 202, "mount body={body_mnt}");
    let mid = body_mnt["mount_id"].as_str().unwrap().to_string();
    let _ = rt.block_on(ctrl.take_last_mount_call(Duration::from_secs(3)));

    // 1. Direct DaemonIpcClient call using SetVolumeAccessParams contract.
    let direct_req = SetVolumeAccessParams {
        mount_id: Some(mid.clone()),
        vol_id: None,
        device: Some("UUID-A".into()),
        read_only: true,
    };
    let direct_reply = client
        .call_sync(InProcessRequest {
            method: "POST".into(),
            path_and_query: "/api/v1/volumes/access".into(),
            body: serde_json::to_vec(&direct_req).unwrap(),
        })
        .expect("direct DaemonIpcClient volume-access");
    assert_eq!(direct_reply.status, 200);
    let direct_res: SetVolumeAccessResult =
        serde_json::from_slice(&direct_reply.body).expect("parse SetVolumeAccessResult");
    assert!(direct_res.ok);
    assert_eq!(direct_res.mount_id, mid);
    assert_eq!(direct_res.vol_id, 1);
    assert_eq!(direct_res.device, "disk3s1");
    assert_eq!(direct_res.name, "DataA");
    assert!(direct_res.read_only);
    assert!(direct_res.can_toggle_read_only);

    // 2. Real CLI `anymacfs-cli volume-access --json` over the same Unix socket must produce identical contract.
    let cli_bin = env!("CARGO_BIN_EXE_anymacfs-cli");
    let out_ro = Command::new(cli_bin)
        .env("ANYMACFS_DAEMON_SOCK", &sock_path)
        .args([
            "volume-access",
            "--mount-id",
            &mid,
            "--volume",
            "UUID-A",
            "--read-only",
            "--json",
        ])
        .output()
        .expect("spawn anymacfs-cli volume-access --read-only");
    assert!(
        out_ro.status.success(),
        "CLI volume-access failed: stderr={}",
        String::from_utf8_lossy(&out_ro.stderr)
    );
    let cli_ro_res: SetVolumeAccessResult =
        serde_json::from_slice(&out_ro.stdout).expect("parse CLI JSON output");
    assert_eq!(
        cli_ro_res, direct_res,
        "CLI handle_volume_access JSON contract must match DaemonIpcClient POST /api/v1/volumes/access"
    );

    // 3. Toggle back to RW via CLI `--vol-id 1 --read-write --json` and verify daemon status reflects RW.
    let out_rw = Command::new(cli_bin)
        .env("ANYMACFS_DAEMON_SOCK", &sock_path)
        .args([
            "volume-access",
            "--mount-id",
            &mid,
            "--vol-id",
            "1",
            "--read-write",
            "--json",
        ])
        .output()
        .expect("spawn anymacfs-cli volume-access --read-write");
    assert!(
        out_rw.status.success(),
        "CLI volume-access --read-write failed: stderr={}",
        String::from_utf8_lossy(&out_rw.stderr)
    );
    let cli_rw_res: SetVolumeAccessResult =
        serde_json::from_slice(&out_rw.stdout).expect("parse CLI RW JSON");
    assert!(!cli_rw_res.read_only);
    assert_eq!(cli_rw_res.vol_id, 1);

    let (st_after, status_after) = ipc_json(&client, "GET", "/api/v1/status", None);
    assert_eq!(st_after, 200);
    assert_eq!(status_after["mounts"][0]["volumes"][0]["read_only"], false);

    // 4. Unknown volume via CLI must exit non-zero and surface daemon error message.
    let out_err = Command::new(cli_bin)
        .env("ANYMACFS_DAEMON_SOCK", &sock_path)
        .args([
            "volume-access",
            "--mount-id",
            &mid,
            "--volume",
            "no-such-volume",
            "--read-only",
        ])
        .output()
        .expect("spawn anymacfs-cli volume-access invalid volume");
    assert!(!out_err.status.success());
    let stderr_str = String::from_utf8_lossy(&out_err.stderr);
    assert!(
        stderr_str.contains("未找到匹配的卷"),
        "expected daemon error message in stderr, got: {stderr_str}"
    );

    drop(client);
    server.shutdown();
}
