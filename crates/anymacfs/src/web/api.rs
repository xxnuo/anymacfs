use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::lifecycle::{IoStatsSnapshot, MountedDiskEntry, SessionPhase};
use crate::web::{
    collect_ro_volume_selectors, detect_busy_processes_for_mountpoints,
    format_host_usage_hint_for_mode, FsckVolumeParams, MountParams, SetVolumeAccessParams,
    UnlockParams, UnmountParams, WebAppState, WebControllerError,
};

async fn canonical_target_key(raw: &str) -> String {
    let trimmed = raw.trim().to_string();
    tokio::fs::canonicalize(&trimmed)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(trimmed)
}

fn derive_display_name(target: &str) -> String {
    if let Some(model) = crate::resolve_host_block_display_name(target) {
        return model;
    }
    crate::derive_target_display_name(target)
}

fn mark_mount_error(
    snap: &mut crate::web::WebSessionSnapshot,
    base_cfg: &crate::config::RuntimeConfig,
    mount_id: &str,
    msg: String,
) {
    if let Some(entry) = snap.mounts.iter_mut().find(|m| m.mount_id == mount_id) {
        entry.phase = SessionPhase::Error;
        entry.stage = None;
        entry.stage_detail = None;
        entry.stage_pct = None;
        entry.locked_devices.clear();
        entry.error = Some(msg);
        snap.recompute_aggregate_from_mounts(base_cfg);
    } else if snap.mounts.is_empty() {
        snap.set_phase(SessionPhase::Error);
        snap.error = Some(msg);
    }
}

fn select_target_mount_indices(
    mounts: &[MountedDiskEntry],
    params: &UnmountParams,
    canon_target: Option<&str>,
) -> Vec<usize> {
    if params.all {
        return (0..mounts.len()).collect();
    }
    if let Some(ref id) = params.mount_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return mounts
            .iter()
            .enumerate()
            .filter(|(_, m)| m.mount_id == *id)
            .map(|(i, _)| i)
            .collect();
    }
    if let Some(t) = params.target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return mounts
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.target == t || canon_target.is_some_and(|ct| m.canon_target == ct)
            })
            .map(|(i, _)| i)
            .collect();
    }
    (0..mounts.len()).collect()
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    ok: bool,
    error: &'static str,
    message: String,
}

fn err_response(status: StatusCode, error: &'static str, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorBody {
            ok: false,
            error,
            message: message.into(),
        }),
    )
        .into_response()
}

fn controller_err_response(err: WebControllerError) -> Response {
    match err {
        WebControllerError::MountBusy {
            message,
            busy_processes,
        } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "error": "mount_busy",
                "message": message,
                "busy_processes": busy_processes,
            })),
        )
            .into_response(),
        other => err_response(other.status_code(), other.error_code(), other.to_string()),
    }
}

pub async fn get_health(State(state): State<WebAppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "ok": true,
        "service": "anymacfs",
        "version": env!("CARGO_PKG_VERSION"),
        "auth_required": state.auth.auth_required,
    }))
}

pub async fn get_status(State(state): State<WebAppState>) -> impl IntoResponse {
    let mut snap = state.snapshot.read().await.clone();
    snap.resources = state
        .resource_sampler
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sample_for_snapshot(&snap);
    Json(snap)
}

#[derive(Debug, Default, Deserialize)]
pub struct DisksQuery {
    #[serde(default)]
    pub raw: bool,
}

pub async fn get_disks(
    State(state): State<WebAppState>,
    Query(query): Query<DisksQuery>,
) -> Response {
    if query.raw {
        let extra_paths = crate::collect_scan_extra_paths(&state.config);
        return match tokio::task::spawn_blocking(move || crate::disk::list_disks(&extra_paths)).await
        {
            Ok(Ok(disks)) => Json(disks).into_response(),
            Ok(Err(e)) => err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "scan_failed",
                format!("扫描磁盘失败: {e}"),
            ),
            Err(e) => err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "scan_failed",
                format!("磁盘扫描任务异常: {e}"),
            ),
        };
    }
    match state.controller.list_disks().await {
        Ok(res) => Json(res).into_response(),
        Err(e) => controller_err_response(e),
    }
}

const DISK_HEALTH_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Default, Deserialize)]
pub struct DiskHealthQuery {
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub refresh: bool,
}

pub async fn get_disk_health(
    State(state): State<WebAppState>,
    Query(query): Query<DiskHealthQuery>,
) -> Response {
    let device = query.device.trim().to_string();
    if device.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "请求参数 device 不能为空",
        );
    }

    if !query.refresh {
        let cached_opt = {
            let guard = state.disk_health_cache.read().await;
            guard.get(&device).and_then(|(ts, info)| {
                if ts.elapsed() < DISK_HEALTH_CACHE_TTL {
                    Some(info.clone())
                } else {
                    None
                }
            })
        };
        if let Some(health) = cached_opt {
            return (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "cached": true,
                    "health": health,
                })),
            )
                .into_response();
        }
    }

    let device_bg = device.clone();
    let health = match tokio::task::spawn_blocking(move || {
        crate::disk::query_disk_health(&device_bg)
    })
    .await
    {
        Ok(info) => info,
        Err(e) => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "health_query_failed",
                format!("磁盘健康检测任务异常: {e}"),
            );
        }
    };

    {
        let mut guard = state.disk_health_cache.write().await;
        if guard.len() >= 64 {
            guard.retain(|_, (ts, _)| ts.elapsed() < DISK_HEALTH_CACHE_TTL);
        }
        guard.insert(device, (std::time::Instant::now(), health.clone()));
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "cached": false,
            "health": health,
        })),
    )
        .into_response()
}

pub async fn post_mount(
    State(state): State<WebAppState>,
    peer_ext: Option<axum::extract::Extension<crate::daemon::DaemonPeerContext>>,
    Json(mut params): Json<MountParams>,
) -> Response {
    if params
        .mount_point
        .as_ref()
        .is_some_and(|p| p.to_string_lossy().trim().is_empty())
    {
        params.mount_point = None;
    }
    let mut peer_mount_base: Option<PathBuf> = None;
    if let Some(axum::extract::Extension(peer)) = peer_ext {
        if params.puid.is_none() {
            params.puid = peer.uid;
        }
        if params.pgid.is_none() {
            params.pgid = peer.gid;
        }
        if params.mount_point.is_none() {
            peer_mount_base = peer.default_mount_base;
            params.peer_mount_base = peer_mount_base.clone();
        }
    }
    let target = params.target.trim().to_string();
    if target.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "请求参数 target 不能为空",
        );
    }

    let format_check = tokio::task::spawn_blocking({
        let p = PathBuf::from(&target);
        move || crate::disk::format::probe_image_format(&p).ok()
    })
    .await
    .ok()
    .flatten();
    if let Some(ref fmt) = format_check {
        if !fmt.supported {
            let msg = fmt
                .unsupported_reason
                .clone()
                .unwrap_or_else(|| format!("不支持的镜像格式: {target}"));
            return err_response(StatusCode::BAD_REQUEST, "unsupported_format", msg);
        }
    }
    let format_force_ro = format_check.as_ref().is_some_and(|f| f.force_read_only);
    let requested_engine = match params.engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => match <crate::config::MountEngine as std::str::FromStr>::from_str(s) {
            Ok(e) => e,
            Err(err) => {
                return err_response(StatusCode::BAD_REQUEST, "bad_request", err.to_string());
            }
        },
        None => state.config.engine,
    };
    let engine_force_ro = requested_engine == crate::config::MountEngine::Native;
    if format_force_ro || engine_force_ro {
        params.read_only = Some(true);
    }

    let active_snapshot = params
        .snapshot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let effective_ro = params
        .read_only
        .map(|ro| ro || active_snapshot.is_some() || format_force_ro || engine_force_ro)
        .unwrap_or_else(|| {
            state.config.read_only
                || active_snapshot.is_some()
                || format_force_ro
                || engine_force_ro
        });
    let allow_shared_ro = state.config.allow_shared_ro;
    let auto_unmount_confirmed = params.auto_unmount_host_conflicts;

    // Pre-flight host partition conflict check before creating any Booting placeholder.
    // Never silently unmount host partitions without explicit user confirmation.
    // When confirmed (`auto_unmount_confirmed == true`), defer the single lock+dismount step
    // to `controller.mount_with_id` under the target lock so Windows volumes are not dismounted twice.
    if !auto_unmount_confirmed {
        let target_check = target.clone();
        let conflict_check = tokio::task::spawn_blocking(move || {
            crate::disk::inspect_host_mount_conflicts(&target_check, effective_ro, allow_shared_ro)
        })
        .await;
        if let Ok(Ok(report)) = conflict_check {
            if !report.conflicts.is_empty() {
                let msg = if report.can_auto_unmount {
                    format!(
                        "检测到目标 {} 的关联分区已在宿主机挂载，需您确认后才能安全卸载并继续挂载",
                        target
                    )
                } else {
                    report.blocked_reason.clone().unwrap_or_else(|| {
                        format!(
                            "检测到目标 {} 的关联分区已在宿主机挂载，当前无法自动卸载",
                            target
                        )
                    })
                };
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "ok": false,
                        "error": "host_mount_conflict",
                        "message": msg,
                        "can_auto_unmount": report.can_auto_unmount,
                        "blocked_reason": report.blocked_reason,
                        "host_conflicts": report.conflicts,
                    })),
                )
                    .into_response();
            }
        }
    }

    let canon_target = canonical_target_key(&target).await;
    if !effective_ro
        && params.read_only_partitions.is_empty()
        && params.read_only_volumes.is_empty()
    {
        let persisted = state.get_persisted_config().await;
        if let Some(saved_ro_vols) =
            persisted.read_only_volumes_for_target(&target, Some(&canon_target))
        {
            params.read_only_volumes = saved_ro_vols.to_vec();
        }
    }
    let display_name = derive_display_name(&target);
    let mount_id = state.next_mount_id();

    {
        let mut snap = state.snapshot.write().await;
        let duplicate = snap.mounts.iter().any(|m| {
            m.phase != SessionPhase::Error
                && (m.canon_target == canon_target || m.target == target)
        });
        if duplicate {
            return err_response(
                StatusCode::CONFLICT,
                "conflict",
                "该硬盘或镜像已在挂载列表中",
            );
        }

        if let Some(ref explicit_mp) = params.mount_point {
            if explicit_mp != &state.config.mount_point {
                let mp_conflict = snap.mounts.iter().any(|m| {
                    m.phase != SessionPhase::Error && &m.mount_point == explicit_mp
                });
                if mp_conflict {
                    return err_response(
                        StatusCode::CONFLICT,
                        "conflict",
                        format!("挂载目录 {} 已被其他硬盘使用", explicit_mp.display()),
                    );
                }
            }
        }

        // Replace any stale Error card for the same target on retry.
        snap.mounts.retain(|m| {
            !(m.phase == SessionPhase::Error
                && (m.canon_target == canon_target || m.target == target))
        });

        let entry_mp = params
            .mount_point
            .clone()
            .or_else(|| peer_mount_base.clone())
            .unwrap_or_else(|| state.config.mount_point.clone());
        let entry_ro = params
            .read_only
            .map(|ro| ro || active_snapshot.is_some() || format_force_ro || engine_force_ro)
            .unwrap_or_else(|| {
                state.config.read_only
                    || active_snapshot.is_some()
                    || format_force_ro
                    || engine_force_ro
            });
        let entry_ignore_perms = params
            .ignore_permissions
            .unwrap_or(state.config.ignore_permissions);
        let entry_bus = params
            .disk_bus
            .clone()
            .unwrap_or_else(|| state.config.disk_bus.resolve_effective().as_str().to_string());
        let hint = format_host_usage_hint_for_mode(&snap.runtime_mode, &entry_mp, effective_ro);

        snap.mounts.push(MountedDiskEntry {
            mount_id: mount_id.clone(),
            canon_target,
            slot_serial: None,
            engine: None,
            disk_bus: Some(entry_bus),
            phase: SessionPhase::Booting,
            target: target.clone(),
            display_name: display_name.clone(),
            mount_point: entry_mp,
            finder_root: format!("/{display_name}"),
            host_usage_hint: Some(hint),
            read_only: entry_ro,
            ignore_permissions: entry_ignore_perms,
            active_snapshot: active_snapshot.clone(),
            locked_devices: Vec::new(),
            stage: Some("checking_safety".to_string()),
            stage_detail: Some("正在检查磁盘锁与安全状态...".to_string()),
            stage_pct: Some(5),
            volumes: Vec::new(),
            stats: IoStatsSnapshot::default(),
            error: None,
        });

        if let Some(puid) = params.puid {
            snap.puid = puid;
        }
        if let Some(pgid) = params.pgid {
            snap.pgid = pgid;
        }
        if let Some(fb) = params.fast_boot {
            snap.fast_boot = fb;
        }
        if let Some(ref mv) = params.macos_version {
            snap.macos_version = mv.clone();
        }
        snap.recompute_aggregate_from_mounts(&state.config);
    }

    state.save_mount_params_for_id(&mount_id, &params).await;

    info!(
        mount_id = %mount_id,
        target = %target,
        read_only = ?params.read_only,
        has_passphrase = params.passphrase.as_ref().is_some_and(|p| !p.is_empty()),
        has_key_file = params.key_file.is_some(),
        "收到 Web API 挂载请求"
    );
    state
        .push_log(format!("开始挂载请求 [{mount_id}]: target={target}"))
        .await;

    let st = state.clone();
    let mount_id_bg = mount_id.clone();
    tokio::spawn(crate::PEER_MOUNT_BASE.scope(peer_mount_base, async move {
        if let Err(err) = st.controller.mount_with_id(mount_id_bg.clone(), params).await {
            error!(mount_id = %mount_id_bg, error = %err, "Web API 异步挂载失败");
            st.push_log(format!("挂载失败 [{mount_id_bg}]: {err}")).await;
            // If pre-flight rejects immediately (e.g. 403 permission_denied), drop the
            // transient Booting placeholder instead of leaving a stale failed card behind.
            if matches!(err, WebControllerError::Forbidden(_)) {
                let mut snap = st.snapshot.write().await;
                snap.mounts.retain(|m| m.mount_id != mount_id_bg);
                snap.recompute_aggregate_from_mounts(&st.config);
                st.remove_mount_params_for_id(&mount_id_bg).await;
            } else {
                let mut snap = st.snapshot.write().await;
                mark_mount_error(&mut snap, &st.config, &mount_id_bg, err.to_string());
            }
        }
    }));

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "mount_id": mount_id,
            "state": "booting",
            "message": "正在连接硬盘，请稍候...",
        })),
    )
        .into_response()
}

pub async fn post_unlock(
    State(state): State<WebAppState>,
    Json(params): Json<UnlockParams>,
) -> Response {
    if params.skip_locked {
        info!(mount_id = ?params.mount_id, "收到 Web API 跳过加密卷、仅挂载未加密卷请求");
        return match state.controller.unlock(params).await {
            Ok(resp) if resp.unlocked => {
                state
                    .push_log("已跳过加密卷，正在仅挂载同盘未加密卷".to_string())
                    .await;
                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "unlocked": true,
                        "skipped": true,
                        "device": "",
                        "message": resp.message.unwrap_or_else(|| "已跳过加密分区，正在打开未加密分区".to_string()),
                    })),
                )
                    .into_response()
            }
            Ok(resp) => err_response(
                StatusCode::BAD_REQUEST,
                "bad_request",
                resp.message
                    .unwrap_or_else(|| "无法跳过加密卷".to_string()),
            ),
            Err(e) => controller_err_response(e),
        };
    }

    if params.device.trim().is_empty() || params.passphrase.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "device 与 passphrase 均不能为空",
        );
    }

    let device_for_log = params.device.clone();
    info!(device = %device_for_log, "收到 Web API 解锁 FileVault 加密卷请求");

    match state.controller.unlock(params).await {
        Ok(resp) if resp.unlocked => {
            state
                .push_log(format!("FileVault 加密卷解锁成功: {}", resp.dev_id))
                .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "unlocked": true,
                    "device": resp.dev_id,
                    "message": resp.message.unwrap_or_else(|| "密码正确，正在打开硬盘...".to_string()),
                })),
            )
                .into_response()
        }
        Ok(resp) => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "ok": false,
                "unlocked": false,
                "device": resp.dev_id,
                "error": "unlock_failed",
                "message": resp.message.unwrap_or_else(|| "密码错误，加密卷解锁失败".to_string()),
            })),
        )
            .into_response(),
        Err(e) => controller_err_response(e),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct MountBusyQuery {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
}

pub async fn get_mount_busy(
    State(state): State<WebAppState>,
    Query(query): Query<MountBusyQuery>,
) -> impl IntoResponse {
    let canon_target = match query.target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(canonical_target_key(t).await),
        None => None,
    };

    let mps: Vec<std::path::PathBuf> = {
        let snap = state.snapshot.read().await;
        if !snap.mounts.is_empty() {
            snap.mounts
                .iter()
                .filter(|m| m.phase == SessionPhase::Mounted)
                .filter(|m| {
                    if let Some(ref id) = query.mount_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        m.mount_id == *id
                    } else if let Some(ref t) = query.target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        m.target == *t || canon_target.as_deref().is_some_and(|ct| m.canon_target == ct)
                    } else {
                        true
                    }
                })
                .map(|m| m.mount_point.clone())
                .collect()
        } else if snap.phase == SessionPhase::Mounted {
            vec![snap.mount_point.clone()]
        } else {
            Vec::new()
        }
    };

    if mps.is_empty() {
        return Json(serde_json::json!({
            "ok": true,
            "busy": false,
            "mount_id": query.mount_id,
            "busy_processes": [],
            "processes": [],
        }));
    }

    let procs = detect_busy_processes_for_mountpoints(mps).await;

    Json(serde_json::json!({
        "ok": true,
        "busy": !procs.is_empty(),
        "mount_id": query.mount_id,
        "busy_processes": procs,
        "processes": procs,
    }))
}

