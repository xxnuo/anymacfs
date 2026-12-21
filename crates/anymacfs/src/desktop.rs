use std::env;
use std::ffi::{CStr, CString};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tracing::debug;

/// Desktop user session metadata discovered when running as root via `sudo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SudoDesktopSession {
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    pub home: String,
    pub runtime_dir: String,
    pub dbus_addr: String,
}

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

fn detect_sudo_desktop_session_with<F, L>(
    euid: u32,
    get_env: F,
    lookup_uid: L,
) -> Option<SudoDesktopSession>
where
    F: Fn(&str) -> Option<String>,
    L: Fn(u32) -> Option<(String, u32, String)>,
{
    if euid != 0 {
        return None;
    }
    let uid: u32 = get_env("SUDO_UID")
        .or_else(|| get_env("PKEXEC_UID"))?
        .trim()
        .parse()
        .ok()?;
    if uid == 0 {
        return None;
    }
    let runtime_dir = format!("/run/user/{uid}");
    let bus_sock = format!("{runtime_dir}/bus");
    let meta = std::fs::metadata(&bus_sock).ok()?;
    if meta.uid() != uid {
        return None;
    }

    let passwd_info = lookup_uid(uid);
    let user = get_env("SUDO_USER")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "root")
        .or_else(|| passwd_info.as_ref().map(|(u, _, _)| u.clone()))?;
    let gid = get_env("SUDO_GID")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .or_else(|| passwd_info.as_ref().map(|(_, g, _)| *g))
        .unwrap_or(uid);
    let home = passwd_info
        .as_ref()
        .map(|(_, _, h)| h.clone())
        .filter(|h| !h.is_empty())
        .or_else(|| resolve_user_home(&user))
        .unwrap_or_else(|| format!("/home/{user}"));
    let dbus_addr = get_env("DBUS_SESSION_BUS_ADDRESS")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("unix:path={bus_sock}"));

    Some(SudoDesktopSession {
        uid,
        gid,
        user,
        home,
        runtime_dir,
        dbus_addr,
    })
}

/// Returns `Some(SudoDesktopSession)` when running as root (`geteuid() == 0`) via `sudo` or
/// `pkexec` with a non-root `SUDO_UID`/`PKEXEC_UID` that owns `/run/user/$UID/bus`.
pub fn should_split_sudo_desktop_session() -> Option<SudoDesktopSession> {
    let euid = unsafe { libc::geteuid() };
    detect_sudo_desktop_session_with(euid, |k| env::var(k).ok(), resolve_user_by_uid)
}

fn find_pkexec_bin() -> Option<PathBuf> {
    let usr_bin = Path::new("/usr/bin/pkexec");
    if is_executable_file(usr_bin) {
        return Some(usr_bin.to_path_buf());
    }
    if let Some(path_os) = env::var_os("PATH") {
        for dir in env::split_paths(&path_os) {
            let candidate = dir.join("pkexec");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Returns `true` when running unprivileged outside a container with `pkexec` available.
pub fn can_elevate_via_pkexec() -> bool {
    if crate::config::is_container_env() {
        return false;
    }
    if unsafe { libc::geteuid() } == 0 {
        return false;
    }
    find_pkexec_bin().is_some()
}

/// Spawns an elevated copy of the current executable via `pkexec`, forwarding desktop
/// display and bus environment variables so the root parent can split out a user-owned UI.
pub fn spawn_pkexec_elevated_self(extra_args: &[String]) -> Result<(), String> {
    let pkexec = find_pkexec_bin().ok_or_else(|| "未找到 pkexec，请在终端运行 sudo anymacfs".to_string())?;
    let exe = env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
    let mut env_pairs = collect_desktop_env_pairs();
    if let Ok(home) = env::var("HOME") {
        let h = home.trim();
        if !h.is_empty() {
            env_pairs.push(format!("HOME={h}"));
        }
    }
    let mut cmd = Command::new(&pkexec);
    cmd.arg("env");
    for kv in &env_pairs {
        cmd.arg(kv);
    }
    cmd.arg(&exe)
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map(|_| {
            debug!(pkexec = %pkexec.display(), exe = %exe.display(), "已拉起 pkexec 提权实例");
        })
        .map_err(|e| format!("启动 pkexec 提权进程失败: {e}"))
}

fn resolve_elevating_desktop_user() -> Option<String> {
    if let Some(u) = env::var("SUDO_USER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "root")
    {
        return Some(u);
    }
    let uid: u32 = env::var("PKEXEC_UID").ok()?.trim().parse().ok()?;
    if uid == 0 {
        return None;
    }
    resolve_user_by_uid(uid).map(|(u, _, _)| u)
}

/// Launches the native `anymacfs-desktop` GUI when available (unless `force_browser` is true),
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
        if let Some(sudo_user) = resolve_elevating_desktop_user() {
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

/// Spawns the user's desktop browser or file manager (`xdg-open` / `gio open`) in a detached
/// background process without blocking the caller.
///
/// When `anymacfs` is launched via `sudo` (`geteuid() == 0` with `SUDO_USER`), drops privileges
/// back to `SUDO_USER` and forwards X11/Wayland session variables (`DISPLAY`, `WAYLAND_DISPLAY`,
/// `XAUTHORITY`, `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`) so browsers and file managers
/// launch cleanly under both X11 and Wayland without polluting root-owned config directories.
pub fn open_in_desktop_session(target: &str) -> Result<(), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("待打开的路径或网址不能为空".to_string());
    }

    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        if let Some(sudo_user) = resolve_elevating_desktop_user() {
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
        .or_else(|_| env::var("PKEXEC_UID"))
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

    // Fallback: try direct open if runuser is unavailable.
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

    #[test]
    fn detect_sudo_desktop_session_checks_euid_uid_and_bus_owner() {
        let non_root = detect_sudo_desktop_session_with(
            1000,
            |k| match k {
                "SUDO_UID" => Some("1000".into()),
                "SUDO_USER" => Some("alice".into()),
                _ => None,
            },
            |_| Some(("alice".into(), 1000, "/home/alice".into())),
        );
        assert!(non_root.is_none());

        let root_sudo = detect_sudo_desktop_session_with(
            0,
            |k| match k {
                "SUDO_UID" => Some("0".into()),
                "SUDO_USER" => Some("root".into()),
                _ => None,
            },
            |_| None,
        );
        assert!(root_sudo.is_none());

        let missing_bus = detect_sudo_desktop_session_with(
            0,
            |k| match k {
                "SUDO_UID" => Some("99999999".into()),
                "SUDO_USER" => Some("nobody_test".into()),
                _ => None,
            },
            |_| Some(("nobody_test".into(), 99999999, "/home/nobody_test".into())),
        );
        assert!(missing_bus.is_none());
    }
}
