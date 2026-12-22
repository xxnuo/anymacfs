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

#[derive(Clone)]
struct FinderMountEntry {
    mount_id: String,
    finder_root: String,
    key: String,
    mount_point: PathBuf,
    read_only: bool,
}

#[derive(Clone)]
struct FinderMountTable {
    entries: Vec<FinderMountEntry>,
    virtual_root: bool,
}

enum ResolvedVirtualTarget {
    VirtualRoot,
    Disk {
        entry: FinderMountEntry,
        full_logical: String,
        sub_logical: String,
    },
}

fn entry_key_from_finder_root(finder_root: &str) -> String {
    let trimmed = finder_root.trim().trim_matches('/');
    trimmed.to_string()
}

async fn require_mount_table(state: &WebAppState) -> Result<FinderMountTable, Response> {
    let snap = state.snapshot.read().await;
    if !snap.mounts.is_empty() {
        let entries: Vec<FinderMountEntry> = snap
            .mounts
            .iter()
            .filter(|m| m.phase == SessionPhase::Mounted)
            .map(|m| {
                let norm_root = normalize_logical_path(&m.finder_root)
                    .unwrap_or_else(|_| "/".to_string());
                let key = entry_key_from_finder_root(&norm_root);
                let finder_root = if key.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{key}")
                };
                FinderMountEntry {
                    mount_id: m.mount_id.clone(),
                    finder_root,
                    key,
                    mount_point: m.mount_point.clone(),
                    read_only: m.read_only,
                }
            })
            .collect();
        if entries.is_empty() {
            return Err(err_resp(
                StatusCode::CONFLICT,
                "not_mounted",
                "当前尚未挂载任何 Mac 硬盘，请先在「我的硬盘」中挂载",
            ));
        }
        let virtual_root = entries.iter().any(|e| e.finder_root != "/");
        return Ok(FinderMountTable {
            entries,
            virtual_root,
        });
    }

    if snap.phase != SessionPhase::Mounted {
        return Err(err_resp(
            StatusCode::CONFLICT,
            "not_mounted",
            "当前尚未挂载任何 Mac 硬盘，请先在「我的硬盘」中挂载",
        ));
    }

    Ok(FinderMountTable {
        entries: vec![FinderMountEntry {
            mount_id: String::new(),
            finder_root: "/".to_string(),
            key: String::new(),
            mount_point: snap.mount_point.clone(),
            read_only: snap.read_only,
        }],
        virtual_root: false,
    })
}

fn resolve_virtual_path(
    table: &FinderMountTable,
    raw_path: &str,
) -> Result<ResolvedVirtualTarget, Response> {
    let logical = normalize_logical_path(raw_path)?;
    if !table.virtual_root {
        return Ok(ResolvedVirtualTarget::Disk {
            entry: table.entries[0].clone(),
            full_logical: logical.clone(),
            sub_logical: logical,
        });
    }

    if logical == "/" {
        return Ok(ResolvedVirtualTarget::VirtualRoot);
    }

    let (key, sub_logical) = {
        let trimmed = logical.trim_start_matches('/');
        match trimmed.find('/') {
            Some(idx) => (trimmed[..idx].to_string(), trimmed[idx..].to_string()),
            None => (trimmed.to_string(), "/".to_string()),
        }
    };

    let Some(entry) = table.entries.iter().find(|e| e.key == key).cloned() else {
        return Err(err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("未找到对应的已挂载硬盘目录: /{key}"),
        ));
    };

    Ok(ResolvedVirtualTarget::Disk {
        entry,
        full_logical: logical,
        sub_logical,
    })
}

fn ensure_entry_writable(entry: &FinderMountEntry) -> Result<(), Response> {
    if entry.read_only {
        return Err(err_resp(
            StatusCode::FORBIDDEN,
            "read_only",
            "当前处于只读保护模式，禁止修改硬盘内容",
        ));
    }
    Ok(())
}

fn virtual_root_readonly_err() -> Response {
    err_resp(
        StatusCode::FORBIDDEN,
        "read_only",
        "请先进入具体的硬盘目录后再执行操作",
    )
}

fn full_logical_for_entry(entry: &FinderMountEntry, sub_logical: &str) -> String {
    if entry.finder_root == "/" {
        sub_logical.to_string()
    } else if sub_logical == "/" {
        entry.finder_root.clone()
    } else {
        format!("{}{}", entry.finder_root, sub_logical)
    }
}

