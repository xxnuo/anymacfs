use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tracing::warn;

pub const CONFIG_PATH_ENV: &str = "ANYMACFS_CONFIG_PATH";

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Lightweight persisted runtime preferences stored as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub read_only_volumes_by_target: BTreeMap<String, Vec<String>>,
}

impl PersistedConfig {
    /// Normalizes and updates the read-only volume selector list for `target`.
    /// Removes the key (and optional `canon_target` alias) when `selectors` is empty.
    pub fn set_read_only_volumes_for_target(
        &mut self,
        target: &str,
        canon_target: Option<&str>,
        selectors: Vec<String>,
    ) {
        let primary = target.trim();
        let canon = canon_target.map(str::trim).filter(|s| !s.is_empty());
        if primary.is_empty() && canon.is_none() {
            return;
        }
        let cleaned = normalize_selectors(selectors);
        if cleaned.is_empty() {
            if !primary.is_empty() {
                self.read_only_volumes_by_target.remove(primary);
            }
            if let Some(c) = canon {
                self.read_only_volumes_by_target.remove(c);
            }
        } else {
            let key = if !primary.is_empty() {
                primary.to_string()
            } else {
                canon.unwrap().to_string()
            };
            if let Some(c) = canon {
                if c != key {
                    self.read_only_volumes_by_target.remove(c);
                }
            }
            self.read_only_volumes_by_target.insert(key, cleaned);
        }
    }

    /// Looks up persisted read-only volume selectors by raw target or canonical target.
    pub fn read_only_volumes_for_target(
        &self,
        target: &str,
        canon_target: Option<&str>,
    ) -> Option<&[String]> {
        let primary = target.trim();
        if !primary.is_empty() {
            if let Some(list) = self.read_only_volumes_by_target.get(primary) {
                if !list.is_empty() {
                    return Some(list.as_slice());
                }
            }
        }
        if let Some(c) = canon_target.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(list) = self.read_only_volumes_by_target.get(c) {
                if !list.is_empty() {
                    return Some(list.as_slice());
                }
            }
        }
        None
    }

    /// Cleans up empty keys and duplicate/blank selectors in-place.
    pub fn normalize(&mut self) {
        let raw = std::mem::take(&mut self.read_only_volumes_by_target);
        for (k, v) in raw {
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            let cleaned = normalize_selectors(v);
            if !cleaned.is_empty() {
                self.read_only_volumes_by_target
                    .insert(key.to_string(), cleaned);
            }
        }
    }
}

