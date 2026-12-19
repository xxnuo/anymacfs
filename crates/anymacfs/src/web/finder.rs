use std::cmp::Ordering;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::lifecycle::SessionPhase;
use crate::web::WebAppState;

const MAX_LIST_ENTRIES: usize = 5000;
const MAX_PREVIEW_BYTES: usize = 128 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Serialize)]
struct FinderErrorBody {
    ok: bool,
    error: &'static str,
    message: String,
}

fn err_resp(status: StatusCode, code: &'static str, msg: impl Into<String>) -> Response {
    (
        status,
        Json(FinderErrorBody {
            ok: false,
            error: code,
            message: msg.into(),
        }),
    )
        .into_response()
}

fn normalize_logical_path(raw: &str) -> Result<String, Response> {
    if raw.contains('\0') {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "路径包含非法空字符",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return Ok("/".to_string());
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if !s.is_empty() {
                    parts.push(s.into_owned());
                }
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(err_resp(
                    StatusCode::BAD_REQUEST,
                    "path_traversal",
                    "禁止使用相对上级路径 (..)",
                ));
            }
        }
    }
    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn logical_parent(logical: &str) -> Option<String> {
    if logical == "/" {
        return None;
    }
    match logical.rfind('/') {
        Some(0) | None => Some("/".to_string()),
        Some(idx) => Some(logical[..idx].to_string()),
    }
}

fn join_logical(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn validate_single_name(name: &str) -> Result<String, Response> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "文件或文件夹名称不能为空，且不能包含 '/'、'\\' 或 '..'",
        ));
    }
    Ok(trimmed.to_string())
}

struct MountedSandbox {
    mount_root: PathBuf,
    read_only: bool,
}

async fn require_mounted_sandbox(
    state: &WebAppState,
    require_writable: bool,
) -> Result<MountedSandbox, Response> {
    let (phase, mp, ro) = {
        let snap = state.snapshot.read().await;
        (snap.phase, snap.mount_point.clone(), snap.read_only)
    };
    if phase != SessionPhase::Mounted {
        return Err(err_resp(
            StatusCode::CONFLICT,
            "not_mounted",
            "当前尚未挂载任何 Mac 硬盘，请先在「我的硬盘」中挂载",
        ));
    }
    if require_writable && ro {
        return Err(err_resp(
            StatusCode::FORBIDDEN,
            "read_only",
            "当前处于只读保护模式，禁止修改硬盘内容",
        ));
    }
    let mount_root = tokio::fs::canonicalize(&mp).await.map_err(|e| {
        err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "mount_root_unavailable",
            format!("无法访问已挂载目录 {}: {e}", mp.display()),
        )
    })?;
    Ok(MountedSandbox {
        mount_root,
        read_only: ro,
    })
}

fn join_within_root(root: &Path, logical: &str) -> PathBuf {
    if logical == "/" {
        root.to_path_buf()
    } else {
        root.join(logical.trim_start_matches('/'))
    }
}

/// Resolves an existing path inside `mount_root`, refusing symlinks that escape outside `mount_root`.
fn resolve_existing_readable(mount_root: &Path, raw_path: &str) -> Result<(String, PathBuf), Response> {
    let logical = normalize_logical_path(raw_path)?;
    let candidate = join_within_root(mount_root, &logical);
    let sym_meta = fs::symlink_metadata(&candidate).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            err_resp(StatusCode::NOT_FOUND, "not_found", format!("路径不存在: {logical}"))
        } else {
            err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("读取路径失败: {e}"),
            )
        }
    })?;

    // Canonicalize checks both intermediate directory symlinks and leaf symlinks.
    let canon = fs::canonicalize(&candidate).map_err(|_| {
        if sym_meta.file_type().is_symlink() {
            err_resp(
                StatusCode::FORBIDDEN,
                "symlink_escape",
                "无法解析或禁止访问该符号链接目标",
            )
        } else {
            err_resp(StatusCode::NOT_FOUND, "not_found", format!("路径不存在: {logical}"))
        }
    })?;

    if !canon.starts_with(mount_root) {
        return Err(err_resp(
            StatusCode::FORBIDDEN,
            "symlink_escape",
            "拒绝访问指向挂载目录外部的符号链接",
        ));
    }

    Ok((logical, canon))
}