pub async fn post_unmount(State(state): State<WebAppState>, body: Bytes) -> Response {
    let params: UnmountParams = if body.is_empty() {
        UnmountParams::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(p) => p,
            Err(e) => {
                return err_response(
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    format!("无效的 JSON 请求体: {e}"),
                );
            }
        }
    };

    let canon_target = match params.target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(canonical_target_key(t).await),
        None => None,
    };

    let (target_ids, check_mps) = {
        let snap = state.snapshot.read().await;
        if !snap.mounts.is_empty() {
            let idxs = select_target_mount_indices(&snap.mounts, &params, canon_target.as_deref());
            let ids: Vec<String> = idxs.iter().map(|&i| snap.mounts[i].mount_id.clone()).collect();
            let mps: Vec<std::path::PathBuf> = idxs
                .iter()
                .filter(|&&i| snap.mounts[i].phase == SessionPhase::Mounted)
                .map(|&i| snap.mounts[i].mount_point.clone())
                .collect();
            (ids, mps)
        } else if snap.phase == SessionPhase::Mounted {
            (Vec::new(), vec![snap.mount_point.clone()])
        } else {
            (Vec::new(), Vec::new())
        }
    };

    // Safe-eject busy-process guard: inspect ONLY targeted mounted disk(s).
    if !params.force && !check_mps.is_empty() {
        let busy_procs = detect_busy_processes_for_mountpoints(check_mps).await;
        if !busy_procs.is_empty() {
            let summary: Vec<String> = busy_procs
                .iter()
                .map(|p| format!("{} (PID {})", p.comm, p.pid))
                .collect();
            state
                .push_log(format!(
                    "安全弹出暂停：挂载目录正被程序占用 ({})",
                    summary.join(", ")
                ))
                .await;
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "ok": false,
                    "error": "mount_busy",
                    "mount_id": params.mount_id,
                    "message": "有程序正在使用该硬盘中的文件，为防止数据损坏已暂停弹出。请先关闭相关程序后再重试。",
                    "busy_processes": busy_procs,
                })),
            )
                .into_response();
        }
    }

    {
        let mut snap = state.snapshot.write().await;
        snap.auto_slept = false;
        if !snap.mounts.is_empty() {
            for m in &mut snap.mounts {
                if target_ids.contains(&m.mount_id)
                    && matches!(
                        m.phase,
                        SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
                    )
                {
                    let is_cancel = matches!(m.phase, SessionPhase::Booting | SessionPhase::Locked);
                    m.phase = SessionPhase::Unmounting;
                    if is_cancel {
                        m.stage = Some("cancelling".to_string());
                        m.stage_detail = Some("正在取消挂载并释放设备...".to_string());
                        m.stage_pct = Some(50);
                        m.locked_devices.clear();
                    } else {
                        m.stage = Some("syncing_cache".to_string());
                        m.stage_detail = Some("正在将缓存数据安全刷入物理硬盘...".to_string());
                        m.stage_pct = Some(25);
                    }
                }
            }
            snap.recompute_aggregate_from_mounts(&state.config);
        } else if matches!(
            snap.phase,
            SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
        ) {
            let is_cancel = matches!(snap.phase, SessionPhase::Booting | SessionPhase::Locked);
            snap.set_phase(SessionPhase::Unmounting);
            if is_cancel {
                snap.stage = Some("cancelling".to_string());
                snap.stage_detail = Some("正在取消挂载并释放设备...".to_string());
                snap.stage_pct = Some(50);
            } else {
                snap.stage = Some("syncing_cache".to_string());
                snap.stage_detail = Some("正在将缓存数据安全刷入物理硬盘...".to_string());
                snap.stage_pct = Some(25);
            }
        }
    }

    info!(
        mount_id = ?params.mount_id,
        target = ?params.target,
        all = params.all,
        force = params.force,
        stop_vm = params.stop_vm,
        "收到 Web API 安全卸载/弹出请求"
    );

    match state.controller.unmount(params).await {
        Ok(res) => {
            for id in &target_ids {
                state.remove_mount_params_for_id(id).await;
            }
            let current_state = {
                let mut snap = state.snapshot.write().await;
                if snap.web_mode || res.ok {
                    if !target_ids.is_empty() {
                        snap.mounts.retain(|m| !target_ids.contains(&m.mount_id));
                        if snap.mounts.is_empty() {
                            let last_target = snap.last_target.clone();
                            let recent_hotplug = snap.recent_hotplug.clone();
                            let hotplug_seq = snap.hotplug_seq;
                            let recent_hotplug_event = snap.recent_hotplug_event.clone();
                            let disk_topology_seq = snap.disk_topology_seq;
                            let idle_timeout_secs = snap.idle_timeout_secs;
                            snap.reset_to_idle(&state.config);
                            snap.auto_slept = false;
                            snap.last_target = last_target;
                            snap.recent_hotplug = recent_hotplug;
                            snap.hotplug_seq = hotplug_seq;
                            snap.recent_hotplug_event = recent_hotplug_event;
                            snap.disk_topology_seq = disk_topology_seq;
                            snap.idle_timeout_secs = idle_timeout_secs;
                        } else {
                            snap.recompute_aggregate_from_mounts(&state.config);
                        }
                    } else if snap.mounts.is_empty() {
                        let recent_hotplug = snap.recent_hotplug.clone();
                        let hotplug_seq = snap.hotplug_seq;
                        let recent_hotplug_event = snap.recent_hotplug_event.clone();
                        let disk_topology_seq = snap.disk_topology_seq;
                        let idle_timeout_secs = snap.idle_timeout_secs;
                        snap.reset_to_idle(&state.config);
                        snap.auto_slept = false;
                        snap.recent_hotplug = recent_hotplug;
                        snap.hotplug_seq = hotplug_seq;
                        snap.recent_hotplug_event = recent_hotplug_event;
                        snap.disk_topology_seq = disk_topology_seq;
                        snap.idle_timeout_secs = idle_timeout_secs;
                    }
                }
                snap.state
            };
            state
                .push_log(format!("安全卸载结果: ok={}, {}", res.ok, res.message))
                .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": res.ok,
                    "state": current_state,
                    "message": res.message,
                    "warnings": res.warnings,
                })),
            )
                .into_response()
        }
        Err(e) => {
            state.push_log(format!("安全卸载失败: {e}")).await;
            controller_err_response(e)
        }
    }
}

pub async fn post_volume_access(
    State(state): State<WebAppState>,
    Json(params): Json<SetVolumeAccessParams>,
) -> Response {
    match state.controller.set_volume_access(params).await {
        Ok(res) => {
            let (updated_ro_selectors, entry_target, entry_canon_target, single_mount) = {
                let mut snap = state.snapshot.write().await;
                let mut entry_target = None;
                let mut entry_canon_target = None;
                let mut ro_selectors = None;
                let single_mount = snap.mounts.len() <= 1;

                if let Some(entry) = snap.mounts.iter_mut().find(|m| m.mount_id == res.mount_id) {
                    entry_target = Some(entry.target.clone());
                    entry_canon_target = Some(entry.canon_target.clone());
                    if let Some(vol) = entry.volumes.iter_mut().find(|v| v.vol_id == res.vol_id) {
                        vol.read_only = res.read_only;
                        vol.can_toggle_read_only = res.can_toggle_read_only;
                    }
                    ro_selectors = Some(collect_ro_volume_selectors(&entry.volumes));
                }

                for vol in &mut snap.volumes {
                    let matches_mount = vol.mount_id.as_deref() == Some(res.mount_id.as_str())
                        || (vol.mount_id.is_none() && single_mount);
                    if matches_mount && vol.vol_id == res.vol_id {
                        vol.read_only = res.read_only;
                        vol.can_toggle_read_only = res.can_toggle_read_only;
                    }
                }

                (ro_selectors, entry_target, entry_canon_target, single_mount)
            };

            if let Some(ro_selectors) = updated_ro_selectors {
                {
                    let mut by_id = state.mount_params_by_id.write().await;
                    if let Some(saved) = by_id.get_mut(&res.mount_id) {
                        saved.read_only_volumes = ro_selectors.clone();
                        saved.read_only_partitions.clear();
                    }
                }
                {
                    let mut last_guard = state.last_mount_params.write().await;
                    if let Some(last) = last_guard.as_mut() {
                        let same_target = single_mount
                            || entry_target
                                .as_deref()
                                .is_some_and(|t| last.target.trim() == t.trim());
                        if same_target {
                            last.read_only_volumes = ro_selectors.clone();
                            last.read_only_partitions.clear();
                        }
                    }
                }
                if let Some(target_key) = entry_target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let target_owned = target_key.to_string();
                    let canon_owned = entry_canon_target.clone();
                    if let Err(e) = state
                        .update_persisted_config(move |cfg| {
                            cfg.set_read_only_volumes_for_target(
                                &target_owned,
                                canon_owned.as_deref(),
                                ro_selectors,
                            );
                        })
                        .await
                    {
                        warn!(error = %e, "持久化只读卷偏好失败");
                    }
                }
            }

            state
                .push_log(format!(
                    "分区访问模式已更新 [{} / {} ({})]: {}",
                    res.mount_id,
                    res.name,
                    res.device,
                    if res.read_only { "只读 (RO)" } else { "读写 (RW)" }
                ))
                .await;

            (StatusCode::OK, Json(res)).into_response()
        }
        Err(WebControllerError::NotFound(msg)) => {
            err_response(StatusCode::NOT_FOUND, "not_found", msg)
        }
        Err(WebControllerError::BadRequest(msg)) => {
            err_response(StatusCode::BAD_REQUEST, "bad_request", msg)
        }
        Err(WebControllerError::Conflict(msg)) => {
            err_response(StatusCode::CONFLICT, "read_only_locked", msg)
        }
        Err(err) => controller_err_response(err),
    }
}

pub async fn post_fsck(
    State(state): State<WebAppState>,
    Json(params): Json<FsckVolumeParams>,
) -> Response {
    match state.controller.fsck_volume(params).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => controller_err_response(err),
    }
}

#[derive(Debug, Serialize)]
pub struct UsageCommandItem {
    pub label_zh: &'static str,
    pub label_en: &'static str,
    pub command: String,
}

#[derive(Debug, Serialize)]
pub struct UsageGuideResponse {
    pub mount_point: String,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: u32,
    pub pgid: u32,
    pub host_propagation: &'static str,
    pub title_zh: &'static str,
    pub title_en: &'static str,
    pub summary_zh: String,
    pub summary_en: String,
    pub notes_zh: Vec<String>,
    pub notes_en: Vec<String>,
    pub commands: Vec<UsageCommandItem>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_windows_usage_guide(snap: &crate::web::WebSessionSnapshot) -> UsageGuideResponse {
    let mp = snap.mount_point.display().to_string();
    let mode_zh = if snap.read_only { "只读 (RO)" } else { "读写 (RW)" };
    let mode_en = if snap.read_only { "Read-Only (RO)" } else { "Read-Write (RW)" };
    let dir_target = normalize_mount_root_path(&snap.mount_point, true)
        .to_string_lossy()
        .into_owned();

    UsageGuideResponse {
        mount_point: mp.clone(),
        read_only: snap.read_only,
        ignore_permissions: snap.ignore_permissions,
        puid: snap.puid,
        pgid: snap.pgid,
        host_propagation: "direct",
        title_zh: "宿主机目录读写使用指南",
        title_en: "Host Directory Read/Write Usage Guide",
        summary_zh: format!(
            "当前挂载路径为 {mp}（模式：{mode_zh}）。当前运行于本地原生 Windows 模式，通过 WinFsp 直接挂载到宿主机盘符或目录，可在文件资源管理器与命令行中直接访问。"
        ),
        summary_en: format!(
            "Current mount point is {mp} (mode: {mode_en}). Running in native Windows mode: files are mounted directly via WinFsp on the host and accessible from File Explorer or the command line."
        ),
        notes_zh: vec![
            format!("当前访问模式：{mode_zh}。若开启 READ_ONLY=true，任何写操作在 QEMU、macOS Guest 和 Windows WinFsp 三层均会被拒绝。"),
            "通过 WinFsp 直接挂载到 Windows 宿主机，无需 Linux FUSE3 或 Docker 挂载传播即可直接访问。".to_string(),
            "拔出物理硬盘或退出程序前，务必先点击“安全弹出”或调用 POST /api/v1/eject（或 `anymacfs-cli unmount`），等待提示“安全弹出完成，可安全拔出硬盘”。".to_string(),
        ],
        notes_en: vec![
            format!("Active access mode: {mode_en}. With READ_ONLY=true, writes are blocked across QEMU, macOS guest, and Windows WinFsp."),
            "Mounted directly on Windows via WinFsp without Linux FUSE3 or Docker mount propagation.".to_string(),
            "Always run safe eject (`POST /api/v1/eject` or `anymacfs-cli unmount`) before unplugging physical drives or stopping anymacfs.".to_string(),
        ],
        commands: vec![
            UsageCommandItem {
                label_zh: "查看挂载目录内容",
                label_en: "List mounted files",
                command: format!("dir \"{dir_target}\""),
            },
            UsageCommandItem {
                label_zh: "使用 robocopy 拷贝数据",
                label_en: "Copy files with robocopy",
                command: format!("robocopy \"{dir_target}\" .\\apfs-backup /E"),
            },
            UsageCommandItem {
                label_zh: "安全卸载并弹出磁盘",
                label_en: "Safe unmount and eject",
                command: format!("anymacfs-cli unmount {mp}"),
            },
        ],
    }
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn build_unix_usage_guide(snap: &crate::web::WebSessionSnapshot) -> UsageGuideResponse {
    let mp = snap.mount_point.display().to_string();
    let mode_zh = if snap.read_only { "只读 (RO)" } else { "读写 (RW)" };
    let mode_en = if snap.read_only { "Read-Only (RO)" } else { "Read-Write (RW)" };
    let is_native = snap.runtime_mode == "native";

    let (host_propagation, summary_zh, summary_en, eject_note_zh, eject_note_en, commands) =
        if is_native {
            (
                "direct",
                format!(
                    "当前挂载路径为 {mp}（模式：{mode_zh}，PUID={}，PGID={}）。当前运行于本地原生 Linux 模式，通过 FUSE3 直接挂载到宿主机文件系统，无需 Docker 或挂载传播即可直接读写。",
                    snap.puid, snap.pgid
                ),
                format!(
                    "Current mount point is {mp} (mode: {mode_en}, PUID={}, PGID={}). Running in native Linux mode: files are mounted directly via local FUSE3 on the host without Docker.",
                    snap.puid, snap.pgid
                ),
                "拔出物理硬盘或退出程序前，务必先点击“安全弹出”或调用 POST /api/v1/eject（或 `anymacfs unmount`），等待提示“安全弹出完成，可安全拔出硬盘”。".to_string(),
                "Always run safe eject (`POST /api/v1/eject` or `anymacfs unmount`) before unplugging physical drives or stopping anymacfs.".to_string(),
                vec![
                    UsageCommandItem {
                        label_zh: "查看挂载目录内容",
                        label_en: "List mounted files",
                        command: format!("ls -la {mp}"),
                    },
                    UsageCommandItem {
                        label_zh: "使用 rsync 安全增量拷贝数据",
                        label_en: "Copy files with rsync",
                        command: format!("rsync -ah --progress {mp}/ ./apfs-backup/"),
                    },
                    UsageCommandItem {
                        label_zh: "安全卸载并弹出磁盘",
                        label_en: "Safe unmount and eject",
                        command: format!("anymacfs unmount {mp}"),
                    },
                ],
            )
        } else {
            (
                "rshared",
                format!(
                    "当前挂载路径为 {mp}（模式：{mode_zh}，PUID={}，PGID={}）。在 Docker 容器中运行时，必须通过 `:rshared` 挂载传播才能使宿主机直接看到并读写 FUSE 文件系统内容。",
                    snap.puid, snap.pgid
                ),
                format!(
                    "Current mount point is {mp} (mode: {mode_en}, PUID={}, PGID={}). When running inside Docker, bind mount with `:rshared` propagation so the host VFS sees the FUSE filesystem.",
                    snap.puid, snap.pgid
                ),
                "拔出物理硬盘或停止容器前，务必先点击“安全弹出”或调用 POST /api/v1/eject（或 `anymacfs unmount`），等待提示“安全弹出完成，可安全拔出硬盘”。".to_string(),
                "Always run safe eject (`POST /api/v1/eject` or `anymacfs unmount`) before unplugging physical drives or stopping the container.".to_string(),
                vec![
                    UsageCommandItem {
                        label_zh: "查看挂载目录内容",
                        label_en: "List mounted files",
                        command: format!("ls -la {mp}"),
                    },
                    UsageCommandItem {
                        label_zh: "使用 rsync 安全增量拷贝数据",
                        label_en: "Copy files with rsync",
                        command: format!("rsync -ah --progress {mp}/ ./apfs-backup/"),
                    },
                    UsageCommandItem {
                        label_zh: "Docker 启动并启用 :rshared 宿主机挂载传播",
                        label_en: "Docker run with :rshared mount propagation",
                        command: format!(
                            "docker run --rm -it --device /dev/kvm --device /dev/fuse --device /dev/net/tun --cap-add SYS_ADMIN --cap-add NET_ADMIN -v {mp}:{mp}:rshared -v /cache:/cache -e PUID={} -e PGID={} anymacfs",
                            snap.puid, snap.pgid
                        ),
                    },
                    UsageCommandItem {
                        label_zh: "安全卸载并弹出磁盘",
                        label_en: "Safe unmount and eject",
                        command: format!("anymacfs unmount {mp}"),
                    },
                ],
            )
        };

    UsageGuideResponse {
        mount_point: mp,
        read_only: snap.read_only,
        ignore_permissions: snap.ignore_permissions,
        puid: snap.puid,
        pgid: snap.pgid,
        host_propagation,
        title_zh: "宿主机目录读写使用指南",
        title_en: "Host Directory Read/Write Usage Guide",
        summary_zh,
        summary_en,
        notes_zh: vec![
            format!("当前访问模式：{mode_zh}。若开启 READ_ONLY=true，任何写操作在 QEMU、macOS Guest 和 Linux FUSE 三层均会被拒绝 (EROFS)。"),
            if snap.ignore_permissions {
                format!("IGNORE_PERMISSIONS=true：所有文件属主/属组自动映射为 PUID={} / PGID={}，适合 Linux 宿主机直接读写。", snap.puid, snap.pgid)
            } else {
                "IGNORE_PERMISSIONS=false：保留 macOS 原始 UID/GID 与 POSIX 权限位（Linux FUSE 启用 default_permissions）。".to_string()
            },
            eject_note_zh,
        ],
        notes_en: vec![
            format!("Active access mode: {mode_en}. With READ_ONLY=true, writes are blocked across QEMU, macOS guest, and Linux FUSE (EROFS)."),
            if snap.ignore_permissions {
                format!("IGNORE_PERMISSIONS=true: file ownership is mapped to PUID={} / PGID={} for seamless host access.", snap.puid, snap.pgid)
            } else {
                "IGNORE_PERMISSIONS=false: native macOS UID/GID and POSIX permissions are enforced via FUSE default_permissions.".to_string()
            },
            eject_note_en,
        ],
        commands,
    }
}

pub async fn get_usage(State(state): State<WebAppState>) -> impl IntoResponse {
    let snap = state.snapshot.read().await.clone();
    #[cfg(target_os = "windows")]
    let resp = if snap.runtime_mode == "native" {
        build_windows_usage_guide(&snap)
    } else {
        build_unix_usage_guide(&snap)
    };
    #[cfg(not(target_os = "windows"))]
    let resp = build_unix_usage_guide(&snap);

    Json(resp)
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    #[serde(default = "default_tail")]
    pub tail: usize,
}

const fn default_tail() -> usize {
    200
}

pub async fn get_logs(
    State(state): State<WebAppState>,
    Query(query): Query<LogsQuery>,
) -> impl IntoResponse {
    let lines = state.tail_logs(query.tail).await;
    Json(serde_json::json!({
        "lines": lines,
    }))
}

#[derive(Debug, Deserialize)]
pub struct SnapshotsQuery {
    #[serde(default, alias = "dev_id")]
    pub device: Option<String>,
}

async fn resolve_snapshot_device(
    state: &WebAppState,
    explicit: Option<&str>,
) -> Result<String, Response> {
    if let Some(dev) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(dev.to_string());
    }
    let snap = state.snapshot.read().await;
    if let Some(vol) = snap
        .volumes
        .iter()
        .find(|v| v.fs_type.eq_ignore_ascii_case("apfs"))
        .or_else(|| snap.volumes.first())
    {
        if !vol.dev.trim().is_empty() {
            return Ok(vol.dev.clone());
        }
    }
    Err(err_response(
        StatusCode::BAD_REQUEST,
        "bad_request",
        "缺少参数 device，且当前未发现已挂载的 APFS 卷",
    ))
}

pub async fn get_snapshots(
    State(state): State<WebAppState>,
    Query(query): Query<SnapshotsQuery>,
) -> Response {
    let device = match resolve_snapshot_device(&state, query.device.as_deref()).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };

    match state.controller.list_snapshots(device).await {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => controller_err_response(e),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct TimeMachineTimelineQuery {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default, alias = "dev_id")]
    pub device: Option<String>,
}

fn volume_matches_query_device(
    vol: &crate::lifecycle::MountedVolumeStatus,
    device: &str,
) -> bool {
    let d = device.trim();
    if d.is_empty() {
        return false;
    }
    vol.dev.eq_ignore_ascii_case(d)
        || (!vol.uuid.is_empty() && vol.uuid.eq_ignore_ascii_case(d))
        || (!vol.name.is_empty() && vol.name.eq_ignore_ascii_case(d))
}

fn resolve_volume_host_mount_root(
    entry_mount_point: &Path,
    vol: &crate::lifecycle::MountedVolumeStatus,
) -> PathBuf {
    if let Some(ref mp) = vol.mount_point {
        if !mp.as_os_str().is_empty() {
            return mp.clone();
        }
    }
    let sub = vol.mount_subpath.trim().trim_start_matches(['/', '\\']);
    if sub.is_empty() {
        entry_mount_point.to_path_buf()
    } else {
        entry_mount_point.join(sub)
    }
}

async fn probe_single_volume_timemachine(
    state: &WebAppState,
    mount_id: &str,
    entry_mount_point: &Path,
    active_snapshot: Option<String>,
    vol: &crate::lifecycle::MountedVolumeStatus,
) -> crate::timemachine::TimeMachineTimelineResponse {
    let vol_name = (!vol.name.trim().is_empty()).then(|| vol.name.clone());
    let vol_root = resolve_volume_host_mount_root(entry_mount_point, vol);
    let is_apfs = vol.fs_type.to_ascii_lowercase().contains("apfs");

    if is_apfs && !vol.dev.trim().is_empty() {
        match state.controller.list_snapshots(vol.dev.clone()).await {
            Ok(resp) => {
                let timeline = crate::timemachine::build_apfs_timeline(
                    mount_id.to_string(),
                    vol_name.clone(),
                    Some(vol.role.as_str()),
                    &vol.dev,
                    active_snapshot.clone(),
                    Some(&vol_root),
                    &resp.snapshots,
                );
                if timeline.is_time_machine_volume {
                    return timeline;
                }
            }
            Err(e) => {
                warn!(
                    mount_id = %mount_id,
                    dev = %vol.dev,
                    error = %e,
                    "查询 APFS Time Machine 快照失败，尝试回退检查"
                );
                let active_is_tm = active_snapshot
                    .as_deref()
                    .and_then(crate::timemachine::parse_tm_apfs_snapshot_name)
                    .is_some();
                if crate::timemachine::is_backup_volume_role(Some(vol.role.as_str()))
                    || active_is_tm
                {
                    return crate::timemachine::build_apfs_timeline(
                        mount_id.to_string(),
                        vol_name,
                        Some(vol.role.as_str()),
                        &vol.dev,
                        active_snapshot,
                        Some(&vol_root),
                        &[],
                    );
                }
            }
        }
    }

    let scan_root = vol_root.clone();
    let scan_res = tokio::task::spawn_blocking(move || {
        let has_dir = std::fs::symlink_metadata(scan_root.join("Backups.backupdb"))
            .is_ok_and(|m| m.is_dir());
        if !has_dir {
            return (false, Vec::new(), Vec::new());
        }
        let (machines, entries) = crate::timemachine::scan_hfs_backups_backupdb(&scan_root);
        (true, machines, entries)
    })
    .await;

    match scan_res {
        Ok((has_dir, machines, entries)) if has_dir || !entries.is_empty() => {
            crate::timemachine::build_hfs_timeline(
                mount_id.to_string(),
                vol_name,
                active_snapshot,
                has_dir,
                machines,
                entries,
            )
        }
        _ => crate::timemachine::empty_non_tm_timeline(
            mount_id.to_string(),
            vol_name,
            active_snapshot,
        ),
    }
}

pub async fn get_timemachine_timeline(
    State(state): State<WebAppState>,
    Query(query): Query<TimeMachineTimelineQuery>,
) -> Response {
    let mount_id_opt = query
        .mount_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let device_opt = query
        .device
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (mount_id, entry_mp, active_snapshot, volumes) = {
        let snap = state.snapshot.read().await;
        if let Some(ref mid) = mount_id_opt {
            let Some(entry) = snap
                .mounts
                .iter()
                .find(|m| m.mount_id == *mid && m.phase == SessionPhase::Mounted)
            else {
                return err_response(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    format!("未找到对应的已挂载硬盘会话: {mid}"),
                );
            };
            (
                entry.mount_id.clone(),
                entry.mount_point.clone(),
                entry.active_snapshot.clone(),
                entry.volumes.clone(),
            )
        } else if let Some(ref dev) = device_opt {
            if let Some(entry) = snap
                .mounts
                .iter()
                .find(|m| {
                    m.phase == SessionPhase::Mounted
                        && m.volumes
                            .iter()
                            .any(|v| volume_matches_query_device(v, dev))
                })
                .or_else(|| {
                    snap.mounts
                        .iter()
                        .find(|m| m.phase == SessionPhase::Mounted)
                })
            {
                (
                    entry.mount_id.clone(),
                    entry.mount_point.clone(),
                    entry.active_snapshot.clone(),
                    entry.volumes.clone(),
                )
            } else if snap.phase == SessionPhase::Mounted {
                (
                    String::new(),
                    snap.mount_point.clone(),
                    snap.active_snapshot.clone(),
                    snap.volumes.clone(),
                )
            } else {
                return err_response(
                    StatusCode::CONFLICT,
                    "not_mounted",
                    "当前没有已挂载的硬盘",
                );
            }
        } else if let Some(entry) = snap
            .mounts
            .iter()
            .find(|m| m.phase == SessionPhase::Mounted)
        {
            (
                entry.mount_id.clone(),
                entry.mount_point.clone(),
                entry.active_snapshot.clone(),
                entry.volumes.clone(),
            )
        } else if snap.phase == SessionPhase::Mounted {
            (
                String::new(),
                snap.mount_point.clone(),
                snap.active_snapshot.clone(),
                snap.volumes.clone(),
            )
        } else {
            return err_response(
                StatusCode::CONFLICT,
                "not_mounted",
                "当前没有已挂载的硬盘",
            );
        }
    };

    if let Some(ref dev) = device_opt {
        if let Some(vol) = volumes
            .iter()
            .find(|v| volume_matches_query_device(v, dev))
        {
            let timeline = probe_single_volume_timemachine(
                &state,
                &mount_id,
                &entry_mp,
                active_snapshot,
                vol,
            )
            .await;
            return Json(timeline).into_response();
        }
        return Json(crate::timemachine::empty_non_tm_timeline(
            mount_id,
            None,
            active_snapshot,
        ))
        .into_response();
    }

    if volumes.is_empty() {
        let scan_root = entry_mp.clone();
        let scan_res = tokio::task::spawn_blocking(move || {
            let has_dir = std::fs::symlink_metadata(scan_root.join("Backups.backupdb"))
                .is_ok_and(|m| m.is_dir());
            if !has_dir {
                return (false, Vec::new(), Vec::new());
            }
            let (machines, entries) = crate::timemachine::scan_hfs_backups_backupdb(&scan_root);
            (true, machines, entries)
        })
        .await;
        let timeline = match scan_res {
            Ok((has_dir, machines, entries)) if has_dir || !entries.is_empty() => {
                crate::timemachine::build_hfs_timeline(
                    mount_id,
                    None,
                    active_snapshot,
                    has_dir,
                    machines,
                    entries,
                )
            }
            _ => crate::timemachine::empty_non_tm_timeline(mount_id, None, active_snapshot),
        };
        return Json(timeline).into_response();
    }

    // Prioritize any explicit Backup-role volume first; otherwise probe volumes in order
    // and return the first Time Machine volume found.
    let mut ordered_indices: Vec<usize> = (0..volumes.len()).collect();
    ordered_indices.sort_by_key(|&i| {
        if crate::timemachine::is_backup_volume_role(Some(volumes[i].role.as_str())) {
            0
        } else {
            1
        }
    });

    let mut fallback_resp = None;
    for idx in ordered_indices {
        let resp = probe_single_volume_timemachine(
            &state,
            &mount_id,
            &entry_mp,
            active_snapshot.clone(),
            &volumes[idx],
        )
        .await;
        if resp.is_time_machine_volume {
            return Json(resp).into_response();
        }
        if fallback_resp.is_none() {
            fallback_resp = Some(resp);
        }
    }

    Json(fallback_resp.unwrap_or_else(|| {
        crate::timemachine::empty_non_tm_timeline(mount_id, None, active_snapshot)
    }))
    .into_response()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSnapshotParams {
    #[serde(default, alias = "dev_id")]
    pub device: Option<String>,
    #[serde(alias = "name")]
    pub snapshot_name: String,
}

pub async fn post_snapshots_create(
    State(state): State<WebAppState>,
    Json(params): Json<CreateSnapshotParams>,
) -> Response {
    let device = match resolve_snapshot_device(&state, params.device.as_deref()).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let snap_name = params.snapshot_name.trim().to_string();
    if snap_name.is_empty() || snap_name.contains('\0') || snap_name.contains('/') {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "快照名称不能为空，且不能包含 '/' 或空字符",
        );
    }

    info!(device = %device, snapshot = %snap_name, "收到 Web API 创建 APFS 快照请求");
    match state
        .controller
        .create_snapshot(device.clone(), snap_name.clone())
        .await
    {
        Ok(resp) => {
            state
                .push_log(format!(
                    "已创建 APFS 本地快照: device={}, snapshot={}",
                    resp.dev_id, resp.snapshot_name
                ))
                .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": resp.created,
                    "dev_id": resp.dev_id,
                    "snapshot_name": resp.snapshot_name,
                    "created": resp.created,
                })),
            )
                .into_response()
        }
        Err(e) => controller_err_response(e),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MountSnapshotParams {
    #[serde(default, alias = "dev_id")]
    pub device: Option<String>,
    #[serde(default, alias = "name")]
    pub snapshot_name: Option<String>,
}

