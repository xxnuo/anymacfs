use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::extract::Path as AxumPath;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};

const FALLBACK_INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>anymacfs - Headless APFS/HFS+ Mount Manager</title>
  <style>
    :root { color-scheme: dark light; font-family: ui-sans-serif, system-ui, -apple-system, sans-serif; }
    body { max-width: 780px; margin: 48px auto; padding: 0 20px; line-height: 1.6; }
    code, pre { background: rgba(127,127,127,0.12); padding: 2px 6px; border-radius: 4px; font-family: ui-monospace, monospace; }
    .card { border: 1px solid rgba(127,127,127,0.28); border-radius: 10px; padding: 18px 22px; margin: 18px 0; }
    a { color: #2563eb; text-decoration: none; }
    a:hover { text-decoration: underline; }
    ul { padding-left: 20px; }
  </style>
</head>
<body>
  <h1>anymacfs Web 管理后端</h1>
  <p>未检测到已构建的 <code>webui/dist</code> 前端资源目录（可通过 <code>ANYMACFS_WEB_DIR</code> 指定或运行 <code>pnpm --dir webui build</code>）。API 与 LLM 文档端点已就绪：</p>
  <div class="card">
    <h2>API 与文档入口</h2>
    <ul>
      <li><a href="/llms.txt">/llms.txt</a> — LLM 规范操作指南（纯文本 Markdown）</li>
      <li><a href="/openapi.json">/openapi.json</a> — OpenAPI 3.1.0 Schema</li>
      <li><a href="/api/v1/docs">/api/v1/docs</a> — 结构化操作手册与 curl 模板</li>
      <li><a href="/api/v1/llm-guide">/api/v1/llm-guide</a> — LLM Tool-Use / Function Calling JSON 定义</li>
      <li><a href="/api/v1/health">/api/v1/health</a> — 健康检查</li>
      <li><a href="/api/v1/status">/api/v1/status</a> — 运行状态（如启用 WEB_TOKEN 需携带 Bearer Token）</li>
    </ul>
  </div>
</body>
</html>
"#;

pub fn resolve_web_dist_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = env::var("ANYMACFS_WEB_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(PathBuf::from("/usr/local/share/anymacfs/webui"));
    candidates.push(PathBuf::from("webui/dist"));

    for dir in candidates {
        if dir.join("index.html").is_file() {
            return fs::canonicalize(&dir).ok().or(Some(dir));
        }
    }
    None
}

fn sanitize_rel_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(PathBuf::from("index.html"));
    }
    let rel = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

pub fn mime_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") | Some("map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn serve_file_within_root(root: &Path, rel: &Path, is_immutable_asset: bool) -> Option<Response> {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return None;
    };
    let joined = canon_root.join(rel);
    let Ok(canon_target) = fs::canonicalize(&joined) else {
        return None;
    };
    if !canon_target.starts_with(&canon_root) || !canon_target.is_file() {
        return None;
    }

    let bytes = fs::read(&canon_target).ok()?;
    let mime = mime_type_for_path(&canon_target);
    let cache_ctrl = if is_immutable_asset && rel.starts_with("assets") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(ct) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cc) = HeaderValue::from_str(cache_ctrl) {
        resp.headers_mut().insert(header::CACHE_CONTROL, cc);
    }
    Some(resp)
}

pub async fn serve_index() -> Response {
    if let Some(root) = resolve_web_dist_dir() {
        if let Some(resp) = serve_file_within_root(&root, Path::new("index.html"), false) {
            return resp;
        }
    }
    Html(FALLBACK_INDEX_HTML).into_response()
}

pub async fn serve_asset_path(AxumPath(path): AxumPath<String>) -> Response {
    let Some(rel) = sanitize_rel_path(&format!("assets/{path}")) else {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    };
    if let Some(root) = resolve_web_dist_dir() {
        if let Some(resp) = serve_file_within_root(&root, &rel, true) {
            return resp;
        }
    }
    (StatusCode::NOT_FOUND, "asset not found").into_response()
}

pub async fn serve_fallback(uri: Uri) -> Response {
    let raw = uri.path();
    if raw.starts_with("/api/") || raw.starts_with("/ws/") {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({
                "ok": false,
                "error": "not_found",
                "message": format!("未找到接口路径: {raw}"),
            })),
        )
            .into_response();
    }

    if raw.contains("..") || raw.to_ascii_lowercase().contains("%2e%2e") {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }

    if let Some(root) = resolve_web_dist_dir() {
        if let Some(rel) = sanitize_rel_path(raw) {
            if let Some(resp) = serve_file_within_root(&root, &rel, true) {
                return resp;
            }
        }
        // SPA history fallback to index.html for frontend client routes.
        if let Some(resp) = serve_file_within_root(&root, Path::new("index.html"), false) {
            return resp;
        }
    }

    Html(FALLBACK_INDEX_HTML).into_response()
}
