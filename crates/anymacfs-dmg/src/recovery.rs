use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rand::Rng;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT_ENCODING, CONNECTION, CONTENT_RANGE, CONTENT_TYPE, COOKIE,
    HOST, RANGE, SET_COOKIE, USER_AGENT,
};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tracing::{debug, info, warn};

use crate::chunklist::verify_dmg_with_chunklist;
use crate::udif::{patch_recovery_dmg, verify_cached_patched_dmg, PatchMeta};
use crate::{DmgError, MacOsVersion, RecoveryArtifacts, Result};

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

/// Parses Apple RecoveryImage response supporting both newline-delimited (`OSX-KVM`)
/// and space-delimited (`dockur-macos`) `KEY: VALUE` records.
pub fn parse_recovery_response(body: &str, board_id: &str) -> Result<RecoveryImageInfo> {
    let mut kv: HashMap<String, String> = HashMap::new();
    let mut tokens = body.split_whitespace().peekable();

    while let Some(tok) = tokens.next() {
        if let Some(key) = tok.strip_suffix(':') {
            if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                if let Some(val) = tokens.next() {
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
                } else if let Some(end) = cr.end {
                    total_expected = total_expected.or(Some(end + 1));
                }
            } else if let Some(cl) = resp.content_length() {
                total_expected = total_expected.or(Some(written + cl));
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
        let nonce: u64 = rand::random();
        let dir = tmp_root.join(format!("recovery-{}-{nonce:016x}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await?;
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

pub async fn ensure_recovery_dmg(
    cache_dir: &Path,
    version: MacOsVersion,
) -> Result<RecoveryArtifacts> {
    let version_dir = cache_dir.join(version.as_str());
    let dmg_path = version_dir.join("BaseSystem.dmg");
    let chunklist_path = version_dir.join("BaseSystem.chunklist");
    let meta_path = version_dir.join(".patch-meta.json");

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
                            return Ok(RecoveryArtifacts {
                                version,
                                dmg_path,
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
    tokio::fs::rename(&tmp_cnk, &chunklist_path).await?;
    tokio::fs::rename(&tmp_dmg, &dmg_path).await?;
    tokio::fs::rename(&tmp_meta, &meta_path).await?;

    info!(
        version = %version,
        path = %dmg_path.display(),
        "Recovery DMG verified, patched, and cached"
    );

    Ok(RecoveryArtifacts {
        version,
        dmg_path,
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
}