/// Resolves an existing entry without following the leaf symlink (for safe delete/rename).
fn resolve_existing_nofollow(mount_root: &Path, raw_path: &str) -> Result<(String, PathBuf), Response> {
    let logical = normalize_logical_path(raw_path)?;
    if logical == "/" {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "forbidden_root",
            "不允许删除或重命名挂载根目录",
        ));
    }
    let candidate = join_within_root(mount_root, &logical);
    let parent = candidate.parent().ok_or_else(|| {
        err_resp(StatusCode::BAD_REQUEST, "invalid_path", "无效的父目录路径")
    })?;
    let canon_parent = fs::canonicalize(parent).map_err(|e| {
        err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("父目录不存在: {e}"),
        )
    })?;
    if !canon_parent.starts_with(mount_root) {
        return Err(err_resp(
            StatusCode::FORBIDDEN,
            "symlink_escape",
            "父目录指向挂载根目录外部，已拒绝操作",
        ));
    }
    let file_name = candidate.file_name().ok_or_else(|| {
        err_resp(StatusCode::BAD_REQUEST, "invalid_path", "无效的文件名")
    })?;
    let full = canon_parent.join(file_name);
    if fs::symlink_metadata(&full).is_err() {
        return Err(err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("目标不存在: {logical}"),
        ));
    }
    Ok((logical, full))
}

/// Resolves a destination path whose parent must already exist inside `mount_root`.
fn resolve_new_destination(mount_root: &Path, raw_path: &str) -> Result<(String, PathBuf), Response> {
    let logical = normalize_logical_path(raw_path)?;
    if logical == "/" {
        return Err(err_resp(
            StatusCode::BAD_REQUEST,
            "forbidden_root",
            "目标路径不能是根目录",
        ));
    }
    let candidate = join_within_root(mount_root, &logical);
    let parent = candidate.parent().ok_or_else(|| {
        err_resp(StatusCode::BAD_REQUEST, "invalid_path", "无效的父目录路径")
    })?;
    let canon_parent = fs::canonicalize(parent).map_err(|e| {
        err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("父目录不存在: {e}"),
        )
    })?;
    if !canon_parent.starts_with(mount_root) {
        return Err(err_resp(
            StatusCode::FORBIDDEN,
            "symlink_escape",
            "目标目录指向挂载根目录外部，已拒绝写入",
        ));
    }
    let file_name = candidate.file_name().ok_or_else(|| {
        err_resp(StatusCode::BAD_REQUEST, "invalid_path", "无效的名称")
    })?;
    Ok((logical, canon_parent.join(file_name)))
}

fn statvfs_space(dir: &Path) -> (u64, u64) {
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return (0, 0);
    };
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut sv) };
    if rc != 0 {
        return (0, 0);
    }
    let frsize = if sv.f_frsize > 0 {
        sv.f_frsize as u64
    } else {
        sv.f_bsize as u64
    };
    let total = (sv.f_blocks as u64).saturating_mul(frsize);
    let free = (sv.f_bavail as u64).saturating_mul(frsize);
    (total, free)
}

fn is_hidden_macos_entry(name: &str) -> bool {
    name.starts_with('.')
}

