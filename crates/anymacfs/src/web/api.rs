use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::lifecycle::SessionPhase;
use crate::web::{
    MountParams, UnlockParams, UnmountParams, WebAppState, WebControllerError,
};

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
    err_response(err.status_code(), err.error_code(), err.to_string())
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
    let snap = state.snapshot.read().await.clone();
    Json(snap)
}

pub async fn get_disks(State(state): State<WebAppState>) -> Response {
    match state.controller.list_disks().await {
        Ok(res) => Json(res).into_response(),
        Err(e) => controller_err_response(e),
    }
}

pub async fn post_mount(
    State(state): State<WebAppState>,
    Json(params): Json<MountParams>,
) -> Response {
    let target = params.target.trim().to_string();
    if target.is_empty() {
        return err_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "请求参数 target 不能为空",
        );
    }

    {
        let mut snap = state.snapshot.write().await;
        if !matches!(snap.phase, SessionPhase::Idle | SessionPhase::Error) {
            return err_response(
                StatusCode::CONFLICT,
                "conflict",
                format!(
                    "当前会话处于 {:?} 状态，请先安全卸载后再挂载新磁盘",
                    snap.phase
                ),
            );
        }

        snap.set_phase(SessionPhase::Booting);
        snap.target = Some(target.clone());
        if let Some(ref mp) = params.mount_point {
            snap.mount_point = mp.clone();
            snap.host_usage_hint = crate::web::format_host_usage_hint(&snap.runtime_mode, mp);
        }
        if let Some(ro) = params.read_only {
            snap.read_only = ro;
        }
        if let Some(ip) = params.ignore_permissions {
            snap.ignore_permissions = ip;
        }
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
        if let Some(ref bus) = params.disk_bus {
            snap.disk_bus = bus.clone();
        }
        snap.volumes.clear();
        snap.error = None;
    }

    info!(
        target = %target,
        read_only = ?params.read_only,
        has_passphrase = params.passphrase.as_ref().is_some_and(|p| !p.is_empty()),
        has_key_file = params.key_file.is_some(),
        "收到 Web API 挂载请求"
    );
    state
        .push_log(format!("开始挂载请求: target={target}"))
        .await;

    let st = state.clone();
    tokio::spawn(async move {
        if let Err(err) = st.controller.mount(params).await {
            error!(error = %err, "Web API 异步挂载失败");
            st.push_log(format!("挂载失败: {err}")).await;
            let mut snap = st.snapshot.write().await;
            snap.set_phase(SessionPhase::Error);
            snap.error = Some(err.to_string());
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "state": "booting",
            "message": "已开始挂载流程，请通过 GET /api/v1/status 轮询状态",
        })),
    )
        .into_response()
}

pub async fn post_unlock(
    State(state): State<WebAppState>,
    Json(params): Json<UnlockParams>,
) -> Response {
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
                    "message": resp.message.unwrap_or_else(|| "加密卷解锁成功".to_string()),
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

    {
        let mut snap = state.snapshot.write().await;
        if matches!(
            snap.phase,
            SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Mounted
        ) {
            snap.set_phase(SessionPhase::Unmounting);
        }
    }

    info!(
        force = params.force,
        stop_vm = params.stop_vm,
        "收到 Web API 安全卸载/弹出请求"
    );

    match state.controller.unmount(params).await {
        Ok(res) => {
            let current_state = {
                let mut snap = state.snapshot.write().await;
                if snap.web_mode || res.ok {
                    snap.reset_to_idle(&state.config);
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

pub async fn get_usage(State(state): State<WebAppState>) -> impl IntoResponse {
    let snap = state.snapshot.read().await.clone();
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

    let resp = UsageGuideResponse {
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
    };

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
