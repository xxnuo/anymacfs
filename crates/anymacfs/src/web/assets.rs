use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::Path as AxumPath;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use flate2::write::GzEncoder;
use flate2::Compression;

const MIN_GZIP_BYTES: usize = 512;
const MAX_GZIP_CACHE_ENTRIES: usize = 32;
const MAX_GZIP_CACHE_BYTES: usize = 32 * 1024 * 1024;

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
  <p>未检测到已构建的 <code>ui/dist-web</code> 前端资源目录（可通过 <code>ANYMACFS_WEB_DIR</code> 指定或运行 <code>./scripts/build-ui.sh --web-only</code>）。API 端点已就绪：</p>
  <div class="card">
    <h2>可用 API 入口</h2>
    <ul>
      <li><a href="/api/v1/health">/api/v1/health</a> — 健康检查</li>
      <li><a href="/api/v1/status">/api/v1/status</a> — 运行状态（如启用 WEB_TOKEN 需携带 Bearer Token）</li>
    </ul>
  </div>
</body>
</html>
"#;

type GzipCacheKey = (String, String);

struct GzipCache {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    entries: HashMap<GzipCacheKey, Option<Bytes>>,
    order: VecDeque<GzipCacheKey>,
}

impl GzipCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            total_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &GzipCacheKey) -> Option<Option<Bytes>> {
        let val = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
        Some(val)
    }

    fn insert(&mut self, key: GzipCacheKey, value: Option<Bytes>) {
        let val_len = value.as_ref().map_or(0, Bytes::len);
        if val_len > self.max_bytes || self.max_entries == 0 {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(prev.as_ref().map_or(0, Bytes::len));
            self.order.retain(|k| k != &key);
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(val_len) > self.max_bytes
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(removed.as_ref().map_or(0, Bytes::len));
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(val_len);
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }
}

fn global_gzip_cache() -> &'static Mutex<GzipCache> {
    static CACHE: OnceLock<Mutex<GzipCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(GzipCache::new(
            MAX_GZIP_CACHE_ENTRIES,
            MAX_GZIP_CACHE_BYTES,
        ))
    })
}

fn resolve_valid_web_dir(dir: PathBuf) -> Option<PathBuf> {
    if dir.join("index.html").is_file() {
        fs::canonicalize(&dir).ok().or(Some(dir))
    } else {
        None
    }
}

pub fn resolve_env_web_dir() -> Option<PathBuf> {
    let dir = env::var("ANYMACFS_WEB_DIR").ok()?;
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return None;
    }
    resolve_valid_web_dir(PathBuf::from(trimmed))
}

