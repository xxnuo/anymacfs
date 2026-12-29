pub const ELEVATE_READY_SOCK_ENV: &str = "ANYMACFS_ELEVATE_READY_SOCK";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevateOutcome {
    Launched,
    Cancelled,
    Failed(String),
}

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

#[cfg(target_os = "windows")]
pub use crate::desktop_win::*;

#[cfg(unix)]
pub use unix_impl::*;

#[cfg(unix)]
mod unix_impl {
use super::{ElevateOutcome, SudoDesktopSession, ELEVATE_READY_SOCK_ENV};
use std::env;
use std::ffi::{CStr, CString, OsString};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

fn lchown_if_root_owned(path: &Path, uid: u32, gid: u32) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || meta.uid() != 0 {
        return;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    unsafe {
        let _ = libc::lchown(c_path.as_ptr(), uid as libc::uid_t, gid as libc::gid_t);
    }
}

/// Ensures cache/runtime directories created under a user's home by an elevated (`sudo`/`pkexec`)
/// root engine remain owned by the desktop user (`session.uid:session.gid`) instead of root.
/// Uses `symlink_metadata` + `lchown` and restricts mutations strictly to paths under `session.home`.
pub fn ensure_elevated_user_cache_ownership(session: &SudoDesktopSession) {
    if unsafe { libc::geteuid() } != 0 || session.uid == 0 || session.home.trim().is_empty() {
        return;
    }
    let home = PathBuf::from(session.home.trim());
    if !home.is_dir() {
        return;
    }
    let dot_cache = home.join(".cache");
    let mut dirs = vec![dot_cache.join("anymacfs")];
    for key in ["CACHE_DIR", "RUN_DIR"] {
        if let Ok(raw) = env::var(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.starts_with(&home) && !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
    }

    if !dot_cache.exists() && std::fs::create_dir_all(&dot_cache).is_ok() {
        lchown_if_root_owned(&dot_cache, session.uid, session.gid);
    }
    for dir in dirs {
        if !dir.starts_with(&home) {
            continue;
        }
        if !dir.exists() {
            let _ = std::fs::create_dir_all(&dir);
        }
        lchown_if_root_owned(&dir, session.uid, session.gid);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                lchown_if_root_owned(&entry.path(), session.uid, session.gid);
            }
        }
    }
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

/// Returns `true` when running as root (`geteuid() == 0`).
pub fn is_privileged_user() -> bool {
    unsafe { libc::geteuid() == 0 }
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

fn redirect_pipe_fd_to_devnull(fd: libc::c_int) -> bool {
    use std::os::fd::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFIFO {
        return false;
    }
    let Ok(devnull) = std::fs::OpenOptions::new().write(true).open("/dev/null") else {
        return false;
    };
    unsafe { libc::dup2(devnull.as_raw_fd(), fd) >= 0 }
}

/// Signals the unprivileged parent process that this elevated instance has finished
/// starting its engine (and user UI child, if split) and is ready to take over.
pub fn notify_elevate_ready_from_env() {
    let Some(sock_path) = env::var(ELEVATE_READY_SOCK_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    unsafe {
        env::remove_var(ELEVATE_READY_SOCK_ENV);
    }
    let _ = redirect_pipe_fd_to_devnull(libc::STDERR_FILENO);
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.write_all(b"ok");
        let _ = stream.flush();
    }
}

struct ElevateSockGuard(PathBuf);

impl Drop for ElevateSockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn resolve_elevate_sock_dir_with(
    xdg_runtime_dir: Option<&str>,
    temp_dir: PathBuf,
) -> Result<PathBuf, String> {
    if let Some(trimmed) = xdg_runtime_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(trimmed);
        if p.is_dir() && p.to_string_lossy().len() <= 72 {
            return Ok(p);
        }
    }
    let candidate = temp_dir.join("anymacfs-elevate");
    if candidate.to_string_lossy().len() <= 72 && std::fs::create_dir_all(&candidate).is_ok() {
        let euid = unsafe { libc::geteuid() };
        let owned_or_usable = std::fs::metadata(&candidate)
            .map(|m| m.uid() == euid || euid == 0)
            .unwrap_or(false);
        if owned_or_usable {
            let canon = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if canon.to_string_lossy().len() <= 72 {
                return Ok(canon);
            }
            return Ok(candidate);
        }
    }
    let fallback = PathBuf::from("/tmp");
    if fallback.is_dir() {
        return Ok(fallback);
    }
    Err(format!(
        "创建提权通信目录失败 ({}) 且 /tmp 不可用",
        candidate.display()
    ))
}

fn resolve_elevate_sock_dir() -> Result<PathBuf, String> {
    let xdg = env::var("XDG_RUNTIME_DIR").ok();
    resolve_elevate_sock_dir_with(xdg.as_deref(), env::temp_dir())
}

fn spawn_elevated_with_program_and_wait_ready(
    program: &Path,
    full_args: &[OsString],
    sock_dir: &Path,
    timeout: Duration,
    label: &str,
) -> ElevateOutcome {
    let nonce = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0)) as u32;
    let sock_name = format!("amfs-{}-{nonce:08x}.sock", std::process::id());
    let sock_path = sock_dir.join(&sock_name);
    let _ = std::fs::remove_file(&sock_path);
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => return ElevateOutcome::Failed(format!("创建提权就绪监听失败: {e}")),
    };
    let _guard = ElevateSockGuard(sock_path.clone());
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    if let Err(e) = listener.set_nonblocking(true) {
        return ElevateOutcome::Failed(format!("配置提权监听非阻塞失败: {e}"));
    }

    let abs_sock_path = std::fs::canonicalize(&sock_path).unwrap_or_else(|_| sock_path.clone());
    let mut cmd = Command::new(program);
    let mut final_args = Vec::with_capacity(full_args.len() + 2);
    if label == "pkexec" {
        let mut inserted = false;
        for a in full_args {
            if !inserted && a == "__ELEV_SOCK_PLACEHOLDER__" {
                final_args.push(OsString::from(format!(
                    "{ELEVATE_READY_SOCK_ENV}={}",
                    abs_sock_path.display()
                )));
                inserted = true;
            } else {
                final_args.push(a.clone());
            }
        }
    } else {
        cmd.env(ELEVATE_READY_SOCK_ENV, &abs_sock_path);
        final_args.extend_from_slice(full_args);
    }

    cmd.args(&final_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ElevateOutcome::Failed(format!("启动 {label} 提权进程失败: {e}")),
    };
    debug!(program = %program.display(), "已拉起 {label} 提权实例，等待就绪握手");

    let deadline = Instant::now() + timeout;
    loop {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let mut buf = [0u8; 8];
            let _ = stream.read(&mut buf);
            return ElevateOutcome::Launched;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut buf = [0u8; 8];
                    let _ = stream.read(&mut buf);
                    return ElevateOutcome::Launched;
                }
                if status.code() == Some(126) {
                    return ElevateOutcome::Cancelled;
                }
                let mut err_buf = String::new();
                if let Some(mut se) = child.stderr.take() {
                    let _ = se.read_to_string(&mut err_buf);
                }
                let trimmed = err_buf.trim();
                let msg = if trimmed.is_empty() {
                    format!(
                        "{label} 提权进程退出 (code={})",
                        status
                            .code()
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "signal".to_string())
                    )
                } else {
                    trimmed.to_string()
                };
                return ElevateOutcome::Failed(msg);
            }
            Ok(None) => {}
            Err(e) => return ElevateOutcome::Failed(format!("等待 {label} 提权进程失败: {e}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return ElevateOutcome::Failed("等待管理员授权超时".to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Spawns an elevated copy of the current executable via `pkexec` and waits until the
/// elevated child confirms readiness over a local UNIX socket (or exits / cancels).
pub fn spawn_pkexec_elevated_self_and_wait_ready(
    extra_args: &[String],
    timeout: Duration,
) -> ElevateOutcome {
    let Some(pkexec) = find_pkexec_bin() else {
        return ElevateOutcome::Failed("未找到 pkexec，请在终端运行 sudo anymacfs".to_string());
    };
    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => return ElevateOutcome::Failed(format!("获取当前程序路径失败: {e}")),
    };
    let sock_dir = match resolve_elevate_sock_dir() {
        Ok(d) => d,
        Err(e) => return ElevateOutcome::Failed(e),
    };

    let mut args = Vec::new();
    let env_bin = if Path::new("/usr/bin/env").is_file() {
        "/usr/bin/env"
    } else {
        "env"
    };
    args.push(OsString::from(env_bin));
    for kv in collect_desktop_env_pairs() {
        args.push(OsString::from(kv));
    }
    if let Ok(home) = env::var("HOME") {
        let h = home.trim();
        if !h.is_empty() {
            args.push(OsString::from(format!("HOME={h}")));
        }
    }
    for key in ["CACHE_DIR", "RUN_DIR", "MOUNT_POINT", "RUST_LOG"] {
        if let Ok(val) = env::var(key) {
            let v = val.trim();
            if !v.is_empty() {
                args.push(OsString::from(format!("{key}={v}")));
            }
        }
    }
    args.push(OsString::from("__ELEV_SOCK_PLACEHOLDER__"));
    args.push(exe.into_os_string());
    for a in extra_args {
        args.push(OsString::from(a));
    }

    spawn_elevated_with_program_and_wait_ready(&pkexec, &args, &sock_dir, timeout, "pkexec")
}

/// Spawns an elevated copy of the current executable via `pkexec`, forwarding desktop
/// display and bus environment variables so the root parent can split out a user-owned UI.
#[allow(dead_code)]
pub fn spawn_pkexec_elevated_self(extra_args: &[String]) -> Result<(), String> {
    match spawn_pkexec_elevated_self_and_wait_ready(extra_args, Duration::from_secs(120)) {
        ElevateOutcome::Launched => Ok(()),
        ElevateOutcome::Cancelled => Err("已取消管理员授权".to_string()),
        ElevateOutcome::Failed(msg) => Err(msg),
    }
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
        let home_opt = resolve_elevating_desktop_user()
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

    #[test]
    fn elevate_handshake_returns_launched_when_child_signals_ready_and_stays_alive() {
        let dir = Path::new(".tmp/te-l");
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let py = "import os, socket, time; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(os.environ['ANYMACFS_ELEVATE_READY_SOCK']); s.sendall(b'ok'); s.close(); time.sleep(1)";
        let args = vec![
            OsString::from("run"),
            OsString::from("python"),
            OsString::from("-c"),
            OsString::from(py),
        ];
        let start = Instant::now();
        let out = spawn_elevated_with_program_and_wait_ready(
            Path::new("uv"),
            &args,
            dir,
            Duration::from_secs(5),
            "test",
        );
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(out, ElevateOutcome::Launched);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn elevate_handshake_returns_cancelled_on_exit_126() {
        let dir = Path::new(".tmp/te-c");
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let args = vec![OsString::from("-c"), OsString::from("exit 126")];
        let out = spawn_elevated_with_program_and_wait_ready(
            Path::new("sh"),
            &args,
            dir,
            Duration::from_secs(5),
            "test",
        );
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(out, ElevateOutcome::Cancelled);
    }

    #[test]
    fn elevate_handshake_returns_failed_with_stderr_on_nonzero_exit() {
        let dir = Path::new(".tmp/te-f");
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let args = vec![OsString::from("-c"), OsString::from("echo boom >&2; exit 1")];
        let out = spawn_elevated_with_program_and_wait_ready(
            Path::new("sh"),
            &args,
            dir,
            Duration::from_secs(5),
            "test",
        );
        let _ = std::fs::remove_dir_all(dir);
        match out {
            ElevateOutcome::Failed(msg) => assert!(msg.contains("boom"), "got: {msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn redirect_pipe_fd_to_devnull_heals_broken_pipe_and_ignores_regular_file() {
        use std::os::fd::AsRawFd;

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        unsafe { libc::close(read_fd) };

        let rc = unsafe { libc::write(write_fd, b"x".as_ptr().cast(), 1) };
        assert_eq!(rc, -1);
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::BrokenPipe
        );

        assert!(redirect_pipe_fd_to_devnull(write_fd));
        let rc_after = unsafe { libc::write(write_fd, b"x".as_ptr().cast(), 1) };
        assert_eq!(rc_after, 1);
        unsafe { libc::close(write_fd) };

        let tmp = Path::new(".tmp/te-devnull-test");
        let _ = std::fs::create_dir_all(".tmp");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(tmp)
            .unwrap();
        assert!(!redirect_pipe_fd_to_devnull(file.as_raw_fd()));
        drop(file);
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn resolve_elevate_sock_dir_never_falls_back_to_relative_dot_tmp() {
        let short_tmp = env::temp_dir();
        let dir = resolve_elevate_sock_dir_with(None, short_tmp.clone()).unwrap();
        assert!(dir.is_absolute(), "expected absolute dir, got {}", dir.display());
        assert_ne!(dir, PathBuf::from(".tmp"));
        assert!(dir.to_string_lossy().len() <= 72);

        // Overlong XDG_RUNTIME_DIR + overlong temp_dir falls back to /tmp.
        let overlong = "/".to_string() + &"a".repeat(80);
        let fallback = resolve_elevate_sock_dir_with(
            Some(&overlong),
            PathBuf::from(&overlong),
        )
        .unwrap();
        assert_eq!(fallback, PathBuf::from("/tmp"));
    }
}
}