fn file_ext_lower(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn mime_for_finder_file(name: &str) -> &'static str {
    match file_ext_lower(name).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "ini" | "conf" | "cfg" | "env"
        | "toml" | "yaml" | "yml" | "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "sh" | "zsh"
        | "bash" | "c" | "h" | "cpp" | "hpp" | "go" | "java" | "swift" | "css" | "sql"
        | "dockerfile" | "gitignore" => "text/plain; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "xml" | "plist" => "application/xml; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn preview_kind_for_mime(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime == "application/pdf" {
        "pdf"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else if mime.starts_with("text/")
        || mime.starts_with("application/json")
        || mime.starts_with("application/xml")
    {
        "text"
    } else {
        "binary"
    }
}

fn percent_encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub show_hidden: bool,
}

#[derive(Debug, Serialize)]
pub struct FinderEntry {
    pub name: String,
    pub path: String,
    pub kind: &'static str,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub symlink_target: Option<String>,
    pub ext: String,
}

pub async fn get_fs_list(
    State(state): State<WebAppState>,
    Query(query): Query<ListQuery>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, false).await {
        Ok(s) => s,
        Err(r) => return r,
    };

    let show_hidden = query.show_hidden;
    let raw_path = query.path;
    let mount_root = sandbox.mount_root;
    let res = tokio::task::spawn_blocking(
        move || -> Result<(String, Vec<FinderEntry>, bool, u64, u64), Response> {
            let (logical, dir_path) = resolve_existing_readable(&mount_root, &raw_path)?;
            let meta = fs::metadata(&dir_path)
                .map_err(|e| err_resp(StatusCode::BAD_REQUEST, "list_failed", format!("无法读取目录属性: {e}")))?;
            if !meta.is_dir() {
                return Err(err_resp(StatusCode::BAD_REQUEST, "list_failed", "目标路径不是目录"));
            }
            let (total_bytes, free_bytes) = statvfs_space(&dir_path);
            let read_dir = fs::read_dir(&dir_path)
                .map_err(|e| err_resp(StatusCode::BAD_REQUEST, "list_failed", format!("读取目录内容失败: {e}")))?;

            let mut entries = Vec::new();
            let mut truncated = false;
            for item in read_dir.flatten() {
                let name_os = item.file_name();
                let name = name_os.to_string_lossy().into_owned();
                if !show_hidden && is_hidden_macos_entry(&name) {
                    continue;
                }
                if entries.len() >= MAX_LIST_ENTRIES {
                    truncated = true;
                    break;
                }

                let full = item.path();
                let sym_meta = match fs::symlink_metadata(&full) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let ft = sym_meta.file_type();
                let (kind, symlink_target) = if ft.is_dir() {
                    ("dir", None)
                } else if ft.is_file() {
                    ("file", None)
                } else if ft.is_symlink() {
                    let tgt = fs::read_link(&full)
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned());
                    ("symlink", tgt)
                } else {
                    ("other", None)
                };

                let modified_ms = sym_meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);

                let ext = if kind == "file" {
                    file_ext_lower(&name)
                } else {
                    String::new()
                };

                entries.push(FinderEntry {
                    path: join_logical(&logical, &name),
                    name,
                    kind,
                    size_bytes: if kind == "dir" { 0 } else { sym_meta.len() },
                    modified_ms,
                    symlink_target,
                    ext,
                });
            }

            entries.sort_by(|a, b| {
                let dir_ord = (b.kind == "dir").cmp(&(a.kind == "dir"));
                if dir_ord != Ordering::Equal {
                    return dir_ord;
                }
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.name.cmp(&b.name))
            });

            Ok((logical, entries, truncated, total_bytes, free_bytes))
        },
    )
    .await;

    match res {
        Ok(Ok((logical, entries, truncated, total_bytes, free_bytes))) => Json(serde_json::json!({
            "ok": true,
            "path": logical,
            "parent_path": logical_parent(&logical),
            "read_only": sandbox.read_only,
            "total_bytes": total_bytes,
            "free_bytes": free_bytes,
            "entries": entries,
            "truncated": truncated,
        }))
        .into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("目录遍历任务异常: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct PathQuery {
    pub path: String,
    #[serde(default)]
    pub inline: bool,
}

pub async fn get_fs_preview(
    State(state): State<WebAppState>,
    Query(query): Query<PathQuery>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, false).await {
        Ok(s) => s,
        Err(r) => return r,
    };

    let mount_root = sandbox.mount_root;
    let raw_path = query.path;
    let res = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, Response> {
        let (logical, file_path) = resolve_existing_readable(&mount_root, &raw_path)?;
        let meta = fs::metadata(&file_path).map_err(|e| {
            err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("读取文件属性失败: {e}"),
            )
        })?;
        if !meta.is_file() {
            return Err(err_resp(
                StatusCode::BAD_REQUEST,
                "not_a_file",
                "仅支持预览普通文件",
            ));
        }

        let name = file_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let size_bytes = meta.len();
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let mut mime = mime_for_finder_file(&name);
        let mut preview_kind = preview_kind_for_mime(mime);
        let mut text_content: Option<String> = None;
        let mut truncated = false;

        if preview_kind == "text" || (preview_kind == "binary" && size_bytes <= MAX_PREVIEW_BYTES as u64) {
            if let Ok(mut f) = fs::File::open(&file_path) {
                use std::io::Read as _;
                let read_cap = (size_bytes as usize).min(MAX_PREVIEW_BYTES);
                let mut buf = vec![0u8; read_cap];
                let n = f.read(&mut buf).unwrap_or(0);
                buf.truncate(n);
                let looks_text = !buf.contains(&0u8) && std::str::from_utf8(&buf).is_ok();
                if preview_kind == "text" {
                    text_content = Some(String::from_utf8_lossy(&buf).into_owned());
                    truncated = size_bytes > n as u64;
                } else if looks_text {
                    mime = "text/plain; charset=utf-8";
                    preview_kind = "text";
                    text_content = Some(String::from_utf8(buf).unwrap_or_default());
                    truncated = size_bytes > n as u64;
                }
            }
        }

        Ok(serde_json::json!({
            "ok": true,
            "name": name,
            "path": logical,
            "size_bytes": size_bytes,
            "modified_ms": modified_ms,
            "mime": mime,
            "preview_kind": preview_kind,
            "text_content": text_content,
            "truncated": truncated,
        }))
    })
    .await;

    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("预览任务失败: {e}"),
        ),
    }
}

