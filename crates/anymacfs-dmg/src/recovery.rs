use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use rand::Rng;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT_ENCODING, CONNECTION, CONTENT_RANGE, CONTENT_TYPE, COOKIE,
    HOST, RANGE, SET_COOKIE, USER_AGENT,
};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tracing::{debug, info, warn};

use crate::chunklist::verify_dmg_with_chunklist;
use crate::udif::{
    extract_dmg_to_sparse_raw, patch_recovery_dmg, verify_cached_patched_dmg, PatchMeta,
    RawExtractionMeta,
};
use crate::{DmgError, MacOsVersion, RecoveryArtifacts, Result};

pub const RAW_CACHE_VERSION: u32 = 1;
pub const RAW_OK_FILENAME: &str = "BaseSystem.raw.ok";

static RAW_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_raw_ok_patch_version() -> u32 {
    crate::udif::PATCH_VERSION
}

/// Atomic readiness sidecar (`BaseSystem.raw.ok`) proving `BaseSystem.raw` was extracted from a
/// verified & patched Recovery DMG, enabling offline short-circuit reuse even after the redundant
/// compressed `BaseSystem.dmg` and `.chunklist` are pruned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawReadySidecar {
    pub macos_version: MacOsVersion,
    pub raw_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunklist_sha256: Option<String>,
    #[serde(default = "default_raw_ok_patch_version")]
    pub patch_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCacheMeta {
    pub raw_cache_version: u32,
    pub patch_version: u32,
    pub source_sha256: String,
    pub dmg_size: u64,
    pub dmg_mtime_secs: Option<u64>,
    pub dmg_mtime_nanos: Option<u32>,
    pub raw_size: u64,
    pub extraction: RawExtractionMeta,
}

pub const RECOVERY_USER_AGENT: &str = "InternetRecovery/1.0";
pub const OSRECOVERY_HOST: &str = "osrecovery.apple.com";
pub const OSRECOVERY_ROOT_URL: &str = "https://osrecovery.apple.com/";
pub const OSRECOVERY_IMAGE_URL: &str = "https://osrecovery.apple.com/InstallationPayload/RecoveryImage";
pub const MLB_ZERO: &str = "00000000000000000";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryImageInfo {
    pub board_id: String,
    pub product: Option<String>,
    pub dmg_url: String,
    pub dmg_token: String,
    pub dmg_hash: Option<String>,
    pub chunklist_url: String,
    pub chunklist_token: String,
    pub chunklist_hash: Option<String>,
}

fn random_upper_hex(len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut rng = rand::thread_rng();
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        let idx = rng.gen_range(0..16);
        out.push(HEX[idx] as char);
    }
    out
}

pub fn extract_session_cookie(headers: &HeaderMap) -> Result<String> {
    for val in headers.get_all(SET_COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some(token) = trimmed.strip_prefix("session=") {
                let cleaned = token.trim().trim_matches('"');
                if !cleaned.is_empty() {
                    return Ok(cleaned.to_string());
                }
            }
        }
    }
    Err(DmgError::RecoveryProtocol(
        "Apple osrecovery response missing session cookie".into(),
    ))
}

fn parse_key_token(tok: &str) -> Option<&str> {
    tok.strip_suffix(':')
        .filter(|k| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// Parses Apple RecoveryImage response supporting both newline-delimited (`OSX-KVM`)
/// and space-delimited (`dockur-macos`) `KEY: VALUE` records.
pub fn parse_recovery_response(body: &str, board_id: &str) -> Result<RecoveryImageInfo> {
    let mut kv: HashMap<String, String> = HashMap::new();
    let mut tokens = body.split_whitespace().peekable();

    while let Some(tok) = tokens.next() {
        if let Some(key) = parse_key_token(tok) {
            if let Some(&next) = tokens.peek() {
                if parse_key_token(next).is_none() {
                    let val = tokens.next().unwrap();
                    kv.insert(key.to_string(), val.to_string());
                }
            }
        } else if let Some((key, val)) = tok.split_once(':') {
            if !key.is_empty()
                && !val.is_empty()
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !key.eq_ignore_ascii_case("http")
                && !key.eq_ignore_ascii_case("https")
            {
                kv.insert(key.to_string(), val.to_string());
            }
        }
    }

    let get_req = |k: &str| -> Result<String> {
        kv.get(k)
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| {
                DmgError::RecoveryProtocol(format!(
                    "missing required field '{k}' in Apple Recovery response for board {board_id}"
                ))
            })
    };

    let dmg_url = get_req("AU")?;
    let dmg_token = get_req("AT")?;
    let chunklist_url = get_req("CU")?;
    let chunklist_token = get_req("CT")?;

    Ok(RecoveryImageInfo {
        board_id: board_id.to_string(),
        product: kv.get("AP").cloned(),
        dmg_url,
        dmg_token,
        dmg_hash: kv.get("AH").cloned(),
        chunklist_url,
        chunklist_token,
        chunklist_hash: kv.get("CH").cloned(),
    })
}

pub fn build_recovery_client() -> Result<Client> {
    let client = Client::builder()
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(45))
        .build()?;
    Ok(client)
}

pub async fn acquire_session(client: &Client) -> Result<String> {
    let resp = client
        .get(OSRECOVERY_ROOT_URL)
        .header(HOST, OSRECOVERY_HOST)
        .header(CONNECTION, "close")
        .header(USER_AGENT, RECOVERY_USER_AGENT)
        .send()
        .await?
        .error_for_status()?;

    extract_session_cookie(resp.headers())
}

pub async fn query_recovery_image(
    client: &Client,
    session: &str,
    board_id: &str,
) -> Result<RecoveryImageInfo> {
    let cid = random_upper_hex(16);
    let k = random_upper_hex(64);
    let fg = random_upper_hex(64);

    let payload = format!(
        "cid={cid}\nsn={MLB_ZERO}\nbid={board_id}\nk={k}\nfg={fg}\nos=latest"
    );

    let resp = client
        .post(OSRECOVERY_IMAGE_URL)
        .header(HOST, OSRECOVERY_HOST)
        .header(CONNECTION, "close")
        .header(USER_AGENT, RECOVERY_USER_AGENT)
        .header(COOKIE, format!("session={session}"))
        .header(CONTENT_TYPE, "text/plain")
        .body(payload)
        .send()
        .await?
        .error_for_status()?;

    let body = resp.text().await?;
    parse_recovery_response(&body, board_id)
}

pub async fn query_version_with_fallback(
    client: &Client,
    version: MacOsVersion,
) -> Result<RecoveryImageInfo> {
    let mut last_err = None;
    for &board_id in version.board_ids() {
        let session = match acquire_session(client).await {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        match query_recovery_image(client, &session, board_id).await {
            Ok(info) => {
                info!(
                    version = %version,
                    board_id,
                    product = info.product.as_deref().unwrap_or("unknown"),
                    "resolved Apple Recovery image metadata"
                );
                return Ok(info);
            }
            Err(e) => {
                warn!(version = %version, board_id, error = %e, "board query failed, trying fallback if available");
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        DmgError::RecoveryProtocol(format!("no board IDs configured for {version}"))
    }))
}

const MAX_DOWNLOAD_RETRIES: usize = 20;
const MAX_TOKEN_REFRESHES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub start: Option<u64>,
    pub end: Option<u64>,
    pub total: Option<u64>,
}

/// Parses an HTTP `Content-Range` header (e.g. `bytes 1024-2047/4096`, `bytes */4096`, `bytes 0-99/*`).
pub fn parse_content_range(value: &str) -> Result<ContentRange> {
    let trimmed = value.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))
        .ok_or_else(|| {
            DmgError::RecoveryProtocol(format!("unsupported Content-Range unit: '{value}'"))
        })?
        .trim();

    let (range_part, total_part) = rest.split_once('/').ok_or_else(|| {
        DmgError::RecoveryProtocol(format!("invalid Content-Range syntax: '{value}'"))
    })?;

    let total = if total_part.trim() == "*" {
        None
    } else {
        let t = total_part.trim().parse::<u64>().map_err(|_| {
            DmgError::RecoveryProtocol(format!("invalid Content-Range total: '{value}'"))
        })?;
        Some(t)
    };

    let (start, end) = if range_part.trim() == "*" {
        (None, None)
    } else {
        let (s_str, e_str) = range_part.split_once('-').ok_or_else(|| {
            DmgError::RecoveryProtocol(format!("invalid Content-Range span: '{value}'"))
        })?;
        let s = s_str.trim().parse::<u64>().map_err(|_| {
            DmgError::RecoveryProtocol(format!("invalid Content-Range start: '{value}'"))
        })?;
        let e = e_str.trim().parse::<u64>().map_err(|_| {
            DmgError::RecoveryProtocol(format!("invalid Content-Range end: '{value}'"))
        })?;
        if e < s {
            return Err(DmgError::RecoveryProtocol(format!(
                "invalid Content-Range end < start: '{value}'"
            )));
        }
        (Some(s), Some(e))
    };

    Ok(ContentRange { start, end, total })
}

