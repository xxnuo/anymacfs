// SPDX-License-Identifier: Apache-2.0

//! Automated end-to-end UI functional test suite powered by `nsh_testing::Headless`.
//!
//! Covers real multi-step user journeys (click, type, dialog confirm, polling,
//! layout/viewport assertions) across both stateful mock backends and the real
//! embedded `anymacfs::NativeEngineHandle` engine.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anymacfs_ui::backend::{
    BackendMode, BackendReply, NativeBackend, clear_native_backend, register_native_backend,
};
use anymacfs_ui::types::{
    ApfsSnapshotInfo, DiskHealthInfo, DiskListResult, FsckVolumeRequest, HostDiskInfo,
    HostPartitionInfo, HotplugPromptEvent, MountRequest, MountedDiskEntry, MountedVolumeStatus,
    ResourceUsageSnapshot, SessionPhase, SetVolumeAccessRequest, TimeMachineBackupEntry,
    TimeMachineTimelineResponse, UnmountRequest, WebSessionSnapshot,
};
use anymacfs_ui::AnymacfsApp;
use nsh_core::{Size as Viewport, platform::Os, prelude::*};
use nsh_engine::EngineConfig;
use nsh_testing::Headless;
use serde_json::{Value, json};

static E2E_BACKEND_LOCK: Mutex<()> = Mutex::new(());

struct BackendGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_ui_prefs_path: Option<std::ffi::OsString>,
}

impl BackendGuard {
    fn acquire() -> Self {
        let lock = E2E_BACKEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_ui_prefs_path = std::env::var_os("ANYMACFS_UI_PREFS_PATH");
        // Safety: serialized by E2E_BACKEND_LOCK across all tests in this binary.
        unsafe {
            std::env::set_var("ANYMACFS_UI_PREFS_PATH", "none");
        }
        clear_native_backend();
        nsh_wpui::dismiss_all_toasts();
        Self {
            _lock: lock,
            prev_ui_prefs_path,
        }
    }
}

impl Drop for BackendGuard {
    fn drop(&mut self) {
        clear_native_backend();
        nsh_wpui::dismiss_all_toasts();
        unsafe {
            match self.prev_ui_prefs_path.take() {
                Some(v) => std::env::set_var("ANYMACFS_UI_PREFS_PATH", v),
                None => std::env::remove_var("ANYMACFS_UI_PREFS_PATH"),
            }
        }
    }
}

fn json_reply(status: u16, value: Value) -> BackendReply {
    BackendReply {
        status,
        content_type: "application/json".to_owned(),
        body: serde_json::to_vec(&value).unwrap(),
    }
}

fn start_ui(os: Os, locale_tag: &str, viewport: Viewport<nsh_core::Points>) -> Headless {
    let mut config = EngineConfig {
        viewport,
        clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
        ..EngineConfig::new(nsh_testing::windowed_root::<AnymacfsApp>())
    };
    config.environment.os = os;
    let loc = nsh_core::platform::Locale::parse(locale_tag).unwrap();
    config.environment.locale = loc;
    config.environment.locale_settings.languages = nsh_core::platform::Languages::one(loc);
    let mut app = Headless::start(config).unwrap();
    app.first_render().unwrap();
    app.settle();
    app
}

#[allow(dead_code)]
fn wait_for_any(app: &mut Headless, selectors: &[&str]) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        app.settle();
        for &sel in selectors {
            if app.screen().matches(sel).unwrap_or(false) {
                return sel.to_owned();
            }
        }
        let _ = app.fast_forward(Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for any of {selectors:?}; texts={:?}",
        app.screen().texts()
    );
}

#[derive(Default)]
struct MockServerState {
    status: WebSessionSnapshot,
    disks: DiskListResult,
    snapshots: Vec<ApfsSnapshotInfo>,
    unlock_password: String,
    mount_requests: Vec<MountRequest>,
    unmount_requests: Vec<UnmountRequest>,
    volume_access_requests: Vec<SetVolumeAccessRequest>,
    fsck_requests: Vec<FsckVolumeRequest>,
    snapshot_mount_calls: Vec<(Option<String>, Option<String>)>,
    opened_paths: Vec<String>,
    next_unmount_busy: bool,
    retry_mount_succeeds: bool,
    hotplug_queue: VecDeque<HotplugPromptEvent>,
    reconnect_succeeds: bool,
    reconnect_calls: usize,
    reconnected_to_daemon: bool,
    logs: Vec<String>,
    pref_default_read_only: Option<bool>,
    pref_ro_volumes_by_target: std::collections::BTreeMap<String, Vec<String>>,
    disk_health_by_device: std::collections::HashMap<String, DiskHealthInfo>,
    health_requests: Vec<(String, bool)>,
    tm_timelines: std::collections::HashMap<String, TimeMachineTimelineResponse>,
    tm_timeline_requests: Vec<(Option<String>, Option<String>)>,
    sleep_calls: usize,
}

struct StatefulFunctionalBackend {
    state: Arc<Mutex<MockServerState>>,
}

impl StatefulFunctionalBackend {
    fn new(initial: MockServerState) -> (Arc<Self>, Arc<Mutex<MockServerState>>) {
        let state = Arc::new(Mutex::new(initial));
        (
            Arc::new(Self {
                state: Arc::clone(&state),
            }),
            state,
        )
    }
}

