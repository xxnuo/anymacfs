use serde::{Deserialize, Serialize};

use crate::{i18n::Lang, state::ThemePreference};

#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

pub const UI_PREFS_PATH_ENV: &str = "ANYMACFS_UI_PREFS_PATH";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiPreferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_mount_read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotplug_alerts_enabled: Option<bool>,
}

impl UiPreferences {
    pub fn parse_lang(&self) -> Option<Lang> {
        let raw = self.lang.as_deref()?.trim().to_ascii_lowercase();
        match raw.as_str() {
            "zh" | "zh-cn" | "zh_cn" | "zh-hans" => Some(Lang::Zh),
            "en" | "en-us" | "en_us" => Some(Lang::En),
            _ => None,
        }
    }

    pub fn parse_theme(&self) -> Option<ThemePreference> {
        let raw = self.theme.as_deref()?.trim().to_ascii_lowercase();
        match raw.as_str() {
            "system" => Some(ThemePreference::System),
            "light" => Some(ThemePreference::Light),
            "dark" => Some(ThemePreference::Dark),
            _ => None,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write as _};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn env_nonempty(key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    fn is_disabled_marker(val: &str) -> bool {
        let lower = val.trim().to_ascii_lowercase();
        matches!(lower.as_str(), "none" | "disabled")
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub(super) fn resolve_unix_prefs_path_with<F>(get_env: F) -> PathBuf
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(xdg) = get_env("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("anymacfs").join("ui-prefs.json");
        }
        if let Some(home) = get_env("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("anymacfs")
                .join("ui-prefs.json");
        }
        PathBuf::from(".tmp").join("ui-prefs.json")
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(super) fn resolve_windows_prefs_path_with<F>(get_env: F) -> PathBuf
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(appdata) = get_env("APPDATA") {
            return PathBuf::from(appdata).join("AnyMacFS").join("ui-prefs.json");
        }
        if let Some(local) = get_env("LOCALAPPDATA") {
            return PathBuf::from(local).join("AnyMacFS").join("ui-prefs.json");
        }
        if let Some(profile) = get_env("USERPROFILE") {
            return PathBuf::from(profile)
                .join(".config")
                .join("anymacfs")
                .join("ui-prefs.json");
        }
        PathBuf::from(".tmp").join("ui-prefs.json")
    }

    pub fn default_prefs_path() -> PathBuf {
        if let Some(raw) = env_nonempty(UI_PREFS_PATH_ENV)
            && !is_disabled_marker(&raw)
        {
            return PathBuf::from(raw);
        }
        #[cfg(target_os = "windows")]
        {
            resolve_windows_prefs_path_with(env_nonempty)
        }
        #[cfg(not(target_os = "windows"))]
        {
            resolve_unix_prefs_path_with(env_nonempty)
        }
    }

    pub fn active_prefs_path() -> Option<PathBuf> {
        if let Some(raw) = env_nonempty(UI_PREFS_PATH_ENV) {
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
            Some(default_prefs_path())
        }
    }

    pub fn load_prefs_from(path: &Path) -> UiPreferences {
        let Ok(bytes) = fs::read(path) else {
            return UiPreferences::default();
        };
        serde_json::from_slice::<UiPreferences>(&bytes).unwrap_or_default()
    }

    fn make_temp_sibling(dest: &Path) -> PathBuf {
        let file_name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("ui-prefs.json");
        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = format!(".{file_name}.{pid}.{seq}.tmp");
        match dest.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp),
            _ => PathBuf::from(tmp),
        }
    }

