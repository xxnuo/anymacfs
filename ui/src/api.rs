use std::sync::OnceLock;

use nsh_core::{
    platform::{HttpCache, HttpRequest, Os},
    prelude::*,
};
use serde::{Serialize, de::DeserializeOwned};

use crate::types::{
    ApiErrorBody, BusyProcessInfo, CreateSnapshotResponse, DiskListResult, ElevateResponse,
    FsCopyResponse, FsDeleteResponse, FsListResponse, FsPathOkResponse, FsPreviewResponse,
    FsUploadResponse, GenericOkResponse, HostMountConflictItem, IdleSettingsResponse,
    ListSnapshotsResponse, LogsResponse, MountBusyResponse, MountRequest, MountResponse,
    MountSnapshotResponse, TerminalOpenResponse, TerminalPollResponse, UnlockRequest,
    UnlockResponse, UnmountRequest, UnmountResponse, UsageGuideResponse, WebSessionSnapshot,
};

#[derive(Debug, Clone)]
struct RawReply {
    status: u16,
    body: Vec<u8>,
}

const DEFAULT_API_BASE: &str = "http://127.0.0.1:8080";

#[derive(Debug, Clone)]
pub struct DesktopEndpoint {
    pub api_base: String,
    pub token: Option<String>,
}

static DESKTOP_ENDPOINT: OnceLock<DesktopEndpoint> = OnceLock::new();

pub fn configure_desktop_endpoint(api_url: impl Into<String>, token: Option<String>) {
    let base = normalize_api_base(&api_url.into());
    let tok = token.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    let _ = DESKTOP_ENDPOINT.set(DesktopEndpoint {
        api_base: base,
        token: tok,
    });
}

pub fn desktop_endpoint() -> DesktopEndpoint {
    if let Some(ep) = DESKTOP_ENDPOINT.get() {
        return ep.clone();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let api_base = std::env::var("ANYMACFS_API_URL")
            .ok()
            .map(|s| normalize_api_base(&s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
        let token = std::env::var("ANYMACFS_API_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        DesktopEndpoint { api_base, token }
    }
    #[cfg(target_arch = "wasm32")]
    {
        DesktopEndpoint {
            api_base: DEFAULT_API_BASE.to_owned(),
            token: None,
        }
    }
}

pub fn normalize_api_base(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_API_BASE.to_owned();
    }
    if let Some(scheme_idx) = trimmed.find("://") {
        let rest_start = scheme_idx + 3;
        let rest = &trimmed[rest_start..];
        let end = rest
            .find(['/', '?', '#'])
            .map(|i| rest_start + i)
            .unwrap_or(trimmed.len());
        trimmed[..end].to_owned()
    } else {
        format!("http://{}", trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed))
    }
}

pub fn parse_app_url_origin_and_token(url: &str) -> (Option<String>, Option<String>) {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let origin = trimmed.find("://").map(|scheme_idx| {
        let rest_start = scheme_idx + 3;
        let rest = &trimmed[rest_start..];
        let end = rest
            .find(['/', '?', '#'])
            .map(|i| rest_start + i)
            .unwrap_or(trimmed.len());
        trimmed[..end].to_owned()
    });
    let token = trimmed
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(""))
        .and_then(|query| {
            query.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "token" {
                    let decoded = percent_decode(v).trim().to_owned();
                    if decoded.is_empty() {
                        None
                    } else {
                        Some(decoded)
                    }
                } else {
                    None
                }
            })
        });
    (origin, token)
}