pub async fn post_snapshots_mount(
    State(state): State<WebAppState>,
    peer_ext: Option<axum::extract::Extension<crate::daemon::DaemonPeerContext>>,
    Json(params): Json<MountSnapshotParams>,
) -> Response {
    let peer_default_mount_base =
        peer_ext.and_then(|axum::extract::Extension(peer)| peer.default_mount_base);
    let snap_opt = params
        .snapshot_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(ref s) = snap_opt {
        if s.contains('\0') || s.contains('/') {
            return err_response(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "快照名称不能包含 '/' 或空字符",
            );
        }
    }

    let (
        target_mount_id,
        target_override,
        has_other_active,
        matched_vol_filter,
        orig_entry_read_only,
        orig_entry_active_snapshot,
    ) = {
        let snap = state.snapshot.read().await;
        let matched_entry = params
            .device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|dev| {
                snap.mounts
                    .iter()
                    .find(|m| m.volumes.iter().any(|v| v.dev.eq_ignore_ascii_case(dev)))
            })
            .or_else(|| {
                snap.mounts
                    .iter()
                    .find(|m| m.phase == SessionPhase::Mounted)
                    .or_else(|| snap.mounts.first())
            });

        if let Some(entry) = matched_entry {
            let active = matches!(
                entry.phase,
                SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
            );
            let other_active = snap.mounts.iter().any(|m| {
                m.mount_id != entry.mount_id
                    && matches!(
                        m.phase,
                        SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
                    )
            });
            let vol_filter = if entry.volumes.len() > 1 {
                params.device.as_deref().and_then(|dev| {
                    let d = dev.trim();
                    entry
                        .volumes
                        .iter()
                        .find(|v| v.dev.eq_ignore_ascii_case(d))
                        .map(|v| {
                            if !v.uuid.is_empty() {
                                v.uuid.clone()
                            } else {
                                v.name.clone()
                            }
                        })
                })
            } else {
                None
            };
            (
                Some(entry.mount_id.clone()),
                Some(entry.target.clone()),
                other_active,
                if active { vol_filter } else { None },
                entry.read_only,
                entry.active_snapshot.clone(),
            )
        } else {
            let active = matches!(
                snap.phase,
                SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
            );
            let vol_filter = if snap.volumes.len() > 1 {
                params.device.as_deref().and_then(|dev| {
                    let d = dev.trim();
                    snap.volumes
                        .iter()
                        .find(|v| v.dev.eq_ignore_ascii_case(d))
                        .map(|v| {
                            if !v.uuid.is_empty() {
                                v.uuid.clone()
                            } else {
                                v.name.clone()
                            }
                        })
                })
            } else {
                None
            };
            (
                None,
                None,
                false,
                if active { vol_filter } else { None },
                snap.read_only,
                snap.active_snapshot.clone(),
            )
        }
    };

    let saved_for_mount = if let Some(ref mid) = target_mount_id {
        state.mount_params_by_id.read().await.get(mid).cloned()
    } else {
        None
    };
    let mut remount_params = if let Some(saved) = saved_for_mount.clone() {
        saved
    } else if let Some(last) = state.get_or_synthesize_last_mount_params().await {
        last
    } else {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "当前无已挂载或历史目标磁盘，请先挂载磁盘",
        );
    };

    // Preserve the pre-snapshot session's read-only preference so switching back to live volume
    // never silently upgrades an originally read-only disk into read-write.
    let orig_read_only = if let Some(ref saved) = saved_for_mount {
        saved.read_only.unwrap_or_else(|| {
            if orig_entry_active_snapshot.is_none() {
                orig_entry_read_only
            } else {
                state.config.read_only
            }
        })
    } else if orig_entry_active_snapshot.is_none() {
        orig_entry_read_only
    } else {
        remount_params.read_only.unwrap_or(state.config.read_only)
    };

    if let Some(t) = target_override {
        remount_params.target = t;
    }
    if remount_params
        .mount_point
        .as_ref()
        .is_some_and(|p| p.to_string_lossy().trim().is_empty())
    {
        remount_params.mount_point = None;
    }
    if remount_params.mount_point.is_none() && remount_params.peer_mount_base.is_none() {
        remount_params.peer_mount_base = peer_default_mount_base;
    }
    if remount_params.volume.is_none() {
        remount_params.volume = matched_vol_filter;
    }

    remount_params.snapshot = snap_opt.clone();
    let force_ro = tokio::task::spawn_blocking({
        let p = PathBuf::from(&remount_params.target);
        move || {
            crate::disk::format::probe_image_format(&p)
                .ok()
                .is_some_and(|f| f.force_read_only)
        }
    })
    .await
    .unwrap_or(false);
    let remount_engine = remount_params
        .engine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| <crate::config::MountEngine as std::str::FromStr>::from_str(s).ok())
        .unwrap_or(state.config.engine);
    let remount_force_ro = force_ro || remount_engine == crate::config::MountEngine::Native;
    if snap_opt.is_none() {
        // Returning to live mount; preserve original read-only preference and inherent RO locks.
        remount_params.read_only = Some(orig_read_only || remount_force_ro);
    } else if remount_force_ro {
        remount_params.read_only = Some(true);
    }

    if let Some(ref mid) = target_mount_id {
        {
            let mut snap = state.snapshot.write().await;
            if let Some(m) = snap.mounts.iter_mut().find(|m| m.mount_id == *mid) {
                m.phase = SessionPhase::Unmounting;
            }
            snap.auto_slept = false;
            snap.recompute_aggregate_from_mounts(&state.config);
        }
        info!(
            mount_id = %mid,
            target = %remount_params.target,
            snapshot = ?snap_opt,
            "切换 APFS 快照/实时卷挂载前，先安全卸载目标磁盘"
        );
        let runtime_has_other = has_other_active;
        let _ = runtime_has_other;
        if let Err(e) = state
            .controller
            .unmount(UnmountParams {
                mount_id: Some(mid.clone()),
                target: None,
                all: false,
                force: false,
                stop_vm: false,
            })
            .await
        {
            state
                .push_log(format!("切换快照前卸载当前会话失败: {e}"))
                .await;
            return controller_err_response(e);
        }
        let mut snap = state.snapshot.write().await;
        snap.mounts.retain(|m| m.mount_id != *mid);
        snap.recompute_aggregate_from_mounts(&state.config);
    } else {
        let need_unmount = {
            let snap = state.snapshot.read().await;
            matches!(
                snap.phase,
                SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
            )
        };
        if need_unmount {
            {
                let mut snap = state.snapshot.write().await;
                snap.set_phase(SessionPhase::Unmounting);
                snap.auto_slept = false;
            }
            if let Err(e) = state
                .controller
                .unmount(UnmountParams {
                    mount_id: None,
                    target: None,
                    all: true,
                    force: false,
                    stop_vm: false,
                })
                .await
            {
                state
                    .push_log(format!("切换快照前卸载当前会话失败: {e}"))
                    .await;
                return controller_err_response(e);
            }
        }
    }

    let target = remount_params.target.clone();
    let canon_target = canonical_target_key(&target).await;
    let display_name = derive_display_name(&target);
    let new_mount_id = state.next_mount_id();
    {
        let mut snap = state.snapshot.write().await;
        let entry_mp = remount_params
            .mount_point
            .clone()
            .or_else(|| remount_params.peer_mount_base.clone())
            .unwrap_or_else(|| state.config.mount_point.clone());
        let entry_ro = snap_opt.is_some()
            || remount_force_ro
            || remount_params
                .read_only
                .unwrap_or(state.config.read_only);
        let entry_bus = remount_params
            .disk_bus
            .clone()
            .unwrap_or_else(|| state.config.disk_bus.resolve_effective().as_str().to_string());
        let hint = format_host_usage_hint_for_mode(
            &snap.runtime_mode,
            &entry_mp,
            entry_ro,
        );
        snap.mounts.push(MountedDiskEntry {
            mount_id: new_mount_id.clone(),
            canon_target,
            slot_serial: None,
            engine: None,
            disk_bus: Some(entry_bus),
            phase: SessionPhase::Booting,
            target: target.clone(),
            display_name: display_name.clone(),
            mount_point: entry_mp,
            finder_root: format!("/{display_name}"),
            host_usage_hint: Some(hint),
            read_only: entry_ro,
            ignore_permissions: remount_params
                .ignore_permissions
                .unwrap_or(state.config.ignore_permissions),
            active_snapshot: snap_opt.clone(),
            locked_devices: Vec::new(),
            stage: Some("checking_safety".to_string()),
            stage_detail: Some("正在检查磁盘锁与安全状态...".to_string()),
            stage_pct: Some(5),
            volumes: Vec::new(),
            stats: IoStatsSnapshot::default(),
            error: None,
        });
        snap.recompute_aggregate_from_mounts(&state.config);
    }

    state.save_mount_params_for_id(&new_mount_id, &remount_params).await;
    if let Some(ref old_id) = target_mount_id {
        state.remove_mount_params_for_id(old_id).await;
    }

    let msg = match &snap_opt {
        Some(s) => format!("正在以只读方式重新挂载 APFS 快照 '{s}'"),
        None if orig_read_only || remount_force_ro => "正在切回实时只读 APFS 卷".to_string(),
        None => "正在切回实时可读写 APFS 卷".to_string(),
    };
    state.push_log(msg.clone()).await;

    let st = state.clone();
    let mount_id_bg = new_mount_id.clone();
    let peer_mount_base_bg = remount_params.peer_mount_base.clone();
    tokio::spawn(crate::PEER_MOUNT_BASE.scope(peer_mount_base_bg, async move {
        if let Err(err) = st
            .controller
            .mount_with_id(mount_id_bg.clone(), remount_params)
            .await
        {
            error!(mount_id = %mount_id_bg, error = %err, "快照/实时卷重新挂载失败");
            st.push_log(format!("快照/实时卷重新挂载失败 [{mount_id_bg}]: {err}"))
                .await;
            // If pre-flight rejects immediately (e.g. 403 permission_denied), drop the
            // transient Booting placeholder instead of leaving a stale failed card behind.
            if matches!(err, WebControllerError::Forbidden(_)) {
                let mut snap = st.snapshot.write().await;
                snap.mounts.retain(|m| m.mount_id != mount_id_bg);
                snap.recompute_aggregate_from_mounts(&st.config);
                st.remove_mount_params_for_id(&mount_id_bg).await;
            } else {
                let mut snap = st.snapshot.write().await;
                mark_mount_error(&mut snap, &st.config, &mount_id_bg, err.to_string());
            }
        }
    }));

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "mount_id": new_mount_id,
            "state": "booting",
            "target": target,
            "active_snapshot": snap_opt,
            "message": msg,
        })),
    )
        .into_response()
}

pub async fn get_idle_settings(State(state): State<WebAppState>) -> impl IntoResponse {
    let snap = state.snapshot.read().await;
    Json(serde_json::json!({
        "ok": true,
        "idle_timeout_secs": state.get_idle_timeout_secs(),
        "auto_slept": snap.auto_slept,
        "last_target": snap.last_target,
    }))
}

#[derive(Debug, Clone, Deserialize)]
pub struct IdleSettingsParams {
    pub idle_timeout_secs: u64,
}

pub async fn post_idle_settings(
    State(state): State<WebAppState>,
    Json(params): Json<IdleSettingsParams>,
) -> impl IntoResponse {
    state.set_idle_timeout_secs(params.idle_timeout_secs).await;
    if let Err(e) = state
        .update_persisted_config(|cfg| {
            cfg.idle_timeout_secs = Some(params.idle_timeout_secs);
        })
        .await
    {
        warn!(error = %e, "持久化空闲自动休眠超时失败");
    }
    info!(
        idle_timeout_secs = params.idle_timeout_secs,
        "已更新空闲自动休眠超时设置"
    );
    state
        .push_log(if params.idle_timeout_secs == 0 {
            "已关闭空闲自动休眠".to_string()
        } else {
            format!("已设置空闲自动休眠超时为 {} 秒", params.idle_timeout_secs)
        })
        .await;
    Json(serde_json::json!({
        "ok": true,
        "idle_timeout_secs": params.idle_timeout_secs,
    }))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdatePreferencesParams {
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub default_read_only: Option<bool>,
    #[serde(default)]
    pub read_only_volumes_by_target: Option<BTreeMap<String, Vec<String>>>,
}

pub async fn get_preferences(State(state): State<WebAppState>) -> impl IntoResponse {
    let cfg = state.get_persisted_config().await;
    let effective_idle = cfg
        .idle_timeout_secs
        .unwrap_or_else(|| state.get_idle_timeout_secs());
    Json(serde_json::json!({
        "ok": true,
        "idle_timeout_secs": effective_idle,
        "default_read_only": cfg.default_read_only,
        "read_only_volumes_by_target": cfg.read_only_volumes_by_target,
    }))
}

pub async fn post_preferences(
    State(state): State<WebAppState>,
    Json(params): Json<UpdatePreferencesParams>,
) -> Response {
    if let Some(secs) = params.idle_timeout_secs {
        state.set_idle_timeout_secs(secs).await;
    }
    match state
        .update_persisted_config(|cfg| {
            if let Some(secs) = params.idle_timeout_secs {
                cfg.idle_timeout_secs = Some(secs);
            }
            if let Some(ro) = params.default_read_only {
                cfg.default_read_only = Some(ro);
            }
            if let Some(map) = params.read_only_volumes_by_target {
                cfg.read_only_volumes_by_target = map;
            }
        })
        .await
    {
        Ok(saved) => {
            let effective_idle = saved
                .idle_timeout_secs
                .unwrap_or_else(|| state.get_idle_timeout_secs());
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "idle_timeout_secs": effective_idle,
                    "default_read_only": saved.default_read_only,
                    "read_only_volumes_by_target": saved.read_only_volumes_by_target,
                })),
            )
                .into_response()
        }
        Err(e) => err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_save_failed",
            format!("保存持久化配置失败: {e}"),
        ),
    }
}

pub async fn post_idle_sleep(State(state): State<WebAppState>) -> Response {
    let (has_pending, active_mps) = {
        let snap = state.snapshot.read().await;
        let pending = snap.mounts.iter().any(|m| {
            matches!(
                m.phase,
                SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Unmounting
            )
        });
        let mps: Vec<std::path::PathBuf> = if !snap.mounts.is_empty() {
            snap.mounts
                .iter()
                .filter(|m| m.phase == SessionPhase::Mounted)
                .map(|m| m.mount_point.clone())
                .collect()
        } else if snap.phase == SessionPhase::Mounted {
            vec![snap.mount_point.clone()]
        } else {
            Vec::new()
        };
        (pending, mps)
    };

    if has_pending {
        return err_response(
            StatusCode::CONFLICT,
            "conflict",
            "存在正在启动、解锁或弹出中的硬盘，请稍后再休眠",
        );
    }

    if !active_mps.is_empty() {
        let busy_procs = detect_busy_processes_for_mountpoints(active_mps).await;
        if !busy_procs.is_empty() {
            let summary: Vec<String> = busy_procs
                .iter()
                .map(|p| format!("{} (PID {})", p.comm, p.pid))
                .collect();
            state
                .push_log(format!(
                    "手动休眠暂停：挂载目录正被程序占用 ({})",
                    summary.join(", ")
                ))
                .await;
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "ok": false,
                    "error": "mount_busy",
                    "message": "有程序正在使用已挂载硬盘中的文件，为防止数据损坏已暂停休眠。",
                    "busy_processes": busy_procs,
                })),
            )
                .into_response();
        }
    }

    let saved_mounts = state.snapshot_active_sleep_mounts().await;
    let saved_count = saved_mounts.len();
    if saved_count > 0 {
        state.save_sleep_mounts(saved_mounts).await;
    }

    match state.controller.sleep_now().await {
        Ok(slept) => {
            let effective_slept = if slept > 0 { slept } else { saved_count };
            let message = if effective_slept == 0 {
                "当前无活动挂载，存储引擎已处于休眠状态".to_string()
            } else {
                format!("已休眠卸载 {effective_slept} 块硬盘并释放虚拟机内存")
            };
            {
                let mut snap = state.snapshot.write().await;
                let last_target = snap.last_target.clone();
                let recent_hotplug = snap.recent_hotplug.clone();
                let hotplug_seq = snap.hotplug_seq;
                let recent_hotplug_event = snap.recent_hotplug_event.clone();
                let disk_topology_seq = snap.disk_topology_seq;
                let idle_timeout_secs = snap.idle_timeout_secs;
                if snap.web_mode {
                    snap.reset_to_idle(&state.config);
                    snap.auto_slept = effective_slept > 0;
                    snap.last_target = last_target;
                    snap.recent_hotplug = recent_hotplug;
                    snap.hotplug_seq = hotplug_seq;
                    snap.recent_hotplug_event = recent_hotplug_event;
                    snap.disk_topology_seq = disk_topology_seq;
                    snap.idle_timeout_secs = idle_timeout_secs;
                }
            }
            state.mount_params_by_id.write().await.clear();
            state.push_log(message.clone()).await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "message": message,
                    "slept_count": effective_slept,
                })),
            )
                .into_response()
        }
        Err(e) => {
            state.push_log(format!("休眠释放内存失败: {e}")).await;
            controller_err_response(e)
        }
    }
}

struct WakeInProgressGuard {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl WakeInProgressGuard {
    fn try_acquire(flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        use std::sync::atomic::Ordering;
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self {
                flag: std::sync::Arc::clone(flag),
            })
    }
}

impl Drop for WakeInProgressGuard {
    fn drop(&mut self) {
        self.flag
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

pub async fn post_wake(
    State(state): State<WebAppState>,
    peer_ext: Option<axum::extract::Extension<crate::daemon::DaemonPeerContext>>,
) -> Response {
    let peer_default_mount_base =
        peer_ext.and_then(|axum::extract::Extension(peer)| peer.default_mount_base);
    let Some(_wake_guard) = WakeInProgressGuard::try_acquire(&state.wake_in_progress) else {
        return err_response(
            StatusCode::CONFLICT,
            "conflict",
            "正在唤醒并重新连接硬盘，请勿重复请求",
        );
    };

    let (phase, auto_slept) = {
        let snap = state.snapshot.read().await;
        (snap.phase, snap.auto_slept)
    };

    if !matches!(phase, SessionPhase::Idle | SessionPhase::Error) {
        return err_response(
            StatusCode::CONFLICT,
            "conflict",
            format!("当前会话处于 {:?} 状态，无需唤醒", phase),
        );
    }

    if !auto_slept {
        return err_response(
            StatusCode::CONFLICT,
            "conflict",
            "当前会话不处于自动休眠状态",
        );
    }

    let mut wake_list = state.take_sleep_mounts().await;
    if wake_list.is_empty() {
        if let Some(single) = state.get_or_synthesize_last_mount_params().await {
            wake_list.push(single);
        }
    }
    if wake_list.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "未找到上次挂载配置，无法执行热唤醒",
        );
    }

    let has_complete_snapshot = crate::qemu::snapshot::list_snapshots(&state.config.cache_dir)
        .ok()
        .is_some_and(|snaps| snaps.iter().any(|s| s.complete_files));

    let mut mount_ids = Vec::with_capacity(wake_list.len());
    let mut targets = Vec::with_capacity(wake_list.len());
    let mut prepared = Vec::with_capacity(wake_list.len());

    for mut params in wake_list {
        let target = params.target.trim().to_string();
        if target.is_empty() {
            continue;
        }
        params.target = target.clone();
        if params
            .mount_point
            .as_ref()
            .is_some_and(|p| p.to_string_lossy().trim().is_empty())
        {
            params.mount_point = None;
        }
        if params.mount_point.is_none() && params.peer_mount_base.is_none() {
            params.peer_mount_base = peer_default_mount_base.clone();
        }
        if has_complete_snapshot || params.fast_boot.is_none() {
            params.fast_boot = Some(has_complete_snapshot || state.config.fast_boot);
        }
        let canon_target = canonical_target_key(&target).await;
        let display_name = derive_display_name(&target);
        let mount_id = state.next_mount_id();
        let active_snapshot = params
            .snapshot
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let format_check = tokio::task::spawn_blocking({
            let p = PathBuf::from(&target);
            move || crate::disk::format::probe_image_format(&p).ok()
        })
        .await
        .ok()
        .flatten();
        if let Some(ref fmt) = format_check {
            if !fmt.supported {
                state
                    .push_log(format!(
                        "跳过热唤醒不支持的镜像 [{target}]: {}",
                        fmt.unsupported_reason.as_deref().unwrap_or("不支持的镜像格式")
                    ))
                    .await;
                continue;
            }
        }
        let force_ro = format_check.as_ref().is_some_and(|f| f.force_read_only);
        let wake_engine = params
            .engine
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| <crate::config::MountEngine as std::str::FromStr>::from_str(s).ok())
            .unwrap_or(state.config.engine);
        let wake_force_ro = force_ro || wake_engine == crate::config::MountEngine::Native;
        if wake_force_ro {
            params.read_only = Some(true);
        }