pub async fn get_fs_download(
    State(state): State<WebAppState>,
    Query(query): Query<PathQuery>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, false).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mount_root = sandbox.mount_root;
    let raw_path = query.path;
    let resolved = tokio::task::spawn_blocking(move || -> Result<(PathBuf, u64), Response> {
        let (_logical, file_path) = resolve_existing_readable(&mount_root, &raw_path)?;
        let meta = fs::metadata(&file_path).map_err(|e| {
            err_resp(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("打开文件失败: {e}"),
            )
        })?;
        if !meta.is_file() {
            return Err(err_resp(
                StatusCode::BAD_REQUEST,
                "not_a_file",
                "仅支持下载普通文件",
            ));
        }
        Ok((file_path, meta.len()))
    })
    .await;

    let (file_path, len) = match resolved {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("下载解析任务异常: {e}"),
            );
        }
    };

    let file = match tokio::fs::File::open(&file_path).await {
        Ok(f) => f,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                format!("读取文件失败: {e}"),
            );
        }
    };

    let name = file_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download.bin".to_string());
    let mime = mime_for_finder_file(&name);

    let byte_stream = stream::unfold(file, |mut f| async move {
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), f))
            }
            Err(e) => Some((Err(e), f)),
        }
    });

    let mut resp = Response::new(Body::from_stream(byte_stream));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(ct) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, cl);
    }
    let disp = if query.inline {
        format!(
            "inline; filename*=UTF-8''{}",
            percent_encode_rfc5987(&name)
        )
    } else {
        let ascii_fallback: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!(
            "attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{}",
            percent_encode_rfc5987(&name)
        )
    };
    if let Ok(cd) = HeaderValue::from_str(&disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

#[derive(Debug, Deserialize)]
pub struct MkdirBody {
    pub path: String,
}

pub async fn post_fs_mkdir(
    State(state): State<WebAppState>,
    Json(body): Json<MkdirBody>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, true).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mount_root = sandbox.mount_root;
    let raw_path = body.path;
    let res = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let (logical, target_path) = resolve_new_destination(&mount_root, &raw_path)?;
        fs::create_dir(&target_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                err_resp(
                    StatusCode::CONFLICT,
                    "already_exists",
                    format!("同名文件或文件夹已存在: {logical}"),
                )
            } else {
                err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mkdir_failed",
                    format!("创建文件夹失败: {e}"),
                )
            }
        })?;
        Ok(logical)
    })
    .await;

    match res {
        Ok(Ok(logical)) => Json(serde_json::json!({
            "ok": true,
            "path": logical,
        }))
        .into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("创建文件夹任务异常: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct RenameBody {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub overwrite: bool,
}

pub async fn post_fs_rename(
    State(state): State<WebAppState>,
    Json(body): Json<RenameBody>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, true).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mount_root = sandbox.mount_root;
    let res = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let (_from_logical, from_path) = resolve_existing_nofollow(&mount_root, &body.from)?;
        let (to_logical, to_path) = resolve_new_destination(&mount_root, &body.to)?;
        if !body.overwrite && fs::symlink_metadata(&to_path).is_ok() {
            return Err(err_resp(
                StatusCode::CONFLICT,
                "already_exists",
                format!("目标名称已存在: {to_logical}"),
            ));
        }
        fs::rename(&from_path, &to_path).map_err(|e| {
            err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "rename_failed",
                format!("重命名或移动失败: {e}"),
            )
        })?;
        Ok(to_logical)
    })
    .await;

    match res {
        Ok(Ok(to_logical)) => Json(serde_json::json!({
            "ok": true,
            "path": to_logical,
        }))
        .into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("重命名任务异常: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct CopyBody {
    pub from: String,
    #[serde(default)]
    pub to: Option<String>,
}

fn generate_duplicate_path(src: &Path) -> PathBuf {
    let parent = src.parent().unwrap_or_else(|| Path::new("/"));
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());
    let is_dir = fs::symlink_metadata(src)
        .map(|m| m.is_dir())
        .unwrap_or(false);

    let (stem, ext_suffix) = if is_dir {
        (name.clone(), String::new())
    } else if let Some(dot) = name.rfind('.') {
        if dot > 0 {
            (name[..dot].to_string(), name[dot..].to_string())
        } else {
            (name.clone(), String::new())
        }
    } else {
        (name.clone(), String::new())
    };

    for idx in 1..=999 {
        let candidate_name = if idx == 1 {
            format!("{stem} 副本{ext_suffix}")
        } else {
            format!("{stem} 副本 {idx}{ext_suffix}")
        };
        let cand = parent.join(&candidate_name);
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    parent.join(format!("{stem}-{}{ext_suffix}", uuid::Uuid::new_v4()))
}

fn copy_entry_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if ft.is_file() {
        // On Linux FUSE3, std::fs::copy uses copy_file_range(2) -> APFS clonefile(2) CoW!
        fs::copy(src, dst)?;
        return Ok(());
    }
    if ft.is_dir() {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_entry_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "不支持复制特殊设备文件",
    ))
}

