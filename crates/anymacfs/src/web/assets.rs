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

#[allow(dead_code)]
pub fn resolve_web_dist_dir() -> Option<PathBuf> {
    resolve_env_web_dir().or_else(resolve_local_web_dir)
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
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn build_static_response(body: Body, rel: &Path, is_immutable_asset: bool) -> Response {
    let mime = mime_type_for_path(rel);
    let cache_ctrl = if is_immutable_asset
        && rel != Path::new("index.html")
        && rel != Path::new("manifest.webmanifest")
    {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    if let Ok(ct) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cc) = HeaderValue::from_str(cache_ctrl) {
        resp.headers_mut().insert(header::CACHE_CONTROL, cc);
    }
    resp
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
    Some(build_static_response(
        Body::from(bytes),
        rel,
        is_immutable_asset,
    ))
}

fn serve_embedded_file<F>(lookup: &F, rel: &Path, is_immutable_asset: bool) -> Option<Response>
where
    F: Fn(&str) -> Option<&'static [u8]>,
{
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let bytes = lookup(&rel_str)?;
    Some(build_static_response(
        Body::from(bytes),
        rel,
        is_immutable_asset,
    ))
}

fn has_traversal(raw: &str) -> bool {
    raw.contains("..") || raw.to_ascii_lowercase().contains("%2e%2e")
}

fn serve_index_with<F>(
    env_dir: Option<&Path>,
    has_embedded: bool,
    lookup_embedded: F,
    local_dir: Option<&Path>,
) -> Response
where
    F: Fn(&str) -> Option<&'static [u8]>,
{
    if let Some(root) = env_dir {
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), false) {
            return resp;
        }
    } else if has_embedded {
        if let Some(resp) = serve_embedded_file(&lookup_embedded, Path::new("index.html"), false) {
            return resp;
        }
    } else if let Some(root) = local_dir {
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), false) {
            return resp;
        }
    }
    Html(FALLBACK_INDEX_HTML).into_response()
}

fn serve_asset_path_with<F>(
    path: &str,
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
        if let Some(resp) = serve_file_within_root(root, &rel, true) {
            return resp;
        }
    } else if has_embedded {
        if let Some(resp) = serve_embedded_file(&lookup_embedded, &rel, true) {
            return resp;
        }
    } else if let Some(root) = local_dir {
        if let Some(resp) = serve_file_within_root(root, &rel, true) {
            return resp;
        }
    }

    (StatusCode::NOT_FOUND, "asset not found").into_response()
}

fn serve_fallback_with<F>(
    raw: &str,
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
            if let Some(resp) = serve_file_within_root(root, &rel, true) {
                return resp;
            }
        }
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), false) {
            return resp;
        }
    } else if has_embedded {
        if let Some(rel) = sanitize_rel_path(raw) {
            if let Some(resp) = serve_embedded_file(&lookup_embedded, &rel, true) {
                return resp;
            }
        }
        if let Some(resp) = serve_embedded_file(&lookup_embedded, Path::new("index.html"), false) {
            return resp;
        }
    } else if let Some(root) = local_dir {
        if let Some(rel) = sanitize_rel_path(raw) {
            if let Some(resp) = serve_file_within_root(root, &rel, true) {
                return resp;
            }
        }
        // SPA history fallback to index.html for frontend client routes.
        if let Some(resp) = serve_file_within_root(root, Path::new("index.html"), false) {
            return resp;
        }
    }

    Html(FALLBACK_INDEX_HTML).into_response()
}

pub async fn serve_index() -> Response {
    let env_dir = resolve_env_web_dir();
    let local_dir = if env_dir.is_none() && !crate::embedded::has_embedded_webui() {
        resolve_local_web_dir()
    } else {
        None
    };
    serve_index_with(
        env_dir.as_deref(),
        crate::embedded::has_embedded_webui(),
        crate::embedded::lookup_webui_file,
        local_dir.as_deref(),
    )
}

pub async fn serve_asset_path(AxumPath(path): AxumPath<String>) -> Response {
    let env_dir = resolve_env_web_dir();
    let local_dir = if env_dir.is_none() && !crate::embedded::has_embedded_webui() {
        resolve_local_web_dir()
    } else {
        None
    };
    serve_asset_path_with(
        &path,
        env_dir.as_deref(),
        crate::embedded::has_embedded_webui(),
        crate::embedded::lookup_webui_file,
        local_dir.as_deref(),
    )
}