pub fn parse_content_range_total(headers: &HeaderMap) -> Result<Option<ContentRange>> {
    let Some(val) = headers.get(CONTENT_RANGE) else {
        return Ok(None);
    };
    let s = val.to_str().map_err(|_| {
        DmgError::RecoveryProtocol("non-ASCII Content-Range header".into())
    })?;
    parse_content_range(s).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownloadOutcome {
    Complete(u64),
    TokenExpired,
    NeedsRefresh,
}

async fn download_asset_resumable(
    client: &Client,
    url_str: &str,
    asset_token: &str,
    dest_path: &Path,
    resume_existing: bool,
    allow_refresh: bool,
) -> Result<DownloadOutcome> {
    let url = Url::parse(url_str)
        .map_err(|e| DmgError::RecoveryProtocol(format!("invalid CDN URL '{url_str}': {e}")))?;
    let host = url
        .host_str()
        .ok_or_else(|| DmgError::RecoveryProtocol(format!("CDN URL missing host: {url_str}")))?
        .to_string();

    let mut written: u64 = if resume_existing {
        tokio::fs::metadata(dest_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0)
    } else {
        0
    };
    let mut total_expected: Option<u64> = None;
    let mut last_logged_bucket: u64 = written / (64 * 1024 * 1024);
    let mut last_err: Option<String> = None;
    let mut stalled_attempts: usize = 0;

    for attempt in 0..=MAX_DOWNLOAD_RETRIES {
        if attempt > 0 {
            let backoff_ms = (500u64 << (attempt - 1).min(4)).min(8_000);
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }

        let attempt_start_written = written;

        let mut req = client
            .get(url.clone())
            .header(CONNECTION, "close")
            .header(ACCEPT_ENCODING, "identity")
            .header(USER_AGENT, RECOVERY_USER_AGENT)
            .header(COOKIE, format!("AssetToken={asset_token}"));

        if let Ok(hv) = HeaderValue::from_str(&host) {
            req = req.header(HOST, hv);
        }
        if written > 0 {
            req = req.header(RANGE, format!("bytes={written}-"));
        }

        let mut resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("request error at {written} bytes: {e}");
                warn!(attempt, written, error = %e, "CDN request failed; retrying");
                last_err = Some(msg);
                stalled_attempts += 1;
                if stalled_attempts >= 3 {
                    if allow_refresh && written > 0 {
                        return Ok(DownloadOutcome::NeedsRefresh);
                    }
                    if written > 0 {
                        warn!(attempt, written, "Range retries stalled; resetting to byte 0 for full download");
                        written = 0;
                        total_expected = None;
                        last_logged_bucket = 0;
                        stalled_attempts = 0;
                    }
                }
                continue;
            }
        };

        let status = resp.status();

        if status == StatusCode::FORBIDDEN || status == StatusCode::GONE {
            warn!(%status, written, "Apple CDN AssetToken rejected/expired");
            return Ok(DownloadOutcome::TokenExpired);
        }

        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            let cr = parse_content_range_total(resp.headers())?.and_then(|c| c.total);
            if written > 0 && (total_expected == Some(written) || cr == Some(written)) {
                return Ok(DownloadOutcome::Complete(written));
            }
            warn!(attempt, written, "received 416 Range Not Satisfiable; restarting from byte 0");
            written = 0;
            total_expected = None;
            last_logged_bucket = 0;
            stalled_attempts = 0;
            last_err = Some("HTTP 416 Range Not Satisfiable".into());
            continue;
        }

        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let msg = format!("HTTP {status} from CDN");
            warn!(attempt, %status, written, "transient CDN HTTP error; retrying");
            last_err = Some(msg);
            stalled_attempts += 1;
            if stalled_attempts >= 3 && allow_refresh {
                return Ok(DownloadOutcome::NeedsRefresh);
            }
            continue;
        }

        let file = if status == StatusCode::PARTIAL_CONTENT && written > 0 {
            let cr = parse_content_range_total(resp.headers())?;
            if let Some(cr) = cr {
                if cr.start != Some(written) {
                    warn!(
                        attempt,
                        expected_start = written,
                        actual_start = ?cr.start,
                        "CDN 206 Content-Range start mismatch; restarting from byte 0"
                    );
                    written = 0;
                    total_expected = None;
                    last_logged_bucket = 0;
                    stalled_attempts = 0;
                    last_err = Some("Content-Range start mismatch".into());
                    continue;
                }
                if let Some(total) = cr.total {
                    total_expected = Some(total);
                }
            }

            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(dest_path)
                .await?;
            f.set_len(written).await?;
            f.seek(SeekFrom::Start(written)).await?;
            f
        } else if status == StatusCode::OK {
            if written > 0 {
                warn!(
                    attempt,
                    written,
                    "CDN returned 200 OK instead of 206 Partial Content; restarting from byte 0"
                );
            }
            written = 0;
            last_logged_bucket = 0;
            total_expected = resp.content_length();
            tokio::fs::File::create(dest_path).await?
        } else {
            return Err(DmgError::RecoveryProtocol(format!(
                "unexpected HTTP status {status} downloading {}",
                dest_path.display()
            )));
        };

        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        let mut retry_needed = false;

        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    writer.write_all(&chunk).await?;
                    written += chunk.len() as u64;

                    if let Some(total) = total_expected {
                        if written > total {
                            return Err(DmgError::RecoveryProtocol(format!(
                                "downloaded {written} bytes exceeded expected {total} bytes for {}",
                                dest_path.display()
                            )));
                        }
                    }

                    let bucket = written / (64 * 1024 * 1024);
                    if bucket > last_logged_bucket {
                        last_logged_bucket = bucket;
                        debug!(
                            bytes_mb = written / (1024 * 1024),
                            total_mb = total_expected.map(|t| t / (1024 * 1024)),
                            path = %dest_path.display(),
                            "downloading recovery asset"
                        );
                    }
                }
                Ok(None) => {
                    writer.flush().await?;
                    writer.get_ref().sync_all().await?;
                    if let Some(total) = total_expected {
                        if written < total {
                            let msg = format!(
                                "CDN stream ended early at {written}/{total} bytes ({:.1}/{:.1} MiB)",
                                written as f64 / (1024.0 * 1024.0),
                                total as f64 / (1024.0 * 1024.0)
                            );
                            warn!(attempt, written, total, "{msg}; resuming via Range");
                            last_err = Some(msg);
                            retry_needed = true;
                        }
                    }
                    break;
                }
                Err(e) => {
                    writer.flush().await?;
                    writer.get_ref().sync_all().await?;
                    let msg = format!(
                        "CDN stream interrupted at {written} bytes ({:.1} MiB): {e}",
                        written as f64 / (1024.0 * 1024.0)
                    );
                    warn!(attempt, written, error = %e, "{msg}; resuming via Range");
                    last_err = Some(msg);
                    retry_needed = true;
                    break;
                }
            }
        }

        if !retry_needed {
            return Ok(DownloadOutcome::Complete(written));
        }

        if written > attempt_start_written {
            stalled_attempts = 0;
        } else {
            stalled_attempts += 1;
            if stalled_attempts >= 3 {
                if allow_refresh {
                    warn!(attempt, written, "Range download stalled for 3 attempts; refreshing CDN session/edge");
                    return Ok(DownloadOutcome::NeedsRefresh);
                }
                if written > 0 {
                    warn!(attempt, written, "Range download stalled for 3 attempts; restarting full download from byte 0");
                    written = 0;
                    total_expected = None;
                    last_logged_bucket = 0;
                    stalled_attempts = 0;
                }
            }
        }
    }

    Err(DmgError::RecoveryProtocol(format!(
        "failed downloading {} after {} retries ({})",
        dest_path.display(),
        MAX_DOWNLOAD_RETRIES,
        last_err.unwrap_or_else(|| "unknown stream failure".into())
    )))
}

pub async fn download_asset(
    client: &Client,
    url_str: &str,
    asset_token: &str,
    dest_path: &Path,
) -> Result<u64> {
    match download_asset_resumable(client, url_str, asset_token, dest_path, false, false).await? {
        DownloadOutcome::Complete(bytes) => Ok(bytes),
        DownloadOutcome::TokenExpired | DownloadOutcome::NeedsRefresh => {
            Err(DmgError::RecoveryProtocol(format!(
                "Apple CDN AssetToken expired while downloading {}",
                dest_path.display()
            )))
        }
    }
}

