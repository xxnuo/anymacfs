use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

use tracing::debug;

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
        if let Some(sudo_user) = env::var("SUDO_USER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "root")
        {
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

fn collect_desktop_env_pairs() -> Vec<String> {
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
        .filter(|s| !s.is_empty());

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