pub async fn serve_fallback(uri: Uri) -> Response {
    let env_dir = resolve_env_web_dir();
    let local_dir = if env_dir.is_none() && !crate::embedded::has_embedded_webui() {
        resolve_local_web_dir()
    } else {
        None
    };
    serve_fallback_with(
        uri.path(),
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

    fn mock_embedded_lookup(rel: &str) -> Option<&'static [u8]> {
        match rel.trim_start_matches('/') {
            "" | "index.html" => Some(b"<html><body>EMBEDDED_SPA</body></html>"),
            "assets/app-123.js" => Some(b"console.log('embedded');"),
            "assets/style-123.css" => Some(b"body{color:black;}"),
            "assets/font.ttf" => Some(b"ttf"),
            "assets/font.otf" => Some(b"otf"),
            "nsh.abcdef1234.wasm" => Some(b"\0asm"),
            "manifest.webmanifest" => Some(br#"{"name":"AnyMacFS"}"#),
            "favicon.svg" => Some(b"<svg></svg>"),
            _ => None,
        }
    }

    async fn read_body_string(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn test_tmp_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp")
            .join(format!("test-web-assets-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn embedded_webui_serves_index_assets_mime_cache_and_spa_fallback() {
        let local = test_tmp_dir("local-lower-prio");
        fs::create_dir_all(local.join("assets")).unwrap();
        fs::write(local.join("index.html"), "<html>LOCAL_DIR</html>").unwrap();
        fs::write(local.join("assets/local.js"), "console.log('local');").unwrap();

        // 1. Embedded takes precedence over local directory when env_dir is None
        let idx = serve_index_with(None, true, mock_embedded_lookup, Some(&local));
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
            None,
            true,
            mock_embedded_lookup,
            Some(&local),
        );
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // 3. Fallback exact embedded file outside /assets/ -> immutable cache + MIME
        let svg = serve_fallback_with("/favicon.svg", None, true, mock_embedded_lookup, Some(&local));
        assert_eq!(svg.status(), StatusCode::OK);
        assert_eq!(
            svg.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/svg+xml"
        );
        assert_eq!(
            svg.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        let wasm = serve_fallback_with(
            "/nsh.abcdef1234.wasm",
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

        let ttf = serve_asset_path_with(
            "font.ttf",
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
        let env_dir = test_tmp_dir("env-prio");
        fs::create_dir_all(env_dir.join("assets")).unwrap();
        fs::write(env_dir.join("index.html"), "<html>ENV_OVERRIDE</html>").unwrap();
        fs::write(env_dir.join("assets/override.js"), "console.log('env');").unwrap();

        let local_dir = test_tmp_dir("local-prio");
        fs::write(local_dir.join("index.html"), "<html>LOCAL_DIR</html>").unwrap();

        // 1. env_dir beats embedded and local_dir
        let idx = serve_index_with(Some(&env_dir), true, mock_embedded_lookup, Some(&local_dir));
        assert_eq!(idx.status(), StatusCode::OK);
        assert!(read_body_string(idx).await.contains("ENV_OVERRIDE"));

        let env_js = serve_asset_path_with(
            "override.js",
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
            Some(&env_dir),
            true,
            mock_embedded_lookup,
            Some(&local_dir),
        );
        assert_eq!(masked_js.status(), StatusCode::NOT_FOUND);

        // 2. When no env_dir and no embedded, local_dir is served
        let local_idx = serve_index_with(None, false, |_| None, Some(&local_dir));
        assert_eq!(local_idx.status(), StatusCode::OK);
        assert!(read_body_string(local_idx).await.contains("LOCAL_DIR"));

        // 3. When none exist, FALLBACK_INDEX_HTML is served without dead links
        let fallback_idx = serve_index_with(None, false, |_| None, None);
        assert_eq!(fallback_idx.status(), StatusCode::OK);
        let fallback_body = read_body_string(fallback_idx).await;
        assert!(fallback_body.contains("anymacfs Web 管理后端"));
        assert!(fallback_body.contains("/api/v1/health"));
        assert!(fallback_body.contains("/api/v1/status"));
        for dead in ["/llms.txt", "/openapi.json", "/api/v1/docs", "/api/v1/llm-guide"] {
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
        for bad in ["../secret", "%2e%2e/secret", "foo/%2E%2E/bar"] {
            let r_asset = serve_asset_path_with(bad, None, true, mock_embedded_lookup, None);
            assert_eq!(r_asset.status(), StatusCode::FORBIDDEN, "asset path {bad}");

            let r_fb = serve_fallback_with(
                &format!("/{bad}"),
                None,
                true,
                mock_embedded_lookup,
                None,
            );
            assert_eq!(r_fb.status(), StatusCode::FORBIDDEN, "fallback path {bad}");
        }

        for api_path in ["/api/v1/does-not-exist", "/ws/unknown"] {
            let resp = serve_fallback_with(api_path, None, true, mock_embedded_lookup, None);
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let body = read_body_string(resp).await;
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["ok"], false);
            assert_eq!(v["error"], "not_found");
        }
    }
}