struct TempWorkDir(PathBuf);

impl TempWorkDir {
    async fn create(cache_dir: &Path) -> Result<Self> {
        let tmp_root = cache_dir.join(".tmp");
        tokio::fs::create_dir_all(&tmp_root).await?;
        crate::try_set_nocow(&tmp_root);
        let nonce: u64 = rand::random();
        let dir = tmp_root.join(format!("recovery-{}-{nonce:016x}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await?;
        crate::try_set_nocow(&dir);
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("TempFileGuard path taken")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn file_mtime_parts(meta: &std::fs::Metadata) -> (Option<u64>, Option<u32>) {
    match meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
        Some(dur) => (Some(dur.as_secs()), Some(dur.subsec_nanos())),
        None => (None, None),
    }
}

fn env_flag_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn keep_dmg_enabled() -> bool {
    std::env::var("ANYMACFS_KEEP_DMG")
        .ok()
        .is_some_and(|v| env_flag_truthy(&v))
}

fn force_dmg_recovery_format() -> bool {
    std::env::var("ANYMACFS_RECOVERY_FORMAT")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("dmg"))
}

fn compute_file_sha256_hex(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(hex::encode(Sha256::digest(&bytes)))
}

fn write_raw_ok_sidecar_atomic(
    tmp_root: &Path,
    version_dir: &Path,
    sidecar: &RawReadySidecar,
) -> std::io::Result<()> {
    std::fs::create_dir_all(tmp_root)?;
    crate::try_set_nocow(tmp_root);
    std::fs::create_dir_all(version_dir)?;
    crate::try_set_nocow(version_dir);

    let pid = std::process::id();
    let seq = RAW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = tmp_root.join(format!("{RAW_OK_FILENAME}.tmp.{pid}-{seq}"));
    let mut guard = TempFileGuard::new(tmp_path.clone());

    let mut bytes = serde_json::to_vec_pretty(sidecar)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');

    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }

    std::fs::rename(&tmp_path, version_dir.join(RAW_OK_FILENAME))?;
    guard.disarm();
    Ok(())
}

/// Validates `<version_dir>/BaseSystem.raw` against `<version_dir>/BaseSystem.raw.ok`.
/// Returns `Some((raw_path, sidecar))` iff `BaseSystem.raw` exists with exact `raw_len` matching
/// the sidecar, `macos_version` matches `version`, and `patch_version` matches current code.
pub fn validate_raw_ready_sidecar(
    version_dir: &Path,
    version: MacOsVersion,
) -> Option<(PathBuf, RawReadySidecar)> {
    let raw_path = version_dir.join("BaseSystem.raw");
    let ok_path = version_dir.join(RAW_OK_FILENAME);

    let raw_meta = std::fs::metadata(&raw_path).ok()?;
    if !raw_meta.is_file() || raw_meta.len() == 0 {
        return None;
    }

    let ok_bytes = std::fs::read(&ok_path).ok()?;
    let sidecar: RawReadySidecar = serde_json::from_slice(&ok_bytes).ok()?;

    if sidecar.macos_version != version
        || sidecar.raw_len == 0
        || sidecar.raw_len != raw_meta.len()
        || sidecar.patch_version != crate::udif::PATCH_VERSION
    {
        return None;
    }

    Some((raw_path, sidecar))
}

fn prune_redundant_recovery_dmg_inner(
    cache_dir: &Path,
    version: MacOsVersion,
    keep_dmg: bool,
) -> u64 {
    if keep_dmg || force_dmg_recovery_format() {
        debug!(
            version = %version,
            keep_dmg,
            "skipping redundant Recovery DMG prune (ANYMACFS_KEEP_DMG or DMG format requested)"
        );
        return 0;
    }

    let version_dir = cache_dir.join(version.as_str());
    if validate_raw_ready_sidecar(&version_dir, version).is_none() {
        debug!(
            version = %version,
            dir = %version_dir.display(),
            "skipping redundant Recovery DMG prune (BaseSystem.raw + valid BaseSystem.raw.ok not ready)"
        );
        return 0;
    }

    let mut freed: u64 = 0;
    for filename in ["BaseSystem.dmg", "BaseSystem.chunklist"] {
        let p = version_dir.join(filename);
        if let Ok(meta) = std::fs::metadata(&p) {
            if meta.is_file() {
                let len = meta.len();
                match std::fs::remove_file(&p) {
                    Ok(()) => {
                        freed = freed.saturating_add(len);
                    }
                    Err(e) => {
                        warn!(path = %p.display(), error = %e, "failed pruning redundant recovery artifact");
                    }
                }
            }
        }
    }

    if freed > 0 {
        info!(
            version = %version,
            freed_mib = freed / (1024 * 1024),
            freed_bytes = freed,
            "pruned redundant BaseSystem.dmg and BaseSystem.chunklist after verified BaseSystem.raw"
        );
    }
    freed
}

/// Removes redundant `BaseSystem.dmg` and `BaseSystem.chunklist` (~750-850 MiB) once
/// `BaseSystem.raw` and a valid `BaseSystem.raw.ok` sidecar exist.
///
/// Returns total bytes freed, or `0` if `ANYMACFS_KEEP_DMG=1`, `ANYMACFS_RECOVERY_FORMAT=dmg`,
/// or `BaseSystem.raw` + valid `BaseSystem.raw.ok` are missing.
pub fn prune_redundant_recovery_dmg(cache_dir: &Path, version: MacOsVersion) -> u64 {
    prune_redundant_recovery_dmg_inner(cache_dir, version, keep_dmg_enabled())
}

/// Lazily ensures `<cache_dir>/<version>/BaseSystem.raw` exists and matches the cached
/// patched `BaseSystem.dmg` + `PatchMeta`.
///
/// Extracts into `<cache_dir>/.tmp/BaseSystem.raw.<pid>...` and atomically renames into
/// `<cache_dir>/<version>/BaseSystem.raw` with a companion `.raw-meta.json`.
/// On unsupported compression or extraction/I/O error, logs a warning and returns `None`
/// so callers safely fall back to mounting `BaseSystem.dmg`.
pub async fn ensure_recovery_raw(
    cache_dir: &Path,
    version: MacOsVersion,
    dmg_path: &Path,
    patch_meta: &PatchMeta,
) -> Option<PathBuf> {
    let version_dir = cache_dir.join(version.as_str());
    let raw_path = version_dir.join("BaseSystem.raw");
    let raw_meta_path = version_dir.join(".raw-meta.json");

    let dmg_fs_meta = match tokio::fs::metadata(dmg_path).await {
        Ok(m) => m,
        Err(e) => {
            warn!(
                version = %version,
                path = %dmg_path.display(),
                error = %e,
                "failed stating BaseSystem.dmg for raw cache; falling back to compressed DMG"
            );
            return None;
        }
    };
    let dmg_size = dmg_fs_meta.len();
    let (dmg_mtime_secs, dmg_mtime_nanos) = file_mtime_parts(&dmg_fs_meta);

    // Fast path: reuse existing sparse BaseSystem.raw if `.raw-meta.json` matches DMG & patch meta.
    if raw_path.is_file() && raw_meta_path.is_file() {
        if let (Ok(raw_fs_meta), Ok(meta_bytes)) = (
            tokio::fs::metadata(&raw_path).await,
            tokio::fs::read(&raw_meta_path).await,
        ) {
            if let Ok(cached) = serde_json::from_slice::<RawCacheMeta>(&meta_bytes) {
                let raw_len = raw_fs_meta.len();
                if cached.raw_cache_version == RAW_CACHE_VERSION
                    && cached.patch_version == patch_meta.patch_version
                    && cached.source_sha256 == patch_meta.source_sha256
                    && cached.dmg_size == dmg_size
                    && cached.dmg_size == patch_meta.dmg_size
                    && cached.dmg_mtime_secs == dmg_mtime_secs
                    && cached.dmg_mtime_nanos == dmg_mtime_nanos
                    && cached.raw_size == raw_len
                    && cached.raw_size == cached.extraction.apparent_bytes
                    && raw_len > 0
                {
                    if validate_raw_ready_sidecar(&version_dir, version).is_none() {
                        let tmp_root = cache_dir.join(".tmp");
                        let chunklist_sha256 =
                            compute_file_sha256_hex(&version_dir.join("BaseSystem.chunklist"));
                        let sidecar = RawReadySidecar {
                            macos_version: version,
                            raw_len,
                            chunklist_sha256,
                            patch_version: patch_meta.patch_version,
                            board_id: Some(patch_meta.board_id.clone()),
                            source_sha256: Some(patch_meta.source_sha256.clone()),
                        };
                        if let Err(e) =
                            write_raw_ok_sidecar_atomic(&tmp_root, &version_dir, &sidecar)
                        {
                            warn!(
                                version = %version,
                                error = %e,
                                "failed writing BaseSystem.raw.ok sidecar on cache reuse"
                            );
                        }
                    }
                    info!(
                        version = %version,
                        path = %raw_path.display(),
                        apparent_mb = raw_len / (1024 * 1024),
                        "reusing cached sparse BaseSystem.raw"
                    );
                    return Some(raw_path);
                }
            }
        }
        debug!(
            version = %version,
            path = %raw_path.display(),
            "cached BaseSystem.raw stale or invalid; re-extracting"
        );
    }

    let tmp_root = cache_dir.join(".tmp");
    if let Err(e) = tokio::fs::create_dir_all(&tmp_root).await {
        warn!(
            version = %version,
            dir = %tmp_root.display(),
            error = %e,
            "failed creating temp dir for BaseSystem.raw; falling back to compressed DMG"
        );
        return None;
    }
    crate::try_set_nocow(&tmp_root);

    let pid = std::process::id();
    let seq = RAW_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let suffix = if seq == 0 {
        format!("{pid}")
    } else {
        format!("{pid}-{seq}")
    };
    let mut tmp_raw = TempFileGuard::new(tmp_root.join(format!("BaseSystem.raw.{suffix}")));
    let mut tmp_meta = TempFileGuard::new(tmp_root.join(format!("BaseSystem.raw-meta.{suffix}.json")));

    let dmg_clone = dmg_path.to_path_buf();
    let tmp_raw_clone = tmp_raw.path().to_path_buf();

    let extraction = match tokio::task::spawn_blocking(move || {
        extract_dmg_to_sparse_raw(&dmg_clone, &tmp_raw_clone)
    })
    .await
    {
        Ok(Ok(meta)) => meta,
        Ok(Err(e)) => {
            warn!(
                version = %version,
                path = %dmg_path.display(),
                error = %e,
                "failed extracting BaseSystem.raw; falling back to compressed BaseSystem.dmg"
            );
            return None;
        }
        Err(e) => {
            warn!(
                version = %version,
                error = %e,
                "BaseSystem.raw extraction task panicked; falling back to compressed BaseSystem.dmg"
            );
            return None;
        }
    };

    let cache_meta = RawCacheMeta {
        raw_cache_version: RAW_CACHE_VERSION,
        patch_version: patch_meta.patch_version,
        source_sha256: patch_meta.source_sha256.clone(),
        dmg_size,
        dmg_mtime_secs,
        dmg_mtime_nanos,
        raw_size: extraction.apparent_bytes,
        extraction,
    };

    let meta_json = match serde_json::to_vec_pretty(&cache_meta) {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(version = %version, error = %e, "failed serializing .raw-meta.json; falling back to DMG");
            return None;
        }
    };