pub fn resolve_local_web_dir() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("/usr/local/share/anymacfs/webui"),
        PathBuf::from("ui/dist-web"),
    ];
    for dir in candidates {
        if let Some(resolved) = resolve_valid_web_dir(dir) {
            return Some(resolved);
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

fn normalize_rel_path(rel_path: &str) -> String {
    rel_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string()
}

fn is_hex_fingerprint(segment: &str) -> bool {
    (8..=16).contains(&segment.len()) && segment.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` when `rel_path` identifies a content-hashed or immutable build asset
/// that may safely be cached with `public, max-age=31536000, immutable`.
pub fn is_immutable_asset_path(rel_path: &str) -> bool {
    let norm = normalize_rel_path(rel_path);
    if norm.is_empty() || norm == "index.html" || norm == "manifest.webmanifest" {
        return false;
    }
    if norm.starts_with("assets/") {
        return true;
    }
    let mut segments = norm.split('/');
    let Some(file_name) = segments.next_back() else {
        return false;
    };
    for dir in segments {
        if let Some(hex) = dir.strip_prefix("browser.") {
            if is_hex_fingerprint(hex) {
                return true;
            }
        }
    }
    let parts: Vec<&str> = file_name.split('.').collect();
    if parts.len() >= 3 && !parts[0].is_empty() && !parts[parts.len() - 1].is_empty() {
        return parts[1..parts.len() - 1]
            .iter()
            .any(|seg| is_hex_fingerprint(seg));
    }
    false
}

fn cache_control_for_path(rel_path: &str) -> &'static str {
    let norm = normalize_rel_path(rel_path);
    if norm == "index.html" || norm == "manifest.webmanifest" {
        "no-cache"
    } else if is_immutable_asset_path(&norm) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=300"
    }
}

fn is_compressible_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some(
            "wasm"
                | "js"
                | "mjs"
                | "css"
                | "html"
                | "htm"
                | "svg"
                | "json"
                | "webmanifest"
                | "txt"
        )
    )
}

fn content_fingerprint(bytes: &[u8]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for (idx, &b) in bytes.iter().enumerate() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);

        h2 ^= u64::from(b ^ 0x5a).wrapping_add((idx as u64).wrapping_mul(0x9e37_79b9));
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3).rotate_left(7);
    }
    format!("{:x}-{h1:016x}{h2:016x}", bytes.len())
}

fn strip_weak_etag(tag: &str) -> &str {
    let trimmed = tag.trim();
    trimmed
        .strip_prefix("W/")
        .or_else(|| trimmed.strip_prefix("w/"))
        .unwrap_or(trimmed)
        .trim()
}

fn if_none_match_matches(headers: &HeaderMap, current_etag: &str) -> bool {
    let target = strip_weak_etag(current_etag);
    for value in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed == "*" || (!trimmed.is_empty() && strip_weak_etag(trimmed) == target) {
                return true;
            }
        }
    }
    false
}

fn client_accepts_gzip(headers: &HeaderMap) -> bool {
    let mut gzip_q: Option<f32> = None;
    let mut star_q: Option<f32> = None;

    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let Some(coding_raw) = parts.next() else {
                continue;
            };
            let coding = coding_raw.trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let mut q = 1.0_f32;
            for param in parts {
                let Some((k, v)) = param.split_once('=') else {
                    continue;
                };
                if k.trim().eq_ignore_ascii_case("q") {
                    q = match v.trim().parse::<f32>() {
                        Ok(parsed) if parsed.is_finite() && (0.0..=1.0).contains(&parsed) => parsed,
                        _ => 0.0,
                    };
                }
            }
            if coding == "gzip" || coding == "x-gzip" {
                gzip_q = Some(gzip_q.map_or(q, |prev| prev.max(q)));
            } else if coding == "*" {
                star_q = Some(star_q.map_or(q, |prev| prev.max(q)));
            }
        }
    }

    gzip_q.or(star_q).is_some_and(|q| q > 0.0)
}

fn compress_gzip_cached(rel_norm: &str, fp: &str, raw: &[u8]) -> Option<Bytes> {
    let key = (rel_norm.to_string(), fp.to_string());
    if let Ok(mut guard) = global_gzip_cache().lock() {
        if let Some(hit) = guard.get(&key) {
            return hit;
        }
    }

    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    if encoder.write_all(raw).is_err() {
        return None;
    }
    let compressed = encoder.finish().ok()?;
    let cached_val = if compressed.len() < raw.len() {
        Some(Bytes::from(compressed))
    } else {
        None
    };

    if let Ok(mut guard) = global_gzip_cache().lock() {
        guard.insert(key, cached_val.clone());
    }
    cached_val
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
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn build_static_response(raw: Bytes, rel: &Path, req_headers: &HeaderMap) -> Response {
    let rel_norm = normalize_rel_path(&rel.to_string_lossy());
    let mime = mime_type_for_path(rel);
    let cache_ctrl = cache_control_for_path(&rel_norm);
    let fp = content_fingerprint(&raw);

    let gz_body = if raw.len() >= MIN_GZIP_BYTES
        && is_compressible_path(rel)
        && client_accepts_gzip(req_headers)
    {
        compress_gzip_cached(&rel_norm, &fp, &raw)
    } else {
        None
    };

    let etag = if gz_body.is_some() {
        format!("\"{fp}-gz\"")
    } else {
        format!("\"{fp}\"")
    };

    if if_none_match_matches(req_headers, &etag) {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(et) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, et);
        }
        if let Ok(cc) = HeaderValue::from_str(cache_ctrl) {
            resp.headers_mut().insert(header::CACHE_CONTROL, cc);
        }
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        return resp;
    }

    let (body, is_gzip) = match gz_body {
        Some(compressed) => (Body::from(compressed), true),
        None => (Body::from(raw), false),
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    if let Ok(ct) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cc) = HeaderValue::from_str(cache_ctrl) {
        resp.headers_mut().insert(header::CACHE_CONTROL, cc);
    }
    if let Ok(et) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, et);
    }
    if is_gzip {
        resp.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    resp
}

fn serve_file_within_root(root: &Path, rel: &Path, req_headers: &HeaderMap) -> Option<Response> {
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
    Some(build_static_response(Bytes::from(bytes), rel, req_headers))
}

fn serve_embedded_file<F>(lookup: &F, rel: &Path, req_headers: &HeaderMap) -> Option<Response>
where
    F: Fn(&str) -> Option<&'static [u8]>,
{
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let bytes = lookup(&rel_str)?;
    Some(build_static_response(
        Bytes::from_static(bytes),
        rel,
        req_headers,
    ))
}

fn has_traversal(raw: &str) -> bool {
    raw.contains("..") || raw.to_ascii_lowercase().contains("%2e%2e")
}

fn serve_index_with<F>(
    headers: &HeaderMap,
    env_dir: Option<&Path>,
    has_embedded: bool,
    lookup_embedded: F,
    local_dir: Option<&Path>,
) -> Response
where
    F: Fn(&str) -> Option<&'static [u8]>,
{
    if let Some(root) = env_dir {
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), headers) {
            return resp;
        }
    } else if has_embedded {
        if let Some(resp) = serve_embedded_file(&lookup_embedded, Path::new("index.html"), headers)
        {
            return resp;
        }
    } else if let Some(root) = local_dir {
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), headers) {
            return resp;
        }
    }
    Html(FALLBACK_INDEX_HTML).into_response()
}

fn serve_asset_path_with<F>(
    path: &str,
    headers: &HeaderMap,
    env_dir: Option<&Path>,
    has_embedded: bool,
    lookup_embedded: F,
    local_dir: Option<&Path>,
) -> Response
where
    F: Fn(&str) -> Option<&'static [u8]>,
{
    if has_traversal(path) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let Some(rel) = sanitize_rel_path(&format!("assets/{path}")) else {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    };

    if let Some(root) = env_dir {
        if let Some(resp) = serve_file_within_root(root, &rel, headers) {
            return resp;
        }
    } else if has_embedded {
        if let Some(resp) = serve_embedded_file(&lookup_embedded, &rel, headers) {
            return resp;
        }
    } else if let Some(root) = local_dir {
        if let Some(resp) = serve_file_within_root(root, &rel, headers) {
            return resp;
        }
    }

    (StatusCode::NOT_FOUND, "asset not found").into_response()
}

fn serve_fallback_with<F>(
    raw: &str,
    headers: &HeaderMap,
    env_dir: Option<&Path>,
    has_embedded: bool,
    lookup_embedded: F,
    local_dir: Option<&Path>,
) -> Response
where
    F: Fn(&str) -> Option<&'static [u8]>,
{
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

    if has_traversal(raw) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }

    if let Some(root) = env_dir {
        if let Some(rel) = sanitize_rel_path(raw) {
            if let Some(resp) = serve_file_within_root(root, &rel, headers) {
                return resp;
            }
        }
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), headers) {
            return resp;
        }
    } else if has_embedded {
        if let Some(rel) = sanitize_rel_path(raw) {
            if let Some(resp) = serve_embedded_file(&lookup_embedded, &rel, headers) {
                return resp;
            }
        }
        if let Some(resp) = serve_embedded_file(&lookup_embedded, Path::new("index.html"), headers)
        {
            return resp;
        }
    } else if let Some(root) = local_dir {
        if let Some(rel) = sanitize_rel_path(raw) {
            if let Some(resp) = serve_file_within_root(root, &rel, headers) {
                return resp;
            }
        }
        // SPA history fallback to index.html for frontend client routes.
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), headers) {
            return resp;
        }
    }

    Html(FALLBACK_INDEX_HTML).into_response()
}

pub async fn serve_index(headers: HeaderMap) -> Response {
    let env_dir = resolve_env_web_dir();
    let local_dir = if env_dir.is_none() && !crate::embedded::has_embedded_webui() {
        resolve_local_web_dir()
    } else {
        None
    };
    serve_index_with(
        &headers,
        env_dir.as_deref(),
        crate::embedded::has_embedded_webui(),
        crate::embedded::lookup_webui_file,
        local_dir.as_deref(),
    )
}

pub async fn serve_asset_path(AxumPath(path): AxumPath<String>, headers: HeaderMap) -> Response {
    let env_dir = resolve_env_web_dir();
    let local_dir = if env_dir.is_none() && !crate::embedded::has_embedded_webui() {
        resolve_local_web_dir()
    } else {
        None
    };
    serve_asset_path_with(
        &path,
        &headers,
        env_dir.as_deref(),
        crate::embedded::has_embedded_webui(),
        crate::embedded::lookup_webui_file,
        local_dir.as_deref(),
    )
}

pub async fn serve_fallback(uri: Uri, headers: HeaderMap) -> Response {
    let env_dir = resolve_env_web_dir();
    let local_dir = if env_dir.is_none() && !crate::embedded::has_embedded_webui() {
        resolve_local_web_dir()
    } else {
        None
    };
    serve_fallback_with(
        uri.path(),
        &headers,
        env_dir.as_deref(),
        crate::embedded::has_embedded_webui(),
        crate::embedded::lookup_webui_file,
        local_dir.as_deref(),
    )
}

#[cfg(test)]
pub(crate) static WEB_DIR_ENV_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use flate2::read::GzDecoder;
    use std::io::Read;

    fn mock_embedded_lookup(rel: &str) -> Option<&'static [u8]> {
        match rel.trim_start_matches('/') {
            "" | "index.html" => Some(b"<html><body>EMBEDDED_SPA</body></html>"),
            "assets/app-123.js" => Some(b"console.log('embedded');"),
            "assets/style-123.css" => Some(b"body{color:black;}"),
            "assets/font.ttf" => Some(b"ttf"),
            "assets/font.otf" => Some(b"otf"),
            "nsh.abcdef1234.wasm" => Some(b"\0asm"),
            "browser.547665ee8d/bootstrap.js" => Some(b"export const boot = true;"),
            "manifest.webmanifest" => Some(br#"{"name":"AnyMacFS"}"#),
            "favicon.svg" => Some(b"<svg></svg>"),
            _ => None,
        }
    }

    async fn read_body_bytes(resp: Response) -> Vec<u8> {
        to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec()
    }

    async fn read_body_string(resp: Response) -> String {
        String::from_utf8(read_body_bytes(resp).await).unwrap()
    }

    fn test_tmp_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("test-web-assets-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn is_immutable_asset_path_and_cache_control_boundaries() {
        // Always no-cache
        assert!(!is_immutable_asset_path("index.html"));
        assert!(!is_immutable_asset_path("/index.html"));
        assert!(!is_immutable_asset_path("manifest.webmanifest"));
        assert_eq!(cache_control_for_path("index.html"), "no-cache");
        assert_eq!(cache_control_for_path("manifest.webmanifest"), "no-cache");

        // Immutable: assets/*, browser.<hex>/*, and hashed filenames
        for p in [
            "assets/icon.svg",
            "/assets/app-123.js",
            "browser.547665ee8d/bootstrap.js",
            "browser.547665ee8d/sub/runtime.js",
            "nsh.80c8d605c8.wasm",
            "nsh.2d504c1a25.js",
            "nsh-page.13ca3bf84b.css",
            "nsh-emoji.7cbf0b728f.bin",
            "bundle.0123456789abcdef.mjs",
        ] {
            assert!(is_immutable_asset_path(p), "expected immutable for {p}");
            assert_eq!(
                cache_control_for_path(p),
                "public, max-age=31536000, immutable",
                "unexpected cache-control for {p}"
            );
        }

        // Non-hashed root-level files must NOT be locked for 1 year
        for p in [
            "favicon.ico",
            "favicon.svg",
            "robots.txt",
            "foo.1234.js",
            "foo.nothex1234.js",
            "browser.short/bootstrap.js",
        ] {
            assert!(!is_immutable_asset_path(p), "expected mutable for {p}");
            assert_eq!(
                cache_control_for_path(p),
                "public, max-age=300",
                "unexpected cache-control for {p}"
            );
        }
    }

    #[tokio::test]
    async fn etag_and_if_none_match_returns_304_with_empty_body() {
        let empty = HeaderMap::new();
        let first = serve_fallback_with(
            "/index.html",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            None,
        );
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first
            .headers()
            .get(header::ETAG)
            .expect("ETag missing")
            .to_str()
            .unwrap()
            .to_string();
        assert!(etag.starts_with('"') && etag.ends_with('"'));
        assert_eq!(
            first.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );

        // Exact strong match -> 304 + empty body
        let mut req_strong = HeaderMap::new();
        req_strong.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let r_strong = serve_fallback_with(
            "/index.html",
            &req_strong,
            None,
            true,
            mock_embedded_lookup,
            None,
        );
        assert_eq!(r_strong.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(r_strong.headers().get(header::ETAG).unwrap(), etag.as_str());
        assert_eq!(
            r_strong.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(
            r_strong.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );
        assert!(read_body_bytes(r_strong).await.is_empty());

        // Weak ETag prefix + comma-separated list -> 304
        let mut req_list = HeaderMap::new();
        let list_val = format!("\"other-1\", W/{etag}, \"other-2\"");
        req_list.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&list_val).unwrap(),
        );
        let r_list = serve_fallback_with(
            "/index.html",
            &req_list,
            None,
            true,
            mock_embedded_lookup,
            None,
        );
        assert_eq!(r_list.status(), StatusCode::NOT_MODIFIED);
        assert!(read_body_bytes(r_list).await.is_empty());

        // Mismatched ETag -> 200 OK
        let mut req_miss = HeaderMap::new();
        req_miss.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"stale-etag\""),
        );
        let r_miss = serve_fallback_with(
            "/index.html",
            &req_miss,
            None,
            true,
            mock_embedded_lookup,
            None,
        );
        assert_eq!(r_miss.status(), StatusCode::OK);
        assert!(read_body_string(r_miss).await.contains("EMBEDDED_SPA"));
    }

    #[tokio::test]
    async fn gzip_negotiation_roundtrips_and_distinguishes_variant_etag() {
        let dir = test_tmp_dir("gzip-roundtrip");
        let wasm_payload: Vec<u8> = b"\0asm\x01\0\0\0"
            .iter()
            .copied()
            .chain(b"anymacfs-wasm-section-payload-".iter().copied().cycle().take(8192))
            .collect();
        fs::write(dir.join("index.html"), "<html>INDEX</html>").unwrap();
        fs::write(dir.join("nsh.80c8d605c8.wasm"), &wasm_payload).unwrap();

        // 1. Accept-Encoding: gzip -> Content-Encoding: gzip, Vary: Accept-Encoding, smaller body
        let mut gz_headers = HeaderMap::new();
        gz_headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip, deflate"),
        );
        let resp = serve_fallback_with(
            "/nsh.80c8d605c8.wasm",
            &gz_headers,
            Some(&dir),
            false,
            |_| None,
            None,
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/wasm"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        assert_eq!(
            resp.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        let gz_etag = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(gz_etag.ends_with("-gz\""));

        let compressed_bytes = read_body_bytes(resp).await;
        assert!(compressed_bytes.len() < wasm_payload.len());

        // Decompress and verify byte-for-byte equality
        let mut decoder = GzDecoder::new(&compressed_bytes[..]);
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, wasm_payload);

        // 2. Conditional GET with gzip ETag + Accept-Encoding: gzip -> 304 Not Modified
        let mut gz_inm = HeaderMap::new();
        gz_inm.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        gz_inm.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&gz_etag).unwrap(),
        );
        let r304 = serve_fallback_with(
            "/nsh.80c8d605c8.wasm",
            &gz_inm,
            Some(&dir),
            false,
            |_| None,
            None,
        );
        assert_eq!(r304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(r304.headers().get(header::ETAG).unwrap(), gz_etag.as_str());
        assert_eq!(
            r304.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );
        assert!(read_body_bytes(r304).await.is_empty());

        // 3. Same gzip ETag sent WITHOUT Accept-Encoding: gzip must NOT falsely 304
        let mut raw_inm = HeaderMap::new();
        raw_inm.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&gz_etag).unwrap(),
        );
        let r_mismatch = serve_fallback_with(
            "/nsh.80c8d605c8.wasm",
            &raw_inm,
            Some(&dir),
            false,
            |_| None,
            None,
        );
        assert_eq!(r_mismatch.status(), StatusCode::OK);
        assert!(r_mismatch.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(read_body_bytes(r_mismatch).await, wasm_payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gzip_disabled_by_q0_or_missing_header_returns_raw() {
        let dir = test_tmp_dir("gzip-disabled");
        let js_payload = "console.log('anymacfs-webui-bundle');\n".repeat(120);
        fs::write(dir.join("index.html"), "<html>INDEX</html>").unwrap();
        fs::write(dir.join("nsh.2d504c1a25.js"), &js_payload).unwrap();
        fs::write(dir.join("tiny.js"), "const x = 1;").unwrap();

        for ae in [
            None,
            Some("gzip;q=0"),
            Some("gzip; q=0.000, *;q=1"),
            Some("br, deflate"),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(v) = ae {
                headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(v).unwrap());
            }
            let resp = serve_fallback_with(
                "/nsh.2d504c1a25.js",
                &headers,
                Some(&dir),
                false,
                |_| None,
                None,
            );
            assert_eq!(resp.status(), StatusCode::OK, "ae={ae:?}");
            assert!(
                resp.headers().get(header::CONTENT_ENCODING).is_none(),
                "expected uncompressed response for ae={ae:?}"
            );
            assert_eq!(
                resp.headers().get(header::VARY).unwrap(),
                "Accept-Encoding"
            );
            assert_eq!(read_body_string(resp).await, js_payload);
        }

        // Small file (< 512 B) stays uncompressed even when client accepts gzip
        let mut gz = HeaderMap::new();
        gz.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let tiny = serve_fallback_with("/tiny.js", &gz, Some(&dir), false, |_| None, None);
        assert_eq!(tiny.status(), StatusCode::OK);
        assert!(tiny.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(read_body_string(tiny).await, "const x = 1;");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gzip_cache_enforces_entry_and_byte_limits() {
        let mut cache = GzipCache::new(2, 10);
        cache.insert(("a".into(), "1".into()), Some(Bytes::from_static(b"12345")));
        cache.insert(("b".into(), "1".into()), Some(Bytes::from_static(b"67890")));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.total_bytes, 10);

        // Inserting a 3rd entry evicts oldest ("a")
        cache.insert(("c".into(), "1".into()), Some(Bytes::from_static(b"abcd")));
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.total_bytes <= 10);
        assert!(cache.get(&("a".into(), "1".into())).is_none());
        assert!(cache.get(&("b".into(), "1".into())).is_some());
        assert!(cache.get(&("c".into(), "1".into())).is_some());

        // Oversized single entry (> max_bytes) is skipped without corrupting cache
        cache.insert(
            ("huge".into(), "1".into()),
            Some(Bytes::from(vec![0u8; 20])),
        );
        assert!(cache.get(&("huge".into(), "1".into())).is_none());
        assert!(cache.total_bytes <= 10);
    }

    #[tokio::test]
    async fn embedded_webui_serves_index_assets_mime_cache_and_spa_fallback() {
        let empty = HeaderMap::new();
        let local = test_tmp_dir("local-lower-prio");
        fs::create_dir_all(local.join("assets")).unwrap();
        fs::write(local.join("index.html"), "<html>LOCAL_DIR</html>").unwrap();
        fs::write(local.join("assets/local.js"), "console.log('local');").unwrap();

        // 1. Embedded takes precedence over local directory when env_dir is None
        let idx = serve_index_with(&empty, None, true, mock_embedded_lookup, Some(&local));
        assert_eq!(idx.status(), StatusCode::OK);
        assert_eq!(
            idx.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(idx.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert!(read_body_string(idx).await.contains("EMBEDDED_SPA"));

        // 2. Embedded /assets/{path} -> immutable cache + MIME
        let js = serve_asset_path_with(
            "app-123.js",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(js.status(), StatusCode::OK);
        assert_eq!(
            js.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            js.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(read_body_string(js).await, "console.log('embedded');");

        let css = serve_asset_path_with(
            "style-123.css",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(css.status(), StatusCode::OK);
        assert_eq!(
            css.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            css.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        // Missing asset in embedded returns 404 (does NOT leak to local_dir)
        let missing = serve_asset_path_with(
            "local.js",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // 3. Fallback non-hashed root file -> short cache (NOT 1-year immutable)
        let svg = serve_fallback_with(
            "/favicon.svg",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(svg.status(), StatusCode::OK);
        assert_eq!(
            svg.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/svg+xml"
        );
        assert_eq!(
            svg.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=300"
        );

        // Hashed root file and browser.<hex>/* -> immutable cache + MIME
        let wasm = serve_fallback_with(
            "/nsh.abcdef1234.wasm",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(wasm.status(), StatusCode::OK);
        assert_eq!(
            wasm.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/wasm"
        );
        assert_eq!(
            wasm.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let browser_js = serve_fallback_with(
            "/browser.547665ee8d/bootstrap.js",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(browser_js.status(), StatusCode::OK);
        assert_eq!(
            browser_js.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let ttf = serve_asset_path_with(
            "font.ttf",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(ttf.status(), StatusCode::OK);
        assert_eq!(ttf.headers().get(header::CONTENT_TYPE).unwrap(), "font/ttf");
        assert_eq!(
            ttf.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let otf = serve_asset_path_with(
            "font.otf",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(otf.status(), StatusCode::OK);
        assert_eq!(otf.headers().get(header::CONTENT_TYPE).unwrap(), "font/otf");
        assert_eq!(
            otf.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let manifest = serve_fallback_with(
            "/manifest.webmanifest",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(manifest.status(), StatusCode::OK);
        assert_eq!(
            manifest.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/manifest+json; charset=utf-8"
        );
        assert_eq!(
            manifest.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        let direct_idx = serve_fallback_with(
            "/index.html",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(direct_idx.status(), StatusCode::OK);
        assert_eq!(
            direct_idx.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            direct_idx.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        // 4. Fallback exact /assets/* match -> immutable cache
        let fallback_js = serve_fallback_with(
            "/assets/app-123.js",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(fallback_js.status(), StatusCode::OK);
        assert_eq!(
            fallback_js.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        // 5. Fallback unknown client route -> SPA index.html (no-cache)
        let spa = serve_fallback_with(
            "/storage/volumes/123",
            &empty,
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(spa.status(), StatusCode::OK);
        assert_eq!(
            spa.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(spa.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert!(read_body_string(spa).await.contains("EMBEDDED_SPA"));

        let _ = fs::remove_dir_all(&local);
    }

    #[tokio::test]
    async fn env_override_takes_priority_over_embedded_and_local_then_fallback_html() {
        let empty = HeaderMap::new();
        let env_dir = test_tmp_dir("env-prio");
        fs::create_dir_all(env_dir.join("assets")).unwrap();
        fs::write(env_dir.join("index.html"), "<html>ENV_OVERRIDE</html>").unwrap();
        fs::write(env_dir.join("assets/override.js"), "console.log('env');").unwrap();

        let local_dir = test_tmp_dir("local-prio");
        fs::write(local_dir.join("index.html"), "<html>LOCAL_DIR</html>").unwrap();

        // 1. env_dir beats embedded and local_dir
        let idx = serve_index_with(
            &empty,
            Some(&env_dir),
            true,
            mock_embedded_lookup,
            Some(&local_dir),
        );
        assert_eq!(idx.status(), StatusCode::OK);
        assert!(read_body_string(idx).await.contains("ENV_OVERRIDE"));

        let env_js = serve_asset_path_with(
            "override.js",
            &empty,
            Some(&env_dir),
            true,
            mock_embedded_lookup,
            Some(&local_dir),
        );
        assert_eq!(env_js.status(), StatusCode::OK);
        assert_eq!(read_body_string(env_js).await, "console.log('env');");

        // Embedded asset is NOT served when env_dir override is active
        let masked_js = serve_asset_path_with(
            "app-123.js",
            &empty,
            Some(&env_dir),
            true,
            mock_embedded_lookup,
            Some(&local_dir),
        );
        assert_eq!(masked_js.status(), StatusCode::NOT_FOUND);

        // 2. When no env_dir and no embedded, local_dir is served
        let local_idx = serve_index_with(&empty, None, false, |_| None, Some(&local_dir));
        assert_eq!(local_idx.status(), StatusCode::OK);
        assert!(read_body_string(local_idx).await.contains("LOCAL_DIR"));

        // 3. When none exist, FALLBACK_INDEX_HTML is served without dead links
        let fallback_idx = serve_index_with(&empty, None, false, |_| None, None);
        assert_eq!(fallback_idx.status(), StatusCode::OK);
        let fallback_body = read_body_string(fallback_idx).await;
        assert!(fallback_body.contains("anymacfs Web 管理后端"));
        assert!(fallback_body.contains("/api/v1/health"));
        assert!(fallback_body.contains("/api/v1/status"));
        for dead in [
            "/llms.txt",
            "/openapi.json",
            "/api/v1/docs",
            "/api/v1/llm-guide",
        ] {
            assert!(
                !fallback_body.contains(dead),
                "fallback HTML should not contain dead route {dead}"
            );
        }

        // 4. Real ANYMACFS_WEB_DIR env resolution check (locked)
        {
            let _guard = WEB_DIR_ENV_TEST_LOCK.lock().await;
            let empty_dir = test_tmp_dir("env-invalid");
            // Missing index.html -> ignored
            env::set_var("ANYMACFS_WEB_DIR", &empty_dir);
            assert!(resolve_env_web_dir().is_none());

            // Valid index.html -> resolved
            env::set_var("ANYMACFS_WEB_DIR", &env_dir);
            let resolved = resolve_env_web_dir().unwrap();
            assert_eq!(resolved, fs::canonicalize(&env_dir).unwrap());
            env::remove_var("ANYMACFS_WEB_DIR");
            let _ = fs::remove_dir_all(&empty_dir);
        }

        let _ = fs::remove_dir_all(&env_dir);
        let _ = fs::remove_dir_all(&local_dir);
    }

    #[tokio::test]
    async fn traversal_and_api_ws_404_json_handling() {
        let empty = HeaderMap::new();
        for bad in ["../secret", "%2e%2e/secret", "foo/%2E%2E/bar"] {
            let r_asset = serve_asset_path_with(bad, &empty, None, true, mock_embedded_lookup, None);
            assert_eq!(r_asset.status(), StatusCode::FORBIDDEN, "asset path {bad}");

            let r_fb = serve_fallback_with(
                &format!("/{bad}"),
                &empty,
                None,
                true,
                mock_embedded_lookup,
                None,
            );
            assert_eq!(r_fb.status(), StatusCode::FORBIDDEN, "fallback path {bad}");
        }

        for api_path in ["/api/v1/does-not-exist", "/ws/unknown"] {
            let resp = serve_fallback_with(api_path, &empty, None, true, mock_embedded_lookup, None);
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let body = read_body_string(resp).await;
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["ok"], false);
            assert_eq!(v["error"], "not_found");
        }
    }
}
