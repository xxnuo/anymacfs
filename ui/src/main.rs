#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;

#[cfg(target_os = "linux")]
struct DesktopArgs {
    api_url: String,
    #[cfg_attr(not(feature = "native-engine"), allow(dead_code))]
    has_explicit_api_url: bool,
    token: Option<String>,
    #[cfg(not(feature = "native-engine"))]
    no_spawn_backend: bool,
    tray_minimized: bool,
    exit_after_ms: Option<u64>,
    #[cfg_attr(not(feature = "native-engine"), allow(dead_code))]
    no_elevate: bool,
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
struct BackendChildGuard(Option<std::process::Child>);

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
impl Drop for BackendChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        let pid = child.id();
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(target_os = "linux")]
fn parse_args() -> DesktopArgs {
    let env_api_url = std::env::var("ANYMACFS_API_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut has_explicit_api_url = env_api_url.is_some();
    let mut api_url = env_api_url.unwrap_or_else(|| "http://127.0.0.1:8080".to_owned());
    let mut token = std::env::var("ANYMACFS_API_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    #[cfg(not(feature = "native-engine"))]
    let mut no_spawn_backend = false;
    let mut tray_minimized = false;
    let mut exit_after_ms = std::env::var("ANYMACFS_DESKTOP_EXIT_AFTER_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);
    let mut no_elevate = std::env::var("ANYMACFS_NO_ELEVATE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|s| matches!(s.as_str(), "1" | "true" | "yes" | "on"));

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--api-url=") {
            if !val.trim().is_empty() {
                api_url = val.trim().to_owned();
                has_explicit_api_url = true;
            }
        } else if arg == "--api-url" {
            if let Some(val) = args.next()
                && !val.trim().is_empty()
            {
                api_url = val.trim().to_owned();
                has_explicit_api_url = true;
            }
        } else if let Some(val) = arg.strip_prefix("--token=") {
            let trimmed = val.trim();
            token = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        } else if arg == "--token" {
            if let Some(val) = args.next() {
                let trimmed = val.trim();
                token = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                };
            }
        } else if arg == "--no-spawn-backend" {
            #[cfg(not(feature = "native-engine"))]
            {
                no_spawn_backend = true;
            }
        } else if arg == "--tray" || arg == "--minimized" {
            tray_minimized = true;
        } else if arg == "--no-elevate" {
            no_elevate = true;
        } else if let Some(val) = arg.strip_prefix("--exit-after-ms=") {
            exit_after_ms = val.trim().parse::<u64>().ok().filter(|&v| v > 0);
        } else if arg == "--exit-after-ms" {
            if let Some(val) = args.next() {
                exit_after_ms = val.trim().parse::<u64>().ok().filter(|&v| v > 0);
            }
        }
    }

    DesktopArgs {
        api_url: anymacfs_ui::api::normalize_api_base(&api_url),
        has_explicit_api_url,
        token,
        #[cfg(not(feature = "native-engine"))]
        no_spawn_backend,
        tray_minimized,
        exit_after_ms,
        no_elevate,
    }
}

#[cfg(all(target_os = "linux", feature = "native-engine"))]
#[allow(clippy::too_many_arguments)]
fn should_auto_elevate_on_startup(
    euid: u32,
    has_explicit_api_url: bool,
    has_ipc_fd: bool,
    no_elevate: bool,
    has_exit_after_ms: bool,
    is_container: bool,
    can_pkexec: bool,
    has_gui: bool,
) -> bool {
    euid != 0
        && !has_explicit_api_url
        && !has_ipc_fd
        && !no_elevate
        && !has_exit_after_ms
        && !is_container
        && can_pkexec
        && has_gui
}

#[cfg(all(target_os = "linux", feature = "native-engine"))]
fn effective_uid_from_proc() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let mut cols = rest.split_whitespace();
                let _real = cols.next();
                if let Some(effective) = cols.next()
                    && let Ok(uid) = effective.parse::<u32>()
                {
                    return uid;
                }
            }
        }
    }
    1000
}