impl NativeBackend for StatefulFunctionalBackend {
    fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Vec<u8>,
    ) -> Result<BackendReply, String> {
        let mut st = self.state.lock().unwrap();

        if method == "GET" && path_and_query == "/api/v1/status" {
            if let Some(ev) = st.hotplug_queue.pop_front() {
                st.status.recent_hotplug_event = Some(ev);
            }
            return Ok(json_reply(200, serde_json::to_value(&st.status).unwrap()));
        }

        if method == "GET" && path_and_query == "/api/v1/disks" {
            return Ok(json_reply(200, serde_json::to_value(&st.disks).unwrap()));
        }

        if method == "GET" && path_and_query.starts_with("/api/v1/disks/health") {
            let query = path_and_query.split_once('?').map(|(_, q)| q).unwrap_or("");
            let mut device = String::new();
            let mut refresh = false;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "device" {
                        device = v
                            .replace("%2F", "/")
                            .replace("%2f", "/")
                            .replace("%5C", "\\")
                            .replace("%5c", "\\");
                    } else if k == "refresh" {
                        refresh = v == "true";
                    }
                }
            }
            st.health_requests.push((device.clone(), refresh));
            let health = st
                .disk_health_by_device
                .get(&device)
                .cloned()
                .unwrap_or_else(|| DiskHealthInfo {
                    device: device.clone(),
                    status: "unsupported".to_owned(),
                    source: "none".to_owned(),
                    message: Some("当前设备不支持 SMART 健康信息查询".to_owned()),
                    ..Default::default()
                });
            return Ok(json_reply(
                200,
                json!({
                    "ok": true,
                    "cached": !refresh,
                    "health": health,
                }),
            ));
        }

        if method == "GET" && path_and_query == "/api/v1/usage" {
            return Ok(json_reply(
                200,
                json!({
                    "mount_point": "/mnt/anymacfs",
                    "commands": [],
                    "tips": []
                }),
            ));
        }

        if method == "GET" && path_and_query.starts_with("/api/v1/logs") {
            let lines = if st.logs.is_empty() {
                vec!["INFO functional ui test ready".to_owned()]
            } else {
                st.logs.clone()
            };
            return Ok(json_reply(200, json!({ "lines": lines })));
        }

        if method == "GET" && path_and_query == "/api/v1/settings/preferences" {
            return Ok(json_reply(
                200,
                json!({
                    "ok": true,
                    "idle_timeout_secs": st.status.idle_timeout_secs,
                    "default_read_only": st.pref_default_read_only,
                    "read_only_volumes_by_target": st.pref_ro_volumes_by_target,
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/settings/preferences" {
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            if let Some(secs) = req["idle_timeout_secs"].as_u64() {
                st.status.idle_timeout_secs = secs;
            }
            if let Some(ro) = req["default_read_only"].as_bool() {
                st.pref_default_read_only = Some(ro);
            }
            return Ok(json_reply(
                200,
                json!({
                    "ok": true,
                    "idle_timeout_secs": st.status.idle_timeout_secs,
                    "default_read_only": st.pref_default_read_only,
                    "read_only_volumes_by_target": st.pref_ro_volumes_by_target,
                }),
            ));
        }

        if method == "GET" && path_and_query.starts_with("/api/v1/snapshots") {
            return Ok(json_reply(
                200,
                json!({
                    "dev_id": "disk4s1",
                    "snapshots": st.snapshots,
                }),
            ));
        }

        if method == "GET" && path_and_query.starts_with("/api/v1/timemachine/timeline") {
            let query = path_and_query.split_once('?').map(|(_, q)| q).unwrap_or("");
            let mut mount_id = None;
            let mut device = None;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    let val = v.replace("%2F", "/").replace("%2f", "/");
                    if k == "mount_id" && !val.is_empty() {
                        mount_id = Some(val);
                    } else if k == "device" && !val.is_empty() {
                        device = Some(val);
                    }
                }
            }
            st.tm_timeline_requests
                .push((mount_id.clone(), device.clone()));
            let key_full = format!(
                "{}:{}",
                mount_id.as_deref().unwrap_or(""),
                device.as_deref().unwrap_or("")
            );
            let resp = st
                .tm_timelines
                .get(&key_full)
                .or_else(|| mount_id.as_deref().and_then(|m| st.tm_timelines.get(m)))
                .cloned()
                .unwrap_or_else(|| TimeMachineTimelineResponse {
                    ok: true,
                    mount_id: mount_id.unwrap_or_default(),
                    is_time_machine_volume: false,
                    format: "none".to_owned(),
                    ..Default::default()
                });
            return Ok(json_reply(200, serde_json::to_value(resp).unwrap()));
        }

        if method == "POST" && path_and_query == "/api/v1/snapshots/create" {
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            let name = req["snapshot_name"].as_str().unwrap_or("").to_owned();
            let next_idx = st.snapshots.len() + 1;
            st.snapshots.push(ApfsSnapshotInfo {
                name: name.clone(),
                uuid: format!("SNAP-UUID-{next_idx}"),
                xid: Some(100 + next_idx as u64),
                purgeable: Some(false),
            });
            return Ok(json_reply(
                200,
                json!({
                    "ok": true,
                    "dev_id": "disk4s1",
                    "snapshot_name": name,
                    "created": true
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/snapshots/mount" {
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            let device = req["device"].as_str().map(|s| s.to_owned());
            let snap_name = req["snapshot_name"].as_str().map(|s| s.to_owned());
            st.snapshot_mount_calls
                .push((device.clone(), snap_name.clone()));
            st.status.active_snapshot = snap_name.clone();
            if let Some(m) = st.status.mounts.first_mut() {
                m.active_snapshot = snap_name.clone();
                m.read_only = snap_name.is_some();
                if let Some(v) = m.volumes.first_mut() {
                    v.read_only = snap_name.is_some();
                }
            }
            return Ok(json_reply(
                202,
                json!({
                    "ok": true,
                    "state": "mounted",
                    "active_snapshot": snap_name,
                    "message": "switched"
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/unlock" {
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            let pw = req["passphrase"].as_str().unwrap_or("");
            if pw != st.unlock_password {
                return Ok(json_reply(
                    401,
                    json!({
                        "ok": false,
                        "error": "wrong_password",
                        "message": "磁盘密码错误，请重新输入"
                    }),
                ));
            }
            st.status.phase = SessionPhase::Mounted;
            st.status.state = SessionPhase::Mounted;
            if let Some(m) = st.status.mounts.first_mut() {
                m.phase = SessionPhase::Mounted;
                m.locked_devices.clear();
                m.volumes = vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some(m.mount_id.clone()),
                    target: Some(m.target.clone()),
                    mount_point: Some(m.mount_point.clone()),
                    finder_path: Some("/VaultDisk/MacSecret".to_owned()),
                    name: "MacSecret".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    uuid: "VOL-FV-1".to_owned(),
                    capacity_bytes: 500_000_000_000,
                    free_bytes: 250_000_000_000,
                    encrypted: true,
                    locked: false,
                    read_only: false,
                    mount_subpath: "/mnt/vault/MacSecret".to_owned(),
                    ..Default::default()
                }];
            }
            return Ok(json_reply(
                200,
                json!({
                    "ok": true,
                    "unlocked": true,
                    "skipped": false,
                    "device": "disk4s1",
                    "message": "已解锁"
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/mount" {
            let req: MountRequest = serde_json::from_slice(&body).unwrap();
            st.mount_requests.push(req.clone());
            let target = if req.target.is_empty() {
                "/tmp/image.dmg".to_owned()
            } else {
                req.target.clone()
            };
            let read_only =
                req.read_only.unwrap_or(false) || req.engine.as_deref() == Some("native");
            let engine = req.engine.clone().or_else(|| Some("vm".to_owned()));

            if st.retry_mount_succeeds {
                if let Some(existing) = st.status.mounts.iter_mut().find(|m| m.target == target) {
                    let existing_id = existing.mount_id.clone();
                    existing.phase = SessionPhase::Mounted;
                    existing.error = None;
                    existing.volumes = vec![MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some(existing_id.clone()),
                        target: Some(existing.target.clone()),
                        mount_point: Some(existing.mount_point.clone()),
                        finder_path: Some("/Recovered/RecoveredVol".to_owned()),
                        name: "RecoveredVol".to_owned(),
                        dev: "disk5s1".to_owned(),
                        fs_type: "apfs".to_owned(),
                        uuid: "VOL-REC-1".to_owned(),
                        capacity_bytes: 100_000_000_000,
                        free_bytes: 80_000_000_000,
                        read_only,
                        mount_subpath: "/mnt/recovered".to_owned(),
                        ..Default::default()
                    }];
                    st.status.phase = SessionPhase::Mounted;
                    st.status.state = SessionPhase::Mounted;
                    return Ok(json_reply(
                        202,
                        json!({
                            "ok": true,
                            "mount_id": existing_id,
                            "state": "mounted",
                            "message": "已重试挂载"
                        }),
                    ));
                }
            }

            let mount_id = format!("m-{}", st.status.mounts.len() + 1);
            let display_name = std::path::Path::new(&target)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("MountedImage")
                .to_owned();
            st.status.phase = SessionPhase::Mounted;
            st.status.state = SessionPhase::Mounted;
            st.status.recent_hotplug_event = None;
            st.status.mounts.push(MountedDiskEntry {
                mount_id: mount_id.clone(),
                display_name: display_name.clone(),
                target: target.clone(),
                mount_point: format!("/mnt/{mount_id}"),
                finder_root: format!("/{display_name}"),
                phase: SessionPhase::Mounted,
                read_only,
                engine,
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some(mount_id.clone()),
                    target: Some(target.clone()),
                    mount_point: Some(format!("/mnt/{mount_id}")),
                    finder_path: Some(format!("/{display_name}/MacData")),
                    name: "MacData".to_owned(),
                    dev: "disk6s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    uuid: "VOL-IMG-1".to_owned(),
                    capacity_bytes: 64_000_000_000,
                    free_bytes: 32_000_000_000,
                    read_only,
                    can_toggle_read_only: !read_only,
                    mount_subpath: format!("/mnt/{mount_id}/MacData"),
                    ..Default::default()
                }],
                ..Default::default()
            });
            return Ok(json_reply(
                202,
                json!({
                    "ok": true,
                    "mount_id": mount_id,
                    "state": "mounted",
                    "message": "已挂载"
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/unmount" {
            let req: UnmountRequest = serde_json::from_slice(&body).unwrap_or_default();
            st.unmount_requests.push(req.clone());

            if st.next_unmount_busy && !req.force {
                return Ok(json_reply(
                    409,
                    json!({
                        "ok": false,
                        "error": "mount_busy",
                        "message": "硬盘正被占用",
                        "busy_processes": [
                            { "pid": 7788, "comm": "rsync", "kind": "fd", "user": "xxnuo" }
                        ]
                    }),
                ));
            }

            if req.all {
                st.status.mounts.clear();
            } else if let Some(ref mid) = req.mount_id {
                st.status.mounts.retain(|m| &m.mount_id != mid);
            } else if let Some(ref t) = req.target {
                st.status.mounts.retain(|m| &m.target != t);
            } else {
                st.status.mounts.clear();
            }
            if st.status.mounts.is_empty() {
                st.status.phase = SessionPhase::Idle;
                st.status.state = SessionPhase::Idle;
            }
            return Ok(json_reply(
                200,
                json!({ "ok": true, "message": "安全弹出完成" }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/fsck" {
            let req: FsckVolumeRequest = serde_json::from_slice(&body).unwrap_or_default();
            st.fsck_requests.push(req.clone());
            let mount_id = req.mount_id.clone().unwrap_or_else(|| "m-1".to_owned());
            let device = req.device.clone().unwrap_or_else(|| "disk3s1".to_owned());
            if req.repair {
                if !req.confirm {
                    return Ok(json_reply(
                        400,
                        json!({
                            "ok": false,
                            "error": "bad_request",
                            "message": "离线修复需先卸载卷并写入磁盘，请显式确认 confirm=true",
                        }),
                    ));
                }
                return Ok(json_reply(
                    200,
                    json!({
                        "ok": true,
                        "mount_id": mount_id,
                        "device": device,
                        "volume_name": "Data",
                        "fs_type": "apfs",
                        "mode": "repair",
                        "clean": true,
                        "repaired": true,
                        "remounted": true,
                        "exit_code": 0,
                        "duration_ms": 1850,
                        "summary": "文件系统已成功修复，卷状态恢复正常",
                        "output": "** Checking the APFS volume superblock.\n** The volume /dev/rdisk3s1 was repaired successfully.",
                        "warning": null,
                    }),
                ));
            }
            return Ok(json_reply(
                200,
                json!({
                    "ok": true,
                    "mount_id": mount_id,
                    "device": device,
                    "volume_name": "Data",
                    "fs_type": "apfs",
                    "mode": "verify",
                    "clean": true,
                    "repaired": false,
                    "remounted": false,
                    "exit_code": 0,
                    "duration_ms": 420,
                    "summary": "文件系统体检通过，卷状态正常",
                    "output": "** Checking the container superblock.\n** The volume /dev/rdisk3s1 appears to be OK.",
                    "warning": null,
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/volumes/access" {
            let req: SetVolumeAccessRequest = serde_json::from_slice(&body).unwrap();
            st.volume_access_requests.push(req.clone());
            let mut found = None;
            for m in &mut st.status.mounts {
                if req.mount_id.as_deref().is_none_or(|id| id == m.mount_id) {
                    if m.read_only || m.engine.as_deref() == Some("native") {
                        return Ok(json_reply(
                            409,
                            json!({
                                "ok": false,
                                "error": "read_only_mode",
                                "message": "当前为只读模式，无法切换为可读写"
                            }),
                        ));
                    }
                    for v in &mut m.volumes {
                        let match_vol = req.vol_id.is_some_and(|id| v.vol_id == id)
                            || req
                                .device
                                .as_deref()
                                .is_some_and(|d| !d.is_empty() && v.dev == d);
                        if match_vol {
                            if v.fs_type.eq_ignore_ascii_case("ntfs") {
                                return Ok(json_reply(
                                    409,
                                    json!({
                                        "ok": false,
                                        "error": "format_read_only",
                                        "message": "该分区为只读格式，无法切换为可读写"
                                    }),
                                ));
                            }
                            v.read_only = req.read_only;
                            found = Some((m.mount_id.clone(), v.clone()));
                            break;
                        }
                    }
                }
            }
            if let Some((mid, vol)) = found {
                let msg = if vol.read_only {
                    format!("已将 {} 设为只读", vol.name)
                } else {
                    format!("已将 {} 设为可读写", vol.name)
                };
                return Ok(json_reply(
                    200,
                    json!({
                        "ok": true,
                        "mount_id": mid,
                        "vol_id": vol.vol_id,
                        "device": vol.dev,
                        "name": vol.name,
                        "read_only": vol.read_only,
                        "can_toggle_read_only": vol.can_toggle_read_only,
                        "message": msg
                    }),
                ));
            }
            return Ok(json_reply(
                404,
                json!({
                    "ok": false,
                    "error": "volume_not_found",
                    "message": "未找到指定分区"
                }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/system/open-folder" {
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            if let Some(p) = req["path"].as_str() {
                st.opened_paths.push(p.to_owned());
            }
            return Ok(json_reply(200, json!({ "ok": true, "message": "opened" })));
        }

        if method == "POST" && path_and_query == "/api/v1/idle/sleep" {
            st.sleep_calls += 1;
            st.status.auto_slept = true;
            st.status.resources.vm_running = false;
            st.status.resources.memory_rss_bytes = 0;
            return Ok(json_reply(
                200,
                json!({ "ok": true, "message": "slept" }),
            ));
        }

        if method == "POST" && path_and_query == "/api/v1/settings/idle" {
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            let secs = req["idle_timeout_secs"].as_u64().unwrap_or(300);
            st.status.idle_timeout_secs = secs;
            return Ok(json_reply(
                200,
                json!({ "ok": true, "idle_timeout_secs": secs }),
            ));
        }

        Err(format!("unexpected mock request: {method} {path_and_query}"))
    }

    fn open_path(&self, path: &str) -> Result<(), String> {
        self.state.lock().unwrap().opened_paths.push(path.to_owned());
        Ok(())
    }

    fn backend_mode(&self) -> BackendMode {
        if self.state.lock().unwrap().reconnected_to_daemon {
            BackendMode::Daemon
        } else {
            BackendMode::InProcess
        }
    }

    fn try_reconnect_daemon(&self) -> Result<bool, String> {
        let mut st = self.state.lock().unwrap();
        st.reconnect_calls += 1;
        if st.reconnect_succeeds {
            st.reconnected_to_daemon = true;
            for d in &mut st.disks.disks {
                d.access_denied = false;
                d.has_apple_fs = true;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[test]
fn e2e_encrypted_drive_wrong_password_then_unlock_success() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        unlock_password: "correct-mac-password".to_owned(),
        status: WebSessionSnapshot {
            phase: SessionPhase::Locked,
            state: SessionPhase::Locked,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-fv".to_owned(),
                display_name: "VaultDisk".to_owned(),
                target: "/dev/sdc".to_owned(),
                mount_point: "/mnt/vault".to_owned(),
                phase: SessionPhase::Locked,
                locked_devices: vec!["disk4s1".to_owned()],
                volumes: vec![MountedVolumeStatus {
                    vol_id: 0,
                    mount_id: Some("m-fv".to_owned()),
                    name: "MacSecret".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    encrypted: true,
                    locked: true,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, _state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:硬盘已加密，请输入密码").unwrap();

    // 1. Enter wrong password -> verify inline error and still locked.
    app.type_text("text:请输入你在 Mac 上设置的磁盘密码", "wrong-pass")
        .unwrap();
    app.press("text:解锁硬盘").unwrap();
    app.wait_for("text:磁盘密码错误，请重新输入").unwrap();
    app.wait_for("text:硬盘已加密，请输入密码").unwrap();

    // 2. Clear and enter correct password -> verify unlocked mounted volume renders.
    app.clear("text:wrong-pass").unwrap();
    app.type_text("text:请输入你在 Mac 上设置的磁盘密码", "correct-mac-password")
        .unwrap();
    app.press("text:解锁硬盘").unwrap();
    app.wait_for("text:MacSecret").unwrap();
    app.wait_for("text:安全弹出").unwrap();
}

#[test]
fn e2e_disk_image_mount_open_folder_and_safe_eject_lifecycle() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            desktop_gui: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    // Use Web environment so "选择镜像文件" opens the path input modal directly.
    let mut app = start_ui(Os::Web, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:选择镜像文件").unwrap();
    app.press("text:选择镜像文件").unwrap();
    app.wait_for("text:挂载磁盘镜像").unwrap();

    // Type .dmg path -> automatically locked to Read-Only mode -> submits read_only=true, engine=auto.
    app.type_text("text:/macos-disk\\.dmg/", "/data/backup.dmg")
        .unwrap();
    app.wait_for("text:只读模式（开源 Rust 只读驱动：内存占用低，打开迅速，仅查看和拷贝文件）。")
        .unwrap();
    app.wait_for("text:当前镜像格式（.dmg / .iso / .cdr）仅支持只读挂载，已自动锁定为只读模式。")
        .unwrap();
    // Clicking disabled 读写模式 must keep Read-Only locked.
    let _ = app.press("role:radio[读写模式] >> nth=0");
    app.press("text:挂载镜像").unwrap();

    // Verify mounted disk view & mount request payload.
    app.wait_for("text:MacData").unwrap();
    {
        let st = state.lock().unwrap();
        assert_eq!(st.mount_requests.len(), 1);
        assert_eq!(st.mount_requests[0].target, "/data/backup.dmg");
        assert_eq!(st.mount_requests[0].engine.as_deref(), Some("auto"));
        assert_eq!(st.mount_requests[0].read_only, Some(true));
    }

    // Click "打开" on volume row -> verify open-folder request recorded (async backend call).
    app.press("text:打开").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        app.settle();
        if !state.lock().unwrap().opened_paths.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected open-folder path to be triggered"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Safe eject -> confirm modal -> returns to idle empty state.
    app.press("text:安全弹出").unwrap();
    app.wait_for("text:确认安全弹出硬盘？").unwrap();
    app.press("text:确认弹出").unwrap();
    app.wait_for("text:选择镜像文件").unwrap();
    assert_eq!(state.lock().unwrap().unmount_requests.len(), 1);
}

#[test]
fn e2e_mount_mode_ro_rw_and_readonly_image_lock() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Web, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:选择镜像文件").unwrap();
    app.press("text:选择镜像文件").unwrap();
    app.wait_for("text:挂载磁盘镜像").unwrap();

    // 1. Writable image path defaults to Read-Only mode (read_only=true, engine=auto).
    app.type_text("text:/macos-disk\\.dmg/", "/data/work.img")
        .unwrap();
    app.wait_for("text:只读模式（开源 Rust 只读驱动：内存占用低，打开迅速，仅查看和拷贝文件）。")
        .unwrap();
    app.press("text:挂载镜像").unwrap();
    app.wait_for("text:MacData").unwrap();
    {
        let st = state.lock().unwrap();
        assert_eq!(st.mount_requests.len(), 1);
        assert_eq!(st.mount_requests[0].target, "/data/work.img");
        assert_eq!(st.mount_requests[0].read_only, Some(true));
        assert_eq!(st.mount_requests[0].engine.as_deref(), Some("auto"));
    }

    // Dismiss floating toast, open modal again, switch to Read-Write (read_only=false, engine=vm).
    app.wait_for("text:已挂载").unwrap();
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone("text:已挂载", Duration::from_millis(500))
        .unwrap();

    app.wait_for("text:+ 挂载镜像文件").unwrap();
    app.press("text:+ 挂载镜像文件").unwrap();
    app.wait_for("text:挂载磁盘镜像").unwrap();
    app.clear("text:/work\\.img/").unwrap();
    app.type_text("text:/macos-disk\\.dmg/", "/data/rw-disk.img")
        .unwrap();
    app.press("role:radio[读写模式] >> nth=0").unwrap();
    app.wait_for("text:读写模式（原版 macOS 完整驱动：安全但内存占用稍高，支持完整文件读写）。")
        .unwrap();
    app.press("text:挂载镜像").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().mount_requests.len() < 2 && std::time::Instant::now() < deadline {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let st = state.lock().unwrap();
        assert_eq!(st.mount_requests.len(), 2);
        assert_eq!(st.mount_requests[1].target, "/data/rw-disk.img");
        assert_eq!(st.mount_requests[1].read_only, Some(false));
        assert_eq!(st.mount_requests[1].engine.as_deref(), Some("vm"));
    }

    // 3. Entering a .dmg path while RW was previously chosen automatically locks back to Read-Only.
    app.wait_for("text:已挂载").unwrap();
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone("text:已挂载", Duration::from_millis(500))
        .unwrap();

    app.press("text:+ 挂载镜像文件").unwrap();
    app.wait_for("text:挂载磁盘镜像").unwrap();
    app.clear("text:/rw-disk\\.img/").unwrap();
    app.type_text("text:/macos-disk\\.dmg/", "/data/readonly.dmg")
        .unwrap();
    app.wait_for("text:当前镜像格式（.dmg / .iso / .cdr）仅支持只读挂载，已自动锁定为只读模式。")
        .unwrap();
    let _ = app.press("role:radio[读写模式] >> nth=0");
    app.press("text:挂载镜像").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().mount_requests.len() < 3 && std::time::Instant::now() < deadline {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let st = state.lock().unwrap();
        assert_eq!(st.mount_requests.len(), 3);
        assert_eq!(st.mount_requests[2].target, "/data/readonly.dmg");
        assert_eq!(st.mount_requests[2].read_only, Some(true));
        assert_eq!(st.mount_requests[2].engine.as_deref(), Some("auto"));
    }
}

#[test]
fn e2e_apfs_snapshots_create_mount_and_return_to_live_volume() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        snapshots: vec![ApfsSnapshotInfo {
            name: "com.apple.os.update-001".to_owned(),
            uuid: "SNAP-001".to_owned(),
            xid: Some(42),
            purgeable: Some(false),
        }],
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-apfs".to_owned(),
                display_name: "ApfsMain".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/apfs".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: false,
                engine: Some("vm".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-apfs".to_owned()),
                    name: "MacHD".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    uuid: "VOL-APFS-1".to_owned(),
                    capacity_bytes: 256_000_000_000,
                    free_bytes: 128_000_000_000,
                    mount_subpath: "/mnt/apfs/MacHD".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:MacHD").unwrap();

    // Select the APFS volume in the sidebar to open volume detail with APFS Snapshots panel.
    app.press("text:MacHD >> nth=0").unwrap();
    app.wait_for("text:APFS 快照").unwrap();
    app.press("text:APFS 快照").unwrap();
    app.wait_for("text:com.apple.os.update-001").unwrap();

    // Create a new APFS snapshot via input + button.
    app.type_text("text:新快照名称", "pre-upgrade-snap").unwrap();
    app.press("text:创建快照").unwrap();
    app.wait_for("text:pre-upgrade-snap").unwrap();

    // Mount the first snapshot read-only -> verify snapshot mode warning banner appears.
    app.press("text:只读挂载 >> nth=0").unwrap();
    app.press("text:ApfsMain >> nth=0").unwrap();
    app.wait_for("text:切回实时可读写卷").unwrap();

    // Return to live RW volume.
    app.press("text:切回实时可读写卷").unwrap();
    app.wait_for_gone("text:切回实时可读写卷", Duration::from_secs(2))
        .unwrap();

    let calls = &state.lock().unwrap().snapshot_mount_calls;
    assert_eq!(calls.len(), 2);
    assert!(calls[0].1.is_some());
    assert_eq!(calls[1].1, None);
}

#[test]
fn e2e_multidisk_switching_hotplug_banner_and_eject_all() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            recent_hotplug_event: Some(HotplugPromptEvent {
                seq: 1,
                device: "/dev/sdd".to_owned(),
                model: "Samsung T7".to_owned(),
                size_bytes: 1_000_000_000_000,
                has_apple_fs: true,
                fs_summary: "APFS".to_owned(),
                detected_at_ms: 1_700_000_000_000,
            }),
            mounts: vec![
                MountedDiskEntry {
                    mount_id: "m-1".to_owned(),
                    display_name: "DiskAlpha".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/alpha".to_owned(),
                    phase: SessionPhase::Mounted,
                    volumes: vec![MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-1".to_owned()),
                        name: "AlphaVol".to_owned(),
                        dev: "disk4s1".to_owned(),
                        fs_type: "apfs".to_owned(),
                        mount_subpath: "/mnt/alpha/AlphaVol".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                MountedDiskEntry {
                    mount_id: "m-2".to_owned(),
                    display_name: "DiskBeta".to_owned(),
                    target: "/dev/sdc".to_owned(),
                    mount_point: "/mnt/beta".to_owned(),
                    phase: SessionPhase::Mounted,
                    volumes: vec![MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-2".to_owned()),
                        name: "BetaVol".to_owned(),
                        dev: "disk5s1".to_owned(),
                        fs_type: "hfs".to_owned(),
                        mount_subpath: "/mnt/beta/BetaVol".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:DiskAlpha").unwrap();
    app.wait_for("text:DiskBeta").unwrap();
    app.wait_for("text:全部弹出").unwrap();

    // Hotplug banner shows "只读挂载" -> click to mount Samsung T7 read-only.
    app.wait_for("text:立即挂载").unwrap();
    app.press("text:只读挂载").unwrap();
    app.wait_for("text:sdd").unwrap();
    {
        let st = state.lock().unwrap();
        assert_eq!(st.mount_requests.len(), 1);
        assert_eq!(st.mount_requests[0].target, "/dev/sdd");
        assert_eq!(st.mount_requests[0].read_only, Some(true));
    }

    // Switch sidebar to DiskBeta -> detail shows BetaVol.
    app.press("text:DiskBeta >> nth=0").unwrap();
    app.wait_for("text:BetaVol").unwrap();

    // Dismiss the floating "已挂载" toast over the header so top-bar "全部弹出" is clickable.
    app.wait_for("text:已挂载").unwrap();
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone("text:已挂载", Duration::from_millis(500))
        .unwrap();

    // Top-bar Eject All -> confirm -> clears all mounts.
    app.press("text:全部弹出").unwrap();
    app.wait_for("text:确认弹出全部硬盘？").unwrap();
    app.press("role:button[全部弹出] >> nth=0").unwrap();
    app.wait_for("text:选择镜像文件").unwrap();
    assert!(
        state
            .lock()
            .unwrap()
            .unmount_requests
            .iter()
            .any(|r| r.all)
    );
}

#[test]
fn e2e_error_retry_and_busy_force_eject_escalation() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        retry_mount_succeeds: true,
        next_unmount_busy: true,
        status: WebSessionSnapshot {
            phase: SessionPhase::Error,
            state: SessionPhase::Error,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-err".to_owned(),
                display_name: "FlakyDisk".to_owned(),
                target: "/dev/sde".to_owned(),
                mount_point: "/mnt/flaky".to_owned(),
                phase: SessionPhase::Error,
                error: Some("临时通信超时".to_owned()),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:挂载失败").unwrap();
    app.wait_for("text:临时通信超时").unwrap();

    // 1. Click "重试挂载" -> transitions to Mounted with RecoveredVol.
    app.press("text:重试挂载").unwrap();
    app.wait_for("text:RecoveredVol").unwrap();

    // 2. Attempt safe eject -> 409 busy dialog shows PID 7788 rsync -> escalate to force eject.
    app.press("text:安全弹出").unwrap();
    app.wait_for("text:确认安全弹出硬盘？").unwrap();
    app.press("text:确认弹出").unwrap();
    app.wait_for("text:硬盘正被程序占用").unwrap();
    app.wait_for("text:rsync").unwrap();

    app.press("text:强制弹出").unwrap();
    app.wait_for("text:确认强制弹出？").unwrap();
    app.press("text:仍然强制弹出").unwrap();
    app.wait_for("text:选择镜像文件").unwrap();

    let reqs = &state.lock().unwrap().unmount_requests;
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[0].force);
    assert!(reqs[1].force);
}

#[test]
fn e2e_windows_os_english_locale_and_responsive_viewport_layout() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            desktop_gui: true,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-win".to_owned(),
                display_name: "MacWinDrive".to_owned(),
                target: r"\\.\PhysicalDrive2".to_owned(),
                mount_point: r"M:\".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("native".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-win".to_owned()),
                    name: "Macintosh HD".to_owned(),
                    dev: "disk2s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    read_only: true,
                    mount_subpath: r"M:\".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, _state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Windows, "en-US", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:MacWinDrive").unwrap();
    app.wait_for("text:Macintosh HD").unwrap();
    app.wait_for("text:Safely Eject").unwrap();
    app.wait_for("text:M:\\").unwrap();

    // Verify sidebar and detail header sit side-by-side without horizontal overlap.
    let sidebar_rect = app
        .screen()
        .layout("text:AnyMacFS")
        .unwrap()
        .expect("sidebar brand rect");
    let eject_rect = app
        .screen()
        .layout("text:Safely Eject")
        .unwrap()
        .expect("eject button rect");
    assert!(
        eject_rect.bounds.origin.x.0
            > sidebar_rect.bounds.origin.x.0 + sidebar_rect.bounds.size.width.0,
        "detail action button must not overlap sidebar: sidebar={:?}, eject={:?}",
        sidebar_rect.bounds,
        eject_rect.bounds
    );

    // Resize to compact desktop viewport (840x580) and verify controls remain visible and non-overlapping.
    app.set_viewport(Viewport::new(px(840.0), px(580.0)))
        .unwrap();
    app.settle();
    let compact_sidebar = app
        .screen()
        .layout("text:AnyMacFS")
        .unwrap()
        .expect("compact sidebar");
    let compact_eject = app
        .screen()
        .layout("text:Safely Eject")
        .unwrap()
        .expect("compact eject");
    assert!(compact_eject.bounds.origin.x.0 > compact_sidebar.bounds.origin.x.0);
    assert!(
        compact_eject.bounds.origin.x.0 + compact_eject.bounds.size.width.0 <= 845.0,
        "eject button clipped off compact viewport: {:?}",
        compact_eject.bounds
    );
}

#[test]
fn e2e_unmounted_multi_partition_ro_lock_and_rw_toggle_mount() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            default_engine: Some("auto".to_owned()),
            idle_timeout_secs: 300,
            ..Default::default()
        },
        disks: DiskListResult {
            disks: vec![HostDiskInfo {
                path: "/dev/sdb".to_owned(),
                model: "MultiPartSSD".to_owned(),
                size_bytes: 1_000_000_000_000,
                usb_external: true,
                has_apple_fs: true,
                partitions: vec![
                    HostPartitionInfo {
                        index: 1,
                        name: "EFI".to_owned(),
                        type_guid: "C12A7328-F81F-11D2-BA4B-00A0C93EC93B".to_owned(),
                        fs_type: "EFI".to_owned(),
                        start_lba: 40,
                        size_bytes: 200_000_000,
                        encrypted: false,
                    },
                    HostPartitionInfo {
                        index: 2,
                        name: "MacData".to_owned(),
                        fs_type: "apfs".to_owned(),
                        start_lba: 409640,
                        size_bytes: 500_000_000_000,
                        encrypted: false,
                        ..Default::default()
                    },
                    HostPartitionInfo {
                        index: 3,
                        name: "SharedExfat".to_owned(),
                        fs_type: "exfat".to_owned(),
                        start_lba: 1000000,
                        size_bytes: 300_000_000_000,
                        encrypted: false,
                        ..Default::default()
                    },
                    HostPartitionInfo {
                        index: 4,
                        name: "WinNTFS".to_owned(),
                        fs_type: "ntfs".to_owned(),
                        start_lba: 2000000,
                        size_bytes: 200_000_000_000,
                        encrypted: false,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            guest_disks: None,
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:MultiPartSSD").unwrap();
    app.wait_for("text:读写状态").unwrap();
    app.wait_for("role:switch[MacData 读写状态]").unwrap();
    app.wait_for("role:switch[SharedExfat 读写状态]").unwrap();
    app.wait_for("role:switch[WinNTFS 读写状态]").unwrap();
    // EFI partition is non-mountable so it renders "-" instead of a switch.
    assert!(!app.screen().matches("role:switch[EFI 读写状态]").unwrap_or(false));

    // In default Read-Only mode, partition switches are locked to Read-Only (clicking has no effect).
    let _ = app.press("role:switch[MacData 读写状态]");
    let _ = app.press("role:switch[SharedExfat 读写状态]");
    app.settle();
    assert!(!app.screen().texts().iter().any(|t| *t == "读写"));

    // Switch disk mount mode to Read-Write -> APFS & exFAT become RW, NTFS stays locked RO.
    app.press("role:radio[读写模式]").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while app.screen().texts().iter().filter(|t| **t == "读写").count() != 2
        && std::time::Instant::now() < deadline
    {
        app.settle();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        app.screen().texts().iter().filter(|t| **t == "读写").count(),
        2
    );
    let _ = app.press("role:switch[WinNTFS 读写状态]");
    app.settle();
    assert_eq!(
        app.screen().texts().iter().filter(|t| **t == "读写").count(),
        2
    );

    // Toggle SharedExfat (partition 3) individually to Read-Only.
    app.press("role:switch[SharedExfat 读写状态]").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while app.screen().texts().iter().filter(|t| **t == "读写").count() != 1
        && std::time::Instant::now() < deadline
    {
        app.settle();
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        app.screen().texts().iter().filter(|t| **t == "读写").count(),
        1
    );

    // Mount drive -> verify /api/v1/mount carries read_only_partitions: [3].
    app.press("text:挂载硬盘").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().mount_requests.is_empty() && std::time::Instant::now() < deadline {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = state.lock().unwrap();
    assert_eq!(st.mount_requests.len(), 1);
    assert_eq!(st.mount_requests[0].target, "/dev/sdb");
    assert_eq!(st.mount_requests[0].read_only, Some(false));
    assert_eq!(st.mount_requests[0].engine.as_deref(), Some("vm"));
    assert_eq!(st.mount_requests[0].read_only_partitions, vec![3]);
}

#[test]
fn e2e_mounted_multi_volume_access_toggle_rw_and_ro_lock() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            mounts: vec![
                MountedDiskEntry {
                    mount_id: "m-rw".to_owned(),
                    display_name: "RwDisk".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/rw".to_owned(),
                    phase: SessionPhase::Mounted,
                    read_only: false,
                    engine: Some("vm".to_owned()),
                    volumes: vec![
                        MountedVolumeStatus {
                            vol_id: 1,
                            mount_id: Some("m-rw".to_owned()),
                            name: "WorkAPFS".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            read_only: false,
                            can_toggle_read_only: true,
                            capacity_bytes: 200_000_000_000,
                            free_bytes: 100_000_000_000,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 2,
                            mount_id: Some("m-rw".to_owned()),
                            name: "ArchiveExfat".to_owned(),
                            dev: "disk4s2".to_owned(),
                            fs_type: "exfat".to_owned(),
                            read_only: false,
                            can_toggle_read_only: true,
                            capacity_bytes: 100_000_000_000,
                            free_bytes: 50_000_000_000,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 3,
                            mount_id: Some("m-rw".to_owned()),
                            name: "WinNTFS".to_owned(),
                            dev: "disk4s3".to_owned(),
                            fs_type: "ntfs".to_owned(),
                            read_only: true,
                            can_toggle_read_only: false,
                            capacity_bytes: 80_000_000_000,
                            free_bytes: 40_000_000_000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
                MountedDiskEntry {
                    mount_id: "m-ro".to_owned(),
                    display_name: "RoDisk".to_owned(),
                    target: "/dev/sdc".to_owned(),
                    mount_point: "/mnt/ro".to_owned(),
                    phase: SessionPhase::Mounted,
                    read_only: true,
                    engine: Some("native".to_owned()),
                    volumes: vec![MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-ro".to_owned()),
                        name: "ReadOnlyHD".to_owned(),
                        dev: "disk5s1".to_owned(),
                        fs_type: "apfs".to_owned(),
                        read_only: true,
                        can_toggle_read_only: false,
                        capacity_bytes: 120_000_000_000,
                        free_bytes: 60_000_000_000,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:RwDisk").unwrap();
    app.wait_for("role:switch[ArchiveExfat 读写状态]").unwrap();

    // 1. Toggle ArchiveExfat from RW to RO in the mounted volumes table.
    app.press("role:switch[ArchiveExfat 读写状态]").unwrap();
    app.wait_for("text:已将 ArchiveExfat 设为只读").unwrap();
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone("text:已将 ArchiveExfat 设为只读", Duration::from_millis(500))
        .unwrap();

    // Clicking disabled NTFS switch must not send a request.
    let _ = app.press("role:switch[WinNTFS 读写状态]");
    app.settle();

    // 2. Navigate to ArchiveExfat volume detail and toggle back to RW.
    app.press("text:ArchiveExfat >> nth=0").unwrap();
    app.wait_for("role:switch[ArchiveExfat 读写状态]").unwrap();
    app.press("role:switch[ArchiveExfat 读写状态]").unwrap();
    app.wait_for("text:已将 ArchiveExfat 设为可读写").unwrap();
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone("text:已将 ArchiveExfat 设为可读写", Duration::from_millis(500))
        .unwrap();

    // 3. Switch to Read-Only mode disk -> switch is locked RO and sends no access request.
    app.press("text:RoDisk").unwrap();
    app.wait_for("role:switch[ReadOnlyHD 读写状态]").unwrap();
    let _ = app.press("role:switch[ReadOnlyHD 读写状态]");
    app.settle();

    let st = state.lock().unwrap();
    assert_eq!(st.volume_access_requests.len(), 2);
    assert_eq!(st.volume_access_requests[0].mount_id.as_deref(), Some("m-rw"));
    assert_eq!(st.volume_access_requests[0].vol_id, Some(2));
    assert_eq!(st.volume_access_requests[0].device.as_deref(), Some("disk4s2"));
    assert!(st.volume_access_requests[0].read_only);
    assert!(!st.volume_access_requests[1].read_only);
}

#[cfg(all(target_os = "linux", feature = "native-engine"))]
#[test]
fn e2e_real_native_engine_closed_loop_settings_and_mount_validation() {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use anymacfs::{InProcessRequest, NativeEngineHandle, NativeEngineOptions};

    struct RealEngineAdapter {
        handle: Mutex<Option<NativeEngineHandle>>,
    }

    impl NativeBackend for RealEngineAdapter {
        fn request(
            &self,
            method: &str,
            path_and_query: &str,
            body: Vec<u8>,
        ) -> Result<BackendReply, String> {
            let guard = self.handle.lock().unwrap();
            let handle = guard.as_ref().ok_or_else(|| "engine stopped".to_owned())?;
            let reply = handle.call_in_process_sync(InProcessRequest {
                method: method.to_owned(),
                path_and_query: path_and_query.to_owned(),
                body,
            });
            Ok(BackendReply {
                status: reply.status,
                content_type: reply.content_type,
                body: reply.body,
            })
        }

        fn shutdown(&self) {
            if let Some(h) = self.handle.lock().unwrap().take() {
                h.shutdown();
            }
        }
    }

    let _guard = BackendGuard::acquire();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(".tmp")
        .join(format!("ui-real-engine-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&tmp_dir).unwrap();

    // Prepare a synthetic AES-encrypted QCOW2 image that the real backend rejects cleanly.
    let fake_qcow2 = tmp_dir.join("unsupported.qcow2");
    let mut qcow2_bytes = vec![0u8; 4096];
    qcow2_bytes[0..4].copy_from_slice(b"QFI\xfb");
    qcow2_bytes[4..8].copy_from_slice(&3u32.to_be_bytes());
    qcow2_bytes[32..36].copy_from_slice(&1u32.to_be_bytes());
    fs::write(&fake_qcow2, &qcow2_bytes).unwrap();

    let engine = NativeEngineHandle::start_with_options(NativeEngineOptions {
        cache_dir: Some(tmp_dir.join("cache")),
        run_dir: Some(tmp_dir.join("run")),
        mount_point: Some(tmp_dir.join("mnt")),
        assets_dir: None,
        idle_timeout_secs: Some(300),
    })
    .expect("start real NativeEngineHandle");

    let adapter = Arc::new(RealEngineAdapter {
        handle: Mutex::new(Some(engine)),
    });
    register_native_backend(Arc::clone(&adapter) as Arc<dyn NativeBackend>);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:AnyMacFS").unwrap();
    app.wait_for("text:选择镜像文件").unwrap();

    // 1. Open Settings -> switch idle timeout to 15 minutes -> persists in real NativeEngineHandle!
    app.press("text:设置与日志").unwrap();
    app.wait_for("text:15 分钟").unwrap();
    app.press("role:radio[15 分钟]").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut persisted = 0u64;
    while std::time::Instant::now() < deadline {
        app.settle();
        let status_reply = adapter
            .request("GET", "/api/v1/status", Vec::new())
            .expect("real engine status");
        let status_json: Value = serde_json::from_slice(&status_reply.body).unwrap();
        persisted = status_json["idle_timeout_secs"].as_u64().unwrap_or(0);
        if persisted == 900 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(persisted, 900);

    // Return from Settings and dismiss the settings-updated toast before opening mount modal.
    app.press("text:返回").unwrap();
    app.wait_for("text:自动释放设置已更新: 15 分钟").unwrap();
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone(
        "text:自动释放设置已更新: 15 分钟",
        Duration::from_millis(500),
    )
    .unwrap();

    // 2. Pick synthetic encrypted QCOW2 via native file picker -> defaults to Read-Only mode ->
    //    submit -> real engine rejects unsupported format cleanly -> UI displays real backend error!
    app.on_open_dialog(vec![fake_qcow2.clone()]).unwrap();
    app.press("text:磁盘镜像").unwrap();
    app.wait_for("text:+ 挂载镜像文件").unwrap();
    app.press("text:+ 挂载镜像文件").unwrap();
    app.wait_for("text:挂载磁盘镜像").unwrap();
    app.wait_for("role:radio[只读模式] >> nth=0").unwrap();
    app.press("text:挂载镜像").unwrap();

    wait_for_any(&mut app, &["text:/QCOW2/"]);

    // 3. Close modal cleanly.
    app.press("text:取消").unwrap();
    app.wait_for_gone("text:挂载磁盘镜像", Duration::from_secs(2))
        .unwrap();

    adapter.shutdown();
    let _ = fs::remove_dir_all(&tmp_dir);
}

#[test]
fn e2e_settings_vm_running_true_with_empty_mounts_displays_running() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            resources: ResourceUsageSnapshot {
                vm_running: true,
                cpu_pct_x10: 25,
                memory_rss_bytes: 512 * 1024 * 1024,
                memory_total_bytes: 8 * 1024 * 1024 * 1024,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, _state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:设置与日志").unwrap();
    app.press("text:设置与日志").unwrap();
    app.wait_for("text:运行中（待机）").unwrap();
}

#[test]
fn e2e_mounted_volume_can_toggle_read_only_false_locks_switch() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-lock".to_owned(),
                display_name: "VmLockedDisk".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/lock".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: false,
                engine: Some("vm".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-lock".to_owned()),
                    name: "LockedApfs".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    read_only: true,
                    can_toggle_read_only: false,
                    capacity_bytes: 100_000_000_000,
                    free_bytes: 50_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("role:switch[LockedApfs 读写状态]").unwrap();
    app.wait_for("text:固定只读").unwrap();
    let _ = app.press("role:switch[LockedApfs 读写状态]");
    app.settle();
    assert!(
        state.lock().unwrap().volume_access_requests.is_empty(),
        "switch with can_toggle_read_only=false must not send access requests"
    );
}

#[test]
fn e2e_native_engine_allows_ro_apfs_snapshot_browse_and_disables_create() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-native".to_owned(),
                display_name: "NativeApfsDisk".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/native".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("native".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-native".to_owned()),
                    name: "NativeVol".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    read_only: true,
                    can_toggle_read_only: false,
                    capacity_bytes: 100_000_000_000,
                    free_bytes: 50_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        snapshots: vec![ApfsSnapshotInfo {
            name: "manual-ro-snap-1".to_owned(),
            uuid: "SNAP-RO-1".to_owned(),
            xid: Some(77),
            purgeable: Some(false),
        }],
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:NativeVol").unwrap();
    app.press("text:NativeVol >> nth=0").unwrap();
    app.wait_for("text:文件系统").unwrap();
    app.wait_for("text:APFS 快照").unwrap();
    app.press("text:APFS 快照").unwrap();
    app.wait_for("text:manual-ro-snap-1").unwrap();
    // Creating a new snapshot must be disabled under native Rust RO mode.
    assert!(
        app.press("text:创建快照").is_err(),
        "Create Snapshot button must be disabled under native Rust RO engine"
    );
    app.settle();
    assert_eq!(
        state.lock().unwrap().snapshots.len(),
        1,
        "Create Snapshot must not create any snapshot under native Rust RO engine"
    );
    // Mounting an existing snapshot read-only works seamlessly.
    app.press("text:只读挂载").unwrap();
    app.settle();
    assert_eq!(
        state.lock().unwrap().snapshot_mount_calls,
        vec![(Some("disk4s1".to_owned()), Some("manual-ro-snap-1".to_owned()))],
        "Native RO engine should be able to mount existing APFS snapshots read-only"
    );
}

#[test]
fn e2e_hotplug_mount_now_respects_default_readonly_policy() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            default_engine: Some("auto".to_owned()),
            idle_timeout_secs: 300,
            recent_hotplug_event: Some(HotplugPromptEvent {
                seq: 10,
                device: "/dev/sde".to_owned(),
                model: "HotplugSSD".to_owned(),
                size_bytes: 500_000_000_000,
                has_apple_fs: true,
                fs_summary: "APFS".to_owned(),
                detected_at_ms: 1_700_000_000_000,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    app.wait_for("text:立即挂载").unwrap();
    app.press("text:立即挂载").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().mount_requests.is_empty() && std::time::Instant::now() < deadline {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = state.lock().unwrap();
    assert_eq!(st.mount_requests.len(), 1);
    assert_eq!(st.mount_requests[0].target, "/dev/sde");
    assert_eq!(st.mount_requests[0].read_only, Some(true));
    assert_eq!(st.mount_requests[0].engine.as_deref(), Some("auto"));
}

#[test]
fn e2e_per_disk_system_unlock_and_daemon_hot_reconnect() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        reconnect_succeeds: true,
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            ..Default::default()
        },
        disks: DiskListResult {
            disks: vec![
                HostDiskInfo {
                    path: "/dev/sdb".to_owned(),
                    model: "NeedDaemonUSB".to_owned(),
                    size_bytes: 512_000_000_000,
                    usb_external: true,
                    access_denied: true,
                    ..Default::default()
                },
                HostDiskInfo {
                    path: "/dev/nvme0n1".to_owned(),
                    model: "SysDiskA".to_owned(),
                    size_bytes: 1_000_000_000_000,
                    is_system_disk: true,
                    mounted_on_host: true,
                    ..Default::default()
                },
                HostDiskInfo {
                    path: "/dev/nvme1n1".to_owned(),
                    model: "SysDiskB".to_owned(),
                    size_bytes: 1_000_000_000_000,
                    is_system_disk: true,
                    mounted_on_host: true,
                    ..Default::default()
                },
            ],
            guest_disks: None,
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(680.0)));
    // 1. Access-denied external disk shows Reconnect Service button -> clicking reconnects and clears banner.
    app.wait_for("text:NeedDaemonUSB").unwrap();
    app.wait_for("text:重连后台服务").unwrap();
    app.press("text:重连后台服务").unwrap();
    app.wait_for("text:已连接后台守护服务，正在刷新磁盘列表")
        .unwrap();
    app.wait_for_gone("text:重连后台服务", Duration::from_secs(2))
        .unwrap();
    assert_eq!(state.lock().unwrap().reconnect_calls, 1);

    // Dismiss floating toast before navigating system disks.
    app.press("role:button[Dismiss notification]").unwrap();
    app.wait_for_gone(
        "text:已连接后台守护服务，正在刷新磁盘列表",
        Duration::from_millis(500),
    )
    .unwrap();

    // 2. Expand system disks -> unlock SysDiskA -> SysDiskB remains locked!
    app.press("text:其他非 Mac 磁盘 (2)").unwrap();
    app.wait_for("text:SysDiskA").unwrap();
    app.press("text:SysDiskA").unwrap();
    app.wait_for("text:解除保护锁").unwrap();
    app.press("text:解除保护锁").unwrap();
    app.wait_for("text:已解锁").unwrap();

    app.press("text:SysDiskB").unwrap();
    app.wait_for("text:已锁定").unwrap();
    assert!(!app.screen().matches("text:已解锁").unwrap_or(false));
}

#[test]
fn tray_popup_title_matcher_accepts_zh_and_en() {
    assert!(anymacfs_ui::tray::is_tray_popup_title("AnyMacFS 快捷面板"));
    assert!(anymacfs_ui::tray::is_tray_popup_title("AnyMacFS Quick Panel"));
    assert!(!anymacfs_ui::tray::is_tray_popup_title("AnyMacFS"));
}

#[test]
fn e2e_settings_service_status_card_log_filters_and_diagnostics_copy() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        reconnect_succeeds: true,
        logs: vec![
            "INFO engine booted cleanly".to_owned(),
            "WARN high latency on /dev/sdb".to_owned(),
            "ERROR failed to open raw device".to_owned(),
        ],
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            effective_uid: 1000,
            runtime_mode: "native".to_owned(),
            ..Default::default()
        },
        disks: DiskListResult {
            disks: vec![HostDiskInfo {
                path: "/dev/sdb".to_owned(),
                model: "TestMacDrive".to_owned(),
                size_bytes: 256_000_000_000,
                usb_external: true,
                access_denied: true,
                ..Default::default()
            }],
            guest_disks: None,
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(760.0)));
    app.wait_for("text:设置与日志").unwrap();
    app.press("text:设置与日志").unwrap();

    // 1. Background service status card renders InProcess + Limited Privileges + Reconnect Service button.
    app.wait_for("text:后台服务与连接状态").unwrap();
    app.wait_for("text:本地兼容引擎").unwrap();
    app.wait_for("text:权限受限").unwrap();
    app.wait_for("text:重连后台服务").unwrap();

    // Clicking Reconnect Service switches badge to Privileged Background Service.
    app.press("text:重连后台服务").unwrap();
    app.wait_for("text:特权后台守护服务").unwrap();
    assert_eq!(state.lock().unwrap().reconnect_calls, 1);

    // 2. Logs section shows all 3 lines initially, filters down to Warn & Error on toggle.
    app.wait_for("text:INFO engine booted cleanly").unwrap();
    app.wait_for("text:WARN high latency on /dev/sdb").unwrap();
    app.wait_for("text:ERROR failed to open raw device").unwrap();

    app.press("text:仅警告与错误").unwrap();
    app.wait_for_gone("text:INFO engine booted cleanly", Duration::from_secs(2))
        .unwrap();
    app.wait_for("text:WARN high latency on /dev/sdb").unwrap();
    app.wait_for("text:ERROR failed to open raw device").unwrap();

    // 3. Keyword filter + Clear button restores warn/error list.
    app.type_text("text:关键字过滤", "latency").unwrap();
    app.wait_for_gone("text:ERROR failed to open raw device", Duration::from_secs(2))
        .unwrap();
    app.wait_for("text:WARN high latency on /dev/sdb").unwrap();
    app.wait_for("text:清空").unwrap();
    app.press("text:清空").unwrap();
    app.wait_for("text:ERROR failed to open raw device").unwrap();

    // 4. Copy Diagnostics button exists in settings logs bar.
    app.wait_for("text:复制诊断报告").unwrap();
}

#[test]
fn e2e_physical_disk_smart_health_card_refresh_and_image_exclusion() {
    let _guard = BackendGuard::acquire();
    let mut health_map = std::collections::HashMap::new();
    health_map.insert(
        "/dev/nvme0n1".to_owned(),
        DiskHealthInfo {
            device: "/dev/nvme0n1".to_owned(),
            status: "healthy".to_owned(),
            source: "smartctl".to_owned(),
            interface_type: Some("NVMe".to_owned()),
            media_type: Some("SSD".to_owned()),
            model: Some("Samsung SSD 990 PRO 2TB".to_owned()),
            serial: Some("S73WNJ0W999".to_owned()),
            firmware: Some("4B2QJXD7".to_owned()),
            smart_passed: Some(true),
            temperature_c: Some(41),
            power_on_hours: Some(720),
            power_cycle_count: Some(42),
            percentage_used: Some(5),
            available_spare: Some(100),
            data_read_bytes: Some(10 * 1024 * 1024 * 1024),
            data_written_bytes: Some(20 * 1024 * 1024 * 1024),
            media_errors: Some(0),
            critical_warning: Some(0),
            ..Default::default()
        },
    );

    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-img".to_owned(),
                display_name: "ArchiveImage".to_owned(),
                target: "/data/archive.dmg".to_owned(),
                mount_point: "/mnt/archive".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("native".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-img".to_owned()),
                    name: "ArchiveVol".to_owned(),
                    dev: "disk7s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    capacity_bytes: 50_000_000_000,
                    free_bytes: 20_000_000_000,
                    read_only: true,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        disks: DiskListResult {
            disks: vec![HostDiskInfo {
                path: "/dev/nvme0n1".to_owned(),
                kind: "block_device".to_owned(),
                model: "Samsung SSD 990 PRO 2TB".to_owned(),
                size_bytes: 2_000_000_000_000,
                has_apple_fs: true,
                partitions: vec![HostPartitionInfo {
                    index: 1,
                    name: "MacNVMe".to_owned(),
                    fs_type: "apfs".to_owned(),
                    size_bytes: 1_900_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            guest_disks: None,
        },
        disk_health_by_device: health_map,
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1100.0), px(820.0)));

    // 1. Mounted disk image (/data/archive.dmg) is selected first and must NOT render SMART card.
    app.wait_for("text:ArchiveVol").unwrap();
    assert!(
        !app.screen()
            .matches("text:磁盘健康 / SMART")
            .unwrap_or(false),
        "SMART health card must not render for disk images"
    );

    // 2. Select physical host disk -> SMART health card auto-loads and renders all metrics.
    app.wait_for("text:Samsung SSD 990 PRO 2TB").unwrap();
    app.press("text:Samsung SSD 990 PRO 2TB").unwrap();
    app.wait_for("text:磁盘健康 / SMART").unwrap();
    app.wait_for("text:健康").unwrap();
    app.wait_for("text:smartctl").unwrap();
    app.wait_for("text:41 °C").unwrap();
    app.wait_for("text:剩余 95%（已磨损 5%）").unwrap();
    app.wait_for("text:720 小时（约 30 天）").unwrap();
    app.wait_for("text:42 次").unwrap();
    app.wait_for("text:10.00 GiB / 20.00 GiB").unwrap();
    app.wait_for("text:NVMe SSD").unwrap();
    app.wait_for("text:S73WNJ0W999 · 4B2QJXD7").unwrap();

    // Verify initial fetch used refresh=false.
    {
        let st = state.lock().unwrap();
        assert!(
            st.health_requests
                .iter()
                .any(|(d, r)| d == "/dev/nvme0n1" && !*r),
            "expected initial auto-fetch with refresh=false, got {:?}",
            st.health_requests
        );
    }

    // 3. Mutate backend temperature to 74 C (warning) and press Refresh -> triggers refresh=true and updates UI.
    {
        let mut st = state.lock().unwrap();
        let entry = st.disk_health_by_device.get_mut("/dev/nvme0n1").unwrap();
        entry.status = "warning".to_owned();
        entry.temperature_c = Some(74);
    }
    app.press("role:button[刷新磁盘健康状态]").unwrap();
    app.wait_for("text:74 °C").unwrap();
    app.wait_for("text:警告").unwrap();
    {
        let st = state.lock().unwrap();
        assert!(
            st.health_requests
                .iter()
                .any(|(d, r)| d == "/dev/nvme0n1" && *r),
            "expected manual refresh with refresh=true, got {:?}",
            st.health_requests
        );
    }
}

#[test]
fn e2e_timemachine_apfs_timeline_filter_and_browse_snapshot() {
    let _guard = BackendGuard::acquire();
    let mut tm_map = std::collections::HashMap::new();
    tm_map.insert(
        "m-tm-apfs:disk4s1".to_owned(),
        TimeMachineTimelineResponse {
            ok: true,
            mount_id: "m-tm-apfs".to_owned(),
            volume_name: Some("Backups of MacBook".to_owned()),
            is_time_machine_volume: true,
            format: "apfs_snapshots".to_owned(),
            active_snapshot: None,
            machine_names: Vec::new(),
            total_count: 2,
            earliest_iso: Some("2026-12-25T09:15:00".to_owned()),
            latest_iso: Some("2026-12-28T14:30:15".to_owned()),
            entries: vec![
                TimeMachineBackupEntry {
                    id: "com.apple.TimeMachine.2026-12-28-143015.backup".to_owned(),
                    kind: "apfs_backup".to_owned(),
                    timestamp_iso: "2026-12-28T14:30:15".to_owned(),
                    date_group: "2026-12-28".to_owned(),
                    time_label: "14:30:15".to_owned(),
                    machine_name: None,
                    snapshot_name: Some(
                        "com.apple.TimeMachine.2026-12-28-143015.backup".to_owned(),
                    ),
                    browse_path: None,
                    dev: Some("disk4s1".to_owned()),
                    xid: Some(808),
                    uuid: Some("SNAP-1".to_owned()),
                    purgeable: Some(false),
                    is_latest: true,
                    active: false,
                },
                TimeMachineBackupEntry {
                    id: "com.apple.TimeMachine.2026-12-25-091500.local".to_owned(),
                    kind: "apfs_local".to_owned(),
                    timestamp_iso: "2026-12-25T09:15:00".to_owned(),
                    date_group: "2026-12-25".to_owned(),
                    time_label: "09:15:00".to_owned(),
                    machine_name: None,
                    snapshot_name: Some("com.apple.TimeMachine.2026-12-25-091500.local".to_owned()),
                    browse_path: None,
                    dev: Some("disk4s1".to_owned()),
                    xid: Some(700),
                    uuid: Some("SNAP-2".to_owned()),
                    purgeable: Some(true),
                    is_latest: false,
                    active: false,
                },
            ],
        },
    );

    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-tm-apfs".to_owned(),
                display_name: "TimeMachineSSD".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/tm-apfs".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("native".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-tm-apfs".to_owned()),
                    name: "Backups of MacBook".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    role: "Backup".to_owned(),
                    read_only: true,
                    can_toggle_read_only: false,
                    capacity_bytes: 1_000_000_000_000,
                    free_bytes: 400_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        tm_timelines: tm_map,
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1100.0), px(860.0)));
    app.wait_for("text:时间机器备份时间线").unwrap();
    app.wait_for("text:APFS 时间机器").unwrap();
    app.wait_for("text:2 个备份点").unwrap();
    app.wait_for("text:2026-12-28").unwrap();
    app.wait_for("text:14:30:15").unwrap();
    app.wait_for("text:2026-12-25").unwrap();
    app.wait_for("text:09:15:00").unwrap();
    assert!(
        !app.screen().matches("text:APFS 快照").unwrap_or(false),
        "generic APFS snapshots panel must stay hidden under native RO driver"
    );

    // Filter by kind: Local Snapshots
    app.press("role:button[本地快照]").unwrap();
    app.settle();
    assert!(app.screen().matches("text:09:15:00").unwrap_or(false));
    assert!(!app.screen().matches("text:14:30:15").unwrap_or(false));

    // Switch back to All
    app.press("role:button[全部]").unwrap();
    app.wait_for("text:14:30:15").unwrap();

    // Filter by date keyword and clear
    app.type_text("text:按日期或时间过滤", "2026-12-28")
        .unwrap();
    app.settle();
    assert!(app.screen().matches("text:14:30:15").unwrap_or(false));
    assert!(!app.screen().matches("text:09:15:00").unwrap_or(false));
    app.press("role:button[清空]").unwrap();
    app.wait_for("text:09:15:00").unwrap();

    // Click "浏览此时间点" on the first entry -> POST /api/v1/snapshots/mount
    app.press("text:浏览此时间点 >> nth=0").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().snapshot_mount_calls.is_empty()
        && std::time::Instant::now() < deadline
    {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.snapshot_mount_calls,
            vec![(
                Some("disk4s1".to_owned()),
                Some("com.apple.TimeMachine.2026-12-28-143015.backup".to_owned()),
            )]
        );
    }
    app.wait_for("text:当前浏览").unwrap();
    app.wait_for("text:返回实时卷").unwrap();
}

#[test]
fn e2e_timemachine_hfs_backupdb_machines_and_open_backup() {
    let _guard = BackendGuard::acquire();
    let mut tm_map = std::collections::HashMap::new();
    tm_map.insert(
        "m-tm-hfs:disk6s2".to_owned(),
        TimeMachineTimelineResponse {
            ok: true,
            mount_id: "m-tm-hfs".to_owned(),
            volume_name: Some("Time Machine Backups".to_owned()),
            is_time_machine_volume: true,
            format: "hfs_backupdb".to_owned(),
            active_snapshot: None,
            machine_names: vec!["Mac-Studio".to_owned(), "MacBook-Pro".to_owned()],
            total_count: 2,
            earliest_iso: Some("2026-12-25T22:10:05".to_owned()),
            latest_iso: Some("2026-12-28T14:30:15".to_owned()),
            entries: vec![
                TimeMachineBackupEntry {
                    id: "MacBook-Pro/2026-12-28-143015".to_owned(),
                    kind: "hfs_backupdb".to_owned(),
                    timestamp_iso: "2026-12-28T14:30:15".to_owned(),
                    date_group: "2026-12-28".to_owned(),
                    time_label: "14:30:15".to_owned(),
                    machine_name: Some("MacBook-Pro".to_owned()),
                    snapshot_name: None,
                    browse_path: Some(
                        "/mnt/hfs-tm/Backups.backupdb/MacBook-Pro/2026-12-28-143015".to_owned(),
                    ),
                    dev: None,
                    xid: None,
                    uuid: None,
                    purgeable: None,
                    is_latest: true,
                    active: false,
                },
                TimeMachineBackupEntry {
                    id: "Mac-Studio/2026-12-25-221005".to_owned(),
                    kind: "hfs_backupdb".to_owned(),
                    timestamp_iso: "2026-12-25T22:10:05".to_owned(),
                    date_group: "2026-12-25".to_owned(),
                    time_label: "22:10:05".to_owned(),
                    machine_name: Some("Mac-Studio".to_owned()),
                    snapshot_name: None,
                    browse_path: Some(
                        "/mnt/hfs-tm/Backups.backupdb/Mac-Studio/2026-12-25-221005".to_owned(),
                    ),
                    dev: None,
                    xid: None,
                    uuid: None,
                    purgeable: None,
                    is_latest: true,
                    active: false,
                },
            ],
        },
    );

    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-tm-hfs".to_owned(),
                display_name: "LegacyTMDrive".to_owned(),
                target: "/dev/sdc".to_owned(),
                mount_point: "/mnt/hfs-tm".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("native".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-tm-hfs".to_owned()),
                    name: "Time Machine Backups".to_owned(),
                    dev: "disk6s2".to_owned(),
                    fs_type: "hfs".to_owned(),
                    role: String::new(),
                    read_only: true,
                    can_toggle_read_only: false,
                    capacity_bytes: 2_000_000_000_000,
                    free_bytes: 800_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        tm_timelines: tm_map,
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1100.0), px(860.0)));
    app.wait_for("text:时间机器备份时间线").unwrap();
    app.wait_for("text:HFS+ 时间机器").unwrap();
    app.wait_for("role:button[全部设备]").unwrap();
    app.wait_for("role:button[Mac-Studio]").unwrap();
    app.wait_for("role:button[MacBook-Pro]").unwrap();
    app.wait_for("text:14:30:15").unwrap();
    app.wait_for("text:22:10:05").unwrap();

    // Filter by machine name: Mac-Studio
    app.press("role:button[Mac-Studio]").unwrap();
    app.settle();
    assert!(app.screen().matches("text:22:10:05").unwrap_or(false));
    assert!(!app.screen().matches("text:14:30:15").unwrap_or(false));

    // Switch back to All Macs and open first backup
    app.press("role:button[全部设备]").unwrap();
    app.wait_for("text:14:30:15").unwrap();
    app.press("text:打开此备份 >> nth=0").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().opened_paths.is_empty() && std::time::Instant::now() < deadline {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = state.lock().unwrap();
    assert_eq!(
        st.opened_paths,
        vec!["/mnt/hfs-tm/Backups.backupdb/MacBook-Pro/2026-12-28-143015".to_owned()]
    );
}

#[test]
fn e2e_fsck_verify_and_confirmed_offline_repair_on_vm_rw_volume() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-fsck-rw".to_owned(),
                display_name: "MacWorkSSD".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/macwork".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: false,
                engine: Some("vm".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-fsck-rw".to_owned()),
                    name: "Data".to_owned(),
                    dev: "disk3s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    role: "Data".to_owned(),
                    read_only: false,
                    can_toggle_read_only: true,
                    capacity_bytes: 500_000_000_000,
                    free_bytes: 250_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1100.0), px(900.0)));
    app.wait_for("text:文件系统体检与修复").unwrap();

    // 1. Online verify
    app.press("role:button[在线体检（只读）]").unwrap();
    app.wait_for("text:健康正常").unwrap();
    app.wait_for("text:文件系统体检通过，卷状态正常").unwrap();

    // Expand fsck raw output log
    app.press("role:button[展开日志]").unwrap();
    app.wait_for("role:button[收起日志]").unwrap();
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|t| t.contains("appears to be OK")),
        "expected expanded fsck log to contain 'appears to be OK', got {:?}",
        app.screen().texts()
    );

    {
        let st = state.lock().unwrap();
        assert_eq!(st.fsck_requests.len(), 1);
        assert_eq!(st.fsck_requests[0].mount_id.as_deref(), Some("m-fsck-rw"));
        assert_eq!(st.fsck_requests[0].device.as_deref(), Some("disk3s1"));
        assert!(!st.fsck_requests[0].repair);
        assert!(!st.fsck_requests[0].confirm);
    }

    // 2. Offline repair opens second confirmation modal before posting
    app.press("role:button[离线修复]").unwrap();
    app.wait_for("text:确认执行离线文件系统修复？").unwrap();
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|t| t.contains("将短暂卸载此硬盘")),
        "expected confirm modal description to warn about temporary unmount"
    );
    assert_eq!(
        state.lock().unwrap().fsck_requests.len(),
        1,
        "must not post repair before user confirms dialog"
    );

    app.press("role:button[确认离线修复]").unwrap();
    app.wait_for("text:已修复").unwrap();
    app.wait_for("text:文件系统已成功修复，卷状态恢复正常").unwrap();
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|t| t.contains("was repaired successfully")),
        "expected repair output log to contain 'was repaired successfully'"
    );

    let st = state.lock().unwrap();
    assert_eq!(st.fsck_requests.len(), 2);
    assert_eq!(st.fsck_requests[1].mount_id.as_deref(), Some("m-fsck-rw"));
    assert_eq!(st.fsck_requests[1].device.as_deref(), Some("disk3s1"));
    assert!(st.fsck_requests[1].repair);
    assert!(st.fsck_requests[1].confirm);
}

#[test]
fn e2e_fsck_disabled_states_under_native_ro_and_snapshot_modes() {
    let _guard = BackendGuard::acquire();

    // Case 1: Native RO driver -> both Verify and Repair disabled, clear reason shown
    let native_initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-native-ro".to_owned(),
                display_name: "NativeRoSSD".to_owned(),
                target: "/dev/sdc".to_owned(),
                mount_point: "/mnt/native-ro".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("native".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-native-ro".to_owned()),
                    name: "Archive".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    read_only: true,
                    can_toggle_read_only: false,
                    capacity_bytes: 120_000_000_000,
                    free_bytes: 60_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend1, state1) = StatefulFunctionalBackend::new(native_initial);
    register_native_backend(backend1);

    let mut app1 = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1100.0), px(900.0)));
    app1.wait_for("text:文件系统体检与修复").unwrap();
    assert!(
        app1.screen()
            .texts()
            .iter()
            .any(|t| t.contains("需 macOS 虚拟机模式")),
        "expected native RO hint mentioning macOS VM mode, got {:?}",
        app1.screen().texts()
    );
    let _ = app1.press("role:button[在线体检（只读）]");
    let _ = app1.press("role:button[离线修复]");
    app1.settle();
    assert!(
        state1.lock().unwrap().fsck_requests.is_empty(),
        "native RO engine must disable both verify and repair"
    );

    // Case 2: VM snapshot mode -> online verify allowed, offline repair disabled
    let snap_initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-snap-ro".to_owned(),
                display_name: "SnapshotSSD".to_owned(),
                target: "/dev/sdd".to_owned(),
                mount_point: "/mnt/snap-ro".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: true,
                engine: Some("vm".to_owned()),
                active_snapshot: Some("com.apple.TimeMachine.2026-12-28".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-snap-ro".to_owned()),
                    name: "Data".to_owned(),
                    dev: "disk5s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    read_only: true,
                    can_toggle_read_only: false,
                    capacity_bytes: 120_000_000_000,
                    free_bytes: 60_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend2, state2) = StatefulFunctionalBackend::new(snap_initial);
    register_native_backend(backend2);

    let mut app2 = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1100.0), px(900.0)));
    app2.wait_for("text:文件系统体检与修复").unwrap();
    assert!(
        app2.screen()
            .texts()
            .iter()
            .any(|t| t.contains("快照只读模式下仅支持在线体检，不支持离线修复")),
        "expected snapshot mode hint disabling offline repair, got {:?}",
        app2.screen().texts()
    );

    // Offline repair button must be disabled (no confirm modal opens, no request sent)
    let _ = app2.press("role:button[离线修复]");
    app2.settle();
    assert!(!app2
        .screen()
        .matches("text:确认执行离线文件系统修复？")
        .unwrap_or(false));

    // Online verify must still work in VM snapshot mode
    app2.press("role:button[在线体检（只读）]").unwrap();
    app2.wait_for("text:健康正常").unwrap();
    let st2 = state2.lock().unwrap();
    assert_eq!(st2.fsck_requests.len(), 1);
    assert!(!st2.fsck_requests[0].repair);
}

#[test]
fn e2e_settings_appearance_and_language_switching() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, _state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(760.0)));
    app.press("text:设置与日志").unwrap();
    app.wait_for("text:外观与语言").unwrap();
    app.wait_for("text:界面主题").unwrap();
    app.wait_for("text:界面语言").unwrap();
    app.wait_for("text:跟随系统").unwrap();
    app.wait_for("text:浅色").unwrap();
    app.wait_for("text:深色").unwrap();

    // Switch theme via Settings radio options -> top toolbar reflects Light/Dark
    app.press("text:浅色").unwrap();
    app.wait_for("text:主题: 浅色").unwrap();
    app.press("text:深色").unwrap();
    app.wait_for("text:主题: 深色").unwrap();

    // Switch language via Settings radio options -> English UI updates immediately
    app.press("text:English").unwrap();
    app.wait_for("text:Appearance & Language").unwrap();
    app.wait_for("text:Theme: Dark").unwrap();
    app.wait_for("text:Lang: EN").unwrap();

    // Switch theme back to System and language back to Chinese
    app.press("text:System").unwrap();
    app.wait_for("text:Theme: System").unwrap();
    app.press("text:中文").unwrap();
    app.wait_for("text:外观与语言").unwrap();
    app.wait_for("text:主题: 跟随系统").unwrap();
}

#[test]
fn e2e_settings_free_memory_enabled_when_vm_running_idle() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Idle,
            state: SessionPhase::Idle,
            idle_timeout_secs: 300,
            auto_slept: false,
            mounts: Vec::new(),
            resources: ResourceUsageSnapshot {
                vm_running: true,
                memory_rss_bytes: 512 * 1024 * 1024,
                memory_total_bytes: 4 * 1024 * 1024 * 1024,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(760.0)));
    app.press("text:设置与日志").unwrap();
    app.wait_for("text:运行中（待机）").unwrap();
    app.wait_for("role:button[立即释放内存]").unwrap();

    // Clicking "立即释放内存" while VM is running idle with 0 mounts triggers POST /api/v1/idle/sleep directly
    app.press("role:button[立即释放内存]").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().sleep_calls == 0 && std::time::Instant::now() < deadline {
        app.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        state.lock().unwrap().sleep_calls,
        1,
        "expected Free Memory Now to invoke POST /api/v1/idle/sleep when vm_running=true and mounted_count=0"
    );
    app.wait_for("text:已休眠 · 内存已释放").unwrap();
}

#[test]
fn e2e_sidebar_mount_and_volume_ro_rw_and_tm_badges() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-multi".to_owned(),
                display_name: "StudioDrive".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/studio".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: false,
                engine: Some("vm".to_owned()),
                volumes: vec![
                    MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-multi".to_owned()),
                        name: "Projects".to_owned(),
                        dev: "disk4s1".to_owned(),
                        fs_type: "apfs".to_owned(),
                        role: "Data".to_owned(),
                        read_only: false,
                        can_toggle_read_only: true,
                        capacity_bytes: 500_000_000_000,
                        free_bytes: 200_000_000_000,
                        ..Default::default()
                    },
                    MountedVolumeStatus {
                        vol_id: 2,
                        mount_id: Some("m-multi".to_owned()),
                        name: "Backups".to_owned(),
                        dev: "disk4s2".to_owned(),
                        fs_type: "apfs".to_owned(),
                        role: "Backup".to_owned(),
                        read_only: true,
                        can_toggle_read_only: false,
                        capacity_bytes: 1_000_000_000_000,
                        free_bytes: 400_000_000_000,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, _state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    // Chinese locale: disk shows 读写, backup volume shows 时间机器 & 只读
    let mut app = start_ui(Os::Linux, "zh-CN", Viewport::new(px(1060.0), px(720.0)));
    app.wait_for("text:StudioDrive").unwrap();
    app.wait_for("text:Projects").unwrap();
    app.wait_for("text:Backups").unwrap();
    assert!(
        app.screen().texts().iter().any(|t| t.trim() == "读写"),
        "expected sidebar RW badge '读写', got {:?}",
        app.screen().texts()
    );
    assert!(
        app.screen().texts().iter().any(|t| t.trim() == "只读"),
        "expected sidebar RO badge '只读', got {:?}",
        app.screen().texts()
    );
    assert!(
        app.screen().texts().iter().any(|t| t.trim() == "时间机器"),
        "expected sidebar Time Machine badge '时间机器', got {:?}",
        app.screen().texts()
    );

    // Switch to English -> RW, RO, TM badges
    app.press("text:语言: 中文").unwrap();
    app.wait_for("text:Lang: EN").unwrap();
    app.settle();
    let texts = app.screen().texts();
    assert!(
        texts.iter().any(|t| t.trim() == "RW"),
        "expected English sidebar RW badge, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.trim() == "RO"),
        "expected English sidebar RO badge, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.trim() == "TM"),
        "expected English sidebar TM badge, got {texts:?}"
    );
}

#[test]
fn e2e_fsck_english_copy_log_toast_has_no_chinese_or_double_space() {
    let _guard = BackendGuard::acquire();
    let initial = MockServerState {
        status: WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            state: SessionPhase::Mounted,
            desktop_gui: true,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m-fsck-en".to_owned(),
                display_name: "MacWorkSSD".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/macwork".to_owned(),
                phase: SessionPhase::Mounted,
                read_only: false,
                engine: Some("vm".to_owned()),
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    mount_id: Some("m-fsck-en".to_owned()),
                    name: "Data".to_owned(),
                    dev: "disk3s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    role: "Data".to_owned(),
                    read_only: false,
                    can_toggle_read_only: true,
                    capacity_bytes: 500_000_000_000,
                    free_bytes: 250_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let (backend, _state) = StatefulFunctionalBackend::new(initial);
    register_native_backend(backend);

    let mut app = start_ui(Os::Linux, "en-US", Viewport::new(px(1100.0), px(900.0)));
    app.wait_for("text:Filesystem First Aid").unwrap();
    app.press("role:button[Verify Online (RO)]").unwrap();
    app.wait_for("text:Healthy").unwrap();
    app.wait_for("role:button[Copy Log]").unwrap();

    app.press("role:button[Copy Log]").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        app.settle();
        if app
            .screen()
            .texts()
            .iter()
            .any(|t| t.contains("fsck log"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let texts = app.screen().texts();
    let toast_match = texts
        .iter()
        .find(|t| t.contains("fsck log"))
        .cloned()
        .unwrap_or_else(|| panic!("expected English fsck log copy toast, got {texts:?}"));
    assert!(
        !toast_match.contains("fsck 日志"),
        "English copy toast must not contain Chinese: {toast_match}"
    );
    assert!(
        !toast_match.contains("  "),
        "English copy toast must not contain double spaces: {toast_match}"
    );
}