    fn replace_file(src: &Path, dest: &Path) -> io::Result<()> {
        #[cfg(target_os = "windows")]
        {
            match fs::rename(src, dest) {
                Ok(()) => Ok(()),
                Err(_) if dest.exists() => {
                    let _ = fs::remove_file(dest);
                    fs::rename(src, dest)
                }
                Err(e) => Err(e),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            fs::rename(src, dest)
        }
    }

    pub fn save_prefs_to(path: &Path, prefs: &UiPreferences) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut payload = serde_json::to_vec_pretty(prefs)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        payload.push(b'\n');

        let tmp = make_temp_sibling(path);
        let write_res = (|| -> io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&payload)?;
            file.flush()?;
            let _ = file.sync_all();
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = replace_file(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    pub fn load_prefs() -> UiPreferences {
        let Some(path) = active_prefs_path() else {
            return UiPreferences::default();
        };
        load_prefs_from(&path)
    }

    pub fn save_prefs(prefs: &UiPreferences) {
        let Some(path) = active_prefs_path() else {
            return;
        };
        let _ = save_prefs_to(&path, prefs);
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::{active_prefs_path, default_prefs_path, load_prefs, load_prefs_from, save_prefs, save_prefs_to};

#[cfg(target_arch = "wasm32")]
mod wasm_fallback {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    static MEM_PREFS: OnceLock<Mutex<UiPreferences>> = OnceLock::new();

    pub fn load_prefs() -> UiPreferences {
        MEM_PREFS
            .get_or_init(|| Mutex::new(UiPreferences::default()))
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn save_prefs(prefs: &UiPreferences) {
        if let Ok(mut g) = MEM_PREFS
            .get_or_init(|| Mutex::new(UiPreferences::default()))
            .lock()
        {
            *g = prefs.clone();
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use wasm_fallback::{load_prefs, save_prefs};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../.tmp/scratch")
            .join(format!("ui-prefs-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ui_prefs_save_load_overwrite_and_corrupt_fallback() {
        let dir = test_temp_dir("roundtrip");
        let path = dir.join("nested").join("ui-prefs.json");

        // Missing file -> default.
        assert_eq!(load_prefs_from(&path), UiPreferences::default());

        let prefs = UiPreferences {
            lang: Some("en".to_owned()),
            theme: Some("dark".to_owned()),
            default_mount_read_only: Some(false),
            hotplug_alerts_enabled: Some(false),
        };
        save_prefs_to(&path, &prefs).expect("save ui prefs");
        let loaded = load_prefs_from(&path);
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.parse_lang(), Some(Lang::En));
        assert_eq!(loaded.parse_theme(), Some(ThemePreference::Dark));

        // Overwrite existing file cleanly.
        let updated = UiPreferences {
            lang: Some("zh".to_owned()),
            theme: Some("light".to_owned()),
            default_mount_read_only: Some(true),
            hotplug_alerts_enabled: Some(true),
        };
        save_prefs_to(&path, &updated).expect("overwrite ui prefs");
        let reloaded = load_prefs_from(&path);
        assert_eq!(reloaded, updated);
        assert_eq!(reloaded.parse_lang(), Some(Lang::Zh));
        assert_eq!(reloaded.parse_theme(), Some(ThemePreference::Light));

        // Corrupt JSON falls back safely to defaults.
        std::fs::write(&path, b"{broken json").unwrap();
        assert_eq!(load_prefs_from(&path), UiPreferences::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_prefs_platform_paths() {
        assert_eq!(
            native::resolve_unix_prefs_path_with(|k| match k {
                "XDG_CONFIG_HOME" => Some("/xdg/cfg".into()),
                "HOME" => Some("/home/bob".into()),
                _ => None,
            }),
            PathBuf::from("/xdg/cfg/anymacfs/ui-prefs.json")
        );
        assert_eq!(
            native::resolve_unix_prefs_path_with(|k| match k {
                "HOME" => Some("/home/bob".into()),
                _ => None,
            }),
            PathBuf::from("/home/bob/.config/anymacfs/ui-prefs.json")
        );
        assert_eq!(
            native::resolve_windows_prefs_path_with(|k| match k {
                "APPDATA" => Some(r"C:\Users\Bob\AppData\Roaming".into()),
                _ => None,
            }),
            PathBuf::from(r"C:\Users\Bob\AppData\Roaming")
                .join("AnyMacFS")
                .join("ui-prefs.json")
        );
    }
}