    if let Err(e) = tokio::fs::write(tmp_meta.path(), &meta_json).await {
        warn!(version = %version, error = %e, "failed writing temp .raw-meta.json; falling back to DMG");
        return None;
    }
    if let Err(e) = tokio::fs::create_dir_all(&version_dir).await {
        warn!(version = %version, error = %e, "failed ensuring version dir for BaseSystem.raw; falling back to DMG");
        return None;
    }
    crate::try_set_nocow(&version_dir);
    if let Err(e) = tokio::fs::rename(tmp_raw.path(), &raw_path).await {
        warn!(version = %version, error = %e, "failed atomically renaming BaseSystem.raw; falling back to DMG");
        return None;
    }
    tmp_raw.disarm();

    if let Err(e) = tokio::fs::rename(tmp_meta.path(), &raw_meta_path).await {
        warn!(version = %version, error = %e, "failed atomically renaming .raw-meta.json; falling back to DMG");
        return None;
    }
    tmp_meta.disarm();

    let chunklist_sha256 = compute_file_sha256_hex(&version_dir.join("BaseSystem.chunklist"));
    let sidecar = RawReadySidecar {
        macos_version: version,
        raw_len: cache_meta.raw_size,
        chunklist_sha256,
        patch_version: patch_meta.patch_version,
        board_id: Some(patch_meta.board_id.clone()),
        source_sha256: Some(patch_meta.source_sha256.clone()),
    };
    if let Err(e) = write_raw_ok_sidecar_atomic(&tmp_root, &version_dir, &sidecar) {
        warn!(
            version = %version,
            error = %e,
            "failed writing atomic BaseSystem.raw.ok sidecar"
        );
    }

    info!(
        version = %version,
        path = %raw_path.display(),
        apparent_mb = cache_meta.raw_size / (1024 * 1024),
        elapsed_ms = cache_meta.extraction.elapsed_ms,
        "cached sparse Recovery BaseSystem.raw"
    );

    Some(raw_path)
}