pub fn normalize_selectors(raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let s = item.trim();
        if s.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing == s) {
            out.push(s.to_string());
        }
    }
    out
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_disabled_marker(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "none" | "disabled")
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn resolve_unix_config_path_with<F>(is_root: bool, get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if is_root {
        return PathBuf::from("/var/lib/anymacfs/config.json");
    }
    if let Some(xdg) = get_env("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("anymacfs").join("config.json");
    }
    if let Some(home) = get_env("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("anymacfs")
            .join("config.json");
    }
    PathBuf::from(".tmp").join("config.json")
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn resolve_windows_config_path_with<F>(is_service_or_privileged: bool, get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if is_service_or_privileged {
        let base = get_env("ProgramData")
            .or_else(|| get_env("PROGRAMDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        return base.join("AnyMacFS").join("config.json");
    }
    if let Some(appdata) = get_env("APPDATA") {
        return PathBuf::from(appdata).join("AnyMacFS").join("config.json");
    }
    if let Some(local) = get_env("LOCALAPPDATA") {
        return PathBuf::from(local).join("AnyMacFS").join("config.json");
    }
    if let Some(profile) = get_env("USERPROFILE") {
        return PathBuf::from(profile)
            .join(".config")
            .join("anymacfs")
            .join("config.json");
    }
    PathBuf::from(".tmp").join("config.json")
}

/// Resolves the default configuration file path.
/// Honors `ANYMACFS_CONFIG_PATH` when set to a non-empty path (excluding `"none"` / `"disabled"`).
pub fn default_config_path() -> PathBuf {
    if let Some(raw) = env_nonempty(CONFIG_PATH_ENV) {
        if !is_disabled_marker(&raw) {
            return PathBuf::from(raw);
        }
    }
    #[cfg(target_os = "windows")]
    {
        let is_service_or_priv =
            !crate::config::has_desktop_gui_session() || crate::desktop::is_privileged_user();
        resolve_windows_config_path_with(is_service_or_priv, env_nonempty)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let is_root = crate::config::current_euid() == 0;
        resolve_unix_config_path_with(is_root, env_nonempty)
    }
}

/// Resolves the active config path for runtime persistence.
/// Returns `None` when disabled via `ANYMACFS_CONFIG_PATH=none|disabled`,
/// or in `#[cfg(test)]` when `ANYMACFS_CONFIG_PATH` is not explicitly set (to avoid
/// leaking host configuration files into unit tests).
pub fn resolve_active_config_path() -> Option<PathBuf> {
    if let Some(raw) = env_nonempty(CONFIG_PATH_ENV) {
        if is_disabled_marker(&raw) {
            return None;
        }
        return Some(PathBuf::from(raw));
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        Some(default_config_path())
    }
}

/// Loads persisted configuration from `path`.
/// Missing files silently return `PersistedConfig::default()`.
/// Corrupt or unreadable files log a warning and fall back to defaults without failing startup.
pub fn load_config(path: &Path) -> PersistedConfig {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return PersistedConfig::default(),
        Err(e) => {
            warn!(
                path = %path.display(),
                error = %e,
                "读取持久化配置文件失败，已回退默认配置"
            );
            return PersistedConfig::default();
        }
    };
    match serde_json::from_slice::<PersistedConfig>(&bytes) {
        Ok(mut cfg) => {
            cfg.normalize();
            cfg
        }
        Err(e) => {
            warn!(
                path = %path.display(),
                error = %e,
                "解析持久化配置文件失败（JSON 损坏），已回退默认配置"
            );
            PersistedConfig::default()
        }
    }
}

fn make_temp_sibling_path(dest: &Path) -> PathBuf {
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("config.json");
    let pid = std::process::id();
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.{pid}.{seq}.tmp");
    match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

#[cfg(target_os = "windows")]
fn atomic_replace_file(src: &Path, dest: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dest_wide: Vec<u16> = dest.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dest_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "windows"))]
fn atomic_replace_file(src: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(src, dest)
}

/// Atomically persists `cfg` to `path` via a same-directory temporary file and rename/replace.
pub fn save_config(path: &Path, cfg: &PersistedConfig) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut normalized = cfg.clone();
    normalized.normalize();
    let mut payload = serde_json::to_vec_pretty(&normalized)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    payload.push(b'\n');

    let tmp_path = make_temp_sibling_path(path);
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(&payload)?;
        f.flush()?;
        let _ = f.sync_all();
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = atomic_replace_file(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/scratch")
            .join(format!("config-store-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_reload_and_overwrite_atomically() {
        let dir = make_test_dir("roundtrip");
        let path = dir.join("nested").join("config.json");

        // Missing file -> default.
        assert_eq!(load_config(&path), PersistedConfig::default());

        let mut cfg = PersistedConfig {
            idle_timeout_secs: Some(900),
            default_read_only: Some(false),
            read_only_volumes_by_target: BTreeMap::new(),
        };
        cfg.set_read_only_volumes_for_target(
            "/dev/sdb",
            None,
            vec![" UUID-A ".into(), "".into(), "UUID-A".into(), "disk3s2".into()],
        );
        save_config(&path, &cfg).expect("initial atomic save");
        assert!(path.is_file());

        let loaded = load_config(&path);
        assert_eq!(loaded.idle_timeout_secs, Some(900));
        assert_eq!(loaded.default_read_only, Some(false));
        assert_eq!(
            loaded.read_only_volumes_for_target("/dev/sdb", None),
            Some(&["UUID-A".to_string(), "disk3s2".to_string()][..])
        );

        // Overwrite existing file cleanly and remove empty target key.
        let mut cfg2 = loaded.clone();
        cfg2.idle_timeout_secs = Some(0);
        cfg2.set_read_only_volumes_for_target("/dev/sdb", None, Vec::new());
        save_config(&path, &cfg2).expect("overwrite existing config");

        let reloaded = load_config(&path);
        assert_eq!(reloaded.idle_timeout_secs, Some(0));
        assert_eq!(reloaded.default_read_only, Some(false));
        assert!(reloaded.read_only_volumes_by_target.is_empty());

        // No stray temp files left behind in parent directory.
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_falls_back_to_default() {
        let dir = make_test_dir("corrupt");
        let path = dir.join("config.json");
        fs::write(&path, b"{ not valid json !!!").unwrap();

        let loaded = load_config(&path);
        assert_eq!(loaded, PersistedConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn platform_path_resolution_rules() {
        assert_eq!(
            resolve_unix_config_path_with(true, |_| None),
            PathBuf::from("/var/lib/anymacfs/config.json")
        );
        assert_eq!(
            resolve_unix_config_path_with(false, |k| match k {
                "XDG_CONFIG_HOME" => Some("/xdg/cfg".into()),
                "HOME" => Some("/home/alice".into()),
                _ => None,
            }),
            PathBuf::from("/xdg/cfg/anymacfs/config.json")
        );
        assert_eq!(
            resolve_unix_config_path_with(false, |k| match k {
                "HOME" => Some("/home/alice".into()),
                _ => None,
            }),
            PathBuf::from("/home/alice/.config/anymacfs/config.json")
        );

        assert_eq!(
            resolve_windows_config_path_with(true, |k| match k {
                "ProgramData" => Some(r"C:\ProgramData".into()),
                "APPDATA" => Some(r"C:\Users\Alice\AppData\Roaming".into()),
                _ => None,
            }),
            PathBuf::from(r"C:\ProgramData").join("AnyMacFS").join("config.json")
        );
        assert_eq!(
            resolve_windows_config_path_with(false, |k| match k {
                "ProgramData" => Some(r"C:\ProgramData".into()),
                "APPDATA" => Some(r"C:\Users\Alice\AppData\Roaming".into()),
                _ => None,
            }),
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
                .join("AnyMacFS")
                .join("config.json")
        );

        assert!(is_disabled_marker("none"));
        assert!(is_disabled_marker("DISABLED"));
        assert!(!is_disabled_marker("/var/lib/anymacfs/config.json"));
    }
}