        state.save_mount_params_for_id(&mount_id, &params).await;
        mount_ids.push(mount_id.clone());
        targets.push(target.clone());
        prepared.push((mount_id, target, canon_target, display_name, active_snapshot, params));
    }

    if prepared.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "未找到有效的休眠磁盘配置，无法执行热唤醒",
        );
    }

    {
        let mut snap = state.snapshot.write().await;
        for (mount_id, target, canon_target, display_name, active_snapshot, params) in &prepared {
            snap.mounts.retain(|m| {
                !(m.phase == SessionPhase::Error
                    && (m.canon_target == *canon_target || m.target == *target))
            });
            let entry_mp = params
                .mount_point
                .clone()
                .or_else(|| params.peer_mount_base.clone())
                .unwrap_or_else(|| state.config.mount_point.clone());
            let entry_ro = params
                .read_only
                .map(|ro| ro || active_snapshot.is_some())
                .unwrap_or_else(|| state.config.read_only || active_snapshot.is_some());
            let entry_bus = params
                .disk_bus
                .clone()
                .unwrap_or_else(|| state.config.disk_bus.resolve_effective().as_str().to_string());
            let hint = format_host_usage_hint_for_mode(
                &snap.runtime_mode,
                &entry_mp,
                entry_ro,
            );
            snap.mounts.push(MountedDiskEntry {
                mount_id: mount_id.clone(),
                canon_target: canon_target.clone(),
                slot_serial: None,
                engine: None,
                disk_bus: Some(entry_bus),
                phase: SessionPhase::Booting,
                target: target.clone(),
                display_name: display_name.clone(),
                mount_point: entry_mp,
                finder_root: format!("/{display_name}"),
                host_usage_hint: Some(hint),
                read_only: entry_ro,
                ignore_permissions: params
                    .ignore_permissions
                    .unwrap_or(state.config.ignore_permissions),
                active_snapshot: active_snapshot.clone(),
                locked_devices: Vec::new(),
                stage: Some("checking_safety".to_string()),
                stage_detail: Some("正在检查磁盘锁与安全状态...".to_string()),
                stage_pct: Some(5),
                volumes: Vec::new(),
                stats: IoStatsSnapshot::default(),
                error: None,
            });
            if let Some(fb) = params.fast_boot {
                snap.fast_boot = fb;
            }
        }
        snap.auto_slept = false;
        snap.recompute_aggregate_from_mounts(&state.config);
    }

    for (mount_id, target, _, _, _, params) in prepared {
        info!(mount_id = %mount_id, target = %target, fast_boot = ?params.fast_boot, "收到 Web API 热唤醒挂载请求");
        state
            .push_log(format!("开始热唤醒挂载 [{mount_id}]: target={target}"))
            .await;

        let st = state.clone();
        let mount_id_bg = mount_id.clone();
        let peer_mount_base_bg = params.peer_mount_base.clone();
        tokio::spawn(crate::PEER_MOUNT_BASE.scope(peer_mount_base_bg, async move {
            if let Err(err) = st.controller.mount_with_id(mount_id_bg.clone(), params).await {
                error!(mount_id = %mount_id_bg, error = %err, "热唤醒挂载失败");
                st.push_log(format!("热唤醒挂载失败 [{mount_id_bg}]: {err}"))
                    .await;
                let mut snap = st.snapshot.write().await;
                mark_mount_error(&mut snap, &st.config, &mount_id_bg, err.to_string());
            }
        }));
    }

    let first_mount_id = mount_ids.first().cloned().unwrap_or_default();
    let first_target = targets.first().cloned().unwrap_or_default();
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "mount_id": first_mount_id,
            "mount_ids": mount_ids,
            "state": "booting",
            "target": first_target,
            "targets": targets,
            "message": "正在唤醒并重新连接硬盘，请稍候...",
        })),
    )
        .into_response()
}

fn normalize_mount_root_path(mount_root: &Path, is_windows: bool) -> PathBuf {
    if is_windows {
        let s = mount_root.to_string_lossy();
        let trimmed = s.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(format!("{trimmed}\\"));
        }
    }
    mount_root.to_path_buf()
}

fn is_winfsp_canonicalize_fallback_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(1) | Some(50) | Some(87) | Some(1005))
}

/// Canonicalize `path` for `/api/v1/system/open-folder`.
/// On Windows, `std::fs::canonicalize` invokes `GetFinalPathNameByHandleW`, which can
/// return `ERROR_UNRECOGNIZED_VOLUME` (1005) or `ERROR_INVALID_FUNCTION` (1) on WinFsp
/// virtual drive letters (`W:\`) even when the mounted volume is healthy. In that case,
/// fall back to `path` itself when `std::fs::metadata(path)` succeeds.
fn resolve_accessible_open_path(path: &Path, is_windows: bool) -> std::io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(p) => Ok(p),
        Err(e) if is_windows && is_winfsp_canonicalize_fallback_error(&e) => {
            std::fs::metadata(path)?;
            Ok(path.to_path_buf())
        }
        Err(e) => Err(e),
    }
}

fn resolve_relative_open_subpath(
    raw_path: &str,
    finder_root: &str,
    is_windows: bool,
) -> Result<Vec<String>, (&'static str, &'static str)> {
    if raw_path.contains('\0') {
        return Err(("invalid_path", "路径包含非法空字符"));
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .all(|c| c == '/' || (is_windows && c == '\\'))
    {
        return Ok(Vec::new());
    }
    if is_windows {
        let b = trimmed.as_bytes();
        if trimmed.starts_with(r"\\")
            || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        {
            return Err(("invalid_path", "不允许越界路径"));
        }
    }

    let normalized = if is_windows {
        trimmed.replace('\\', "/")
    } else {
        trimmed.to_string()
    };
    let normalized = normalized.trim_start_matches('/');
    let root_key_owned = finder_root.trim().replace('\\', "/");
    let root_key = root_key_owned.trim_matches('/');

    let rel = if !root_key.is_empty() {
        let matches_root = if is_windows {
            normalized.eq_ignore_ascii_case(root_key)
        } else {
            normalized == root_key
        };
        if matches_root {
            ""
        } else if normalized.len() > root_key.len()
            && normalized.as_bytes()[root_key.len()] == b'/'
            && ((is_windows && normalized[..root_key.len()].eq_ignore_ascii_case(root_key))
                || (!is_windows && &normalized[..root_key.len()] == root_key))
        {
            &normalized[root_key.len() + 1..]
        } else {
            normalized
        }
    } else {
        normalized
    };

    let mut parts = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || (is_windows && seg.contains(':')) {
            return Err(("invalid_path", "不允许越界路径"));
        }
        parts.push(seg.to_string());
    }
    Ok(parts)
}

fn normalize_for_prefix_match(raw: &str, is_windows: bool) -> String {
    let mut s = raw.trim().to_string();
    if is_windows {
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_string();
        }
        s = s.replace('\\', "/");
        let bytes = s.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            s.push('/');
        }
        s = s.to_ascii_lowercase();
    }
    while s.len() > 1 && s.ends_with('/') {
        if is_windows && s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    s
}