pub async fn ensure_recovery_dmg(
    cache_dir: &Path,
    version: MacOsVersion,
) -> Result<RecoveryArtifacts> {
    let version_dir = cache_dir.join(version.as_str());
    let dmg_path = version_dir.join("BaseSystem.dmg");
    let chunklist_path = version_dir.join("BaseSystem.chunklist");
    let meta_path = version_dir.join(".patch-meta.json");

    // Offline slimmed-cache fast path: when BaseSystem.raw matches a valid BaseSystem.raw.ok
    // sidecar, return immediately without requiring BaseSystem.dmg or contacting Apple.
    if !(force_dmg_recovery_format() && dmg_path.is_file()) {
        if let Some((raw_path, sidecar)) = validate_raw_ready_sidecar(&version_dir, version) {
            let meta = tokio::fs::read(&meta_path)
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<PatchMeta>(&b).ok())
                .unwrap_or_else(|| PatchMeta {
                    patch_version: sidecar.patch_version,
                    board_id: sidecar
                        .board_id
                        .clone()
                        .unwrap_or_else(|| version.board_ids()[0].to_string()),
                    source_sha256: sidecar.source_sha256.clone().unwrap_or_default(),
                    dmg_size: 0,
                    patched_chunks: Vec::new(),
                });
            info!(
                version = %version,
                path = %raw_path.display(),
                apparent_mb = sidecar.raw_len / (1024 * 1024),
                dmg_present = dmg_path.is_file(),
                "reusing verified BaseSystem.raw via BaseSystem.raw.ok sidecar"
            );
            return Ok(RecoveryArtifacts {
                version,
                dmg_path,
                raw_path: Some(raw_path),
                chunklist_path,
                meta_path,
                meta,
            });
        }
    }

    // Fast path: reuse verified, patched cached DMG if `.patch-meta.json` matches.
    if dmg_path.is_file() && meta_path.is_file() {
        match tokio::fs::read(&meta_path).await {
            Ok(meta_bytes) => match serde_json::from_slice::<PatchMeta>(&meta_bytes) {
                Ok(meta) => {
                    let dmg_check = dmg_path.clone();
                    let meta_check = meta.clone();
                    match tokio::task::spawn_blocking(move || {
                        verify_cached_patched_dmg(&dmg_check, &meta_check)
                    })
                    .await
                    {
                        Ok(Ok(())) => {
                            info!(
                                version = %version,
                                path = %dmg_path.display(),
                                "reusing cached patched Recovery DMG"
                            );
                            let raw_path =
                                ensure_recovery_raw(cache_dir, version, &dmg_path, &meta).await;
                            return Ok(RecoveryArtifacts {
                                version,
                                dmg_path,
                                raw_path,
                                chunklist_path,
                                meta_path,
                                meta,
                            });
                        }
                        Ok(Err(e)) => {
                            warn!(error = %e, "cached Recovery DMG failed verification; re-downloading");
                        }
                        Err(e) => {
                            warn!(error = %e, "cached Recovery DMG verification task failed; re-downloading");
                        }
                    }
                }
                Err(e) => {
                    warn!(error = %e, "invalid .patch-meta.json; re-downloading");
                }
            },
            Err(e) => {
                warn!(error = %e, "failed reading .patch-meta.json; re-downloading");
            }
        }
    }

    let work = TempWorkDir::create(cache_dir).await?;
    let tmp_cnk = work.path().join("recovery.chunklist");
    let tmp_dmg = work.path().join("recovery.dmg");
    let tmp_meta = work.path().join("patch-meta.json");

    let mut client = build_recovery_client()?;
    let mut info = query_version_with_fallback(&client, version).await?;

    info!(version = %version, "downloading Apple Recovery .chunklist");
    for refresh in 0..=MAX_TOKEN_REFRESHES {
        match download_asset_resumable(
            &client,
            &info.chunklist_url,
            &info.chunklist_token,
            &tmp_cnk,
            refresh > 0,
            refresh < MAX_TOKEN_REFRESHES,
        )
        .await?
        {
            DownloadOutcome::Complete(_) => break,
            DownloadOutcome::TokenExpired | DownloadOutcome::NeedsRefresh
                if refresh < MAX_TOKEN_REFRESHES =>
            {
                info!(version = %version, refresh = refresh + 1, "refreshing Apple Recovery token/client for .chunklist");
                client = build_recovery_client()?;
                info = query_version_with_fallback(&client, version).await?;
            }
            DownloadOutcome::TokenExpired | DownloadOutcome::NeedsRefresh => {
                return Err(DmgError::RecoveryProtocol(
                    "Apple CDN AssetToken/session failed repeatedly for .chunklist".into(),
                ));
            }
        }
    }

    info!(version = %version, "downloading Apple Recovery BaseSystem.dmg");
    for refresh in 0..=MAX_TOKEN_REFRESHES {
        match download_asset_resumable(
            &client,
            &info.dmg_url,
            &info.dmg_token,
            &tmp_dmg,
            refresh > 0,
            refresh < MAX_TOKEN_REFRESHES,
        )
        .await?
        {
            DownloadOutcome::Complete(_) => break,
            DownloadOutcome::TokenExpired | DownloadOutcome::NeedsRefresh
                if refresh < MAX_TOKEN_REFRESHES =>
            {
                info!(version = %version, refresh = refresh + 1, "refreshing Apple Recovery token/client for BaseSystem.dmg");
                client = build_recovery_client()?;
                info = query_version_with_fallback(&client, version).await?;
            }
            DownloadOutcome::TokenExpired | DownloadOutcome::NeedsRefresh => {
                return Err(DmgError::RecoveryProtocol(
                    "Apple CDN AssetToken/session failed repeatedly for BaseSystem.dmg".into(),
                ));
            }
        }
    }

    info!(version = %version, "verifying BaseSystem.dmg against signed CNKL chunklist");
    let cnk_clone = tmp_cnk.clone();
    let dmg_clone = tmp_dmg.clone();
    let verified = tokio::task::spawn_blocking(move || verify_dmg_with_chunklist(&dmg_clone, &cnk_clone))
        .await
        .map_err(|e| DmgError::ChunkList(format!("chunklist verify task panicked: {e}")))??;

    if let Some(ref ah) = info.dmg_hash {
        if !ah.eq_ignore_ascii_case(&verified.dmg_sha256_hex) {
            warn!(
                ah,
                actual = %verified.dmg_sha256_hex,
                "Recovery AH hash differed from full DMG SHA-256 (CNKL RSA verification succeeded)"
            );
        }
    }

    info!(version = %version, "patching BaseSystem.dmg in-place for headless virtio-9p boot");
    let dmg_clone = tmp_dmg.clone();
    let board_id = info.board_id.clone();
    let source_sha = verified.dmg_sha256_hex.clone();
    let meta = tokio::task::spawn_blocking(move || {
        patch_recovery_dmg(&dmg_clone, &board_id, &source_sha)
    })
    .await
    .map_err(|e| DmgError::Udif(format!("UDIF patch task panicked: {e}")))??;

    let meta_json = serde_json::to_vec_pretty(&meta)?;
    tokio::fs::write(&tmp_meta, &meta_json).await?;

    tokio::fs::create_dir_all(&version_dir).await?;
    crate::try_set_nocow(&version_dir);
    tokio::fs::rename(&tmp_cnk, &chunklist_path).await?;
    tokio::fs::rename(&tmp_dmg, &dmg_path).await?;
    tokio::fs::rename(&tmp_meta, &meta_path).await?;

    info!(
        version = %version,
        path = %dmg_path.display(),
        "Recovery DMG verified, patched, and cached"
    );

    let raw_path = ensure_recovery_raw(cache_dir, version, &dmg_path, &meta).await;

    Ok(RecoveryArtifacts {
        version,
        dmg_path,
        raw_path,
        chunklist_path,
        meta_path,
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_newline_delimited_osx_kvm_format() {
        let body = "\
AP: 694-12345\n\
AU: https://oscdn.apple.com/content/downloads/12/34/BaseSystem.dmg\n\
AH: 0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF\n\
AT: ~expires=1700000000~hmac=deadbeef~dmg\n\
CU: https://oscdn.apple.com/content/downloads/12/34/BaseSystem.chunklist\n\
CH: FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210\n\
CT: ~expires=1700000000~hmac=cafebabe~chunklist\n";

        let info = parse_recovery_response(body, "Mac-937A206F2EE63C01").unwrap();
        assert_eq!(info.product.as_deref(), Some("694-12345"));
        assert_eq!(
            info.dmg_url,
            "https://oscdn.apple.com/content/downloads/12/34/BaseSystem.dmg"
        );
        assert_eq!(info.dmg_token, "~expires=1700000000~hmac=deadbeef~dmg");
        assert_eq!(
            info.chunklist_url,
            "https://oscdn.apple.com/content/downloads/12/34/BaseSystem.chunklist"
        );
        assert_eq!(
            info.chunklist_token,
            "~expires=1700000000~hmac=cafebabe~chunklist"
        );
        assert!(info.dmg_hash.is_some());
    }

    #[test]
    fn parse_space_delimited_dockur_format() {
        let body = "AP: 694-99999 AU: https://oscdn.apple.com/a/BaseSystem.dmg AH: AAAA AT: ~expires=1~dmg CU: https://oscdn.apple.com/a/BaseSystem.chunklist CT: ~expires=1~chunklist";

        let info = parse_recovery_response(body, "Mac-827FAC58A8FDFA22").unwrap();
        assert_eq!(info.dmg_url, "https://oscdn.apple.com/a/BaseSystem.dmg");
        assert_eq!(info.dmg_token, "~expires=1~dmg");
        assert_eq!(
            info.chunklist_url,
            "https://oscdn.apple.com/a/BaseSystem.chunklist"
        );
        assert_eq!(info.chunklist_token, "~expires=1~chunklist");
    }

    #[test]
    fn parse_missing_field_fails_cleanly() {
        let body = "AP: 694-12345\nAU: https://oscdn.apple.com/a/BaseSystem.dmg\n";
        let err = parse_recovery_response(body, "Mac-827FAC58A8FDFA22").unwrap_err();
        assert!(err.to_string().contains("missing required field"));
    }

    #[test]
    fn extract_session_from_set_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            SET_COOKIE,
            HeaderValue::from_static("session=\"abc123XYZ==\"; Path=/; Secure; HttpOnly"),
        );
        let tok = extract_session_cookie(&headers).unwrap();
        assert_eq!(tok, "abc123XYZ==");
    }

    #[test]
    fn parse_content_range_formats() {
        assert_eq!(
            parse_content_range("bytes 0-999/888123456").unwrap(),
            ContentRange {
                start: Some(0),
                end: Some(999),
                total: Some(888_123_456),
            }
        );
        assert_eq!(
            parse_content_range("bytes 1048576-888123455/888123456").unwrap(),
            ContentRange {
                start: Some(1_048_576),
                end: Some(888_123_455),
                total: Some(888_123_456),
            }
        );
        assert_eq!(
            parse_content_range("bytes */888123456").unwrap(),
            ContentRange {
                start: None,
                end: None,
                total: Some(888_123_456),
            }
        );
        assert_eq!(
            parse_content_range("bytes 0-99/*").unwrap(),
            ContentRange {
                start: Some(0),
                end: Some(99),
                total: None,
            }
        );
        assert!(parse_content_range("items 0-5/10").is_err());
        assert!(parse_content_range("bytes 20-10/100").is_err());
    }

    #[tokio::test]
    async fn download_asset_resumes_across_dropped_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload: Vec<u8> = (0..512u32).map(|i| (i % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let payload_srv = payload.clone();
        let srv = tokio::spawn(async move {
            // Attempt 1: advertise 512 bytes, send only 180 bytes, then drop TCP stream
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await.unwrap();
                let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 512\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n";
                sock.write_all(hdr.as_bytes()).await.unwrap();
                sock.write_all(&payload_srv[..180]).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            // Attempt 2: verify Range: bytes=180-, send 206 with remaining 332 bytes
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                assert!(
                    req_str.contains("range: bytes=180-"),
                    "expected Range: bytes=180-, got:\n{req_str}"
                );
                let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 180-511/512\r\nContent-Length: 332\r\nConnection: close\r\n\r\n";
                sock.write_all(hdr.as_bytes()).await.unwrap();
                sock.write_all(&payload_srv[180..]).await.unwrap();
                sock.shutdown().await.unwrap();
            }
        });

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-resume")
            .join(format!("{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dest = dir.join("asset.dmg");

        let client = build_recovery_client().unwrap();
        let url = format!("http://{addr}/BaseSystem.dmg");
        let total = download_asset(&client, &url, "tok123", &dest)
            .await
            .expect("resumable download succeeds");
        assert_eq!(total, 512);

        let got = tokio::fs::read(&dest).await.unwrap();
        assert_eq!(got, payload);

        srv.await.unwrap();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn download_asset_recovers_from_stalled_range_via_full_restart() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload: Vec<u8> = (0..512u32).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let payload_srv = payload.clone();
        let srv = tokio::spawn(async move {
            // Attempt 1: 200 OK with partial 128 bytes then EOF
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await.unwrap();
                let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 512\r\nConnection: close\r\n\r\n";
                sock.write_all(hdr.as_bytes()).await.unwrap();
                sock.write_all(&payload_srv[..128]).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            // Attempts 2..=4: Range stalls with 0 body bytes (broken chunked / immediate EOF)
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                assert!(req_str.contains("range: bytes=128-"));
                let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 128-511/512\r\nContent-Length: 384\r\nConnection: close\r\n\r\n";
                sock.write_all(hdr.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            // Attempt 5: after 3 stalled Range retries, client resets to byte 0 (no Range header)
            {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                assert!(
                    !req_str.contains("range:"),
                    "expected full restart without Range header, got:\n{req_str}"
                );
                let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 512\r\nConnection: close\r\n\r\n";
                sock.write_all(hdr.as_bytes()).await.unwrap();
                sock.write_all(&payload_srv).await.unwrap();
                sock.shutdown().await.unwrap();
            }
        });

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-resume-stall")
            .join(format!("{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dest = dir.join("asset.dmg");

        let client = build_recovery_client().unwrap();
        let url = format!("http://{addr}/BaseSystem.dmg");
        let total = download_asset(&client, &url, "tok123", &dest)
            .await
            .expect("full restart fallback succeeds");
        assert_eq!(total, 512);

        let got = tokio::fs::read(&dest).await.unwrap();
        assert_eq!(got, payload);

        srv.await.unwrap();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    fn build_minimal_udif_for_recovery_tests(
        run_type: u32,
        include_patch_targets: bool,
    ) -> Vec<u8> {
        use base64::Engine;
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        let mut payload = vec![0u8; 4096];
        if include_patch_targets {
            let prefix = b"#!/bin/sh\n";
            payload[..prefix.len()].copy_from_slice(prefix);
            let s_off = prefix.len();
            payload[s_off..s_off + crate::udif::SCRIPT_ORIGINAL.len()]
                .copy_from_slice(crate::udif::SCRIPT_ORIGINAL);
            let r_off = 2048;
            payload[r_off..r_off + crate::udif::RECOVERY_ORIGINAL.len()]
                .copy_from_slice(crate::udif::RECOVERY_ORIGINAL);
        } else {
            for (i, b) in payload.iter_mut().enumerate() {
                *b = ((i * 7 + 3) % 251) as u8;
            }
        }

        let stored = if run_type == crate::udif::UDZO {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&payload).unwrap();
            enc.finish().unwrap()
        } else if run_type == crate::udif::UDRW {
            payload
        } else {
            vec![0x42, 0x5a, 0x68, 0x39]
        };

        let stored_len = stored.len() as u64;
        let mut image = stored;

        // 3 runs: data (8 sectors), IGNORE hole (64 sectors), LAST
        let mut mish = vec![0u8; crate::udif::MISH_HEADER_SIZE + 3 * crate::udif::MISH_RUN_SIZE];
        mish[0..4].copy_from_slice(crate::udif::MISH_MAGIC);

        let r0 = crate::udif::MISH_HEADER_SIZE;
        mish[r0..r0 + 4].copy_from_slice(&run_type.to_be_bytes());
        mish[r0 + 8..r0 + 16].copy_from_slice(&0u64.to_be_bytes());
        mish[r0 + 16..r0 + 24].copy_from_slice(&8u64.to_be_bytes());
        mish[r0 + 24..r0 + 32].copy_from_slice(&0u64.to_be_bytes());
        mish[r0 + 32..r0 + 40].copy_from_slice(&stored_len.to_be_bytes());

        let r1 = r0 + crate::udif::MISH_RUN_SIZE;
        mish[r1..r1 + 4].copy_from_slice(&crate::udif::UDIF_IGNORE.to_be_bytes());
        mish[r1 + 8..r1 + 16].copy_from_slice(&8u64.to_be_bytes());
        mish[r1 + 16..r1 + 24].copy_from_slice(&64u64.to_be_bytes());

        let r2 = r1 + crate::udif::MISH_RUN_SIZE;
        mish[r2..r2 + 4].copy_from_slice(&crate::udif::UDIF_LAST.to_be_bytes());

        let mish_b64 = base64::engine::general_purpose::STANDARD.encode(&mish);
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>resource-fork</key><dict><key>blkx</key><array>
<dict><key>Data</key><data>{mish_b64}</data></dict>
</array></dict></dict></plist>"#
        );

        let xml_offset = image.len() as u64;
        let xml_bytes = xml.as_bytes();
        image.extend_from_slice(xml_bytes);

        let mut koly = [0u8; 512];
        koly[0..4].copy_from_slice(crate::udif::KOLY_MAGIC);
        koly[216..224].copy_from_slice(&xml_offset.to_be_bytes());
        koly[224..232].copy_from_slice(&(xml_bytes.len() as u64).to_be_bytes());
        koly[492..500].copy_from_slice(&72u64.to_be_bytes());
        image.extend_from_slice(&koly);
        image
    }

    #[tokio::test]
    async fn ensure_recovery_raw_atomic_reuse_and_invalidation() {
        let cache_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-raw-cache-reuse")
            .join(format!("{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&cache_dir).await;
        let version_dir = cache_dir.join("sequoia");
        tokio::fs::create_dir_all(&version_dir).await.unwrap();

        let dmg_path = version_dir.join("BaseSystem.dmg");
        let dmg_bytes = build_minimal_udif_for_recovery_tests(crate::udif::UDZO, true);
        tokio::fs::write(&dmg_path, &dmg_bytes).await.unwrap();

        let mut meta = patch_recovery_dmg(&dmg_path, "Mac-937A206F2EE63C01", "sha-v1").unwrap();
        let meta_path = version_dir.join(".patch-meta.json");
        tokio::fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap())
            .await
            .unwrap();

        // 1. Lazy build via cached ensure_recovery_dmg fast path (zero network)
        let artifacts1 = ensure_recovery_dmg(&cache_dir, MacOsVersion::Sequoia)
            .await
            .expect("cached DMG fast path succeeds");
        let raw_path = artifacts1.raw_path.expect("BaseSystem.raw should be built");
        assert_eq!(raw_path, version_dir.join("BaseSystem.raw"));
        assert!(raw_path.is_file());
        assert!(version_dir.join(".raw-meta.json").is_file());
        assert_eq!(tokio::fs::metadata(&raw_path).await.unwrap().len(), 72 * 512);

        // No leftover temp files in .tmp
        let mut tmp_entries = tokio::fs::read_dir(cache_dir.join(".tmp")).await.unwrap();
        assert!(
            tmp_entries.next_entry().await.unwrap().is_none(),
            ".tmp should be empty after atomic rename"
        );

        #[cfg(unix)]
        let ino1 = {
            use std::os::unix::fs::MetadataExt;
            tokio::fs::metadata(&raw_path).await.unwrap().ino()
        };

        // 2. Second call must reuse cached BaseSystem.raw without re-extracting
        let artifacts2 = ensure_recovery_dmg(&cache_dir, MacOsVersion::Sequoia)
            .await
            .expect("second cached DMG call succeeds");
        assert_eq!(artifacts2.raw_path.as_deref(), Some(raw_path.as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino2 = tokio::fs::metadata(&raw_path).await.unwrap().ino();
            assert_eq!(ino1, ino2, "cached BaseSystem.raw should be reused in-place");
        }

        // 3. Mutating patch_meta.source_sha256 invalidates raw cache and triggers atomic rebuild
        meta.source_sha256 = "sha-v2".into();
        let rebuilt = ensure_recovery_raw(&cache_dir, MacOsVersion::Sequoia, &dmg_path, &meta)
            .await
            .expect("raw cache rebuild succeeds");
        assert_eq!(rebuilt, raw_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino3 = tokio::fs::metadata(&raw_path).await.unwrap().ino();
            assert_ne!(ino1, ino3, "rebuilt BaseSystem.raw should be atomically replaced");
        }

        // 4. Truncated BaseSystem.raw is detected and rebuilt cleanly
        let f = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&raw_path)
            .await
            .unwrap();
        f.set_len(128).await.unwrap();
        drop(f);
        let repaired = ensure_recovery_raw(&cache_dir, MacOsVersion::Sequoia, &dmg_path, &meta)
            .await
            .expect("truncated raw should be repaired");
        assert_eq!(tokio::fs::metadata(&repaired).await.unwrap().len(), 72 * 512);

        let _ = tokio::fs::remove_dir_all(&cache_dir).await;
    }

    #[tokio::test]
    async fn ensure_recovery_raw_unsupported_chunk_falls_back_to_none() {
        let cache_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-raw-fallback")
            .join(format!("{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&cache_dir).await;
        let version_dir = cache_dir.join("sequoia");
        tokio::fs::create_dir_all(&version_dir).await.unwrap();

        let dmg_path = version_dir.join("BaseSystem.dmg");
        let dmg_bytes = build_minimal_udif_for_recovery_tests(crate::udif::UDIF_BZ2, false);
        tokio::fs::write(&dmg_path, &dmg_bytes).await.unwrap();

        let meta = PatchMeta {
            patch_version: crate::udif::PATCH_VERSION,
            board_id: "Mac-937A206F2EE63C01".into(),
            source_sha256: "bz2-sha".into(),
            dmg_size: dmg_bytes.len() as u64,
            patched_chunks: Vec::new(),
        };

        let res = ensure_recovery_raw(&cache_dir, MacOsVersion::Sequoia, &dmg_path, &meta).await;
        assert!(res.is_none(), "unsupported BZ2 chunk must cleanly fall back to None");
        assert!(!version_dir.join("BaseSystem.raw").exists());
        assert!(!version_dir.join(".raw-meta.json").exists());

        let mut tmp_entries = tokio::fs::read_dir(cache_dir.join(".tmp")).await.unwrap();
        assert!(
            tmp_entries.next_entry().await.unwrap().is_none(),
            "no leftover temp files on fallback"
        );

        let _ = tokio::fs::remove_dir_all(&cache_dir).await;
    }

    #[tokio::test]
    async fn recovery_cache_slimming_prunes_dmg_and_short_circuits_offline() {
        let cache_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-raw-cache-slim")
            .join(format!("{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&cache_dir).await;
        let version_dir = cache_dir.join("sequoia");
        tokio::fs::create_dir_all(&version_dir).await.unwrap();

        let dmg_path = version_dir.join("BaseSystem.dmg");
        let chunklist_path = version_dir.join("BaseSystem.chunklist");
        let dmg_bytes = build_minimal_udif_for_recovery_tests(crate::udif::UDZO, true);
        let chunklist_bytes = b"CNKL-synthetic-chunklist-payload".to_vec();
        tokio::fs::write(&dmg_path, &dmg_bytes).await.unwrap();
        tokio::fs::write(&chunklist_path, &chunklist_bytes)
            .await
            .unwrap();

        let meta = patch_recovery_dmg(&dmg_path, "Mac-937A206F2EE63C01", "sha-slim").unwrap();
        let meta_path = version_dir.join(".patch-meta.json");
        tokio::fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap())
            .await
            .unwrap();

        // Pruning BEFORE BaseSystem.raw + BaseSystem.raw.ok exist must be a no-op.
        assert_eq!(
            prune_redundant_recovery_dmg_inner(&cache_dir, MacOsVersion::Sequoia, false),
            0
        );
        assert!(dmg_path.is_file());
        assert!(chunklist_path.is_file());

        // First call extracts BaseSystem.raw and writes BaseSystem.raw.ok sidecar.
        let artifacts1 = ensure_recovery_dmg(&cache_dir, MacOsVersion::Sequoia)
            .await
            .expect("initial cached DMG extraction succeeds");
        let raw_path = artifacts1.raw_path.expect("BaseSystem.raw must exist");
        let ok_path = version_dir.join(RAW_OK_FILENAME);
        assert!(ok_path.is_file());

        let sidecar: RawReadySidecar =
            serde_json::from_slice(&tokio::fs::read(&ok_path).await.unwrap()).unwrap();
        assert_eq!(sidecar.macos_version, MacOsVersion::Sequoia);
        assert_eq!(sidecar.raw_len, 72 * 512);
        assert_eq!(
            sidecar.chunklist_sha256.as_deref(),
            Some(hex::encode(Sha256::digest(&chunklist_bytes)).as_str())
        );

        // When keep_dmg=true (ANYMACFS_KEEP_DMG=1), pruning must be a no-op.
        assert_eq!(
            prune_redundant_recovery_dmg_inner(&cache_dir, MacOsVersion::Sequoia, true),
            0
        );
        assert!(dmg_path.is_file());
        assert!(chunklist_path.is_file());
        assert!(env_flag_truthy("1"));
        assert!(env_flag_truthy("true"));
        assert!(!env_flag_truthy("0"));

        // Pruning with keep_dmg=false removes BaseSystem.dmg + BaseSystem.chunklist and returns bytes freed.
        let expected_freed =
            tokio::fs::metadata(&dmg_path).await.unwrap().len() + chunklist_bytes.len() as u64;
        let freed = prune_redundant_recovery_dmg_inner(&cache_dir, MacOsVersion::Sequoia, false);
        assert_eq!(freed, expected_freed);
        assert!(!dmg_path.exists());
        assert!(!chunklist_path.exists());
        assert!(raw_path.is_file());
        assert!(ok_path.is_file());

        // Idempotent second prune returns 0.
        assert_eq!(
            prune_redundant_recovery_dmg_inner(&cache_dir, MacOsVersion::Sequoia, false),
            0
        );

        // ensure_recovery_dmg must now short-circuit completely offline WITHOUT BaseSystem.dmg!
        let artifacts2 = ensure_recovery_dmg(&cache_dir, MacOsVersion::Sequoia)
            .await
            .expect("offline short-circuit after DMG prune must succeed");
        assert_eq!(artifacts2.raw_path.as_deref(), Some(raw_path.as_path()));
        assert!(!artifacts2.dmg_path.exists());

        // Even if .patch-meta.json is removed too, minimal BaseSystem.raw + BaseSystem.raw.ok suffices.
        tokio::fs::remove_file(&meta_path).await.unwrap();
        let artifacts3 = ensure_recovery_dmg(&cache_dir, MacOsVersion::Sequoia)
            .await
            .expect("offline short-circuit without .patch-meta.json must succeed");
        assert_eq!(artifacts3.raw_path.as_deref(), Some(raw_path.as_path()));

        // Corrupted/mismatched raw_len invalidates sidecar cleanly.
        let f = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&raw_path)
            .await
            .unwrap();
        f.set_len(128).await.unwrap();
        drop(f);
        assert!(validate_raw_ready_sidecar(&version_dir, MacOsVersion::Sequoia).is_none());

        let _ = tokio::fs::remove_dir_all(&cache_dir).await;
    }

    #[test]
    fn parse_empty_value_before_next_key_does_not_swallow_next_key() {
        // Optional AP: and AH: have empty values immediately followed by the next KEY: token.
        let body = "\
AP:\n\
AU: https://oscdn.apple.com/a/BaseSystem.dmg\n\
AH:\n\
AT: ~expires=1~dmg\n\
CU: https://oscdn.apple.com/a/BaseSystem.chunklist\n\
CH:\n\
CT: ~expires=1~chunklist\n";

        let info = parse_recovery_response(body, "Mac-937A206F2EE63C01").unwrap();
        assert_eq!(info.product, None);
        assert_eq!(info.dmg_hash, None);
        assert_eq!(info.chunklist_hash, None);
        assert_eq!(info.dmg_url, "https://oscdn.apple.com/a/BaseSystem.dmg");
        assert_eq!(info.dmg_token, "~expires=1~dmg");
        assert_eq!(
            info.chunklist_url,
            "https://oscdn.apple.com/a/BaseSystem.chunklist"
        );
        assert_eq!(info.chunklist_token, "~expires=1~chunklist");

        // Required field AU: with empty value followed by AT: must fail as missing AU,
        // NOT consume "AT:" as AU's value!
        let missing_au = "AU:\nAT: ~expires=1~dmg\nCU: https://oscdn.apple.com/c\nCT: ~c\n";
        let err = parse_recovery_response(missing_au, "Mac-937A206F2EE63C01").unwrap_err();
        assert!(
            err.to_string().contains("missing required field 'AU'"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn download_resumable_403_and_410_return_token_expired() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (code, reason) in [(403u16, "Forbidden"), (410u16, "Gone")] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await.unwrap();
                let resp = format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            });

            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.tmp/test-dl-expired")
                .join(format!("{}-{code}", std::process::id()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let dest = dir.join("asset.dmg");

            let client = build_recovery_client().unwrap();
            let url = format!("http://{addr}/BaseSystem.dmg");
            let outcome = download_asset_resumable(&client, &url, "tok", &dest, false, true)
                .await
                .unwrap();
            assert_eq!(outcome, DownloadOutcome::TokenExpired);

            srv.await.unwrap();
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    #[tokio::test]
    async fn download_resumable_416_exact_complete_and_mismatched_restart() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-dl-416")
            .join(format!("{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let client = build_recovery_client().unwrap();

        // Case 1: 416 with Content-Range: bytes */128 matching existing 128-byte file -> Complete(128)
        {
            let dest = dir.join("exact.dmg");
            let existing = vec![0x42u8; 128];
            tokio::fs::write(&dest, &existing).await.unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                assert!(req_str.contains("range: bytes=128-"));
                let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */128\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            });

            let url = format!("http://{addr}/exact.dmg");
            let outcome = download_asset_resumable(&client, &url, "tok", &dest, true, false)
                .await
                .unwrap();
            assert_eq!(outcome, DownloadOutcome::Complete(128));
            assert_eq!(tokio::fs::read(&dest).await.unwrap(), existing);
            srv.await.unwrap();
        }

        // Case 2: 416 with mismatched total (bytes */200 while disk has 250) -> restarts from 0
        {
            let dest = dir.join("mismatch.dmg");
            tokio::fs::write(&dest, vec![0xFFu8; 250]).await.unwrap();
            let fresh_payload: Vec<u8> = (0..200u8).collect();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let payload_srv = fresh_payload.clone();
            let srv = tokio::spawn(async move {
                // Attempt 1: Range: bytes=250- -> 416 bytes */200
                {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut req_buf = [0u8; 2048];
                    let n = sock.read(&mut req_buf).await.unwrap();
                    let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                    assert!(req_str.contains("range: bytes=250-"));
                    let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */200\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    sock.shutdown().await.unwrap();
                }
                // Attempt 2: no Range header -> 200 OK full payload
                {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut req_buf = [0u8; 2048];
                    let n = sock.read(&mut req_buf).await.unwrap();
                    let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                    assert!(!req_str.contains("range:"));
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 200\r\nConnection: close\r\n\r\n";
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.write_all(&payload_srv).await.unwrap();
                    sock.shutdown().await.unwrap();
                }
            });

            let url = format!("http://{addr}/mismatch.dmg");
            let outcome = download_asset_resumable(&client, &url, "tok", &dest, true, false)
                .await
                .unwrap();
            assert_eq!(outcome, DownloadOutcome::Complete(200));
            assert_eq!(tokio::fs::read(&dest).await.unwrap(), fresh_payload);
            srv.await.unwrap();
        }

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn download_resumable_429_and_503_transient_retries_succeed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let payload: Vec<u8> = (0..128u8).map(|i| i.wrapping_mul(5)).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_srv = payload.clone();

        let srv = tokio::spawn(async move {
            for resp in [
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await.unwrap();
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await.unwrap();
            let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\n";
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&payload_srv).await.unwrap();
            sock.shutdown().await.unwrap();
        });

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-dl-transient")
            .join(format!("{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dest = dir.join("asset.dmg");

        let client = build_recovery_client().unwrap();
        let url = format!("http://{addr}/asset.dmg");
        let outcome = download_asset_resumable(&client, &url, "tok", &dest, false, false)
            .await
            .unwrap();
        assert_eq!(outcome, DownloadOutcome::Complete(128));
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), payload);

        srv.await.unwrap();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn download_resumable_206_unknown_total_star_does_not_confuse_chunk_end_with_total() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-dl-206-star")
            .join(format!("{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let client = build_recovery_client().unwrap();

        // Scenario A: resume_existing=true with 100 bytes on disk (total_expected == None).
        // Server returns 206 with `Content-Range: bytes 100-199/*` and streams 150 bytes
        // (past end+1=200). Because cr.total is None, total_expected must NOT be set to 200.
        {
            let payload: Vec<u8> = (0..250u32).map(|i| (i % 251) as u8).collect();
            let dest = dir.join("star_stream.dmg");
            tokio::fs::write(&dest, &payload[..100]).await.unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let payload_srv = payload.clone();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 2048];
                let n = sock.read(&mut req_buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                assert!(req_str.contains("range: bytes=100-"));
                let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 100-199/*\r\nConnection: close\r\n\r\n";
                sock.write_all(hdr.as_bytes()).await.unwrap();
                sock.write_all(&payload_srv[100..]).await.unwrap();
                sock.shutdown().await.unwrap();
            });

            let url = format!("http://{addr}/star_stream.dmg");
            let outcome = download_asset_resumable(&client, &url, "tok", &dest, true, false)
                .await
                .expect("206 with unknown total must not error when streaming past chunk end");
            assert_eq!(outcome, DownloadOutcome::Complete(250));
            assert_eq!(tokio::fs::read(&dest).await.unwrap(), payload);
            srv.await.unwrap();
        }

        // Scenario B: 200 OK advertises 300 bytes and drops at 100 -> 206 returns
        // `Content-Range: bytes 100-199/*` with 100 bytes -> must NOT finish early at 200;
        // must request bytes=200- to complete all 300 bytes.
        {
            let payload: Vec<u8> = (0..300u32).map(|i| ((i * 3 + 1) % 251) as u8).collect();
            let dest = dir.join("star_continue.dmg");

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let payload_srv = payload.clone();
            let srv = tokio::spawn(async move {
                // Attempt 1: 200 OK Content-Length: 300, drop after 100 bytes
                {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut req_buf = [0u8; 2048];
                    let _ = sock.read(&mut req_buf).await.unwrap();
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 300\r\nConnection: close\r\n\r\n";
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.write_all(&payload_srv[..100]).await.unwrap();
                    sock.shutdown().await.unwrap();
                }
                // Attempt 2: 206 with unknown total bytes 100-199/*
                {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut req_buf = [0u8; 2048];
                    let n = sock.read(&mut req_buf).await.unwrap();
                    let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                    assert!(req_str.contains("range: bytes=100-"));
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 100-199/*\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.write_all(&payload_srv[100..200]).await.unwrap();
                    sock.shutdown().await.unwrap();
                }
                // Attempt 3: 206 with remaining 100 bytes
                {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut req_buf = [0u8; 2048];
                    let n = sock.read(&mut req_buf).await.unwrap();
                    let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
                    assert!(req_str.contains("range: bytes=200-"));
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 200-299/300\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.write_all(&payload_srv[200..]).await.unwrap();
                    sock.shutdown().await.unwrap();
                }
            });

            let url = format!("http://{addr}/star_continue.dmg");
            let outcome = download_asset_resumable(&client, &url, "tok", &dest, false, false)
                .await
                .unwrap();
            assert_eq!(outcome, DownloadOutcome::Complete(300));
            assert_eq!(tokio::fs::read(&dest).await.unwrap(), payload);
            srv.await.unwrap();
        }

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn download_resumable_200_ok_resets_when_server_ignores_range() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-dl-200-reset")
            .join(format!("{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dest = dir.join("reset.dmg");
        // Seed stale partial data on disk
        tokio::fs::write(&dest, vec![0xAAu8; 100]).await.unwrap();

        let fresh_payload: Vec<u8> = (0..256u32).map(|i| (i % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_srv = fresh_payload.clone();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 2048];
            let n = sock.read(&mut req_buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
            assert!(req_str.contains("range: bytes=100-"));
            // Server ignores Range and responds with full 200 OK
            let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 256\r\nConnection: close\r\n\r\n";
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&payload_srv).await.unwrap();
            sock.shutdown().await.unwrap();
        });

        let client = build_recovery_client().unwrap();
        let url = format!("http://{addr}/reset.dmg");
        let outcome = download_asset_resumable(&client, &url, "tok", &dest, true, false)
            .await
            .unwrap();
        assert_eq!(outcome, DownloadOutcome::Complete(256));
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), fresh_payload);

        srv.await.unwrap();
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