pub fn url_encode_component(raw: &str) -> String {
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

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub enum ApiError {
    HostConflict {
        message: String,
        can_auto_unmount: bool,
        blocked_reason: Option<String>,
        host_conflicts: Vec<HostMountConflictItem>,
    },
    Busy {
        message: String,
        mount_id: Option<String>,
        busy_processes: Vec<BusyProcessInfo>,
    },
    Http {
        status: u16,
        code: String,
        message: String,
    },
    Network(String),
    Parse(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HostConflict { message, .. } => f.write_str(message),
            Self::Busy { message, .. } => f.write_str(message),
            Self::Http { message, .. } => f.write_str(message),
            Self::Network(msg) => write!(f, "网络请求失败: {msg}"),
            Self::Parse(msg) => write!(f, "响应解析失败: {msg}"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct ApiClient {
    pub api_base: Signal<SharedString>,
    pub token: Signal<Option<SharedString>>,
}

impl ApiClient {
    pub fn new(api_base: Signal<SharedString>, token: Signal<Option<SharedString>>) -> Self {
        Self { api_base, token }
    }

    pub fn from_defaults() -> Self {
        let ep = desktop_endpoint();
        let api_base = signal(SharedString::from(ep.api_base));
        let token = signal(ep.token.map(SharedString::from));
        Self { api_base, token }
    }

    pub async fn init_web_endpoint_from_app_url(&self) {
        if try_os() != Some(Os::Web) {
            return;
        }
        if let Some(url) = app_url().await {
            let (origin, tok) = parse_app_url_origin_and_token(&url);
            if let Some(base) = origin {
                self.api_base.set(SharedString::from(base));
            }
            if let Some(t) = tok {
                self.token.set(Some(SharedString::from(t)));
                let _ = set_app_url("/");
            }
        }
    }

    pub fn endpoint_url(&self, path_and_query: &str) -> String {
        let base = self.api_base.get_untracked();
        let trimmed = base.trim_end_matches('/');
        if path_and_query.starts_with('/') {
            format!("{trimmed}{path_and_query}")
        } else {
            format!("{trimmed}/{path_and_query}")
        }
    }

    pub fn download_url(&self, path: &str, inline: bool) -> String {
        let mut url = format!(
            "{}/api/v1/fs/download?path={}",
            self.api_base.get_untracked().trim_end_matches('/'),
            url_encode_component(path)
        );
        if inline {
            url.push_str("&inline=true");
        }
        if let Some(tok) = self.token.get_untracked()
            && !tok.is_empty()
        {
            url.push_str("&token=");
            url.push_str(&url_encode_component(tok.as_ref()));
        }
        url
    }

    fn apply_auth(&self, mut req: HttpRequest) -> HttpRequest {
        req = req.cache(HttpCache::NoStore);
        if let Some(tok) = self.token.get_untracked()
            && !tok.is_empty()
        {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        req
    }

    async fn send_raw(
        &self,
        method: &str,
        path_and_query: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<RawReply, ApiError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(backend) = crate::backend::native_backend() {
            let method_owned = method.to_owned();
            let path_owned = path_and_query.to_owned();
            let reply = crate::backend::run_blocking(move || {
                backend.request(&method_owned, &path_owned, body)
            })
            .await
            .map_err(ApiError::Network)?;
            return Ok(RawReply {
                status: reply.status,
                body: reply.body,
            });
        }

        let url = self.endpoint_url(path_and_query);
        let mut req = match method {
            "GET" => HttpRequest::get(url),
            "POST" => HttpRequest::post(url, body),
            other if !body.is_empty() => HttpRequest::new(other, url).body(body),
            other => HttpRequest::new(other, url),
        };
        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        }
        let resp = fetch(self.apply_auth(req))
            .await
            .map_err(ApiError::Network)?;
        Ok(RawReply {
            status: resp.status(),
            body: resp.body,
        })
    }

    async fn send_json_raw<T: DeserializeOwned>(
        &self,
        method: &str,
        path_and_query: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> Result<T, ApiError> {
        let reply = self
            .send_raw(method, path_and_query, content_type, body)
            .await?;
        let body_text = String::from_utf8_lossy(&reply.body);
        if (200..300).contains(&reply.status) {
            serde_json::from_str::<T>(&body_text)
                .map_err(|e| ApiError::Parse(format!("{e}: {}", truncate_snippet(&body_text))))
        } else {
            Err(parse_error_response(reply.status, &body_text))
        }
    }

    async fn get_json<T: DeserializeOwned>(&self, path_and_query: &str) -> Result<T, ApiError> {
        self.send_json_raw("GET", path_and_query, None, Vec::new())
            .await
    }

    async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let bytes = serde_json::to_vec(body).map_err(|e| ApiError::Parse(e.to_string()))?;
        self.send_json_raw("POST", path_and_query, Some("application/json"), bytes)
            .await
    }

    pub async fn put_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let bytes = serde_json::to_vec(body).map_err(|e| ApiError::Parse(e.to_string()))?;
        self.send_json_raw("PUT", path_and_query, Some("application/json"), bytes)
            .await
    }

    pub async fn delete_json<T: DeserializeOwned>(
        &self,
        path_and_query: &str,
    ) -> Result<T, ApiError> {
        self.send_json_raw("DELETE", path_and_query, None, Vec::new())
            .await
    }

    pub async fn get_status(&self) -> Result<WebSessionSnapshot, ApiError> {
        self.get_json("/api/v1/status").await
    }

    pub async fn get_disks(&self) -> Result<DiskListResult, ApiError> {
        self.get_json("/api/v1/disks").await
    }

    pub async fn post_mount(&self, req: &MountRequest) -> Result<MountResponse, ApiError> {
        self.post_json("/api/v1/mount", req).await
    }

    pub async fn post_unlock(&self, req: &UnlockRequest) -> Result<UnlockResponse, ApiError> {
        self.post_json("/api/v1/unlock", req).await
    }

    pub async fn post_unmount(&self, req: &UnmountRequest) -> Result<UnmountResponse, ApiError> {
        self.post_json("/api/v1/unmount", req).await
    }

    pub async fn get_mount_busy(
        &self,
        mount_id: Option<&str>,
        target: Option<&str>,
    ) -> Result<MountBusyResponse, ApiError> {
        let mut params = Vec::new();
        if let Some(id) = mount_id.filter(|s| !s.is_empty()) {
            params.push(format!("mount_id={}", url_encode_component(id)));
        }
        if let Some(t) = target.filter(|s| !s.is_empty()) {
            params.push(format!("target={}", url_encode_component(t)));
        }
        let path = if params.is_empty() {
            "/api/v1/mount/busy".to_owned()
        } else {
            format!("/api/v1/mount/busy?{}", params.join("&"))
        };
        self.get_json(&path).await
    }

    pub async fn get_snapshots(
        &self,
        device: Option<&str>,
    ) -> Result<ListSnapshotsResponse, ApiError> {
        let path = match device.filter(|s| !s.trim().is_empty()) {
            Some(d) => format!("/api/v1/snapshots?device={}", url_encode_component(d)),
            None => "/api/v1/snapshots".to_owned(),
        };
        self.get_json(&path).await
    }

    pub async fn post_snapshots_create(
        &self,
        device: Option<&str>,
        snapshot_name: &str,
    ) -> Result<CreateSnapshotResponse, ApiError> {
        let body = serde_json::json!({
            "device": device,
            "snapshot_name": snapshot_name,
        });
        self.post_json("/api/v1/snapshots/create", &body).await
    }

    pub async fn post_snapshots_mount(
        &self,
        device: Option<&str>,
        snapshot_name: Option<&str>,
    ) -> Result<MountSnapshotResponse, ApiError> {
        let body = serde_json::json!({
            "device": device,
            "snapshot_name": snapshot_name,
        });
        self.post_json("/api/v1/snapshots/mount", &body).await
    }

    pub async fn get_idle_settings(&self) -> Result<IdleSettingsResponse, ApiError> {
        self.get_json("/api/v1/settings/idle").await
    }

    pub async fn post_idle_settings(
        &self,
        idle_timeout_secs: u64,
    ) -> Result<IdleSettingsResponse, ApiError> {
        let body = serde_json::json!({
            "idle_timeout_secs": idle_timeout_secs,
        });
        self.post_json("/api/v1/settings/idle", &body).await
    }

    pub async fn post_wake(&self) -> Result<MountResponse, ApiError> {
        let body = serde_json::json!({});
        self.post_json("/api/v1/wake", &body).await
    }

    pub async fn sleep_now(&self) -> Result<GenericOkResponse, ApiError> {
        let body = serde_json::json!({});
        self.post_json("/api/v1/idle/sleep", &body).await
    }

    pub async fn get_usage(&self) -> Result<UsageGuideResponse, ApiError> {
        self.get_json("/api/v1/usage").await
    }

    pub async fn get_logs(&self, tail: usize) -> Result<LogsResponse, ApiError> {
        self.get_json(&format!("/api/v1/logs?tail={tail}")).await
    }

    pub async fn get_fs_list(
        &self,
        path: &str,
        show_hidden: bool,
    ) -> Result<FsListResponse, ApiError> {
        let q = format!(
            "/api/v1/fs/list?path={}&show_hidden={show_hidden}",
            url_encode_component(path)
        );
        self.get_json(&q).await
    }

    pub async fn get_fs_preview_text(&self, path: &str) -> Result<FsPreviewResponse, ApiError> {
        let q = format!("/api/v1/fs/preview?path={}", url_encode_component(path));
        self.get_json(&q).await
    }

    pub async fn post_fs_mkdir(&self, path: &str) -> Result<FsPathOkResponse, ApiError> {
        let body = serde_json::json!({ "path": path });
        self.post_json("/api/v1/fs/mkdir", &body).await
    }

    pub async fn post_fs_rename(
        &self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<FsPathOkResponse, ApiError> {
        let body = serde_json::json!({
            "from": from,
            "to": to,
            "overwrite": overwrite,
        });
        self.post_json("/api/v1/fs/rename", &body).await
    }

    pub async fn post_fs_copy(
        &self,
        from: &str,
        to: Option<&str>,
        dst_dir: Option<&str>,
        overwrite: bool,
    ) -> Result<FsCopyResponse, ApiError> {
        let body = serde_json::json!({
            "from": from,
            "to": to,
            "dst_dir": dst_dir,
            "overwrite": overwrite,
        });
        self.post_json("/api/v1/fs/copy", &body).await
    }

    pub async fn post_fs_delete(&self, paths: &[String]) -> Result<FsDeleteResponse, ApiError> {
        let body = serde_json::json!({ "paths": paths });
        self.post_json("/api/v1/fs/delete", &body).await
    }

    pub async fn get_fs_download_bytes(&self, path: &str) -> Result<Vec<u8>, ApiError> {
        let q = format!(
            "/api/v1/fs/download?path={}",
            url_encode_component(path)
        );
        let reply = self.send_raw("GET", &q, None, Vec::new()).await?;
        if (200..300).contains(&reply.status) {
            Ok(reply.body)
        } else {
            let body_text = String::from_utf8_lossy(&reply.body);
            Err(parse_error_response(reply.status, &body_text))
        }
    }

    pub async fn post_fs_upload(
        &self,
        dir: &str,
        name: &str,
        overwrite: bool,
        bytes: Vec<u8>,
    ) -> Result<FsUploadResponse, ApiError> {
        let path = format!(
            "/api/v1/fs/upload?dir={}&name={}&overwrite={overwrite}",
            url_encode_component(dir),
            url_encode_component(name)
        );
        self.send_json_raw("POST", &path, Some("application/octet-stream"), bytes)
            .await
    }

    pub async fn post_system_open_folder(
        &self,
        path: Option<&str>,
        mount_id: Option<&str>,
    ) -> Result<GenericOkResponse, ApiError> {
        let body = serde_json::json!({
            "path": path,
            "mount_id": mount_id,
        });
        self.post_json("/api/v1/system/open-folder", &body).await
    }

    pub async fn post_system_elevate(&self) -> Result<ElevateResponse, ApiError> {
        let body = serde_json::json!({});
        self.post_json("/api/v1/system/elevate", &body).await
    }

    pub async fn terminal_open(
        &self,
        target: &str,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalOpenResponse, ApiError> {
        let body = serde_json::json!({
            "target": target,
            "cols": cols,
            "rows": rows,
        });
        self.post_json("/api/v1/terminal/open", &body).await
    }

    pub async fn terminal_poll(
        &self,
        session_id: &str,
        timeout_ms: u32,
    ) -> Result<TerminalPollResponse, ApiError> {
        let path = format!(
            "/api/v1/terminal/poll?session_id={}&timeout_ms={timeout_ms}",
            url_encode_component(session_id)
        );
        self.get_json(&path).await
    }

    pub async fn terminal_input(&self, session_id: &str, bytes: &[u8]) -> Result<(), ApiError> {
        let body = serde_json::json!({
            "session_id": session_id,
            "data_hex": hex::encode(bytes),
        });
        let _: GenericOkResponse = self.post_json("/api/v1/terminal/input", &body).await?;
        Ok(())
    }

    pub async fn terminal_resize(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), ApiError> {
        let body = serde_json::json!({
            "session_id": session_id,
            "cols": cols,
            "rows": rows,
        });
        let _: GenericOkResponse = self.post_json("/api/v1/terminal/resize", &body).await?;
        Ok(())
    }

    pub async fn terminal_close(&self, session_id: &str) -> Result<(), ApiError> {
        let body = serde_json::json!({
            "session_id": session_id,
        });
        let _: GenericOkResponse = self.post_json("/api/v1/terminal/close", &body).await?;
        Ok(())
    }
}

fn parse_error_response(status: u16, body: &str) -> ApiError {
    if let Ok(parsed) = serde_json::from_str::<ApiErrorBody>(body) {
        let code = parsed.error.unwrap_or_else(|| format!("http_{status}"));
        let message = parsed
            .message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("请求失败 (HTTP {status})"));
        if status == 409 && code == "host_mount_conflict" {
            return ApiError::HostConflict {
                message,
                can_auto_unmount: parsed.can_auto_unmount,
                blocked_reason: parsed.blocked_reason,
                host_conflicts: parsed.host_conflicts,
            };
        }
        if status == 409 && code == "mount_busy" {
            return ApiError::Busy {
                message,
                mount_id: parsed.mount_id,
                busy_processes: parsed.busy_processes,
            };
        }
        return ApiError::Http {
            status,
            code,
            message,
        };
    }
    let msg = if body.trim().is_empty() {
        format!("请求失败 (HTTP {status})")
    } else {
        truncate_snippet(body)
    };
    ApiError::Http {
        status,
        code: format!("http_{status}"),
        message: msg,
    }
}

fn truncate_snippet(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= 160 {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(160).collect();
        format!("{head}...")
    }
}