fn is_path_within_mount_root(target: &str, root: &str, is_windows: bool) -> bool {
    let norm_root = normalize_for_prefix_match(root, is_windows);
    let norm_target = normalize_for_prefix_match(target, is_windows);
    if norm_root.is_empty() || norm_target.is_empty() {
        return false;
    }
    if norm_target == norm_root {
        return true;
    }
    if norm_root.ends_with('/') {
        norm_target.starts_with(&norm_root)
    } else {
        norm_target
            .strip_prefix(&norm_root)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct OpenFolderBody {
    #[serde(default)]
    pub mount_id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

pub async fn post_system_open_folder(
    State(state): State<WebAppState>,
    body: Bytes,
) -> Response {
    handle_system_open_folder_inner(state, body, crate::config::has_desktop_gui_session()).await
}

async fn handle_system_open_folder_inner(
    state: WebAppState,
    body: Bytes,
    has_gui_session: bool,
) -> Response {
    let req: OpenFolderBody = if body.is_empty() {
        OpenFolderBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return err_response(
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    format!("无效的 JSON 请求体: {e}"),
                );
            }
        }
    };

    let mount_id_opt = req
        .mount_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let (mount_root, finder_root) = {
        let snap = state.snapshot.read().await;
        if let Some(ref mid) = mount_id_opt {
            let Some(entry) = snap
                .mounts
                .iter()
                .find(|m| m.mount_id == *mid && m.phase == SessionPhase::Mounted)
            else {
                return err_response(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    format!("未找到对应的已挂载硬盘会话: {mid}"),
                );
            };
            (entry.mount_point.clone(), entry.finder_root.clone())
        } else if let Some(entry) = snap
            .mounts
            .iter()
            .find(|m| m.phase == SessionPhase::Mounted)
        {
            (entry.mount_point.clone(), entry.finder_root.clone())
        } else if snap.phase == SessionPhase::Mounted {
            (snap.mount_point.clone(), "/".to_string())
        } else {
            return err_response(
                StatusCode::CONFLICT,
                "not_mounted",
                "当前没有已挂载的硬盘",
            );
        }
    };

    let raw_path = req.path.unwrap_or_default();
    let resolved = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let is_windows = cfg!(target_os = "windows");
        let rel_parts =
            resolve_relative_open_subpath(&raw_path, &finder_root, is_windows).map_err(
                |(code, msg)| err_response(StatusCode::BAD_REQUEST, code, msg),
            )?;
        let root_for_canon = normalize_mount_root_path(&mount_root, is_windows);
        // On Windows, `std::fs::canonicalize("W:\\")` calls `GetFinalPathNameByHandleW`
        // which can fail with `ERROR_UNRECOGNIZED_VOLUME` (os error 1005) or
        // `ERROR_INVALID_FUNCTION` (os error 1) on WinFsp virtual drive letters even
        // when the volume is healthy and readable. Fall back to the normalized root path
        // if `std::fs::metadata` confirms it is accessible.
        let canon_root = resolve_accessible_open_path(&root_for_canon, is_windows).map_err(|e| {
            err_response(
                StatusCode::NOT_FOUND,
                "mount_missing",
                format!("挂载目录不存在或不可访问: {e}"),
            )
        })?;

        let mut candidate = canon_root.clone();
        for seg in rel_parts {
            candidate.push(seg);
        }

        let canon_target = resolve_accessible_open_path(&candidate, is_windows).map_err(|e| {
            err_response(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("目标路径不存在: {e}"),
            )
        })?;
        if !is_path_within_mount_root(
            &canon_target.to_string_lossy(),
            &canon_root.to_string_lossy(),
            is_windows,
        ) {
            return Err(err_response(
                StatusCode::FORBIDDEN,
                "path_escape",
                "目标路径超出挂载目录范围",
            ));
        }
        let open_dir = if canon_target.is_dir() {
            canon_target
        } else {
            canon_target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(canon_root)
        };
        let display_str = open_dir.to_string_lossy();
        if is_windows {
            Ok(strip_windows_verbatim_prefix(&display_str))
        } else {
            Ok(display_str.into_owned())
        }
    })
    .await;

    let open_path = match resolved {
        Ok(Ok(p)) => p,
        Ok(Err(resp)) => return resp,
        Err(e) => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("解析打开目录失败: {e}"),
            );
        }
    };

    if !has_gui_session {
        return err_response(
            StatusCode::BAD_REQUEST,
            "no_desktop_gui",
            "当前运行于无图形桌面或后台服务会话，无法打开系统文件管理器",
        );
    }

    let path_for_open = open_path.clone();
    match tokio::task::spawn_blocking(move || {
        crate::desktop::open_in_desktop_session(&path_for_open)
    })
    .await
    {
        Ok(Ok(())) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "opened": open_path,
            })),
        )
            .into_response(),
        Ok(Err(err)) => err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "open_failed",
            format!("打开系统文件管理器失败: {err}"),
        ),
        Err(e) => err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "open_failed",
            format!("打开系统文件管理器任务异常: {e}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mount_root_path_expands_bare_windows_drive_letter() {
        assert_eq!(
            normalize_mount_root_path(Path::new("M:"), true),
            PathBuf::from(r"M:\")
        );
        assert_eq!(
            normalize_mount_root_path(Path::new(r"M:\"), true),
            PathBuf::from(r"M:\")
        );
        assert_eq!(
            normalize_mount_root_path(Path::new(r"C:\Users\alice\Disk"), true),
            PathBuf::from(r"C:\Users\alice\Disk")
        );
        assert_eq!(
            normalize_mount_root_path(Path::new("M:"), false),
            PathBuf::from("M:")
        );
        assert_eq!(
            normalize_mount_root_path(Path::new("/mnt/apfs"), false),
            PathBuf::from("/mnt/apfs")
        );
    }

    #[test]
    fn resolve_relative_open_subpath_handles_slashes_and_rejects_escape() {
        assert_eq!(
            resolve_relative_open_subpath("", "/MyDisk", true).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            resolve_relative_open_subpath(r"\MyDisk\Photos\2025", "/MyDisk", true).unwrap(),
            vec!["Photos", "2025"]
        );
        assert_eq!(
            resolve_relative_open_subpath("/mydisk/Docs/Report.pdf", r"\MyDisk", true).unwrap(),
            vec!["Docs", "Report.pdf"]
        );
        assert_eq!(
            resolve_relative_open_subpath("/MyDisk/Sub", "/MyDisk", false).unwrap(),
            vec!["Sub"]
        );
        assert!(resolve_relative_open_subpath(r"..\secret", "/MyDisk", true).is_err());
        assert!(resolve_relative_open_subpath("../secret", "/MyDisk", false).is_err());
        assert!(resolve_relative_open_subpath(r"C:\Windows", "/MyDisk", true).is_err());
        assert!(resolve_relative_open_subpath(r"\\server\share", "/MyDisk", true).is_err());
        assert!(resolve_relative_open_subpath("a\0b", "/MyDisk", true).is_err());
    }

    #[test]
    fn is_path_within_mount_root_checks_windows_and_unix_boundaries() {
        // Bare drive letter and verbatim drive root boundaries
        assert!(is_path_within_mount_root(r"M:\", "M:", true));
        assert!(is_path_within_mount_root(r"M:\Vol\Photos", "M:", true));
        assert!(is_path_within_mount_root(r"\\?\M:\Vol\Photos", r"\\?\M:\", true));
        assert!(is_path_within_mount_root("m:/Vol/Photos", r"M:\", true));
        assert!(!is_path_within_mount_root(r"N:\Vol", "M:", true));

        // Directory mount root boundary: C:\Users\alice\Disk vs C:\Users\alice\Disk2
        assert!(is_path_within_mount_root(
            r"C:\Users\alice\Disk",
            r"C:\Users\alice\Disk",
            true
        ));
        assert!(is_path_within_mount_root(
            r"C:\Users\alice\Disk\Sub\File.txt",
            r"C:\Users\alice\Disk",
            true
        ));
        assert!(is_path_within_mount_root(
            "C:/Users/alice/Disk/Sub",
            r"\\?\C:\Users\alice\Disk\",
            true
        ));
        assert!(!is_path_within_mount_root(
            r"C:\Users\alice\Disk2\Sub",
            r"C:\Users\alice\Disk",
            true
        ));
        assert!(!is_path_within_mount_root(
            r"C:\Users\alice\Other",
            r"C:\Users\alice\Disk",
            true
        ));

        // Unix boundaries
        assert!(is_path_within_mount_root("/mnt/apfs/Vol", "/mnt/apfs", false));
        assert!(!is_path_within_mount_root("/mnt/apfs2/Vol", "/mnt/apfs", false));
    }

    #[test]
    fn strip_windows_verbatim_prefix_handles_drive_and_unc() {
        assert_eq!(strip_windows_verbatim_prefix(r"\\?\M:\"), r"M:\");
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\alice\Disk"),
            r"C:\Users\alice\Disk"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\dir"),
            r"\\server\share\dir"
        );
        assert_eq!(strip_windows_verbatim_prefix("/mnt/apfs"), "/mnt/apfs");
    }

    #[test]
    fn windows_usage_guide_avoids_linux_hardcoding() {
        let snap = crate::web::WebSessionSnapshot {
            state: SessionPhase::Mounted,
            phase: SessionPhase::Mounted,
            pid: 1,
            target: Some(r"\\.\PhysicalDrive1".into()),
            mount_point: PathBuf::from("M:"),
            host_usage_hint: String::new(),
            read_only: false,
            ignore_permissions: true,
            puid: 1000,
            pgid: 1000,
            macos_version: "sequoia".into(),
            default_engine: Some("auto".into()),
            engine: Some("vm".into()),
            disk_bus: "virtio-blk".into(),
            network_mode: "nat".into(),
            mtu: 1500,
            fast_boot: true,
            active_snapshot: None,
            idle_timeout_secs: 300,
            auto_slept: false,
            last_target: None,
            recent_hotplug: None,
            hotplug_seq: 0,
            recent_hotplug_event: None,
            disk_topology_seq: 0,
            stage: None,
            stage_detail: None,
            stage_pct: None,
            desktop_gui: true,
            snapshot_cached: false,
            volumes: Vec::new(),
            mounts: Vec::new(),
            stats: IoStatsSnapshot::default(),
            resources: crate::web::ResourceUsageSnapshot::default(),
            error: None,
            auth_required: false,
            web_mode: true,
            runtime_mode: "native".into(),
            kvm_available: false,
            effective_uid: 0,
        };

        let win = build_windows_usage_guide(&snap);
        assert!(win.summary_zh.contains("WinFsp"));
        assert!(!win.summary_zh.contains("FUSE3"));
        assert!(win.commands.iter().any(|c| c.command.starts_with("dir ")));
        assert!(win
            .commands
            .iter()
            .any(|c| c.command.contains("anymacfs-cli unmount M:")));
        assert!(win.commands.iter().all(|c| !c.command.contains("ls -la")));
    }

    struct AccessTestController {
        captured_mount: std::sync::Arc<tokio::sync::Mutex<Option<MountParams>>>,
        captured_scoped_peer_base: std::sync::Arc<tokio::sync::Mutex<Option<Option<PathBuf>>>>,
        locked_ro: bool,
    }

    impl crate::web::MountController for AccessTestController {
        fn list_disks(
            &self,
        ) -> crate::web::BoxFuture<'_, Result<crate::web::DiskListResult, WebControllerError>> {
            Box::pin(async { Ok(crate::web::DiskListResult::default()) })
        }

        fn mount(
            &self,
            params: MountParams,
        ) -> crate::web::BoxFuture<'_, Result<(), WebControllerError>> {
            self.mount_with_id("m-1".into(), params)
        }

        fn mount_with_id(
            &self,
            _mount_id: String,
            params: MountParams,
        ) -> crate::web::BoxFuture<'_, Result<(), WebControllerError>> {
            let captured = std::sync::Arc::clone(&self.captured_mount);
            let captured_scope = std::sync::Arc::clone(&self.captured_scoped_peer_base);
            let scoped = crate::PEER_MOUNT_BASE.try_with(Clone::clone).ok().flatten();
            Box::pin(async move {
                *captured_scope.lock().await = Some(scoped);
                *captured.lock().await = Some(params);
                Ok(())
            })
        }

        fn unlock(
            &self,
            _params: UnlockParams,
        ) -> crate::web::BoxFuture<
            '_,
            Result<anymacfs_proto::control::UnlockVolumeResponse, WebControllerError>,
        > {
            Box::pin(async {
                Err(WebControllerError::ServiceUnavailable("unused".into()))
            })
        }

        fn unmount(
            &self,
            _params: UnmountParams,
        ) -> crate::web::BoxFuture<'_, Result<crate::web::UnmountResult, WebControllerError>> {
            Box::pin(async { Ok(crate::web::UnmountResult::default()) })
        }

        fn list_snapshots(
            &self,
            _dev_id: String,
        ) -> crate::web::BoxFuture<
            '_,
            Result<anymacfs_proto::control::ListSnapshotsResponse, WebControllerError>,
        > {
            Box::pin(async {
                Err(WebControllerError::ServiceUnavailable("unused".into()))
            })
        }

        fn create_snapshot(
            &self,
            _dev_id: String,
            _snapshot_name: String,
        ) -> crate::web::BoxFuture<
            '_,
            Result<anymacfs_proto::control::CreateSnapshotResponse, WebControllerError>,
        > {
            Box::pin(async {
                Err(WebControllerError::ServiceUnavailable("unused".into()))
            })
        }

        fn set_volume_access(
            &self,
            params: SetVolumeAccessParams,
        ) -> crate::web::BoxFuture<'_, Result<crate::web::SetVolumeAccessResult, WebControllerError>>
        {
            let locked_ro = self.locked_ro;
            Box::pin(async move {
                if locked_ro && !params.read_only {
                    return Err(WebControllerError::Conflict(
                        "当前处于只读模式或该分区格式仅支持只读，固定为只读状态".into(),
                    ));
                }
                let vol_id = params.vol_id.unwrap_or(1);
                Ok(crate::web::SetVolumeAccessResult {
                    ok: true,
                    mount_id: params.mount_id.unwrap_or_else(|| "m-1".into()),
                    vol_id,
                    device: params.device.unwrap_or_else(|| format!("disk3s{vol_id}")),
                    name: if vol_id == 1 {
                        "DataA".into()
                    } else {
                        "DataB".into()
                    },
                    read_only: if locked_ro { true } else { params.read_only },
                    can_toggle_read_only: !locked_ro,
                    message: "ok".into(),
                })
            })
        }
    }

    async fn spawn_api_test_server(
        locked_ro: bool,
    ) -> (
        std::net::SocketAddr,
        WebAppState,
        std::sync::Arc<tokio::sync::Mutex<Option<MountParams>>>,
    ) {
        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = PathBuf::from(".tmp/api-test-cache");
        cfg.run_dir = PathBuf::from(".tmp/api-test-run");
        cfg.mount_point = PathBuf::from(".tmp/api-test-mnt");
        cfg.web_no_auth = true;
        let captured = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let captured_scope = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let ctrl = std::sync::Arc::new(AccessTestController {
            captured_mount: std::sync::Arc::clone(&captured),
            captured_scoped_peer_base: std::sync::Arc::clone(&captured_scope),
            locked_ro,
        });
        let state = WebAppState::new(cfg, SessionPhase::Idle, true, ctrl);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = crate::web::build_router(state.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (addr, state, captured)
    }

    fn make_test_volume_status(
        mount_id: &str,
        vol_id: u32,
        dev: &str,
        name: &str,
        uuid: &str,
        read_only: bool,
        can_toggle: bool,
    ) -> crate::lifecycle::MountedVolumeStatus {
        crate::lifecycle::MountedVolumeStatus {
            vol_id,
            mount_id: Some(mount_id.into()),
            target: Some("/tmp/fake.img".into()),
            mount_point: Some(PathBuf::from(format!(".tmp/api-test-mnt/{name}"))),
            finder_path: Some(format!("/Disk/{name}")),
            read_only,
            can_toggle_read_only: can_toggle,
            name: name.into(),
            uuid: uuid.into(),
            dev: dev.into(),
            fs_type: "apfs".into(),
            role: "Data".into(),
            encrypted: false,
            locked: false,
            mount_subpath: format!("/{name}"),
            capacity_bytes: 1_000_000,
            free_bytes: 500_000,
        }
    }

    #[tokio::test]
    async fn volume_access_toggles_single_volume_and_syncs_sleep_params() {
        let (addr, state, _captured) = spawn_api_test_server(false).await;
        let base = format!("http://{addr}");
        let v1 = make_test_volume_status("m-1", 1, "disk3s1", "DataA", "UUID-A", false, true);
        let v2 = make_test_volume_status("m-1", 2, "disk3s2", "DataB", "UUID-B", false, true);
        {
            let mut snap = state.snapshot.write().await;
            snap.mounts.push(MountedDiskEntry {
                mount_id: "m-1".into(),
                canon_target: "/tmp/fake.img".into(),
                slot_serial: None,
                engine: Some("vm".into()),
                disk_bus: Some("virtio-blk".into()),
                phase: SessionPhase::Mounted,
                target: "/tmp/fake.img".into(),
                display_name: "Disk".into(),
                mount_point: PathBuf::from(".tmp/api-test-mnt"),
                finder_root: "/Disk".into(),
                host_usage_hint: None,
                read_only: false,
                ignore_permissions: true,
                active_snapshot: None,
                locked_devices: Vec::new(),
                stage: None,
                stage_detail: None,
                stage_pct: None,
                volumes: vec![v1.clone(), v2.clone()],
                stats: IoStatsSnapshot::default(),
                error: None,
            });
            snap.recompute_aggregate_from_mounts(&state.config);
        }
        let mut init_mp = MountParams::default();
        init_mp.target = "/tmp/fake.img".into();
        init_mp.read_only_partitions = vec![2];
        state.save_mount_params_for_id("m-1", &init_mp).await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{base}/api/v1/volumes/access"))
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "mount_id": "m-1",
                    "vol_id": 1,
                    "device": "disk3s1",
                    "read_only": true
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["read_only"], true);
        assert_eq!(body["can_toggle_read_only"], true);

        let status_resp = client
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap();
        let status: serde_json::Value =
            serde_json::from_slice(&status_resp.bytes().await.unwrap()).unwrap();
        let vols = status["mounts"][0]["volumes"].as_array().unwrap();
        assert_eq!(vols[0]["read_only"], true);
        assert_eq!(vols[1]["read_only"], false);
        assert_eq!(status["volumes"][0]["read_only"], true);
        assert_eq!(status["volumes"][1]["read_only"], false);

        let saved = state
            .mount_params_by_id
            .read()
            .await
            .get("m-1")
            .cloned()
            .unwrap();
        assert_eq!(saved.read_only_volumes, vec!["UUID-A"]);
        assert!(saved.read_only_partitions.is_empty());

        let last = state.last_mount_params.read().await.clone().unwrap();
        assert_eq!(last.read_only_volumes, vec!["UUID-A"]);
        assert!(last.read_only_partitions.is_empty());

        // Toggle back to RW
        let resp2 = client
            .post(format!("{base}/api/v1/volumes/access"))
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "mount_id": "m-1",
                    "vol_id": 1,
                    "device": "disk3s1",
                    "read_only": false
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let saved2 = state
            .mount_params_by_id
            .read()
            .await
            .get("m-1")
            .cloned()
            .unwrap();
        assert!(saved2.read_only_volumes.is_empty());
        assert!(saved2.read_only_partitions.is_empty());
    }

    #[tokio::test]
    async fn volume_access_returns_409_when_read_only_locked() {
        let (addr, _state, _captured) = spawn_api_test_server(true).await;
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://{addr}/api/v1/volumes/access"))
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "mount_id": "m-1",
                    "vol_id": 1,
                    "read_only": false
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], "read_only_locked");
    }

    #[tokio::test]
    async fn mount_forwards_read_only_partitions_and_volumes() {
        let (addr, state, captured) = spawn_api_test_server(false).await;
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://{addr}/api/v1/mount"))
            .header("content-type", "application/json")
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "target": ".tmp/nonexistent-ro-preset.img",
                    "engine": "vm",
                    "read_only": false,
                    "read_only_partitions": [2, 3],
                    "read_only_volumes": ["UUID-RO", "disk3s2"]
                }))
                .unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        let mount_id = body["mount_id"].as_str().unwrap().to_string();

        let mut got = None;
        for _ in 0..100 {
            if let Some(params) = captured.lock().await.clone() {
                got = Some(params);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let got = got.expect("mount_with_id called");
        assert_eq!(got.read_only_partitions, vec![2, 3]);
        assert_eq!(got.read_only_volumes, vec!["UUID-RO", "disk3s2"]);

        let saved = state
            .mount_params_by_id
            .read()
            .await
            .get(&mount_id)
            .cloned()
            .expect("saved mount params");
        assert_eq!(saved.read_only_partitions, vec![2, 3]);
        assert_eq!(saved.read_only_volumes, vec!["UUID-RO", "disk3s2"]);
    }

    #[tokio::test]
    async fn open_folder_validates_escape_and_existence_before_no_desktop_gui_check() {
        let (_addr, state, _captured) = spawn_api_test_server(false).await;
        let sandbox = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("open-folder-order-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sandbox);
        let mnt_root = sandbox.join("mnt");
        let outside_dir = sandbox.join("outside");
        std::fs::create_dir_all(mnt_root.join("Photos")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(mnt_root.join("Photos").join("img.jpg"), b"ok").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_dir, mnt_root.join("escape_link")).unwrap();

        let call_headless = |payload: serde_json::Value| {
            let st = state.clone();
            async move {
                let resp = handle_system_open_folder_inner(
                    st,
                    Bytes::from(serde_json::to_vec(&payload).unwrap()),
                    false,
                )
                .await;
                let code = resp.status();
                let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                (code, json)
            }
        };

        // 1. No active mount -> 409 not_mounted (not 400 no_desktop_gui).
        let (code, body) = call_headless(serde_json::json!({})).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(body["error"], "not_mounted");

        // Register an active mounted disk entry.
        {
            let mut snap = state.snapshot.write().await;
            snap.mounts.push(MountedDiskEntry {
                mount_id: "m-open".into(),
                canon_target: "/tmp/fake.img".into(),
                slot_serial: None,
                engine: Some("native".into()),
                disk_bus: Some("virtio-blk".into()),
                phase: SessionPhase::Mounted,
                target: "/tmp/fake.img".into(),
                display_name: "Disk".into(),
                mount_point: mnt_root.clone(),
                finder_root: "/Disk".into(),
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
            snap.recompute_aggregate_from_mounts(&state.config);
        }

        // 2. Unknown mount_id -> 404 not_found.
        let (code, body) =
            call_headless(serde_json::json!({ "mount_id": "m-missing", "path": "" })).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");

        // 3. Relative escape path -> 400 invalid_path even in headless / Session 0 mode.
        let (code, body) =
            call_headless(serde_json::json!({ "mount_id": "m-open", "path": "../secret" })).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_path");

        // 4. Symlink escaping outside mount root -> 403 path_escape even in headless mode.
        #[cfg(unix)]
        {
            let (code, body) = call_headless(
                serde_json::json!({ "mount_id": "m-open", "path": "/Disk/escape_link" }),
            )
            .await;
            assert_eq!(code, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "path_escape");
        }

        // 5. Non-existent subpath -> 404 not_found even in headless / Session 0 mode.
        let (code, body) = call_headless(
            serde_json::json!({ "mount_id": "m-open", "path": "/Disk/__missing_probe__" }),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");

        // 6. Valid existing root / directory / file -> reaches final guard and returns 400 no_desktop_gui.
        for valid_path in ["", "/Disk/Photos", "/Disk/Photos/img.jpg"] {
            let (code, body) = call_headless(
                serde_json::json!({ "mount_id": "m-open", "path": valid_path }),
            )
            .await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "path={valid_path}");
            assert_eq!(body["error"], "no_desktop_gui", "path={valid_path}");
        }

        let _ = std::fs::remove_dir_all(&sandbox);
    }

    async fn call_router_with_peer(
        router: axum::Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
        peer: Option<crate::daemon::DaemonPeerContext>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req_builder = axum::http::Request::builder().method(method).uri(uri);
        let bytes = match body {
            Some(v) => {
                req_builder = req_builder.header("content-type", "application/json");
                serde_json::to_vec(&v).unwrap()
            }
            None => Vec::new(),
        };
        let mut req = req_builder
            .body(axum::body::Body::from(bytes))
            .unwrap();
        if let Some(p) = peer {
            req.extensions_mut().insert(p);
        }
        let mut svc = router;
        let _ = std::future::poll_fn(|cx| {
            <axum::Router as tower_service::Service<axum::http::Request<axum::body::Body>>>::poll_ready(
                &mut svc, cx,
            )
        })
        .await;
        let resp = <axum::Router as tower_service::Service<axum::http::Request<axum::body::Body>>>::call(
            &mut svc, req,
        )
        .await
        .unwrap();
        let status = resp.status();
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn post_mount_normalizes_empty_mount_point_and_inherits_peer_mount_base() {
        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = PathBuf::from(".tmp/api-peer-test-cache");
        cfg.run_dir = PathBuf::from(".tmp/api-peer-test-run");
        cfg.mount_point = PathBuf::from(".tmp/api-peer-default-mnt");
        cfg.web_no_auth = true;

        let captured = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let captured_scope = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let ctrl = std::sync::Arc::new(AccessTestController {
            captured_mount: std::sync::Arc::clone(&captured),
            captured_scoped_peer_base: std::sync::Arc::clone(&captured_scope),
            locked_ro: false,
        });
        let state = WebAppState::new(cfg, SessionPhase::Idle, true, ctrl);
        let router = crate::web::build_router(state.clone());

        let user_base = PathBuf::from(".tmp/alice-MacDrives");
        let peer = crate::daemon::DaemonPeerContext {
            uid: Some(1000),
            gid: Some(1000),
            default_mount_base: Some(user_base.clone()),
        };

        // First disk with whitespace-only mount_point -> normalized to None and inherits peer base.
        let (st1, body1) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/mount",
            Some(serde_json::json!({
                "target": ".tmp/nonexistent-peer-a.img",
                "mount_point": "   ",
                "engine": "vm",
                "read_only": false
            })),
            Some(peer.clone()),
        )
        .await;
        assert_eq!(st1, StatusCode::ACCEPTED, "body1={body1}");
        let mid1 = body1["mount_id"].as_str().unwrap().to_string();

        let mut got1 = None;
        for _ in 0..100 {
            if let Some(p) = captured.lock().await.take() {
                got1 = Some(p);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let got1 = got1.expect("first mount_with_id called");
        assert_eq!(got1.mount_point, None);
        assert_eq!(got1.peer_mount_base, Some(user_base.clone()));
        assert_eq!(got1.puid, Some(1000));
        assert_eq!(got1.pgid, Some(1000));
        assert_eq!(
            captured_scope.lock().await.take().flatten(),
            Some(user_base.clone())
        );

        {
            let snap = state.snapshot.read().await;
            let entry = snap.mounts.iter().find(|m| m.mount_id == mid1).unwrap();
            assert_eq!(entry.mount_point, user_base);
        }

        // Second disk with empty mount_point "" must NOT falsely trigger mp_conflict.
        let (st2, body2) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/mount",
            Some(serde_json::json!({
                "target": ".tmp/nonexistent-peer-b.img",
                "mount_point": "",
                "engine": "vm",
                "read_only": false
            })),
            Some(peer),
        )
        .await;
        assert_eq!(st2, StatusCode::ACCEPTED, "body2={body2}");
    }

    #[tokio::test]
    async fn peer_mount_base_and_ro_volumes_survive_volume_access_sleep_wake_and_snapshot_mount() {
        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = PathBuf::from(".tmp/api-peer-cycle-cache");
        cfg.run_dir = PathBuf::from(".tmp/api-peer-cycle-run");
        cfg.mount_point = PathBuf::from(".tmp/api-peer-cycle-daemon-mnt");
        cfg.web_no_auth = true;

        let captured = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let captured_scope = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let ctrl = std::sync::Arc::new(AccessTestController {
            captured_mount: std::sync::Arc::clone(&captured),
            captured_scoped_peer_base: std::sync::Arc::clone(&captured_scope),
            locked_ro: false,
        });
        let state = WebAppState::new(cfg, SessionPhase::Idle, true, ctrl);
        let router = crate::web::build_router(state.clone());

        let user_base = PathBuf::from(".tmp/bob-MacDrives");
        let peer = crate::daemon::DaemonPeerContext {
            uid: Some(1001),
            gid: Some(1001),
            default_mount_base: Some(user_base.clone()),
        };

        // 1. Mount via daemon peer context with empty mount_point and initial read_only_partitions.
        let (st, body) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/mount",
            Some(serde_json::json!({
                "target": ".tmp/nonexistent-cycle.img",
                "mount_point": "",
                "engine": "vm",
                "read_only": false,
                "read_only_partitions": [2]
            })),
            Some(peer),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "mount body={body}");
        let mid1 = body["mount_id"].as_str().unwrap().to_string();

        for _ in 0..100 {
            if captured.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let first_params = captured.lock().await.take().expect("initial mount called");
        assert_eq!(first_params.mount_point, None);
        assert_eq!(first_params.peer_mount_base, Some(user_base.clone()));
        assert_eq!(
            captured_scope.lock().await.take().flatten(),
            Some(user_base.clone())
        );

        // Simulate mounted state with two volumes.
        let v1 = make_test_volume_status(&mid1, 1, "disk3s1", "DataA", "UUID-A", false, true);
        let v2 = make_test_volume_status(&mid1, 2, "disk3s2", "DataB", "UUID-B", false, true);
        {
            let mut snap = state.snapshot.write().await;
            let entry = snap.mounts.iter_mut().find(|m| m.mount_id == mid1).unwrap();
            entry.phase = SessionPhase::Mounted;
            entry.volumes = vec![v1.clone(), v2.clone()];
            snap.recompute_aggregate_from_mounts(&state.config);
        }

        // 2. Toggle DataA read-only via POST /api/v1/volumes/access.
        let (st_acc, body_acc) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/volumes/access",
            Some(serde_json::json!({
                "mount_id": mid1,
                "vol_id": 1,
                "device": "disk3s1",
                "read_only": true
            })),
            None,
        )
        .await;
        assert_eq!(st_acc, StatusCode::OK, "access body={body_acc}");

        // 3. Sleep via POST /api/v1/idle/sleep.
        let (st_sleep, body_sleep) =
            call_router_with_peer(router.clone(), "POST", "/api/v1/idle/sleep", None, None).await;
        assert_eq!(st_sleep, StatusCode::OK, "sleep body={body_sleep}");
        {
            let saved_sleep = state.saved_sleep_mounts.read().await;
            assert_eq!(saved_sleep.len(), 1);
            assert_eq!(saved_sleep[0].peer_mount_base, Some(user_base.clone()));
            assert_eq!(saved_sleep[0].read_only_volumes, vec!["UUID-A"]);
        }

        // 4. Wake WITHOUT DaemonPeerContext -> must preserve user_base & read_only_volumes.
        let (st_wake, body_wake) =
            call_router_with_peer(router.clone(), "POST", "/api/v1/wake", None, None).await;
        assert_eq!(st_wake, StatusCode::ACCEPTED, "wake body={body_wake}");
        let mid_wake = body_wake["mount_id"].as_str().unwrap().to_string();

        for _ in 0..100 {
            if captured.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let wake_params = captured.lock().await.take().expect("wake mount called");
        let wake_scope = captured_scope.lock().await.take().flatten();
        assert_eq!(wake_params.mount_point, None);
        assert_eq!(wake_params.peer_mount_base, Some(user_base.clone()));
        assert_eq!(wake_scope, Some(user_base.clone()));
        assert_eq!(wake_params.read_only_volumes, vec!["UUID-A"]);
        {
            let snap = state.snapshot.read().await;
            let entry = snap.mounts.iter().find(|m| m.mount_id == mid_wake).unwrap();
            assert_eq!(
                entry.mount_point, user_base,
                "wake entry mount_point must not drift back to daemon default"
            );
        }

        // Mark woken session mounted, then switch to snapshot WITHOUT DaemonPeerContext.
        {
            let mut snap = state.snapshot.write().await;
            let entry = snap
                .mounts
                .iter_mut()
                .find(|m| m.mount_id == mid_wake)
                .unwrap();
            entry.phase = SessionPhase::Mounted;
            entry.volumes = vec![
                make_test_volume_status(&mid_wake, 1, "disk3s1", "DataA", "UUID-A", true, true),
                make_test_volume_status(&mid_wake, 2, "disk3s2", "DataB", "UUID-B", false, true),
            ];
            snap.recompute_aggregate_from_mounts(&state.config);
        }

        // 5. Switch to snapshot via POST /api/v1/snapshots/mount -> preserves user_base & RO volumes.
        let (st_snap, body_snap) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/snapshots/mount",
            Some(serde_json::json!({
                "snapshot_name": "com.apple.TimeMachine.2026-01-01"
            })),
            None,
        )
        .await;
        assert_eq!(st_snap, StatusCode::ACCEPTED, "snapshot mount body={body_snap}");
        let mid_snap = body_snap["mount_id"].as_str().unwrap().to_string();

        for _ in 0..100 {
            if captured.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let snap_params = captured
            .lock()
            .await
            .take()
            .expect("snapshot remount called");
        let snap_scope = captured_scope.lock().await.take().flatten();
        assert_eq!(snap_params.mount_point, None);
        assert_eq!(snap_params.peer_mount_base, Some(user_base.clone()));
        assert_eq!(snap_scope, Some(user_base.clone()));
        assert_eq!(snap_params.read_only_volumes, vec!["UUID-A"]);
        assert_eq!(
            snap_params.snapshot.as_deref(),
            Some("com.apple.TimeMachine.2026-01-01")
        );
        {
            let snap = state.snapshot.read().await;
            let entry = snap.mounts.iter().find(|m| m.mount_id == mid_snap).unwrap();
            assert_eq!(
                entry.mount_point, user_base,
                "snapshot mount entry mount_point must not drift back to daemon default"
            );
        }
    }

    #[tokio::test]
    async fn preferences_api_and_idle_volume_access_persistence_closed_loop() {
        use clap::Parser as _;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let test_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/scratch")
            .join(format!("api-prefs-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&test_dir).unwrap();
        let cfg_path = test_dir.join("config.json");

        let make_state = |path: PathBuf| {
            let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
            let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
            cfg.cache_dir = test_dir.join("cache");
            cfg.run_dir = test_dir.join("run");
            cfg.mount_point = test_dir.join("mnt");
            cfg.web_no_auth = true;
            cfg.idle_timeout_secs = 300;
            let captured = std::sync::Arc::new(tokio::sync::Mutex::new(None));
            let captured_scope = std::sync::Arc::new(tokio::sync::Mutex::new(None));
            let ctrl = std::sync::Arc::new(AccessTestController {
                captured_mount: std::sync::Arc::clone(&captured),
                captured_scoped_peer_base: std::sync::Arc::clone(&captured_scope),
                locked_ro: false,
            });
            let auth = crate::web::WebAuthPolicy {
                auth_required: false,
                expected_token: None,
                auto_generated: false,
            };
            let state = WebAppState::with_auth_policy_and_config_path(
                cfg,
                SessionPhase::Idle,
                true,
                ctrl,
                auth,
                Some(path),
            );
            (state, captured)
        };

        let (state1, _captured1) = make_state(cfg_path.clone());
        let router1 = crate::web::build_router(state1.clone());

        // 1. Initial GET preferences returns defaults.
        let (st, body) = call_router_with_peer(
            router1.clone(),
            "GET",
            "/api/v1/settings/preferences",
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["idle_timeout_secs"], 300);
        assert!(body["default_read_only"].is_null());
        assert_eq!(body["read_only_volumes_by_target"], serde_json::json!({}));

        // 2. POST /api/v1/settings/preferences updates default_read_only & idle_timeout_secs atomically.
        let (st, body) = call_router_with_peer(
            router1.clone(),
            "POST",
            "/api/v1/settings/preferences",
            Some(serde_json::json!({
                "idle_timeout_secs": 900,
                "default_read_only": false
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["idle_timeout_secs"], 900);
        assert_eq!(body["default_read_only"], false);
        assert_eq!(state1.get_idle_timeout_secs(), 900);

        // 3. POST /api/v1/settings/idle also persists idle_timeout_secs to disk.
        let (st, _) = call_router_with_peer(
            router1.clone(),
            "POST",
            "/api/v1/settings/idle",
            Some(serde_json::json!({ "idle_timeout_secs": 1800 })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let on_disk = crate::config_store::load_config(&cfg_path);
        assert_eq!(on_disk.idle_timeout_secs, Some(1800));
        assert_eq!(on_disk.default_read_only, Some(false));

        // 4. POST /api/v1/volumes/access persists read_only_volumes_by_target for that target.
        let target_path = ".tmp/nonexistent-persist-vol.img";
        {
            let mut snap = state1.snapshot.write().await;
            snap.mounts.push(MountedDiskEntry {
                mount_id: "m-p1".into(),
                canon_target: target_path.into(),
                slot_serial: None,
                engine: Some("vm".into()),
                disk_bus: Some("virtio-blk".into()),
                phase: SessionPhase::Mounted,
                target: target_path.into(),
                display_name: "PersistDisk".into(),
                mount_point: test_dir.join("mnt"),
                finder_root: "/PersistDisk".into(),
                host_usage_hint: None,
                read_only: false,
                ignore_permissions: true,
                active_snapshot: None,
                locked_devices: Vec::new(),
                stage: None,
                stage_detail: None,
                stage_pct: None,
                volumes: vec![
                    make_test_volume_status("m-p1", 1, "disk3s1", "DataA", "UUID-A", false, true),
                    make_test_volume_status("m-p1", 2, "disk3s2", "DataB", "UUID-B", false, true),
                ],
                stats: IoStatsSnapshot::default(),
                error: None,
            });
            snap.recompute_aggregate_from_mounts(&state1.config);
        }
        let (st, _) = call_router_with_peer(
            router1.clone(),
            "POST",
            "/api/v1/volumes/access",
            Some(serde_json::json!({
                "mount_id": "m-p1",
                "vol_id": 1,
                "device": "disk3s1",
                "read_only": true
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let on_disk2 = crate::config_store::load_config(&cfg_path);
        assert_eq!(
            on_disk2.read_only_volumes_for_target(target_path, None),
            Some(&["UUID-A".to_string()][..])
        );

        // 5. Simulate restart: new WebAppState loads persisted idle_timeout_secs (1800)
        //    and post_mount automatically inherits persisted read_only_volumes for target_path.
        let (state2, captured2) = make_state(cfg_path.clone());
        assert_eq!(state2.get_idle_timeout_secs(), 1800);
        let router2 = crate::web::build_router(state2.clone());
        let (st_mnt, body_mnt) = call_router_with_peer(
            router2.clone(),
            "POST",
            "/api/v1/mount",
            Some(serde_json::json!({
                "target": target_path,
                "engine": "vm",
                "read_only": false
            })),
            None,
        )
        .await;
        assert_eq!(st_mnt, StatusCode::ACCEPTED, "body={body_mnt}");
        let mut got_mount = None;
        for _ in 0..100 {
            if let Some(p) = captured2.lock().await.take() {
                got_mount = Some(p);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let got_mount = got_mount.expect("mount_with_id called after restart");
        assert_eq!(got_mount.read_only_volumes, vec!["UUID-A"]);

        // 6. Toggling back to RW removes the target key from persisted read_only_volumes_by_target.
        let (st_rw, _) = call_router_with_peer(
            router1.clone(),
            "POST",
            "/api/v1/volumes/access",
            Some(serde_json::json!({
                "mount_id": "m-p1",
                "vol_id": 1,
                "device": "disk3s1",
                "read_only": false
            })),
            None,
        )
        .await;
        assert_eq!(st_rw, StatusCode::OK);
        let on_disk3 = crate::config_store::load_config(&cfg_path);
        assert!(on_disk3.read_only_volumes_by_target.is_empty());

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn disk_health_api_validates_device_caches_30s_and_honors_refresh() {
        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = PathBuf::from(".tmp/api-health-test-cache");
        cfg.run_dir = PathBuf::from(".tmp/api-health-test-run");
        cfg.mount_point = PathBuf::from(".tmp/api-health-test-mnt");
        cfg.web_no_auth = true;

        let ctrl = std::sync::Arc::new(crate::web::NoopMountController);
        let auth = crate::web::WebAuthPolicy {
            auth_required: false,
            expected_token: None,
            auto_generated: false,
        };
        let state = WebAppState::with_auth_policy_and_config_path(
            cfg,
            SessionPhase::Idle,
            true,
            ctrl,
            auth,
            None,
        );
        let router = crate::web::build_router(state.clone());

        // 1. Missing / blank device -> 400 bad_request.
        let (st_empty, body_empty) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/disks/health?device=%20%20",
            None,
            None,
        )
        .await;
        assert_eq!(st_empty, StatusCode::BAD_REQUEST);
        assert_eq!(body_empty["error"], "bad_request");

        // 2. First call for an image path -> cached: false, status: unsupported, interface_type: Image.
        let (st1, body1) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/disks/health?device=%2Fdata%2Ftest.dmg",
            None,
            None,
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "body1={body1}");
        assert_eq!(body1["ok"], true);
        assert_eq!(body1["cached"], false);
        assert_eq!(body1["health"]["status"], "unsupported");
        assert_eq!(body1["health"]["interface_type"], "Image");

        // 3. Second call within 30s -> cached: true.
        let (st2, body2) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/disks/health?device=%2Fdata%2Ftest.dmg&refresh=false",
            None,
            None,
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "body2={body2}");
        assert_eq!(body2["cached"], true);
        assert_eq!(body2["health"]["device"], "/data/test.dmg");

        // 4. Refresh=true bypasses 30s cache -> cached: false.
        let (st3, body3) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/disks/health?device=%2Fdata%2Ftest.dmg&refresh=true",
            None,
            None,
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "body3={body3}");
        assert_eq!(body3["cached"], false);

        // 5. Expired cache entry (> 30s) triggers fresh collection.
        {
            let mut cache = state.disk_health_cache.write().await;
            if let Some((ts, _)) = cache.get_mut("/data/test.dmg") {
                *ts = std::time::Instant::now() - std::time::Duration::from_secs(31);
            }
        }
        let (st4, body4) = call_router_with_peer(
            router,
            "GET",
            "/api/v1/disks/health?device=%2Fdata%2Ftest.dmg",
            None,
            None,
        )
        .await;
        assert_eq!(st4, StatusCode::OK, "body4={body4}");
        assert_eq!(body4["cached"], false);
    }

    struct TimelineTestController {
        snapshots_by_dev:
            std::collections::HashMap<String, Vec<anymacfs_proto::control::ApfsSnapshotInfo>>,
    }

    impl crate::web::MountController for TimelineTestController {
        fn list_disks(
            &self,
        ) -> crate::web::BoxFuture<'_, Result<crate::web::DiskListResult, WebControllerError>> {
            Box::pin(async { Ok(crate::web::DiskListResult::default()) })
        }

        fn mount(
            &self,
            _params: MountParams,
        ) -> crate::web::BoxFuture<'_, Result<(), WebControllerError>> {
            Box::pin(async { Ok(()) })
        }

        fn unlock(
            &self,
            _params: UnlockParams,
        ) -> crate::web::BoxFuture<
            '_,
            Result<anymacfs_proto::control::UnlockVolumeResponse, WebControllerError>,
        > {
            Box::pin(async {
                Err(WebControllerError::ServiceUnavailable("unused".into()))
            })
        }

        fn unmount(
            &self,
            _params: UnmountParams,
        ) -> crate::web::BoxFuture<'_, Result<crate::web::UnmountResult, WebControllerError>> {
            Box::pin(async { Ok(crate::web::UnmountResult::default()) })
        }

        fn list_snapshots(
            &self,
            dev_id: String,
        ) -> crate::web::BoxFuture<
            '_,
            Result<anymacfs_proto::control::ListSnapshotsResponse, WebControllerError>,
        > {
            let snaps = self
                .snapshots_by_dev
                .get(&dev_id)
                .cloned()
                .unwrap_or_default();
            Box::pin(async move {
                Ok(anymacfs_proto::control::ListSnapshotsResponse {
                    dev_id,
                    snapshots: snaps,
                })
            })
        }

        fn create_snapshot(
            &self,
            _dev_id: String,
            _snapshot_name: String,
        ) -> crate::web::BoxFuture<
            '_,
            Result<anymacfs_proto::control::CreateSnapshotResponse, WebControllerError>,
        > {
            Box::pin(async {
                Err(WebControllerError::ServiceUnavailable("unused".into()))
            })
        }
    }

    #[tokio::test]
    async fn timemachine_timeline_api_covers_apfs_native_vm_hfs_and_plain_volumes() {
        use clap::Parser as _;
        let test_dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".tmp/scratch")
            .join(format!("api-tm-timeline-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&test_dir);
        std::fs::create_dir_all(&test_dir).expect("create test dir");
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = CleanupDir(test_dir.clone());
        let hfs_root = test_dir.join("hfs-tm");
        let plain_root = test_dir.join("plain-apfs");
        let apfs_vm_root = test_dir.join("apfs-vm-tm");
        let apfs_native_root = test_dir.join("apfs-native-tm");
        std::fs::create_dir_all(
            hfs_root.join("Backups.backupdb/MacBook-Pro/2026-12-28-143015"),
        )
        .unwrap();
        std::fs::create_dir_all(
            hfs_root.join("Backups.backupdb/MacBook-Pro/2026-12-27-091000"),
        )
        .unwrap();
        std::fs::create_dir_all(
            hfs_root.join("Backups.backupdb/MacBook-Pro/2026-12-29-010203.inProgress"),
        )
        .unwrap();
        std::fs::create_dir_all(
            hfs_root.join("Backups.backupdb/Mac-Mini/2026-12-26-180000"),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            "2026-12-28-143015",
            hfs_root.join("Backups.backupdb/MacBook-Pro/Latest"),
        )
        .unwrap();
        std::fs::create_dir_all(&plain_root).unwrap();
        std::fs::create_dir_all(&apfs_vm_root).unwrap();
        std::fs::create_dir_all(&apfs_native_root).unwrap();

        let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = test_dir.join("cache");
        cfg.run_dir = test_dir.join("run");
        cfg.mount_point = test_dir.join("mnt");
        cfg.web_no_auth = true;

        let mut snaps_by_dev = std::collections::HashMap::new();
        snaps_by_dev.insert(
            "disk3s1".to_string(),
            vec![
                anymacfs_proto::control::ApfsSnapshotInfo {
                    name: "com.apple.TimeMachine.2026-12-28-143015.backup".into(),
                    uuid: "TM-UUID-1".into(),
                    xid: Some(501),
                    purgeable: Some(false),
                },
                anymacfs_proto::control::ApfsSnapshotInfo {
                    name: "com.apple.TimeMachine.2026-12-27-080000.local".into(),
                    uuid: "TM-UUID-2".into(),
                    xid: Some(420),
                    purgeable: Some(true),
                },
                anymacfs_proto::control::ApfsSnapshotInfo {
                    name: "user_manual_snap".into(),
                    uuid: "USER-1".into(),
                    xid: Some(300),
                    purgeable: Some(false),
                },
            ],
        );
        snaps_by_dev.insert(
            "disk4s1".to_string(),
            vec![anymacfs_proto::control::ApfsSnapshotInfo {
                name: "com.apple.TimeMachine.2026-12-25-101530.backup".into(),
                uuid: String::new(),
                xid: Some(77),
                purgeable: None,
            }],
        );
        snaps_by_dev.insert(
            "disk5s1".to_string(),
            vec![anymacfs_proto::control::ApfsSnapshotInfo {
                name: "manual_only".into(),
                uuid: "U-MAN".into(),
                xid: Some(12),
                purgeable: Some(false),
            }],
        );

        let ctrl = std::sync::Arc::new(TimelineTestController {
            snapshots_by_dev: snaps_by_dev,
        });
        let auth = crate::web::WebAuthPolicy {
            auth_required: false,
            expected_token: None,
            auto_generated: false,
        };
        let state = WebAppState::with_auth_policy_and_config_path(
            cfg.clone(),
            SessionPhase::Idle,
            true,
            ctrl,
            auth,
            None,
        );

        {
            let mut snap = state.snapshot.write().await;
            snap.mounts = vec![
                MountedDiskEntry {
                    mount_id: "m-apfs-vm".into(),
                    canon_target: "/dev/sdb".into(),
                    slot_serial: None,
                    engine: Some("vm".into()),
                    disk_bus: Some("virtio".into()),
                    phase: SessionPhase::Mounted,
                    target: "/dev/sdb".into(),
                    display_name: "TM-APFS-VM".into(),
                    mount_point: apfs_vm_root.clone(),
                    finder_root: "/TM-APFS-VM".into(),
                    host_usage_hint: None,
                    read_only: true,
                    ignore_permissions: false,
                    active_snapshot: Some(
                        "com.apple.TimeMachine.2026-12-28-143015.backup".into(),
                    ),
                    locked_devices: Vec::new(),
                    stage: None,
                    stage_detail: None,
                    stage_pct: None,
                    volumes: vec![crate::lifecycle::MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-apfs-vm".into()),
                        target: Some("/dev/sdb".into()),
                        mount_point: Some(apfs_vm_root.clone()),
                        finder_path: Some("/TM-APFS-VM".into()),
                        read_only: true,
                        can_toggle_read_only: false,
                        name: "Backups of MacBook".into(),
                        uuid: "VOL-VM-TM".into(),
                        dev: "disk3s1".into(),
                        fs_type: "apfs".into(),
                        role: "Backup".into(),
                        encrypted: false,
                        locked: false,
                        mount_subpath: "/".into(),
                        capacity_bytes: 1_000_000,
                        free_bytes: 400_000,
                    }],
                    stats: IoStatsSnapshot::default(),
                    error: None,
                },
                MountedDiskEntry {
                    mount_id: "m-apfs-native".into(),
                    canon_target: "/dev/sdc".into(),
                    slot_serial: None,
                    engine: Some("native".into()),
                    disk_bus: Some("native-ro".into()),
                    phase: SessionPhase::Mounted,
                    target: "/dev/sdc".into(),
                    display_name: "TM-APFS-Native".into(),
                    mount_point: apfs_native_root.clone(),
                    finder_root: "/TM-APFS-Native".into(),
                    host_usage_hint: None,
                    read_only: true,
                    ignore_permissions: false,
                    active_snapshot: None,
                    locked_devices: Vec::new(),
                    stage: None,
                    stage_detail: None,
                    stage_pct: None,
                    volumes: vec![crate::lifecycle::MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-apfs-native".into()),
                        target: Some("/dev/sdc".into()),
                        mount_point: Some(apfs_native_root.clone()),
                        finder_path: Some("/TM-APFS-Native".into()),
                        read_only: true,
                        can_toggle_read_only: false,
                        name: "Native TM".into(),
                        uuid: "VOL-NAT-TM".into(),
                        dev: "disk4s1".into(),
                        fs_type: "apfs".into(),
                        role: "Backup".into(),
                        encrypted: false,
                        locked: false,
                        mount_subpath: "/".into(),
                        capacity_bytes: 2_000_000,
                        free_bytes: 1_000_000,
                    }],
                    stats: IoStatsSnapshot::default(),
                    error: None,
                },
                MountedDiskEntry {
                    mount_id: "m-hfs".into(),
                    canon_target: "/dev/sdd".into(),
                    slot_serial: None,
                    engine: Some("native".into()),
                    disk_bus: Some("native-ro".into()),
                    phase: SessionPhase::Mounted,
                    target: "/dev/sdd".into(),
                    display_name: "HFS-TM".into(),
                    mount_point: hfs_root.clone(),
                    finder_root: "/HFS-TM".into(),
                    host_usage_hint: None,
                    read_only: true,
                    ignore_permissions: false,
                    active_snapshot: None,
                    locked_devices: Vec::new(),
                    stage: None,
                    stage_detail: None,
                    stage_pct: None,
                    volumes: vec![crate::lifecycle::MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-hfs".into()),
                        target: Some("/dev/sdd".into()),
                        mount_point: Some(hfs_root.clone()),
                        finder_path: Some("/HFS-TM".into()),
                        read_only: true,
                        can_toggle_read_only: false,
                        name: "Time Machine Backups".into(),
                        uuid: "VOL-HFS-TM".into(),
                        dev: "disk6s2".into(),
                        fs_type: "hfs".into(),
                        role: String::new(),
                        encrypted: false,
                        locked: false,
                        mount_subpath: "/".into(),
                        capacity_bytes: 2_000_000,
                        free_bytes: 800_000,
                    }],
                    stats: IoStatsSnapshot::default(),
                    error: None,
                },
                MountedDiskEntry {
                    mount_id: "m-plain".into(),
                    canon_target: "/dev/sde".into(),
                    slot_serial: None,
                    engine: Some("native".into()),
                    disk_bus: Some("native-ro".into()),
                    phase: SessionPhase::Mounted,
                    target: "/dev/sde".into(),
                    display_name: "PlainDisk".into(),
                    mount_point: plain_root.clone(),
                    finder_root: "/PlainDisk".into(),
                    host_usage_hint: None,
                    read_only: true,
                    ignore_permissions: false,
                    active_snapshot: None,
                    locked_devices: Vec::new(),
                    stage: None,
                    stage_detail: None,
                    stage_pct: None,
                    volumes: vec![crate::lifecycle::MountedVolumeStatus {
                        vol_id: 1,
                        mount_id: Some("m-plain".into()),
                        target: Some("/dev/sde".into()),
                        mount_point: Some(plain_root.clone()),
                        finder_path: Some("/PlainDisk".into()),
                        read_only: true,
                        can_toggle_read_only: false,
                        name: "Data".into(),
                        uuid: "VOL-PLAIN".into(),
                        dev: "disk5s1".into(),
                        fs_type: "apfs".into(),
                        role: "Data".into(),
                        encrypted: false,
                        locked: false,
                        mount_subpath: "/".into(),
                        capacity_bytes: 500_000,
                        free_bytes: 200_000,
                    }],
                    stats: IoStatsSnapshot::default(),
                    error: None,
                },
            ];
            snap.recompute_aggregate_from_mounts(&cfg);
        }

        let router = crate::web::build_router(state.clone());

        // 1. APFS VM Time Machine with active snapshot
        let (st1, body1) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/timemachine/timeline?mount_id=m-apfs-vm&device=disk3s1",
            None,
            None,
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "body1={body1}");
        assert_eq!(body1["ok"], true);
        assert_eq!(body1["is_time_machine_volume"], true);
        assert_eq!(body1["format"], "apfs_snapshots");
        assert_eq!(body1["total_count"], 2);
        assert_eq!(body1["entries"][0]["active"], true);
        assert_eq!(body1["entries"][0]["is_latest"], true);
        assert!(body1["entries"][0]["browse_path"].as_str().is_some());
        assert_eq!(body1["entries"][1]["kind"], "apfs_local");
        assert_eq!(body1["entries"][1]["active"], false);

        // 2. APFS Native RO Time Machine
        let (st2, body2) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/timemachine/timeline?mount_id=m-apfs-native&device=disk4s1",
            None,
            None,
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "body2={body2}");
        assert_eq!(body2["ok"], true);
        assert_eq!(body2["is_time_machine_volume"], true);
        assert_eq!(body2["format"], "apfs_snapshots");
        assert_eq!(body2["total_count"], 1);
        assert_eq!(body2["entries"][0]["xid"], 77);
        assert_eq!(body2["entries"][0]["dev"], "disk4s1");

        // 3. HFS+ Backups.backupdb multi-machine
        let (st3, body3) = call_router_with_peer(
            router.clone(),
            "GET",
            "/api/v1/timemachine/timeline?mount_id=m-hfs",
            None,
            None,
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "body3={body3}");
        assert_eq!(body3["ok"], true);
        assert_eq!(body3["is_time_machine_volume"], true);
        assert_eq!(body3["format"], "hfs_backupdb");
        assert_eq!(body3["total_count"], 3);
        assert_eq!(body3["machine_names"], serde_json::json!(["Mac-Mini", "MacBook-Pro"]));
        assert_eq!(body3["entries"][0]["id"], "MacBook-Pro/2026-12-28-143015");
        assert!(body3["entries"][0]["browse_path"]
            .as_str()
            .unwrap()
            .ends_with("2026-12-28-143015"));
        #[cfg(unix)]
        assert_eq!(body3["entries"][0]["is_latest"], true);

        // 4. Plain non-TM APFS volume -> ok: true, is_time_machine_volume: false, format: "none"
        let (st4, body4) = call_router_with_peer(
            router,
            "GET",
            "/api/v1/timemachine/timeline?mount_id=m-plain&device=disk5s1",
            None,
            None,
        )
        .await;
        assert_eq!(st4, StatusCode::OK, "body4={body4}");
        assert_eq!(body4["ok"], true);
        assert_eq!(body4["is_time_machine_volume"], false);
        assert_eq!(body4["format"], "none");
        assert_eq!(body4["total_count"], 0);
        assert_eq!(body4["entries"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn post_fsck_handles_verify_confirm_ro_busy_and_repair_success() {
        use std::sync::Arc;
        use tokio::sync::Mutex;

        use crate::web::{FsckVolumeParams, FsckVolumeResult};

        enum FsckMockOutcome {
            Ok(FsckVolumeResult),
            Err(WebControllerError),
        }

        struct FsckTestController {
            captured: Arc<Mutex<Vec<FsckVolumeParams>>>,
            outcome: Arc<Mutex<Option<FsckMockOutcome>>>,
        }

        impl crate::web::MountController for FsckTestController {
            fn list_disks(
                &self,
            ) -> crate::web::BoxFuture<'_, Result<crate::web::DiskListResult, WebControllerError>>
            {
                Box::pin(async { Ok(crate::web::DiskListResult::default()) })
            }

            fn mount(
                &self,
                _params: MountParams,
            ) -> crate::web::BoxFuture<'_, Result<(), WebControllerError>> {
                Box::pin(async { Ok(()) })
            }

            fn unlock(
                &self,
                _params: UnlockParams,
            ) -> crate::web::BoxFuture<
                '_,
                Result<anymacfs_proto::control::UnlockVolumeResponse, WebControllerError>,
            > {
                Box::pin(async { Err(WebControllerError::BadRequest("unused".into())) })
            }

            fn unmount(
                &self,
                _params: UnmountParams,
            ) -> crate::web::BoxFuture<'_, Result<crate::web::UnmountResult, WebControllerError>>
            {
                Box::pin(async { Ok(crate::web::UnmountResult::default()) })
            }

            fn list_snapshots(
                &self,
                _dev_id: String,
            ) -> crate::web::BoxFuture<
                '_,
                Result<anymacfs_proto::control::ListSnapshotsResponse, WebControllerError>,
            > {
                Box::pin(async { Err(WebControllerError::BadRequest("unused".into())) })
            }

            fn create_snapshot(
                &self,
                _dev_id: String,
                _snapshot_name: String,
            ) -> crate::web::BoxFuture<
                '_,
                Result<anymacfs_proto::control::CreateSnapshotResponse, WebControllerError>,
            > {
                Box::pin(async { Err(WebControllerError::BadRequest("unused".into())) })
            }

            fn fsck_volume(
                &self,
                params: FsckVolumeParams,
            ) -> crate::web::BoxFuture<'_, Result<FsckVolumeResult, WebControllerError>> {
                let captured = Arc::clone(&self.captured);
                let outcome = Arc::clone(&self.outcome);
                Box::pin(async move {
                    captured.lock().await.push(params);
                    match outcome.lock().await.take() {
                        Some(FsckMockOutcome::Ok(res)) => Ok(res),
                        Some(FsckMockOutcome::Err(e)) => Err(e),
                        None => Err(WebControllerError::Internal("no mock outcome".into())),
                    }
                })
            }
        }

        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from(["anymacfs"]).unwrap();
        let mut cfg = crate::config::RuntimeConfig::from_env_and_cli(&cli, None).unwrap();
        cfg.cache_dir = PathBuf::from(".tmp/api-fsck-test-cache");
        cfg.run_dir = PathBuf::from(".tmp/api-fsck-test-run");
        cfg.mount_point = PathBuf::from(".tmp/api-fsck-test-mnt");
        cfg.web_no_auth = true;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let outcome = Arc::new(Mutex::new(None));
        let ctrl = Arc::new(FsckTestController {
            captured: Arc::clone(&captured),
            outcome: Arc::clone(&outcome),
        });
        let state = WebAppState::new(cfg, SessionPhase::Idle, true, ctrl);
        let router = crate::web::build_router(state);

        // 1. Online verify succeeds (200 OK)
        *outcome.lock().await = Some(FsckMockOutcome::Ok(FsckVolumeResult {
            ok: true,
            mount_id: "m-1".into(),
            device: "disk3s1".into(),
            volume_name: Some("Data".into()),
            fs_type: "apfs".into(),
            mode: "verify".into(),
            clean: true,
            repaired: false,
            remounted: false,
            exit_code: 0,
            duration_ms: 420,
            summary: "文件系统体检通过，卷状态正常".into(),
            output: "** The volume /dev/rdisk3s1 appears to be OK.".into(),
            warning: None,
        }));
        let (st, body) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/fsck",
            Some(serde_json::json!({
                "mount_id": "m-1",
                "device": "disk3s1",
                "repair": false,
                "confirm": false,
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["mode"], "verify");
        assert_eq!(body["clean"], true);
        assert_eq!(body["repaired"], false);
        assert_eq!(body["remounted"], false);

        // 2. Repair without confirm -> 400 BadRequest
        *outcome.lock().await = Some(FsckMockOutcome::Err(WebControllerError::BadRequest(
            "离线修复需先卸载卷并写入磁盘，请显式确认 confirm=true".into(),
        )));
        let (st, body) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/fsck",
            Some(serde_json::json!({
                "mount_id": "m-1",
                "device": "disk3s1",
                "repair": true,
                "confirm": false,
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}");
        assert_eq!(body["error"], "bad_request");

        // 3. Read-only / snapshot conflict -> 409 Conflict
        *outcome.lock().await = Some(FsckMockOutcome::Err(WebControllerError::Conflict(
            "只读挂载或快照会话不支持离线修复，请先以读写模式挂载实时卷".into(),
        )));
        let (st, body) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/fsck",
            Some(serde_json::json!({
                "mount_id": "m-ro",
                "device": "disk3s1",
                "repair": true,
                "confirm": true,
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "body={body}");
        assert_eq!(body["error"], "conflict");

        // 4. Busy mountpoint -> 409 mount_busy with busy_processes
        *outcome.lock().await = Some(FsckMockOutcome::Err(WebControllerError::MountBusy {
            message: "有程序正在使用已挂载硬盘中的文件，无法执行离线修复".into(),
            busy_processes: vec![crate::disk::BusyProcessInfo {
                pid: 4321,
                comm: "bash".into(),
                kind: "cwd".into(),
            }],
        }));
        let (st, body) = call_router_with_peer(
            router.clone(),
            "POST",
            "/api/v1/fsck",
            Some(serde_json::json!({
                "mount_id": "m-1",
                "device": "disk3s1",
                "repair": true,
                "confirm": true,
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "body={body}");
        assert_eq!(body["error"], "mount_busy");
        assert_eq!(body["busy_processes"][0]["pid"], 4321);

        // 5. Offline repair succeeds with remounted=true
        *outcome.lock().await = Some(FsckMockOutcome::Ok(FsckVolumeResult {
            ok: true,
            mount_id: "m-1".into(),
            device: "disk3s1".into(),
            volume_name: Some("Data".into()),
            fs_type: "apfs".into(),
            mode: "repair".into(),
            clean: true,
            repaired: true,
            remounted: true,
            exit_code: 0,
            duration_ms: 2150,
            summary: "文件系统已成功修复，卷状态恢复正常".into(),
            output: "** The volume /dev/rdisk3s1 was repaired successfully.".into(),
            warning: None,
        }));
        let (st, body) = call_router_with_peer(
            router,
            "POST",
            "/api/v1/fsck",
            Some(serde_json::json!({
                "mount_id": "m-1",
                "device": "disk3s1",
                "repair": true,
                "confirm": true,
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["mode"], "repair");
        assert_eq!(body["repaired"], true);
        assert_eq!(body["remounted"], true);

        let seen = captured.lock().await;
        assert_eq!(seen.len(), 5);
        assert!(seen[4].repair);
        assert!(seen[4].confirm);
    }
}