#[cfg(all(target_os = "linux", feature = "native-engine"))]
mod native_glue {
    use std::ffi::OsString;
    use std::os::unix::io::RawFd;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};

    use anymacfs::{InProcessRequest, IpcEngineClient, NativeEngineHandle};
    use anymacfs_ui::backend::{BackendReply, NativeBackend};

    const CLI_SUBCOMMANDS: &[&str] = &[
        "mount",
        "unmount",
        "list",
        "status",
        "shell",
        "bench",
        "cache",
        "probe",
        "web",
        "serve",
        "app",
        "__internal-zstd",
    ];

    const VALUE_FLAGS: &[&str] = &[
        "--cache-dir",
        "--assets-dir",
        "--idle-timeout",
        "--api-url",
        "--token",
        "--exit-after-ms",
    ];

    pub const IPC_FD_ENV: &str = "ANYMACFS_IPC_FD";

    pub fn build_cli_delegation_args(args: &[OsString]) -> Option<Vec<OsString>> {
        if args.len() <= 1 {
            return None;
        }
        let mut delegate = false;
        let mut has_web_cmd = false;
        let mut first_positional: Option<String> = None;
        let mut skip_next = false;

        for raw in &args[1..] {
            if skip_next {
                skip_next = false;
                continue;
            }
            let s = raw.to_string_lossy();
            if s == "--" {
                break;
            }
            if matches!(
                s.as_ref(),
                "--help" | "-h" | "--version" | "-V" | "--headless" | "--server"
            ) {
                delegate = true;
                continue;
            }
            if VALUE_FLAGS.contains(&s.as_ref()) {
                skip_next = true;
                continue;
            }
            if s.starts_with('-') {
                continue;
            }
            if first_positional.is_none() {
                if matches!(s.as_ref(), "web" | "serve" | "app") {
                    has_web_cmd = true;
                }
                if CLI_SUBCOMMANDS.contains(&s.as_ref()) {
                    delegate = true;
                }
                first_positional = Some(s.into_owned());
            }
        }

        if !delegate {
            return None;
        }

        let mut out = Vec::with_capacity(args.len());
        out.push(args[0].clone());
        let mut inserted_web = has_web_cmd;
        for raw in &args[1..] {
            let s = raw.to_string_lossy();
            if s == "--headless" || s == "--server" {
                if !inserted_web {
                    out.push(OsString::from("web"));
                    inserted_web = true;
                }
                continue;
            }
            out.push(raw.clone());
        }
        Some(out)
    }

    pub struct InProcessBackend {
        handle: RwLock<Option<NativeEngineHandle>>,
    }

    impl InProcessBackend {
        pub fn new(handle: NativeEngineHandle) -> Self {
            Self {
                handle: RwLock::new(Some(handle)),
            }
        }
    }

    impl NativeBackend for InProcessBackend {
        fn request(
            &self,
            method: &str,
            path_and_query: &str,
            body: Vec<u8>,
        ) -> Result<BackendReply, String> {
            let guard = self
                .handle
                .read()
                .map_err(|_| "引擎状态锁异常".to_owned())?;
            let Some(handle) = guard.as_ref() else {
                return Err("引擎已关闭".to_owned());
            };
            let reply = handle.call_in_process_sync(InProcessRequest {
                method: method.to_owned(),
                path_and_query: path_and_query.to_owned(),
                body,
            });
            Ok(BackendReply {
                status: reply.status,
                content_type: reply.content_type,
                body: reply.body,
            })
        }

        fn import_local_file(&self, local_src: &str, finder_dir: &str) -> Result<String, String> {
            let guard = self
                .handle
                .read()
                .map_err(|_| "引擎状态锁异常".to_owned())?;
            let Some(handle) = guard.as_ref() else {
                return Err("引擎已关闭".to_owned());
            };
            handle
                .import_local_file(Path::new(local_src), finder_dir)
                .map_err(|e| e.to_string())
        }

        fn export_local_file(&self, finder_path: &str, local_dest: &str) -> Result<u64, String> {
            let guard = self
                .handle
                .read()
                .map_err(|_| "引擎状态锁异常".to_owned())?;
            let Some(handle) = guard.as_ref() else {
                return Err("引擎已关闭".to_owned());
            };
            handle
                .export_local_file(finder_path, Path::new(local_dest))
                .map_err(|e| e.to_string())
        }

        fn open_path(&self, path: &str) -> Result<(), String> {
            anymacfs::desktop::open_in_desktop_session(path)
        }

        fn shutdown(&self) {
            let handle = self.handle.write().ok().and_then(|mut slot| slot.take());
            if let Some(h) = handle {
                h.shutdown();
            }
        }
    }

    pub struct IpcBackend {
        client: Arc<IpcEngineClient>,
        shutdown_done: AtomicBool,
    }

    impl IpcBackend {
        pub fn new(client: Arc<IpcEngineClient>) -> Self {
            Self {
                client,
                shutdown_done: AtomicBool::new(false),
            }
        }
    }

    impl NativeBackend for IpcBackend {
        fn request(
            &self,
            method: &str,
            path_and_query: &str,
            body: Vec<u8>,
        ) -> Result<BackendReply, String> {
            let reply = self
                .client
                .call_sync(InProcessRequest {
                    method: method.to_owned(),
                    path_and_query: path_and_query.to_owned(),
                    body,
                })
                .map_err(|e| e.to_string())?;
            Ok(BackendReply {
                status: reply.status,
                content_type: reply.content_type,
                body: reply.body,
            })
        }

        fn import_local_file(&self, local_src: &str, finder_dir: &str) -> Result<String, String> {
            self.client
                .import_local_file(Path::new(local_src), finder_dir)
                .map_err(|e| e.to_string())
        }

        fn export_local_file(&self, finder_path: &str, local_dest: &str) -> Result<u64, String> {
            self.client
                .export_local_file(finder_path, Path::new(local_dest))
                .map_err(|e| e.to_string())
        }

        fn open_path(&self, path: &str) -> Result<(), String> {
            anymacfs::desktop::open_in_desktop_session(path)
        }

        fn shutdown(&self) {
            if !self.shutdown_done.swap(true, Ordering::SeqCst) {
                let _ = self.client.shutdown();
            }
        }
    }

    pub fn parse_ipc_fd_env() -> Option<Result<RawFd, String>> {
        let raw = std::env::var(IPC_FD_ENV).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(
            trimmed
                .parse::<RawFd>()
                .ok()
                .filter(|&fd| fd >= 0)
                .ok_or_else(|| format!("无效的 {IPC_FD_ENV} 值: {trimmed}")),
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn to_os(items: &[&str]) -> Vec<OsString> {
            items.iter().map(OsString::from).collect()
        }

        #[test]
        fn cli_delegation_detects_subcommands_and_flags() {
            assert_eq!(build_cli_delegation_args(&to_os(&["anymacfs"])), None);
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--tray"])),
                None
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&[
                    "anymacfs",
                    "--api-url",
                    "http://127.0.0.1:8080",
                    "--minimized"
                ])),
                None
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "list", "--json"])),
                Some(to_os(&["anymacfs", "list", "--json"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--debug", "mount", "/dev/sdb"])),
                Some(to_os(&["anymacfs", "--debug", "mount", "/dev/sdb"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&[
                    "anymacfs",
                    "--headless",
                    "--no-open",
                    "--port",
                    "18090"
                ])),
                Some(to_os(&["anymacfs", "web", "--no-open", "--port", "18090"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--server", "web"])),
                Some(to_os(&["anymacfs", "web"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--help"])),
                Some(to_os(&["anymacfs", "--help"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "-V"])),
                Some(to_os(&["anymacfs", "-V"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "__internal-zstd", "--compress", "a"])),
                Some(to_os(&["anymacfs", "__internal-zstd", "--compress", "a"]))
            );
        }

        #[test]
        fn ipc_backend_roundtrips_over_socketpair() {
            use std::os::unix::net::UnixStream;

            let (parent, child) = UnixStream::pair().expect("socketpair");
            let server = std::thread::spawn(move || {
                let handle = NativeEngineHandle::start().expect("start native engine");
                anymacfs::serve_ipc_stream(handle, parent).expect("serve ipc stream");
            });

            let client = Arc::new(IpcEngineClient::from_stream(child));
            let backend = IpcBackend::new(client);

            let health = backend
                .request("GET", "/api/v1/health", Vec::new())
                .expect("health request");
            assert_eq!(health.status, 200);
            let json: serde_json::Value =
                serde_json::from_slice(&health.body).expect("health json");
            assert_eq!(json.get("ok").and_then(|v| v.as_bool()), Some(true));

            let status = backend
                .request("GET", "/api/v1/status", Vec::new())
                .expect("status request");
            assert_eq!(status.status, 200);
            let sjson: serde_json::Value =
                serde_json::from_slice(&status.body).expect("status json");
            assert_eq!(
                sjson.get("idle_timeout_secs").and_then(|v| v.as_u64()),
                Some(300)
            );

            backend.shutdown();
            backend.shutdown();
            server.join().expect("ipc server thread");
        }

        #[test]
        fn auto_elevate_startup_policy_checks_all_guards() {
            use crate::should_auto_elevate_on_startup;
            assert!(should_auto_elevate_on_startup(
                1000, false, false, false, false, false, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                0, false, false, false, false, false, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, true, false, false, false, false, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, false, true, false, false, false, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, false, false, true, false, false, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, false, false, false, true, false, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, false, false, false, false, true, true, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, false, false, false, false, false, false, true
            ));
            assert!(!should_auto_elevate_on_startup(
                1000, false, false, false, false, false, true, false
            ));
        }
    }
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
fn parse_loopback_host_port(api_url: &str) -> Option<(String, u16)> {
    let without_scheme = api_url
        .strip_prefix("http://")
        .or_else(|| api_url.strip_prefix("https://"))
        .unwrap_or(api_url);
    let authority = without_scheme.split(['/', '?', '#']).next()?;
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(8080);
        return (host == "::1").then(|| (host.to_owned(), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 8080),
    };
    let is_loopback = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost");
    is_loopback.then(|| (host.to_owned(), port))
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
fn is_backend_reachable(host: &str, port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let timeout = std::time::Duration::from_millis(150);
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
fn is_effective_root() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut cols = rest.split_whitespace();
            let _real = cols.next();
            if let Some(effective) = cols.next() {
                return effective == "0";
            }
        }
    }
    false
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
fn can_rw_device(path: &str) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .is_ok()
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
fn maybe_spawn_backend(args: &DesktopArgs) -> BackendChildGuard {
    if args.no_spawn_backend {
        return BackendChildGuard(None);
    }
    let Some((host, port)) = parse_loopback_host_port(&args.api_url) else {
        return BackendChildGuard(None);
    };
    if is_backend_reachable(&host, port) {
        return BackendChildGuard(None);
    }
    let Ok(exe) = std::env::current_exe() else {
        return BackendChildGuard(None);
    };
    let Some(exe_dir) = exe.parent() else {
        return BackendChildGuard(None);
    };
    let backend_bin = exe_dir.join("anymacfs");
    if backend_bin == exe || !backend_bin.is_file() {
        return BackendChildGuard(None);
    }
    if !(is_effective_root() || (can_rw_device("/dev/kvm") && can_rw_device("/dev/fuse"))) {
        return BackendChildGuard(None);
    }
    let child = std::process::Command::new(&backend_bin)
        .args(["web", "--no-open", "--port", &port.to_string()])
        .stdin(std::process::Stdio::null())
        .spawn()
        .ok();
    BackendChildGuard(child)
}

#[cfg(target_os = "linux")]
fn install_linux_popup_css_reset() {
    gtk4::glib::idle_add_local_once(|| {
        if let Some(display) = gtk4::gdk::Display::default() {
            let provider = gtk4::CssProvider::new();
            provider.load_from_string(
                "popover.nsh-popup, popover.nsh-popup > contents {
                    background: none;
                    background-color: transparent;
                    background-image: none;
                    border: none;
                    border-radius: 0;
                    box-shadow: none;
                    margin: 0;
                    padding: 0;
                    min-width: 0;
                    min-height: 0;
                }
                popover.nsh-popup > arrow { min-width: 0; min-height: 0; }",
            );
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_USER + 1,
            );
        }
    });
}

#[cfg(all(target_os = "linux", not(feature = "native-engine")))]
static BACKEND_GUARD: std::sync::Mutex<Option<BackendChildGuard>> = std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
fn release_backend_guard() {
    #[cfg(not(feature = "native-engine"))]
    if let Ok(mut slot) = BACKEND_GUARD.lock() {
        drop(slot.take());
    }
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    #[cfg(feature = "native-engine")]
    {
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if let Some(cli_args) = native_glue::build_cli_delegation_args(&raw_args) {
            return match anymacfs::run_cli_from_iter(cli_args) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("Error: {e:#}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
    }

    env_logger::init();
    let args = parse_args();
    if args.tray_minimized {
        anymacfs_ui::backend::set_startup_minimized(true);
    }

    #[cfg(feature = "native-engine")]
    {
        use anymacfs_ui::backend::NativeBackend as _;
        if args.has_explicit_api_url {
            anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        } else if let Some(fd_res) = native_glue::parse_ipc_fd_env() {
            let fd = match fd_res {
                Ok(fd) => fd,
                Err(msg) => {
                    eprintln!("Error: {msg}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            let client = std::sync::Arc::new(unsafe { anymacfs::IpcEngineClient::from_raw_fd(fd) });
            let backend = std::sync::Arc::new(native_glue::IpcBackend::new(client));
            let hook_backend = std::sync::Arc::clone(&backend);
            anymacfs_ui::backend::register_native_backend(backend);
            anymacfs_ui::backend::set_quit_hook(move || {
                hook_backend.shutdown();
            });
        } else if let Some(session) = anymacfs::desktop::should_split_sudo_desktop_session() {
            let handle = match anymacfs::NativeEngineHandle::start() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("Error: 启动内置引擎失败: {e:#}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("Error: 获取当前可执行文件路径失败: {e}");
                    handle.shutdown();
                    return std::process::ExitCode::FAILURE;
                }
            };
            let ui_args: Vec<String> = std::env::args().skip(1).collect();
            let (mut child, parent_stream) = match anymacfs::spawn_sudo_ui_child(
                &session,
                &exe,
                &ui_args,
                native_glue::IPC_FD_ENV,
            ) {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("Error: 启动桌面用户会话界面进程失败: {e:#}");
                    handle.shutdown();
                    return std::process::ExitCode::FAILURE;
                }
            };
            anymacfs::desktop::notify_elevate_ready_from_env();
            if let Err(e) = anymacfs::serve_ipc_stream(handle, parent_stream) {
                eprintln!("Warning: IPC 引擎通道异常结束: {e:#}");
            }
            return match child.wait() {
                Ok(status) => {
                    let code = status.code().unwrap_or(1).clamp(0, 255) as u8;
                    std::process::ExitCode::from(code)
                }
                Err(e) => {
                    eprintln!("Error: 等待界面子进程失败: {e}");
                    std::process::ExitCode::FAILURE
                }
            };
        } else {
            if should_auto_elevate_on_startup(
                effective_uid_from_proc(),
                args.has_explicit_api_url,
                false,
                args.no_elevate,
                args.exit_after_ms.is_some(),
                anymacfs::is_container_env(),
                anymacfs::desktop::can_elevate_via_pkexec(),
                anymacfs::has_desktop_gui_session(),
            ) {
                let forward_args: Vec<String> = std::env::args().skip(1).collect();
                match anymacfs::desktop::spawn_pkexec_elevated_self_and_wait_ready(
                    &forward_args,
                    std::time::Duration::from_secs(120),
                ) {
                    anymacfs::desktop::ElevateOutcome::Launched => {
                        return std::process::ExitCode::SUCCESS;
                    }
                    anymacfs::desktop::ElevateOutcome::Cancelled => {
                        eprintln!("Info: 已取消管理员授权，将以普通用户模式继续启动");
                    }
                    anymacfs::desktop::ElevateOutcome::Failed(err) => {
                        eprintln!("Warning: 自动申请管理员权限失败，将以普通用户模式继续启动: {err}");
                    }
                }
            }
            let handle = match anymacfs::NativeEngineHandle::start() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("Error: 启动内置引擎失败: {e:#}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            anymacfs::desktop::notify_elevate_ready_from_env();
            let backend = std::sync::Arc::new(native_glue::InProcessBackend::new(handle));
            let hook_backend = std::sync::Arc::clone(&backend);
            anymacfs_ui::backend::register_native_backend(backend);
            anymacfs_ui::backend::set_quit_hook(move || {
                hook_backend.shutdown();
            });
        }
    }

    #[cfg(not(feature = "native-engine"))]
    {
        anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        let guard = maybe_spawn_backend(&args);
        if let Ok(mut slot) = BACKEND_GUARD.lock() {
            *slot = Some(guard);
        }
    }

    install_linux_popup_css_reset();
    if let Some(ms) = args.exit_after_ms {
        gtk4::glib::timeout_add_local_once(std::time::Duration::from_millis(ms), || {
            anymacfs_ui::backend::run_quit_hook();
            release_backend_guard();
            std::process::exit(0);
        });
    }

    let exit = platform::run_app(
        platform::AppSource::Rust(nsh_wpui::with_fonts(
            platform::Root::of::<anymacfs_ui::AnymacfsApp>(),
        )),
        platform::AppOptions {
            title: "AnyMacFS".to_owned(),
            app_id: "io.anymacfs.ui".to_owned(),
            size: (1060, 680),
            appearance: nsh_core::platform::Appearance::Dark,
            ..Default::default()
        },
    );
    anymacfs_ui::backend::run_quit_hook();
    release_backend_guard();
    std::process::Termination::report(exit)
}

#[cfg(not(target_os = "linux"))]
compile_error!("Run anymacfs desktop binary on Linux; use `nsh package --target web` for Web.");
