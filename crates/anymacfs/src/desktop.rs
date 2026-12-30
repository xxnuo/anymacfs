#[cfg(target_os = "windows")]
pub use crate::desktop_win::*;

#[cfg(unix)]
pub use unix_impl::*;

#[cfg(unix)]
mod unix_impl {
    use std::env;
    use std::ffi::{CStr, CString};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use tracing::debug;

    fn resolve_user_by_uid(uid: u32) -> Option<(String, u32, String)> {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 && !result.is_null() {
            let user = if !pwd.pw_name.is_null() {
                unsafe { CStr::from_ptr(pwd.pw_name) }
                    .to_string_lossy()
                    .into_owned()
            } else {
                String::new()
            };
            let home = if !pwd.pw_dir.is_null() {
                unsafe { CStr::from_ptr(pwd.pw_dir) }
                    .to_string_lossy()
                    .into_owned()
            } else {
                String::new()
            };
            if !user.is_empty() {
                return Some((user, pwd.pw_gid, home));
            }
        }
        None
    }

    /// Returns `true` when running as root (`geteuid() == 0`).
    pub fn is_privileged_user() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    fn resolve_sudo_desktop_user() -> Option<String> {
        if let Some(u) = env::var("SUDO_USER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "root")
        {
            return Some(u);
        }
        let uid: u32 = env::var("SUDO_UID").ok()?.trim().parse().ok()?;
        if uid == 0 {
            return None;
        }
        resolve_user_by_uid(uid).map(|(u, _, _)| u)
    }

    /// Launches the native desktop GUI when available (unless `force_browser` is true),
    /// otherwise falls back to opening the WebUI URL (with optional `?token=`) in the desktop browser.
    pub fn launch_desktop_ui_or_browser(
        api_url: &str,
        api_token: Option<&str>,
        force_browser: bool,
    ) -> Result<(), String> {
        if !force_browser {
            if let Some(desktop_bin) = resolve_desktop_bin() {
                return spawn_desktop_binary(&desktop_bin, api_url, api_token);
            }
        }

        let launch_url = build_browser_launch_url(api_url, api_token);
        open_in_desktop_session(&launch_url)
    }

    fn build_browser_launch_url(api_url: &str, api_token: Option<&str>) -> String {
        let base = api_url.trim_end_matches('/');
        match api_token.map(str::trim).filter(|s| !s.is_empty()) {
            Some(tok) => format!("{base}/?token={tok}"),
            None => base.to_string(),
        }
    }

    fn is_executable_file(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    }

    fn resolve_desktop_bin() -> Option<PathBuf> {
        if let Some(raw) = env::var("ANYMACFS_DESKTOP_BIN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            let p = PathBuf::from(raw);
            if is_executable_file(&p) {
                return Some(p);
            }
        }

        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                let candidate = dir.join("anymacfs-desktop");
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }

        let dist_candidate = PathBuf::from("dist/anymacfs-desktop");
        if is_executable_file(&dist_candidate) {
            return Some(dist_candidate);
        }

        if let Some(path_os) = env::var_os("PATH") {
            for dir in env::split_paths(&path_os) {
                let candidate = dir.join("anymacfs-desktop");
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }

        None
    }

    fn resolve_user_home(user: &str) -> Option<String> {
        let c_user = CString::new(user).ok()?;
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                c_user.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 && !result.is_null() && !pwd.pw_dir.is_null() {
            let dir = unsafe { CStr::from_ptr(pwd.pw_dir) }
                .to_string_lossy()
                .into_owned();
            if !dir.is_empty() {
                return Some(dir);
            }
        }
        let fallback = format!("/home/{user}");
        Path::new(&fallback).is_dir().then_some(fallback)
    }

    fn spawn_desktop_binary(
        desktop_bin: &Path,
        api_url: &str,
        api_token: Option<&str>,
    ) -> Result<(), String> {
        let token = api_token.map(str::trim).filter(|s| !s.is_empty());
        let euid = unsafe { libc::geteuid() };
        if euid == 0 {
            if let Some(sudo_user) = resolve_sudo_desktop_user() {
                let mut env_pairs = collect_desktop_env_pairs();
                if let Some(home) = resolve_user_home(&sudo_user) {
                    env_pairs.push(format!("HOME={home}"));
                }
                env_pairs.push(format!("ANYMACFS_API_URL={api_url}"));
                if let Some(tok) = token {
                    env_pairs.push(format!("ANYMACFS_API_TOKEN={tok}"));
                }

                let mut cmd = Command::new("runuser");
                cmd.arg("-u").arg(&sudo_user).arg("--").arg("env");
                for kv in &env_pairs {
                    cmd.arg(kv);
                }
                cmd.arg(desktop_bin)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if cmd.spawn().is_ok() {
                    debug!(
                        sudo_user,
                        bin = %desktop_bin.display(),
                        api_url,
                        "已通过 runuser 在桌面用户会话中拉起 anymacfs-desktop"
                    );
                    return Ok(());
                }
            }
        }

        let mut cmd = Command::new(desktop_bin);
        cmd.env("ANYMACFS_API_URL", api_url);
        if let Some(tok) = token {
            cmd.env("ANYMACFS_API_TOKEN", tok);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| {
                debug!(
                    bin = %desktop_bin.display(),
                    api_url,
                    "已在桌面会话中拉起 anymacfs-desktop"
                );
            })
            .map_err(|e| format!("拉起 anymacfs-desktop 失败 ({}): {e}", desktop_bin.display()))
    }

    pub fn open_in_desktop_session(target: &str) -> Result<(), String> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err("待打开的路径或网址不能为空".to_string());
        }