fn canonicalize_mount_root_blocking(mp: &Path) -> Result<PathBuf, Response> {
    fs::canonicalize(mp).map_err(|e| {
        err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "mount_root_unavailable",
            format!("无法访问已挂载目录 {}: {e}", mp.display()),
        )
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };

    let show_hidden = query.show_hidden;
    let raw_path = query.path;
    let res = tokio::task::spawn_blocking(
        move || -> Result<(String, Option<String>, bool, Vec<FinderEntry>, bool, u64, u64), Response> {
            match resolve_virtual_path(&table, &raw_path)? {
                ResolvedVirtualTarget::VirtualRoot => {
                    let mut entries = Vec::with_capacity(table.entries.len());
                    let mut total_bytes: u64 = 0;
                    let mut free_bytes: u64 = 0;
                    for e in &table.entries {
                        let (t, f) = statvfs_space(&e.mount_point);
                        total_bytes = total_bytes.saturating_add(t);
                        free_bytes = free_bytes.saturating_add(f);
                        entries.push(FinderEntry {
                            name: e.key.clone(),
                            path: e.finder_root.clone(),
                            kind: "dir",
                            size_bytes: 0,
                            modified_ms: 0,
                            symlink_target: None,
                            ext: String::new(),
                        });
                    }
                    entries.sort_by(|a, b| {
                        a.name
                            .to_ascii_lowercase()
                            .cmp(&b.name.to_ascii_lowercase())
                            .then_with(|| a.name.cmp(&b.name))
                    });
                    Ok((
                        "/".to_string(),
                        None,
                        true,
                        entries,
                        false,
                        total_bytes,
                        free_bytes,
                    ))
                }
                ResolvedVirtualTarget::Disk {
                    entry,
                    full_logical,
                    sub_logical,
                } => {
                    let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
                    let (_sub, dir_path) = resolve_existing_readable(&mount_root, &sub_logical)?;
                    let meta = fs::metadata(&dir_path).map_err(|e| {
                        err_resp(
                            StatusCode::BAD_REQUEST,
                            "list_failed",
                            format!("无法读取目录属性: {e}"),
                        )
                    })?;
                    if !meta.is_dir() {
                        return Err(err_resp(
                            StatusCode::BAD_REQUEST,
                            "list_failed",
                            "目标路径不是目录",
                        ));
                    }
                    let (total_bytes, free_bytes) = statvfs_space(&dir_path);
                    let read_dir = fs::read_dir(&dir_path).map_err(|e| {
                        err_resp(
                            StatusCode::BAD_REQUEST,
                            "list_failed",
                            format!("读取目录内容失败: {e}"),
                        )
                    })?;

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
                            path: join_logical(&full_logical, &name),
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

                    Ok((
                        full_logical.clone(),
                        logical_parent(&full_logical),
                        entry.read_only,
                        entries,
                        truncated,
                        total_bytes,
                        free_bytes,
                    ))
                }
            }
        },
    )
    .await;

    match res {
        Ok(Ok((logical, parent_path, read_only, entries, truncated, total_bytes, free_bytes))) => {
            Json(serde_json::json!({
                "ok": true,
                "path": logical,
                "parent_path": parent_path,
                "read_only": read_only,
                "total_bytes": total_bytes,
                "free_bytes": free_bytes,
                "entries": entries,
                "truncated": truncated,
            }))
            .into_response()
        }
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };

    let raw_path = query.path;
    let res = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, Response> {
        let (entry, full_logical, sub_logical) = match resolve_virtual_path(&table, &raw_path)? {
            ResolvedVirtualTarget::VirtualRoot => {
                return Err(err_resp(
                    StatusCode::BAD_REQUEST,
                    "not_a_file",
                    "仅支持预览普通文件",
                ));
            }
            ResolvedVirtualTarget::Disk {
                entry,
                full_logical,
                sub_logical,
            } => (entry, full_logical, sub_logical),
        };
        let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
        let (_sub, file_path) = resolve_existing_readable(&mount_root, &sub_logical)?;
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

        if preview_kind == "text"
            || (preview_kind == "binary" && size_bytes <= MAX_PREVIEW_BYTES as u64)
        {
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
            "path": full_logical,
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let raw_path = query.path;
    let resolved = tokio::task::spawn_blocking(move || -> Result<(PathBuf, u64), Response> {
        let (entry, sub_logical) = match resolve_virtual_path(&table, &raw_path)? {
            ResolvedVirtualTarget::VirtualRoot => {
                return Err(err_resp(
                    StatusCode::BAD_REQUEST,
                    "not_a_file",
                    "仅支持下载普通文件",
                ));
            }
            ResolvedVirtualTarget::Disk {
                entry,
                sub_logical,
                ..
            } => (entry, sub_logical),
        };
        let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
        let (_sub, file_path) = resolve_existing_readable(&mount_root, &sub_logical)?;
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let raw_path = body.path;
    let res = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let norm_req = normalize_logical_path(&raw_path)?;
        if table.virtual_root && logical_parent(&norm_req).as_deref() == Some("/") {
            return Err(virtual_root_readonly_err());
        }
        let (entry, full_logical, sub_logical) = match resolve_virtual_path(&table, &norm_req)? {
            ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
            ResolvedVirtualTarget::Disk {
                entry,
                full_logical,
                sub_logical,
            } => (entry, full_logical, sub_logical),
        };
        ensure_entry_writable(&entry)?;
        let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
        let (_sub, target_path) = resolve_new_destination(&mount_root, &sub_logical)?;
        fs::create_dir(&target_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                err_resp(
                    StatusCode::CONFLICT,
                    "already_exists",
                    format!("同名文件或文件夹已存在: {full_logical}"),
                )
            } else {
                err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mkdir_failed",
                    format!("创建文件夹失败: {e}"),
                )
            }
        })?;
        Ok(full_logical)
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let res = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let (from_entry, _from_full, from_sub) = match resolve_virtual_path(&table, &body.from)? {
            ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
            ResolvedVirtualTarget::Disk {
                entry,
                full_logical,
                sub_logical,
            } => (entry, full_logical, sub_logical),
        };
        let (to_entry, to_full, to_sub) = match resolve_virtual_path(&table, &body.to)? {
            ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
            ResolvedVirtualTarget::Disk {
                entry,
                full_logical,
                sub_logical,
            } => (entry, full_logical, sub_logical),
        };
        ensure_entry_writable(&from_entry)?;
        ensure_entry_writable(&to_entry)?;
        let from_root = canonicalize_mount_root_blocking(&from_entry.mount_point)?;
        let to_root = canonicalize_mount_root_blocking(&to_entry.mount_point)?;
        let (_fs, from_path) = resolve_existing_nofollow(&from_root, &from_sub)?;
        let (_ts, to_path) = resolve_new_destination(&to_root, &to_sub)?;
        if !body.overwrite && fs::symlink_metadata(&to_path).is_ok() {
            return Err(err_resp(
                StatusCode::CONFLICT,
                "already_exists",
                format!("目标名称已存在: {to_full}"),
            ));
        }
        fs::rename(&from_path, &to_path).map_err(|e| {
            err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "rename_failed",
                format!("重命名或移动失败: {e}"),
            )
        })?;
        Ok(to_full)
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
    #[serde(alias = "src")]
    pub from: String,
    #[serde(default, alias = "dst")]
    pub to: Option<String>,
    #[serde(default)]
    pub dst_dir: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let start = Instant::now();
    let res = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        // Resolve source with require_writable = false (supports RO -> RW cross-disk copy).
        let (from_entry, from_full, from_sub) = match resolve_virtual_path(&table, &body.from)? {
            ResolvedVirtualTarget::VirtualRoot => {
                return Err(err_resp(
                    StatusCode::BAD_REQUEST,
                    "invalid_copy",
                    "不支持复制虚拟根目录",
                ));
            }
            ResolvedVirtualTarget::Disk {
                entry,
                full_logical,
                sub_logical,
            } => (entry, full_logical, sub_logical),
        };
        if from_sub == "/" {
            return Err(err_resp(
                StatusCode::BAD_REQUEST,
                "invalid_copy",
                "不支持直接复制整个硬盘根目录",
            ));
        }
        let from_root = canonicalize_mount_root_blocking(&from_entry.mount_point)?;
        let (_fs, from_path) = resolve_existing_nofollow(&from_root, &from_sub)?;
        let src_name = from_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| err_resp(StatusCode::BAD_REQUEST, "invalid_path", "无效的源文件名"))?;

        let raw_to = body.to.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let raw_dst_dir = body
            .dst_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (to_logical, to_path, auto_renamed) = match (raw_to, raw_dst_dir) {
            (Some(rt), _)
                if normalize_logical_path(rt).ok().as_deref() != Some(from_full.as_str()) =>
            {
                let (to_entry, to_full, to_sub) = match resolve_virtual_path(&table, rt)? {
                    ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
                    ResolvedVirtualTarget::Disk {
                        entry,
                        full_logical,
                        sub_logical,
                    } => (entry, full_logical, sub_logical),
                };
                ensure_entry_writable(&to_entry)?;
                let to_root = canonicalize_mount_root_blocking(&to_entry.mount_point)?;
                let (_ts, dst_path) = resolve_new_destination(&to_root, &to_sub)?;
                (to_full, dst_path, false)
            }
            (_, Some(dd)) => {
                let (to_entry, _dd_full, dd_sub) = match resolve_virtual_path(&table, dd)? {
                    ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
                    ResolvedVirtualTarget::Disk {
                        entry,
                        full_logical,
                        sub_logical,
                    } => (entry, full_logical, sub_logical),
                };
                ensure_entry_writable(&to_entry)?;
                let to_root = canonicalize_mount_root_blocking(&to_entry.mount_point)?;
                let (dd_canon_sub, dst_dir_path) = resolve_existing_readable(&to_root, &dd_sub)?;
                if !dst_dir_path.is_dir() {
                    return Err(err_resp(
                        StatusCode::BAD_REQUEST,
                        "not_a_dir",
                        "目标路径不是文件夹",
                    ));
                }
                let direct_dst = dst_dir_path.join(&src_name);
                let final_dst = if direct_dst == from_path {
                    generate_duplicate_path(&from_path)
                } else if fs::symlink_metadata(&direct_dst).is_ok() && !body.overwrite {
                    generate_duplicate_path(&direct_dst)
                } else {
                    direct_dst
                };
                let dst_sub_rel = final_dst
                    .strip_prefix(&to_root)
                    .map(|p| {
                        let s = p.to_string_lossy();
                        if s.is_empty() {
                            "/".to_string()
                        } else {
                            format!("/{s}")
                        }
                    })
                    .unwrap_or_else(|_| join_logical(&dd_canon_sub, &src_name));
                (full_logical_for_entry(&to_entry, &dst_sub_rel), final_dst, true)
            }
            _ => {
                ensure_entry_writable(&from_entry)?;
                let dup = generate_duplicate_path(&from_path);
                let rel = dup
                    .strip_prefix(&from_root)
                    .map(|p| format!("/{}", p.to_string_lossy()))
                    .unwrap_or_else(|_| from_sub.clone());
                (full_logical_for_entry(&from_entry, &rel), dup, true)
            }
        };

        if to_path.starts_with(&from_path) && to_path != from_path {
            return Err(err_resp(
                StatusCode::BAD_REQUEST,
                "invalid_copy",
                "不能将文件夹复制到其自身子目录中",
            ));
        }

        if let Ok(existing_meta) = fs::symlink_metadata(&to_path) {
            if body.overwrite && !auto_renamed {
                if to_path == from_path {
                    return Err(err_resp(
                        StatusCode::BAD_REQUEST,
                        "invalid_copy",
                        "源路径与目标路径相同",
                    ));
                }
                if existing_meta.file_type().is_dir() {
                    fs::remove_dir_all(&to_path).map_err(|e| {
                        err_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "copy_failed",
                            format!("覆盖目标目录失败: {e}"),
                        )
                    })?;
                } else {
                    fs::remove_file(&to_path).map_err(|e| {
                        err_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "copy_failed",
                            format!("覆盖目标文件失败: {e}"),
                        )
                    })?;
                }
            } else if body.overwrite && auto_renamed && to_path != from_path {
                if existing_meta.file_type().is_dir() {
                    fs::remove_dir_all(&to_path).map_err(|e| {
                        err_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "copy_failed",
                            format!("覆盖目标目录失败: {e}"),
                        )
                    })?;
                } else {
                    fs::remove_file(&to_path).map_err(|e| {
                        err_resp(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "copy_failed",
                            format!("覆盖目标文件失败: {e}"),
                        )
                    })?;
                }
            } else {
                return Err(err_resp(
                    StatusCode::CONFLICT,
                    "already_exists",
                    format!("目标路径已存在: {to_logical}"),
                ));
            }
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    if body.paths.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "bad_request", "请至少选择一项要删除的文件");
    }

    let raw_paths = body.paths;
    let res = tokio::task::spawn_blocking(move || -> Result<usize, Response> {
        let mut targets = Vec::with_capacity(raw_paths.len());
        for raw in &raw_paths {
            let (entry, full_logical, sub_logical) = match resolve_virtual_path(&table, raw)? {
                ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
                ResolvedVirtualTarget::Disk {
                    entry,
                    full_logical,
                    sub_logical,
                } => (entry, full_logical, sub_logical),
            };
            ensure_entry_writable(&entry)?;
            let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
            let (_sub, full) = resolve_existing_nofollow(&mount_root, &sub_logical)?;
            targets.push((full_logical, full));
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
    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let clean_name = match validate_single_name(&query.name) {
        Ok(n) => n,
        Err(r) => return r,
    };
    let raw_dir = query.dir;
    let overwrite = query.overwrite;
    let name_for_block = clean_name.clone();
    let prep = tokio::task::spawn_blocking(
        move || -> Result<(PathBuf, String, PathBuf), Response> {
            let (entry, dir_full, dir_sub) = match resolve_virtual_path(&table, &raw_dir)? {
                ResolvedVirtualTarget::VirtualRoot => return Err(virtual_root_readonly_err()),
                ResolvedVirtualTarget::Disk {
                    entry,
                    full_logical,
                    sub_logical,
                } => (entry, full_logical, sub_logical),
            };
            ensure_entry_writable(&entry)?;
            let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
            let (_sub, dir_path) = resolve_existing_readable(&mount_root, &dir_sub)?;
            if !dir_path.is_dir() {
                return Err(err_resp(
                    StatusCode::BAD_REQUEST,
                    "not_a_dir",
                    "上传目标路径不是目录",
                ));
            }
            let dest_logical = join_logical(&dir_full, &name_for_block);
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
    #[serde(default)]
    pub mount_id: Option<String>,
}

async fn response_to_anyhow(resp: Response) -> anyhow::Error {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap_or_default();
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return anyhow::anyhow!("{msg}");
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    if text.trim().is_empty() {
        anyhow::anyhow!("操作失败 (HTTP {})", status.as_u16())
    } else {
        anyhow::anyhow!("{}", text.trim())
    }
}

/// Directly copies a local host file into a mounted writable Finder directory (zero HTTP).
pub(crate) async fn import_local_file_to_finder(
    state: &WebAppState,
    local_src: &Path,
    finder_dir: &str,
) -> anyhow::Result<String> {
    let src_path = local_src.to_path_buf();
    let src_name = src_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("源文件路径缺少有效文件名: {}", src_path.display()))?
        .to_string();
    let clean_name = match validate_single_name(&src_name) {
        Ok(n) => n,
        Err(resp) => return Err(response_to_anyhow(resp).await),
    };

    let table = match require_mount_table(state).await {
        Ok(t) => t,
        Err(resp) => return Err(response_to_anyhow(resp).await),
    };

    let raw_dir = finder_dir.to_string();
    let res = tokio::task::spawn_blocking(move || -> Result<String, Result<Response, anyhow::Error>> {
        let src_meta = fs::metadata(&src_path)
            .map_err(|e| Err(anyhow::anyhow!("无法读取源文件 {}: {e}", src_path.display())))?;
        if !src_meta.is_file() {
            return Err(Err(anyhow::anyhow!("仅支持导入普通文件: {}", src_path.display())));
        }

        let (entry, dir_full, dir_sub) = match resolve_virtual_path(&table, &raw_dir) {
            Ok(ResolvedVirtualTarget::VirtualRoot) => return Err(Ok(virtual_root_readonly_err())),
            Ok(ResolvedVirtualTarget::Disk {
                entry,
                full_logical,
                sub_logical,
            }) => (entry, full_logical, sub_logical),
            Err(resp) => return Err(Ok(resp)),
        };
        if let Err(resp) = ensure_entry_writable(&entry) {
            return Err(Ok(resp));
        }
        let mount_root = canonicalize_mount_root_blocking(&entry.mount_point).map_err(Ok)?;
        let (_sub, dir_path) = resolve_existing_readable(&mount_root, &dir_sub).map_err(Ok)?;
        if !dir_path.is_dir() {
            return Err(Err(anyhow::anyhow!("目标路径不是目录: {dir_full}")));
        }

        let dest_logical = join_logical(&dir_full, &clean_name);
        let dest_path = dir_path.join(&clean_name);
        if fs::symlink_metadata(&dest_path).is_ok() {
            return Err(Err(anyhow::anyhow!("目标文件已存在: {dest_logical}")));
        }

        let part_path = dir_path.join(format!(".anymacfs-import-{}.part", uuid::Uuid::new_v4()));
        let copy_res = (|| -> anyhow::Result<()> {
            fs::copy(&src_path, &part_path)?;
            if let Ok(f) = fs::File::open(&part_path) {
                let _ = f.sync_all();
            }
            fs::rename(&part_path, &dest_path)?;
            Ok(())
        })();
        if let Err(e) = copy_res {
            let _ = fs::remove_file(&part_path);
            return Err(Err(anyhow::anyhow!("导入文件失败: {e}")));
        }
        Ok(dest_logical)
    })
    .await
    .map_err(|e| anyhow::anyhow!("导入任务异常: {e}"))?;

    match res {
        Ok(path) => Ok(path),
        Err(Ok(resp)) => Err(response_to_anyhow(resp).await),
        Err(Err(err)) => Err(err),
    }
}

/// Directly copies a file from a mounted Finder path to a local host destination (zero HTTP).
pub(crate) async fn export_local_file_from_finder(
    state: &WebAppState,
    finder_path: &str,
    local_dest: &Path,
) -> anyhow::Result<u64> {
    let table = match require_mount_table(state).await {
        Ok(t) => t,
        Err(resp) => return Err(response_to_anyhow(resp).await),
    };

    let raw_path = finder_path.to_string();
    let dest_path = local_dest.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> Result<u64, Result<Response, anyhow::Error>> {
        let (entry, sub_logical) = match resolve_virtual_path(&table, &raw_path) {
            Ok(ResolvedVirtualTarget::VirtualRoot) => {
                return Err(Err(anyhow::anyhow!("仅支持导出普通文件")));
            }
            Ok(ResolvedVirtualTarget::Disk {
                entry,
                sub_logical,
                ..
            }) => (entry, sub_logical),
            Err(resp) => return Err(Ok(resp)),
        };
        let mount_root = canonicalize_mount_root_blocking(&entry.mount_point).map_err(Ok)?;
        let (_sub, src_path) = resolve_existing_readable(&mount_root, &sub_logical).map_err(Ok)?;
        let src_meta = fs::metadata(&src_path)
            .map_err(|e| Err(anyhow::anyhow!("读取源文件失败: {e}")))?;
        if !src_meta.is_file() {
            return Err(Err(anyhow::anyhow!("仅支持导出普通文件")));
        }

        if dest_path.is_dir() {
            return Err(Err(anyhow::anyhow!(
                "导出目标路径是目录: {}",
                dest_path.display()
            )));
        }
        let parent = dest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| Err(anyhow::anyhow!("创建导出目录失败: {e}")))?;

        let part_path = parent.join(format!(".anymacfs-export-{}.part", uuid::Uuid::new_v4()));
        let copy_res = (|| -> anyhow::Result<u64> {
            let copied = fs::copy(&src_path, &part_path)?;
            if let Ok(f) = fs::File::open(&part_path) {
                let _ = f.sync_all();
            }
            fs::rename(&part_path, &dest_path)?;
            Ok(copied)
        })();
        match copy_res {
            Ok(n) => Ok(n),
            Err(e) => {
                let _ = fs::remove_file(&part_path);
                Err(Err(anyhow::anyhow!("导出文件失败: {e}")))
            }
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("导出任务异常: {e}"))?;

    match res {
        Ok(bytes) => Ok(bytes),
        Err(Ok(resp)) => Err(response_to_anyhow(resp).await),
        Err(Err(err)) => Err(err),
    }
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

    let table = match require_mount_table(&state).await {
        Ok(t) => t,
        Err(r) => return r,
    };

    let base_mp = state.config.mount_point.clone();
    let raw_sub = req.path.unwrap_or_else(|| "/".to_string());
    let mount_id_opt = req
        .mount_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let resolved = tokio::task::spawn_blocking(move || -> Result<String, Response> {
        let open_dir = if let Some(mid) = mount_id_opt {
            let entry = table
                .entries
                .iter()
                .find(|e| e.mount_id == mid)
                .ok_or_else(|| {
                    err_resp(
                        StatusCode::NOT_FOUND,
                        "not_found",
                        format!("未找到对应的已挂载硬盘会话: {mid}"),
                    )
                })?;
            let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
            let norm = normalize_logical_path(&raw_sub)?;
            let sub = if entry.finder_root != "/" {
                if norm == entry.finder_root {
                    "/".to_string()
                } else if let Some(rest) = norm.strip_prefix(&format!("{}/", entry.finder_root)) {
                    format!("/{rest}")
                } else {
                    norm
                }
            } else {
                norm
            };
            let (_logical, target_dir) = resolve_existing_readable(&mount_root, &sub)?;
            if target_dir.is_dir() {
                target_dir
            } else {
                target_dir
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or(mount_root)
            }
        } else {
            match resolve_virtual_path(&table, &raw_sub)? {
                ResolvedVirtualTarget::VirtualRoot => {
                    fs::canonicalize(&base_mp).unwrap_or_else(|_| {
                        table
                            .entries
                            .first()
                            .map(|e| e.mount_point.clone())
                            .unwrap_or(base_mp)
                    })
                }
                ResolvedVirtualTarget::Disk {
                    entry,
                    sub_logical,
                    ..
                } => {
                    let mount_root = canonicalize_mount_root_blocking(&entry.mount_point)?;
                    let (_logical, target_dir) =
                        resolve_existing_readable(&mount_root, &sub_logical)?;
                    if target_dir.is_dir() {
                        target_dir
                    } else {
                        target_dir
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or(mount_root)
                    }
                }
            }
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
            auto_unmount_host: false,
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

    #[tokio::test]
    async fn finder_multi_root_cross_disk_copy_ro_guard_and_symlink_isolation() {
        let base_dir = PathBuf::from(".tmp").join(format!("finder-multi-{}", uuid::Uuid::new_v4()));
        let ro_dir = base_dir.join("DiskRO");
        let rw_dir = base_dir.join("DiskRW");
        fs::create_dir_all(&ro_dir).unwrap();
        fs::create_dir_all(&rw_dir).unwrap();
        fs::write(ro_dir.join("source.txt"), b"from-ro-disk").unwrap();
        fs::create_dir_all(ro_dir.join("Folder")).unwrap();
        fs::write(ro_dir.join("Folder/nested.txt"), b"nested-ro").unwrap();
        fs::write(rw_dir.join("secret.txt"), b"in-rw-disk").unwrap();
        // Symlink inside DiskRO pointing directly into DiskRW must still be blocked!
        std::os::unix::fs::symlink(
            fs::canonicalize(rw_dir.join("secret.txt")).unwrap(),
            ro_dir.join("cross_escape"),
        )
        .unwrap();

        let cfg = RuntimeConfig {
            target: None,
            mount_point: base_dir.clone(),
            macos_version: MacOsVersion::Sequoia,
            puid: 1000,
            pgid: 1000,
            ignore_permissions: true,
            read_only: false,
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
            auto_unmount_host: false,
            daemon: false,
            probe_only: false,
        };
        let state = WebAppState::new(
            cfg.clone(),
            SessionPhase::Mounted,
            true,
            Arc::new(NoopMountController),
        );
        {
            let mut snap = state.snapshot.write().await;
            snap.mounts = vec![
                crate::lifecycle::MountedDiskEntry {
                    mount_id: "m-1".into(),
                    canon_target: ".tmp/ro.img".into(),
                    slot_serial: Some("ANYMACFS-S00".into()),
                    disk_bus: Some("virtio-blk".into()),
                    phase: SessionPhase::Mounted,
                    target: ".tmp/ro.img".into(),
                    display_name: "DiskRO".into(),
                    mount_point: ro_dir.clone(),
                    finder_root: "/DiskRO".into(),
                    host_usage_hint: None,
                    read_only: true,
                    ignore_permissions: true,
                    active_snapshot: None,
                    locked_devices: vec![],
                    stage: None,
                    stage_detail: None,
                    stage_pct: None,
                    volumes: vec![],
                    stats: crate::lifecycle::IoStatsSnapshot::default(),
                    error: None,
                },
                crate::lifecycle::MountedDiskEntry {
                    mount_id: "m-2".into(),
                    canon_target: ".tmp/rw.img".into(),
                    slot_serial: Some("ANYMACFS-S01".into()),
                    disk_bus: Some("virtio-blk".into()),
                    phase: SessionPhase::Mounted,
                    target: ".tmp/rw.img".into(),
                    display_name: "DiskRW".into(),
                    mount_point: rw_dir.clone(),
                    finder_root: "/DiskRW".into(),
                    host_usage_hint: None,
                    read_only: false,
                    ignore_permissions: true,
                    active_snapshot: None,
                    locked_devices: vec![],
                    stage: None,
                    stage_detail: None,
                    stage_pct: None,
                    volumes: vec![],
                    stats: crate::lifecycle::IoStatsSnapshot::default(),
                    error: None,
                },
            ];
            snap.recompute_aggregate_from_mounts(&cfg);
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_web_with_listener(listener, state).await;
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. Virtual root lists both disks as read-only virtual directory
        let root_list = get_json(&client, &format!("{base}/api/v1/fs/list?path=/")).await;
        assert_eq!(root_list["read_only"], true);
        let root_names: Vec<&str> = root_list["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(root_names, vec!["DiskRO", "DiskRW"]);

        // 2. Mutating virtual root or DiskRO is rejected (403)
        let mk_root = post_json(
            &client,
            &format!("{base}/api/v1/fs/mkdir"),
            &serde_json::json!({ "path": "/NewRootDir" }),
        )
        .await;
        assert_eq!(mk_root.status(), StatusCode::FORBIDDEN);

        let mk_ro = post_json(
            &client,
            &format!("{base}/api/v1/fs/mkdir"),
            &serde_json::json!({ "path": "/DiskRO/blocked" }),
        )
        .await;
        assert_eq!(mk_ro.status(), StatusCode::FORBIDDEN);

        // 3. Cross-disk symlink escape from DiskRO -> DiskRW is rejected (403)
        let esc = client
            .get(format!("{base}/api/v1/fs/download?path=/DiskRO/cross_escape"))
            .send()
            .await
            .unwrap();
        assert_eq!(esc.status(), StatusCode::FORBIDDEN);

        // 4. Cross-disk RO -> RW copy via { src, dst_dir } succeeds (and auto-renames on collision)
        let cp1 = post_json(
            &client,
            &format!("{base}/api/v1/fs/copy"),
            &serde_json::json!({ "src": "/DiskRO/source.txt", "dst_dir": "/DiskRW" }),
        )
        .await;
        assert_eq!(cp1.status(), StatusCode::OK);
        let cp1_json: serde_json::Value = serde_json::from_slice(&cp1.bytes().await.unwrap()).unwrap();
        assert_eq!(cp1_json["path"], "/DiskRW/source.txt");
        assert_eq!(fs::read(rw_dir.join("source.txt")).unwrap(), b"from-ro-disk");

        let cp2 = post_json(
            &client,
            &format!("{base}/api/v1/fs/copy"),
            &serde_json::json!({ "src": "/DiskRO/source.txt", "dst_dir": "/DiskRW" }),
        )
        .await;
        assert_eq!(cp2.status(), StatusCode::OK);
        let cp2_json: serde_json::Value = serde_json::from_slice(&cp2.bytes().await.unwrap()).unwrap();
        assert!(cp2_json["path"].as_str().unwrap().contains("副本"));

        // 5. Recursive directory copy RO -> RW succeeds
        let cp_dir = post_json(
            &client,
            &format!("{base}/api/v1/fs/copy"),
            &serde_json::json!({ "src": "/DiskRO/Folder", "dst_dir": "/DiskRW" }),
        )
        .await;
        assert_eq!(cp_dir.status(), StatusCode::OK);
        assert_eq!(fs::read(rw_dir.join("Folder/nested.txt")).unwrap(), b"nested-ro");

        // 6. Copying RW -> RO is rejected (403)
        let cp_to_ro = post_json(
            &client,
            &format!("{base}/api/v1/fs/copy"),
            &serde_json::json!({ "src": "/DiskRW/secret.txt", "dst_dir": "/DiskRO" }),
        )
        .await;
        assert_eq!(cp_to_ro.status(), StatusCode::FORBIDDEN);

        let _ = fs::remove_dir_all(&base_dir);
    }
}