pub async fn post_fs_copy(
    State(state): State<WebAppState>,
    Json(body): Json<CopyBody>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, true).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mount_root = sandbox.mount_root;
    let start = Instant::now();
    let res = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let (from_logical, from_path) = resolve_existing_nofollow(&mount_root, &body.from)?;
        let (to_logical, to_path) = match body.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw_to)
                if normalize_logical_path(raw_to).ok().as_deref() != Some(from_logical.as_str()) =>
            {
                resolve_new_destination(&mount_root, raw_to)?
            }
            _ => {
                let dup = generate_duplicate_path(&from_path);
                let rel = dup
                    .strip_prefix(&mount_root)
                    .map(|p| format!("/{}", p.to_string_lossy()))
                    .unwrap_or_else(|_| from_logical.clone());
                (rel, dup)
            }
        };

        if fs::symlink_metadata(&to_path).is_ok() {
            return Err(err_resp(
                StatusCode::CONFLICT,
                "already_exists",
                format!("目标路径已存在: {to_logical}"),
            ));
        }
        if to_path.starts_with(&from_path) {
            return Err(err_resp(
                StatusCode::BAD_REQUEST,
                "invalid_copy",
                "不能将文件夹复制到其自身子目录中",
            ));
        }

        copy_entry_recursive(&from_path, &to_path).map_err(|e| {
            err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "copy_failed",
                format!("复制失败: {e}"),
            )
        })?;
        Ok(to_logical)
    })
    .await;
    let elapsed_ms = start.elapsed().as_millis() as u64;

    match res {
        Ok(Ok(to_logical)) => Json(serde_json::json!({
            "ok": true,
            "path": to_logical,
            "elapsed_ms": elapsed_ms,
        }))
        .into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("复制任务异常: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct DeleteBody {
    pub paths: Vec<String>,
}

pub async fn post_fs_delete(
    State(state): State<WebAppState>,
    Json(body): Json<DeleteBody>,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, true).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if body.paths.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "bad_request", "请至少选择一项要删除的文件");
    }

    let mount_root = sandbox.mount_root;
    let raw_paths = body.paths;
    let res = tokio::task::spawn_blocking(move || -> Result<usize, Response> {
        let mut targets = Vec::with_capacity(raw_paths.len());
        for raw in &raw_paths {
            let (logical, full) = resolve_existing_nofollow(&mount_root, raw)?;
            targets.push((logical, full));
        }

        let mut deleted = 0usize;
        for (logical, path) in targets {
            let meta = fs::symlink_metadata(&path).map_err(|e| {
                err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "delete_failed",
                    format!("无法访问 {logical}: {e}"),
                )
            })?;
            if meta.file_type().is_dir() {
                fs::remove_dir_all(&path).map_err(|e| {
                    err_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "delete_failed",
                        format!("删除文件夹 {logical} 失败: {e}"),
                    )
                })?;
            } else {
                fs::remove_file(&path).map_err(|e| {
                    err_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "delete_failed",
                        format!("删除文件 {logical} 失败: {e}"),
                    )
                })?;
            }
            deleted += 1;
        }
        Ok(deleted)
    })
    .await;

    match res {
        Ok(Ok(deleted)) => Json(serde_json::json!({
            "ok": true,
            "deleted": deleted,
        }))
        .into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("删除任务异常: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    #[serde(default)]
    pub dir: String,
    pub name: String,
    #[serde(default)]
    pub overwrite: bool,
}

pub async fn post_fs_upload(
    State(state): State<WebAppState>,
    Query(query): Query<UploadQuery>,
    req: Request,
) -> Response {
    let sandbox = match require_mounted_sandbox(&state, true).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let clean_name = match validate_single_name(&query.name) {
        Ok(n) => n,
        Err(r) => return r,
    };
    let mount_root = sandbox.mount_root;
    let raw_dir = query.dir;
    let overwrite = query.overwrite;
    let name_for_block = clean_name.clone();
    let prep = tokio::task::spawn_blocking(
        move || -> Result<(PathBuf, String, PathBuf), Response> {
            let (dir_logical, dir_path) = resolve_existing_readable(&mount_root, &raw_dir)?;
            if !dir_path.is_dir() {
                return Err(err_resp(
                    StatusCode::BAD_REQUEST,
                    "not_a_dir",
                    "上传目标路径不是目录",
                ));
            }
            let dest_logical = join_logical(&dir_logical, &name_for_block);
            let dest_path = dir_path.join(&name_for_block);
            if !overwrite && fs::symlink_metadata(&dest_path).is_ok() {
                return Err(err_resp(
                    StatusCode::CONFLICT,
                    "already_exists",
                    format!("目标文件已存在: {dest_logical}"),
                ));
            }
            Ok((dir_path, dest_logical, dest_path))
        },
    )
    .await;

    let (dir_path, dest_logical, dest_path) = match prep {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("上传路径准备异常: {e}"),
            );
        }
    };

    let part_name = format!(".anymacfs-upload-{}.part", uuid::Uuid::new_v4());
    let part_path = dir_path.join(part_name);
    let mut file = match tokio::fs::File::create(&part_path).await {
        Ok(f) => f,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "upload_create_failed",
                format!("创建上传临时文件失败: {e}"),
            );
        }
    };

    let mut total_written: u64 = 0;
    let mut body_stream = req.into_body().into_data_stream();
    while let Some(chunk_res) = body_stream.next().await {
        match chunk_res {
            Ok(chunk) => {
                if let Err(e) = file.write_all(&chunk).await {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return err_resp(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "upload_write_failed",
                        format!("写入硬盘失败: {e}"),
                    );
                }
                total_written = total_written.saturating_add(chunk.len() as u64);
            }
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return err_resp(
                    StatusCode::BAD_REQUEST,
                    "upload_stream_error",
                    format!("上传数据流中断: {e}"),
                );
            }
        }
    }

    if let Err(e) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        return err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upload_flush_failed",
            format!("刷新上传文件缓存失败: {e}"),
        );
    }
    drop(file);

    if let Err(e) = tokio::fs::rename(&part_path, &dest_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upload_commit_failed",
            format!("保存上传文件失败: {e}"),
        );
    }

    Json(serde_json::json!({
        "ok": true,
        "path": dest_logical,
        "size_bytes": total_written,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct OpenFolderBody {
    #[serde(default)]
    pub path: Option<String>,
}

pub async fn post_system_open_folder(
    State(state): State<WebAppState>,
    body: Bytes,
) -> Response {
    if !crate::config::has_desktop_gui_session() {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "no_desktop_gui",
            "当前运行于无图形桌面或容器环境，请直接使用内置「文件管理 (Finder)」浏览和传输文件",
        );
    }

    let req: OpenFolderBody = if body.is_empty() {
        OpenFolderBody::default()
    } else {
        serde_json::from_slice(&body).unwrap_or_default()
    };

    let sandbox = match require_mounted_sandbox(&state, false).await {
        Ok(s) => s,
        Err(r) => return r,
    };

    let raw_sub = req.path.unwrap_or_else(|| "/".to_string());
    let mount_root = sandbox.mount_root;
    let resolved = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let (_logical, target_dir) = resolve_existing_readable(&mount_root, &raw_sub)?;
        let open_dir = if target_dir.is_dir() {
            target_dir
        } else {
            target_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(mount_root)
        };
        Ok(open_dir.to_string_lossy().into_owned())
    })
    .await;
    let open_str = match resolved {
        Ok(Ok(s)) => s,
        Ok(Err(resp)) => return resp,
        Err(e) => {
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("解析文件夹路径失败: {e}"),
            );
        }
    };

    match crate::desktop::open_in_desktop_session(&open_str) {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "opened_path": open_str,
        }))
        .into_response(),
        Err(msg) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "open_failed", msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use std::sync::Arc;

    use crate::config::{DiskBus, RecoveryBus, RuntimeConfig};
    use crate::web::{serve_web_with_listener, NoopMountController, WebAppState};
    use anymacfs_dmg::MacOsVersion;
    use tokio::net::TcpListener;

    async fn spawn_finder_test_server(mount_dir: PathBuf, read_only: bool) -> std::net::SocketAddr {
        let cfg = RuntimeConfig {
            target: Some(".tmp/fake.img".into()),
            mount_point: mount_dir.clone(),
            macos_version: MacOsVersion::Sequoia,
            puid: 1000,
            pgid: 1000,
            ignore_permissions: true,
            read_only,
            passphrase: None,
            key_file: None,
            volume: None,
            snapshot: None,
            idle_timeout_secs: 0,
            cpu_cores: 4,
            ram_mib: 4096,
            disk_bus: DiskBus::Auto,
            recovery_bus: RecoveryBus::VirtioBlk,
            fast_boot: true,
            cache_dir: PathBuf::from(".tmp/cache"),
            assets_dir: PathBuf::from("assets"),
            run_dir: PathBuf::from(".tmp/run"),
            debug: false,
            web_enable: true,
            web_port: 0,
            web_bind: IpAddr::from([127, 0, 0, 1]),
            web_token: None,
            web_no_auth: true,
            web_no_open: true,
            agent_mtu: 9000,
            agent_port: 19999,
            allow_shared_ro: false,
            daemon: false,
            probe_only: false,
        };
        let state = WebAppState::new(
            cfg,
            SessionPhase::Mounted,
            true,
            Arc::new(NoopMountController),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_web_with_listener(listener, state).await;
        });
        addr
    }

    async fn get_json(client: &reqwest::Client, url: &str) -> serde_json::Value {
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {url} failed");
        let bytes = resp.bytes().await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn post_json(
        client: &reqwest::Client,
        url: &str,
        body: &serde_json::Value,
    ) -> reqwest::Response {
        client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(body).unwrap())
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn finder_crud_upload_download_copy_hidden_and_security_guards() {
        let root = PathBuf::from(".tmp").join(format!("finder-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".DS_Store"), b"junk").unwrap();
        fs::write(root.join("._appledouble"), b"junk").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("escape_link")).unwrap();

        let addr = spawn_finder_test_server(root.clone(), false).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. Upload file via streaming POST
        let payload = "Hello APFS Finder 中文内容 12345\n";
        let up = client
            .post(format!("{base}/api/v1/fs/upload?dir=/&name=notes.txt"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(up.status(), StatusCode::OK);

        // 2. List hides dotfiles by default, shows them with show_hidden=true
        let list_default = get_json(&client, &format!("{base}/api/v1/fs/list?path=/")).await;
        let names_default: Vec<&str> = list_default["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names_default.contains(&"notes.txt"));
        assert!(!names_default.contains(&".DS_Store"));
        assert!(!names_default.contains(&"._appledouble"));

        let list_all = get_json(
            &client,
            &format!("{base}/api/v1/fs/list?path=/&show_hidden=true"),
        )
        .await;
        let names_all: Vec<&str> = list_all["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names_all.contains(&".DS_Store"));

        // 3. Preview & Download
        let prev = get_json(&client, &format!("{base}/api/v1/fs/preview?path=/notes.txt")).await;
        assert_eq!(prev["preview_kind"], "text");
        assert_eq!(prev["text_content"], payload);

        let dl = client
            .get(format!("{base}/api/v1/fs/download?path=/notes.txt"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(dl, payload);

        // 4. 1-click Copy (auto "副本")
        let cp_resp = post_json(
            &client,
            &format!("{base}/api/v1/fs/copy"),
            &serde_json::json!({ "from": "/notes.txt" }),
        )
        .await;
        assert_eq!(cp_resp.status(), StatusCode::OK);
        let cp: serde_json::Value =
            serde_json::from_slice(&cp_resp.bytes().await.unwrap()).unwrap();
        assert_eq!(cp["ok"], true);
        let copied_path = cp["path"].as_str().unwrap().to_string();
        assert!(copied_path.contains("副本"));

        // 5. Mkdir & Rename
        let mk = post_json(
            &client,
            &format!("{base}/api/v1/fs/mkdir"),
            &serde_json::json!({ "path": "/Docs" }),
        )
        .await;
        assert_eq!(mk.status(), StatusCode::OK);

        let rn = post_json(
            &client,
            &format!("{base}/api/v1/fs/rename"),
            &serde_json::json!({ "from": copied_path, "to": "/Docs/renamed.txt" }),
        )
        .await;
        assert_eq!(rn.status(), StatusCode::OK);
        assert!(root.join("Docs/renamed.txt").is_file());

        // 6. Security: traversal & symlink escape MUST be rejected
        let trav = client
            .get(format!("{base}/api/v1/fs/download?path=/../Cargo.toml"))
            .send()
            .await
            .unwrap();
        assert_eq!(trav.status(), StatusCode::BAD_REQUEST);

        let esc = client
            .get(format!("{base}/api/v1/fs/download?path=/escape_link"))
            .send()
            .await
            .unwrap();
        assert_eq!(esc.status(), StatusCode::FORBIDDEN);

        // 7. Delete
        let del = post_json(
            &client,
            &format!("{base}/api/v1/fs/delete"),
            &serde_json::json!({ "paths": ["/Docs", "/notes.txt"] }),
        )
        .await;
        assert_eq!(del.status(), StatusCode::OK);
        assert!(!root.join("Docs").exists());
        assert!(!root.join("notes.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn finder_enforces_read_only_protection() {
        let root = PathBuf::from(".tmp").join(format!("finder-ro-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("keep.txt"), b"safe").unwrap();

        let addr = spawn_finder_test_server(root.clone(), true).await;
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Reading succeeds
        let list = client
            .get(format!("{base}/api/v1/fs/list?path=/"))
            .send()
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);

        // Mutations return 403 Forbidden
        let mk = post_json(
            &client,
            &format!("{base}/api/v1/fs/mkdir"),
            &serde_json::json!({ "path": "/blocked" }),
        )
        .await;
        assert_eq!(mk.status(), StatusCode::FORBIDDEN);

        let del = post_json(
            &client,
            &format!("{base}/api/v1/fs/delete"),
            &serde_json::json!({ "paths": ["/keep.txt"] }),
        )
        .await;
        assert_eq!(del.status(), StatusCode::FORBIDDEN);
        assert!(root.join("keep.txt").is_file());

        let _ = fs::remove_dir_all(&root);
    }
}