        let euid = unsafe { libc::geteuid() };
        if euid == 0 {
            if let Some(sudo_user) = resolve_sudo_desktop_user() {
                return spawn_as_desktop_user(&sudo_user, trimmed);
            }
        }

        spawn_direct(trimmed)
    }

    fn spawn_direct(target: &str) -> Result<(), String> {
        for (bin, args) in [("xdg-open", vec![target]), ("gio", vec!["open", target])] {
            let res = Command::new(bin)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            match res {
                Ok(_) => {
                    debug!(bin, target, "已在桌面会话中拉起目标");
                    return Ok(());
                }
                Err(e) => {
                    debug!(bin, error = %e, "拉起桌面程序失败，尝试下一个候选命令");
                }
            }
        }
        Err("未找到可用的桌面打开工具 (xdg-open / gio)".to_string())
    }

    pub fn collect_desktop_env_pairs() -> Vec<String> {
        let mut pairs = Vec::new();
        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "XDG_SESSION_TYPE",
            "XDG_CURRENT_DESKTOP",
        ] {
            if let Ok(val) = env::var(key) {
                let v = val.trim();
                if !v.is_empty() {
                    pairs.push(format!("{key}={v}"));
                }
            }
        }

        let sudo_uid = env::var("SUDO_UID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "0");

        if let Ok(xdg_rt) = env::var("XDG_RUNTIME_DIR") {
            let v = xdg_rt.trim();
            if !v.is_empty() {
                pairs.push(format!("XDG_RUNTIME_DIR={v}"));
            }
        } else if let Some(ref uid) = sudo_uid {
            let candidate = format!("/run/user/{uid}");
            if Path::new(&candidate).is_dir() {
                pairs.push(format!("XDG_RUNTIME_DIR={candidate}"));
            }
        }

        if let Ok(dbus) = env::var("DBUS_SESSION_BUS_ADDRESS") {
            let v = dbus.trim();
            if !v.is_empty() {
                pairs.push(format!("DBUS_SESSION_BUS_ADDRESS={v}"));
            }
        } else if let Some(ref uid) = sudo_uid {
            let bus_sock = format!("/run/user/{uid}/bus");
            if Path::new(&bus_sock).exists() {
                pairs.push(format!("DBUS_SESSION_BUS_ADDRESS=unix:path={bus_sock}"));
            }
        }

        let has_display = env::var("DISPLAY")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
        let has_wayland = env::var("WAYLAND_DISPLAY")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
        let has_xauth = env::var("XAUTHORITY")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());

        if !has_xauth {
            let home_opt = resolve_sudo_desktop_user()
                .and_then(|u| resolve_user_home(&u))
                .or_else(|| {
                    env::var("HOME")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                });
            if let Some(home) = home_opt {
                let xauth = PathBuf::from(home).join(".Xauthority");
                if xauth.is_file() {
                    pairs.push(format!("XAUTHORITY={}", xauth.display()));
                }
            }
        }

        if !has_wayland && !has_display {
            if let Some(ref uid) = sudo_uid {
                for candidate in ["wayland-0", "wayland-1"] {
                    let sock = PathBuf::from(format!("/run/user/{uid}/{candidate}"));
                    if sock.exists() {
                        pairs.push(format!("WAYLAND_DISPLAY={candidate}"));
                        break;
                    }
                }
            }
        }

        pairs
    }

    fn spawn_as_desktop_user(sudo_user: &str, target: &str) -> Result<(), String> {
        let env_pairs = collect_desktop_env_pairs();

        for opener in [vec!["xdg-open", target], vec!["gio", "open", target]] {
            let mut cmd = Command::new("runuser");
            cmd.arg("-u").arg(sudo_user).arg("--").arg("env");
            for kv in &env_pairs {
                cmd.arg(kv);
            }
            cmd.args(&opener)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if cmd.spawn().is_ok() {
                debug!(sudo_user, target, "已通过 runuser 在桌面用户会话中拉起目标");
                return Ok(());
            }
        }

        spawn_direct(target)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn build_browser_launch_url_appends_optional_token() {
            assert_eq!(
                build_browser_launch_url("http://127.0.0.1:8080", None),
                "http://127.0.0.1:8080"
            );
            assert_eq!(
                build_browser_launch_url("http://127.0.0.1:8080/", Some("")),
                "http://127.0.0.1:8080"
            );
            assert_eq!(
                build_browser_launch_url("http://127.0.0.1:8080/", Some("abc123")),
                "http://127.0.0.1:8080/?token=abc123"
            );
        }
    }
}
