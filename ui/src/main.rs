#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;
#[cfg(target_os = "linux")]
mod tray_position;

#[cfg(any(target_os = "linux", target_os = "windows"))]
struct DesktopArgs {
    api_url: String,
    #[cfg_attr(not(feature = "native-engine"), allow(dead_code))]
    has_explicit_api_url: bool,
    token: Option<String>,
    #[cfg(all(target_os = "linux", not(feature = "native-engine")))]
    no_spawn_backend: bool,
    tray_minimized: bool,
    exit_after_ms: Option<u64>,
    #[cfg_attr(not(all(target_os = "windows", feature = "native-engine")), allow(dead_code))]
    elevate_wait_pid: Option<u32>,
    #[cfg(target_os = "linux")]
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

#[cfg(any(target_os = "linux", target_os = "windows"))]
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
    #[cfg(all(target_os = "linux", not(feature = "native-engine")))]
    let mut no_spawn_backend = false;
    let mut tray_minimized = false;
    let mut exit_after_ms = std::env::var("ANYMACFS_DESKTOP_EXIT_AFTER_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);
    let mut elevate_wait_pid = std::env::var("ANYMACFS_ELEVATE_WAIT_PID")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v > 0);
    #[cfg(target_os = "linux")]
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
            #[cfg(all(target_os = "linux", not(feature = "native-engine")))]
            {
                no_spawn_backend = true;
            }
        } else if arg == "--tray" || arg == "--minimized" {
            tray_minimized = true;
        } else if arg == "--no-elevate" {
            #[cfg(target_os = "linux")]
            {
                no_elevate = true;
            }
        } else if let Some(val) = arg.strip_prefix("--exit-after-ms=") {
            exit_after_ms = val.trim().parse::<u64>().ok().filter(|&v| v > 0);
        } else if arg == "--exit-after-ms" {
            if let Some(val) = args.next() {
                exit_after_ms = val.trim().parse::<u64>().ok().filter(|&v| v > 0);
            }
        } else if let Some(val) = arg.strip_prefix("--elevate-wait-pid=") {
            elevate_wait_pid = val.trim().parse::<u32>().ok().filter(|&v| v > 0);
        } else if arg == "--elevate-wait-pid" {
            if let Some(val) = args.next() {
                elevate_wait_pid = val.trim().parse::<u32>().ok().filter(|&v| v > 0);
            }
        }
    }

    DesktopArgs {
        api_url: anymacfs_ui::api::normalize_api_base(&api_url),
        has_explicit_api_url,
        token,
        #[cfg(all(target_os = "linux", not(feature = "native-engine")))]
        no_spawn_backend,
        tray_minimized,
        exit_after_ms,
        elevate_wait_pid,
        #[cfg(target_os = "linux")]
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
fn is_elevate_takeover_value(val: Option<&std::ffi::OsStr>) -> bool {
    val.is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

#[cfg(all(target_os = "linux", feature = "native-engine"))]
fn is_elevate_takeover_process() -> bool {
    let raw = std::env::var_os(anymacfs::desktop::ELEVATE_READY_SOCK_ENV);
    is_elevate_takeover_value(raw.as_deref())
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

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "native-engine"))]
mod native_glue {
    use std::ffi::OsString;
    #[cfg(target_os = "linux")]
    use std::os::unix::io::RawFd;
    #[cfg(target_os = "linux")]
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(target_os = "linux")]
    use std::sync::Arc;
    use std::sync::RwLock;

    #[cfg(target_os = "linux")]
    use anymacfs::IpcEngineClient;
    use anymacfs::{InProcessRequest, NativeEngineHandle};
    use anymacfs_ui::backend::{BackendReply, NativeBackend};

    const DESKTOP_BOOL_FLAGS: &[&str] = &[
        "--tray",
        "--minimized",
        "--no-elevate",
        "--no-spawn-backend",
    ];

    const DESKTOP_VALUE_FLAGS: &[&str] = &[
        "--api-url",
        "--token",
        "--exit-after-ms",
        "--elevate-wait-pid",
    ];

    #[cfg(target_os = "linux")]
    pub const IPC_FD_ENV: &str = "ANYMACFS_IPC_FD";

    pub fn build_cli_delegation_args(args: &[OsString]) -> Option<Vec<OsString>> {
        if args.len() <= 1 {
            return None;
        }
        let mut delegate = false;
        let mut has_web_cmd = false;
        let mut idx = 1;

        while idx < args.len() {
            let s = args[idx].to_string_lossy();
            if s == "--" {
                delegate = true;
                break;
            }
            if DESKTOP_BOOL_FLAGS.contains(&s.as_ref()) {
                idx += 1;
                continue;
            }
            if DESKTOP_VALUE_FLAGS.contains(&s.as_ref()) {
                if idx + 1 >= args.len() {
                    delegate = true;
                    break;
                }
                idx += 2;
                continue;
            }
            if let Some((flag, val)) = s.split_once('=')
                && DESKTOP_VALUE_FLAGS.contains(&flag)
                && !val.is_empty()
            {
                idx += 1;
                continue;
            }
            if matches!(s.as_ref(), "web") {
                has_web_cmd = true;
            }
            delegate = true;
            idx += 1;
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

    #[cfg(target_os = "linux")]
    pub struct IpcBackend {
        client: Arc<IpcEngineClient>,
        shutdown_done: AtomicBool,
    }

    #[cfg(target_os = "linux")]
    impl IpcBackend {
        pub fn new(client: Arc<IpcEngineClient>) -> Self {
            Self {
                client,
                shutdown_done: AtomicBool::new(false),
            }
        }
    }

    #[cfg(target_os = "linux")]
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

        fn open_path(&self, path: &str) -> Result<(), String> {
            anymacfs::desktop::open_in_desktop_session(path)
        }

        fn shutdown(&self) {
            if !self.shutdown_done.swap(true, Ordering::SeqCst) {
                let _ = self.client.shutdown();
            }
        }
    }

    #[cfg(target_os = "linux")]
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
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--no-elevate"])),
                None
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--elevate-wait-pid=4321"])),
                None
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&[
                    "anymacfs",
                    "--elevate-wait-pid",
                    "4321",
                    "--tray"
                ])),
                None
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "disks"])),
                Some(to_os(&["anymacfs", "disks"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "/dev/sdb"])),
                Some(to_os(&["anymacfs", "/dev/sdb"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "--unknown"])),
                Some(to_os(&["anymacfs", "--unknown"]))
            );
        }

        #[cfg(target_os = "linux")]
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
            assert!(
                sjson
                    .pointer("/resources/memory_rss_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    > 0
            );
            assert!(
                sjson
                    .pointer("/resources/process_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    >= 1
            );

            backend.shutdown();
            backend.shutdown();
            server.join().expect("ipc server thread");
        }

        #[cfg(target_os = "linux")]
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
                popover.nsh-popup > arrow { min-width: 0; min-height: 0; }
                windowcontrols.nsh-on-dark, windowcontrols.nsh-on-light {
                    border-spacing: 4px;
                }
                windowcontrols.nsh-on-dark button, windowcontrols.nsh-on-light button,
                windowcontrols.nsh-on-dark button:backdrop, windowcontrols.nsh-on-light button:backdrop {
                    background: none;
                    background-color: transparent;
                    background-image: none;
                    border: none;
                    box-shadow: none;
                    outline: none;
                    min-width: 28px;
                    min-height: 28px;
                    padding: 0;
                    border-radius: 0;
                }
                windowcontrols.nsh-on-dark button { color: rgba(255, 255, 255, 0.85); }
                windowcontrols.nsh-on-dark button:backdrop { color: rgba(255, 255, 255, 0.45); }
                windowcontrols.nsh-on-dark button:hover { background-color: rgba(255, 255, 255, 0.14); color: #ffffff; }
                windowcontrols.nsh-on-dark button:active { background-color: rgba(255, 255, 255, 0.22); color: #ffffff; }
                windowcontrols.nsh-on-dark button.close:hover { background-color: #f04438; color: #ffffff; }
                windowcontrols.nsh-on-dark button.close:active { background-color: #d92d20; color: #ffffff; }
                windowcontrols.nsh-on-light button { color: rgba(0, 0, 0, 0.85); }
                windowcontrols.nsh-on-light button:backdrop { color: rgba(0, 0, 0, 0.45); }
                windowcontrols.nsh-on-light button:hover { background-color: rgba(0, 0, 0, 0.08); color: #000000; }
                windowcontrols.nsh-on-light button:active { background-color: rgba(0, 0, 0, 0.14); color: #000000; }
                windowcontrols.nsh-on-light button.close:hover { background-color: #e51400; color: #ffffff; }
                windowcontrols.nsh-on-light button.close:active { background-color: #c50f00; color: #ffffff; }",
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
mod single_instance {
    use std::fs::{File, OpenOptions, TryLockError};
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    const LOCK_FILE_NAME: &str = "desktop.lock";
    const SOCK_FILE_NAME: &str = "desktop.sock";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ActivateProbe {
        Activated,
        Starting,
        NotRunning,
    }

    #[derive(Debug)]
    pub enum AcquireError {
        AlreadyRunning(ActivateProbe),
        Io(std::io::Error),
    }

    pub struct SingleInstanceGuard {
        sock_path: PathBuf,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
        _lock_file: File,
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.sock_path);
            let _ = std::fs::remove_file(&self.sock_path);
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn should_enforce_single_instance(
        has_exit_after_ms: bool,
        has_explicit_api_url: bool,
    ) -> bool {
        let allow_multi = std::env::var("ANYMACFS_ALLOW_MULTI_INSTANCE")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .is_some_and(|s| matches!(s.as_str(), "1" | "true" | "yes" | "on"));
        !allow_multi && !has_exit_after_ms && !has_explicit_api_url
    }

    pub fn resolve_single_instance_dir(runtime_dir_override: Option<&str>) -> Option<PathBuf> {
        if let Some(dir) = runtime_dir_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(PathBuf::from(dir).join("anymacfs"));
        }
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
                return Some(PathBuf::from(trimmed).join("anymacfs"));
            }
        }
        let is_root = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines().find_map(|line| {
                    let rest = line.strip_prefix("Uid:")?;
                    let mut cols = rest.split_whitespace();
                    let _real = cols.next();
                    cols.next().map(|eff| eff == "0")
                })
            })
            .unwrap_or(false);
        if is_root && Path::new("/run").is_dir() {
            return Some(PathBuf::from("/run/anymacfs"));
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed).join(".cache").join("anymacfs"));
            }
        }
        None
    }

    fn send_activate_command(sock_path: &Path, show_tray: bool) -> bool {
        let Ok(mut stream) = UnixStream::connect(sock_path) else {
            return false;
        };
        let timeout = Some(Duration::from_millis(500));
        let _ = stream.set_read_timeout(timeout);
        let _ = stream.set_write_timeout(timeout);
        let cmd = if show_tray { b"TRAY\n" } else { b"SHOW\n" };
        if stream.write_all(cmd).is_err() {
            return false;
        }
        let mut buf = [0u8; 16];
        match stream.read(&mut buf) {
            Ok(n) if n > 0 => buf[..n].starts_with(b"OK"),
            _ => false,
        }
    }

    fn wait_for_existing_socket(sock_path: &Path, show_tray: bool) -> ActivateProbe {
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if send_activate_command(sock_path, show_tray) {
                return ActivateProbe::Activated;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        ActivateProbe::Starting
    }

    /// Waits up to `timeout` for the outgoing instance to release `desktop.lock`
    /// during an elevation handover so the new elevated instance does not collide
    /// with the exiting unprivileged process.
    #[cfg_attr(not(feature = "native-engine"), allow(dead_code))]
    pub fn wait_for_single_instance_release(dir: &Path, timeout: Duration) -> bool {
        let lock_path = dir.join(LOCK_FILE_NAME);
        let deadline = Instant::now() + timeout;
        loop {
            match OpenOptions::new().read(true).write(true).open(&lock_path) {
                Ok(file) => match file.try_lock() {
                    Ok(()) => {
                        drop(file);
                        return true;
                    }
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Error(_)) => return true,
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
                Err(_) => return true,
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    pub fn try_activate_existing(
        dir: &Path,
        show_tray: bool,
        allow_create_lock: bool,
    ) -> ActivateProbe {
        let sock_path = dir.join(SOCK_FILE_NAME);
        if send_activate_command(&sock_path, show_tray) {
            return ActivateProbe::Activated;
        }
        let lock_path = dir.join(LOCK_FILE_NAME);
        let file_res = if allow_create_lock {
            let _ = std::fs::create_dir_all(dir);
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
        } else {
            OpenOptions::new().read(true).write(true).open(&lock_path)
        };
        let Ok(file) = file_res else {
            return ActivateProbe::NotRunning;
        };
        match file.try_lock() {
            Ok(()) => {
                drop(file);
                ActivateProbe::NotRunning
            }
            Err(TryLockError::WouldBlock) => wait_for_existing_socket(&sock_path, show_tray),
            Err(TryLockError::Error(_)) => ActivateProbe::NotRunning,
        }
    }

    pub fn acquire_single_instance(
        dir: &Path,
        show_tray: bool,
    ) -> Result<SingleInstanceGuard, AcquireError> {
        acquire_single_instance_with(dir, show_tray, |tray| {
            anymacfs_ui::backend::request_window_activate(tray);
            gtk4::glib::MainContext::default().invoke(move || present_existing_gtk_windows(tray));
        })
    }

    fn acquire_single_instance_with<F>(
        dir: &Path,
        show_tray: bool,
        on_activate: F,
    ) -> Result<SingleInstanceGuard, AcquireError>
    where
        F: Fn(bool) + Send + 'static,
    {
        std::fs::create_dir_all(dir).map_err(AcquireError::Io)?;
        let lock_path = dir.join(LOCK_FILE_NAME);
        let sock_path = dir.join(SOCK_FILE_NAME);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(AcquireError::Io)?;

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let probe = wait_for_existing_socket(&sock_path, show_tray);
                return Err(AcquireError::AlreadyRunning(probe));
            }
            Err(TryLockError::Error(e)) => return Err(AcquireError::Io(e)),
        }

        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).map_err(AcquireError::Io)?;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("anymacfs-single-instance".to_owned())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let timeout = Some(Duration::from_millis(500));
                    let _ = stream.set_read_timeout(timeout);
                    let _ = stream.set_write_timeout(timeout);
                    let mut buf = [0u8; 32];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let msg = String::from_utf8_lossy(&buf[..n]);
                    let wants_tray = msg.trim().starts_with("TRAY");
                    on_activate(wants_tray);
                    let _ = stream.write_all(b"OK\n");
                }
            })
            .map_err(AcquireError::Io)?;

        Ok(SingleInstanceGuard {
            sock_path,
            stop,
            worker: Some(worker),
            _lock_file: lock_file,
        })
    }

    fn present_existing_gtk_windows(show_tray: bool) {
        use gtk4::prelude::{Cast, GtkWindowExt, WidgetExt};
        let target_title = if show_tray {
            anymacfs_ui::tray::TRAY_POPUP_TITLE
        } else {
            "AnyMacFS"
        };
        for widget in gtk4::Window::list_toplevels() {
            if let Ok(win) = widget.downcast::<gtk4::Window>()
                && win.title().is_some_and(|t| t == target_title)
                && win.is_visible()
            {
                win.present();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::mpsc;

        #[test]
        fn single_instance_locks_wakes_and_releases() {
            let dir = std::env::current_dir()
                .unwrap()
                .join(".tmp")
                .join(format!("single-instance-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let (tx, rx) = mpsc::channel::<bool>();

            let guard = acquire_single_instance_with(&dir, false, move |tray| {
                let _ = tx.send(tray);
            })
            .expect("first instance acquires lock");

            assert_eq!(
                try_activate_existing(&dir, true, false),
                ActivateProbe::Activated
            );
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), true);

            assert_eq!(
                try_activate_existing(&dir, false, false),
                ActivateProbe::Activated
            );
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), false);

            match acquire_single_instance_with(&dir, false, |_| {}) {
                Err(AcquireError::AlreadyRunning(ActivateProbe::Activated)) => {}
                Ok(_) => panic!("second instance must not acquire lock"),
                Err(other) => panic!("unexpected error: {other:?}"),
            }

            drop(guard);
            assert!(!dir.join(SOCK_FILE_NAME).exists());

            let _guard2 = acquire_single_instance_with(&dir, false, |_| {})
                .expect("acquire succeeds after drop");
            drop(_guard2);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn wait_for_single_instance_release_waits_for_outgoing_guard() {
            let dir = std::env::current_dir()
                .unwrap()
                .join(".tmp")
                .join(format!("single-instance-handover-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);

            let guard = acquire_single_instance_with(&dir, false, |_| {})
                .expect("outgoing instance acquires lock");
            let releaser = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                drop(guard);
            });

            assert!(wait_for_single_instance_release(
                &dir,
                Duration::from_secs(2)
            ));
            releaser.join().unwrap();

            let guard2 = acquire_single_instance_with(&dir, false, |_| {})
                .expect("elevated instance acquires lock after handover");
            drop(guard2);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[cfg(feature = "native-engine")]
        #[test]
        fn elevate_takeover_env_value_detection() {
            assert!(!super::super::is_elevate_takeover_value(None));
            assert!(!super::super::is_elevate_takeover_value(Some(
                std::ffi::OsStr::new("   ")
            )));
            assert!(super::super::is_elevate_takeover_value(Some(
                std::ffi::OsStr::new("/run/user/1000/amfs-123.sock")
            )));
        }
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

    let enforce_single_instance = single_instance::should_enforce_single_instance(
        args.exit_after_ms.is_some(),
        args.has_explicit_api_url,
    );
    let mut _single_instance_guard: Option<single_instance::SingleInstanceGuard> = None;

    #[cfg(feature = "native-engine")]
    {
        use anymacfs_ui::backend::NativeBackend as _;
        if args.has_explicit_api_url {
            anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        } else if let Some(fd_res) = native_glue::parse_ipc_fd_env() {
            if enforce_single_instance
                && let Some(dir) = single_instance::resolve_single_instance_dir(None)
            {
                match single_instance::acquire_single_instance(&dir, args.tray_minimized) {
                    Ok(guard) => _single_instance_guard = Some(guard),
                    Err(single_instance::AcquireError::AlreadyRunning(probe)) => {
                        match probe {
                            single_instance::ActivateProbe::Activated => {
                                eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                            }
                            _ => {
                                eprintln!("Info: AnyMacFS 正在启动中，请稍候");
                            }
                        }
                        return std::process::ExitCode::SUCCESS;
                    }
                    Err(single_instance::AcquireError::Io(e)) => {
                        eprintln!("Warning: 初始化单实例锁失败，继续启动: {e}");
                    }
                }
            }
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
            let is_elevate_takeover = is_elevate_takeover_process();
            let single_instance_dir = if enforce_single_instance {
                single_instance::resolve_single_instance_dir(Some(&session.runtime_dir))
            } else {
                None
            };
            if !is_elevate_takeover
                && let Some(ref dir) = single_instance_dir
            {
                match single_instance::try_activate_existing(dir, args.tray_minimized, false) {
                    single_instance::ActivateProbe::Activated => {
                        eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                        return std::process::ExitCode::SUCCESS;
                    }
                    single_instance::ActivateProbe::Starting => {
                        eprintln!("Info: AnyMacFS 正在启动中，请稍候");
                        return std::process::ExitCode::SUCCESS;
                    }
                    single_instance::ActivateProbe::NotRunning => {}
                }
            }
            anymacfs::desktop::ensure_elevated_user_cache_ownership(&session);
            let handle = match anymacfs::NativeEngineHandle::start() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("Error: 启动内置引擎失败: {e:#}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            anymacfs::desktop::ensure_elevated_user_cache_ownership(&session);
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("Error: 获取当前可执行文件路径失败: {e}");
                    handle.shutdown();
                    return std::process::ExitCode::FAILURE;
                }
            };
            if is_elevate_takeover {
                // Signal the outgoing unprivileged process to exit and release desktop.lock
                // before spawning the split UI child, avoiding single-instance lock collision.
                anymacfs::desktop::notify_elevate_ready_from_env();
                if let Some(ref dir) = single_instance_dir {
                    let _ = single_instance::wait_for_single_instance_release(
                        dir,
                        std::time::Duration::from_secs(10),
                    );
                }
            }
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
            if !is_elevate_takeover {
                anymacfs::desktop::notify_elevate_ready_from_env();
            }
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
            let is_elevate_takeover = is_elevate_takeover_process();
            let will_elevate = !is_elevate_takeover
                && should_auto_elevate_on_startup(
                    effective_uid_from_proc(),
                    args.has_explicit_api_url,
                    false,
                    args.no_elevate,
                    args.exit_after_ms.is_some(),
                    anymacfs::is_container_env(),
                    anymacfs::desktop::can_elevate_via_pkexec(),
                    anymacfs::has_desktop_gui_session(),
                );
            if !is_elevate_takeover
                && enforce_single_instance
                && let Some(dir) = single_instance::resolve_single_instance_dir(None)
            {
                if will_elevate {
                    match single_instance::try_activate_existing(&dir, args.tray_minimized, true) {
                        single_instance::ActivateProbe::Activated => {
                            eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                            return std::process::ExitCode::SUCCESS;
                        }
                        single_instance::ActivateProbe::Starting => {
                            eprintln!("Info: AnyMacFS 正在启动中，请稍候");
                            return std::process::ExitCode::SUCCESS;
                        }
                        single_instance::ActivateProbe::NotRunning => {}
                    }
                } else {
                    match single_instance::acquire_single_instance(&dir, args.tray_minimized) {
                        Ok(guard) => _single_instance_guard = Some(guard),
                        Err(single_instance::AcquireError::AlreadyRunning(probe)) => {
                            match probe {
                                single_instance::ActivateProbe::Activated => {
                                    eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                                }
                                _ => {
                                    eprintln!("Info: AnyMacFS 正在启动中，请稍候");
                                }
                            }
                            return std::process::ExitCode::SUCCESS;
                        }
                        Err(single_instance::AcquireError::Io(e)) => {
                            eprintln!("Warning: 初始化单实例锁失败，继续启动: {e}");
                        }
                    }
                }
            }
            if will_elevate {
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
                if enforce_single_instance
                    && let Some(dir) = single_instance::resolve_single_instance_dir(None)
                {
                    match single_instance::acquire_single_instance(&dir, args.tray_minimized) {
                        Ok(guard) => _single_instance_guard = Some(guard),
                        Err(single_instance::AcquireError::AlreadyRunning(_)) => {
                            eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                            return std::process::ExitCode::SUCCESS;
                        }
                        Err(single_instance::AcquireError::Io(e)) => {
                            eprintln!("Warning: 初始化单实例锁失败，继续启动: {e}");
                        }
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
            if is_elevate_takeover
                && enforce_single_instance
                && let Some(dir) = single_instance::resolve_single_instance_dir(None)
            {
                let _ = single_instance::wait_for_single_instance_release(
                    &dir,
                    std::time::Duration::from_secs(10),
                );
                match single_instance::acquire_single_instance(&dir, args.tray_minimized) {
                    Ok(guard) => _single_instance_guard = Some(guard),
                    Err(single_instance::AcquireError::AlreadyRunning(_)) => {
                        handle.shutdown();
                        eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                        return std::process::ExitCode::SUCCESS;
                    }
                    Err(single_instance::AcquireError::Io(e)) => {
                        eprintln!("Warning: 初始化单实例锁失败，继续启动: {e}");
                    }
                }
            }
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
        if enforce_single_instance
            && let Some(dir) = single_instance::resolve_single_instance_dir(None)
        {
            match single_instance::acquire_single_instance(&dir, args.tray_minimized) {
                Ok(guard) => _single_instance_guard = Some(guard),
                Err(single_instance::AcquireError::AlreadyRunning(probe)) => {
                    match probe {
                        single_instance::ActivateProbe::Activated => {
                            eprintln!("Info: AnyMacFS 已在运行，已唤醒现有窗口");
                        }
                        _ => {
                            eprintln!("Info: AnyMacFS 正在启动中，请稍候");
                        }
                    }
                    return std::process::ExitCode::SUCCESS;
                }
                Err(single_instance::AcquireError::Io(e)) => {
                    eprintln!("Warning: 初始化单实例锁失败，继续启动: {e}");
                }
            }
        }
        anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        let guard = maybe_spawn_backend(&args);
        if let Ok(mut slot) = BACKEND_GUARD.lock() {
            *slot = Some(guard);
        }
    }

    install_linux_popup_css_reset();
    tray_position::install_tray_popup_positioner();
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

#[cfg(target_os = "windows")]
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

    let allow_multi = std::env::var("ANYMACFS_ALLOW_MULTI_INSTANCE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|s| matches!(s.as_str(), "1" | "true" | "yes" | "on"));
    let single_instance =
        !allow_multi && !args.has_explicit_api_url && args.exit_after_ms.is_none();

    #[cfg(feature = "native-engine")]
    let mut _engine_mutex_guard: Option<anymacfs::desktop::WindowsInstanceMutexGuard> = None;

    #[cfg(feature = "native-engine")]
    {
        if let Some(wait_pid) = args.elevate_wait_pid {
            let exited = anymacfs::desktop::wait_for_elevate_parent_exit(
                wait_pid,
                std::time::Duration::from_secs(15),
            );
            if !exited {
                eprintln!(
                    "Warning: 等待旧进程 (PID {wait_pid}) 退出超时，继续尝试启动提权实例"
                );
            }
        }

        use anymacfs_ui::backend::NativeBackend as _;
        if args.has_explicit_api_url {
            anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        } else {
            // Confirm primary desktop instance ownership via a lightweight named Win32 mutex
            // before spinning up NativeEngineHandle so secondary launches do not start duplicate engines.
            // If this process is elevated (Administrator) and the running primary instance is
            // non-elevated, gracefully ask the old unprivileged instance to quit and take over.
            if single_instance {
                let is_elevated = anymacfs::desktop::is_privileged_user();
                let mut takeover_sent = false;
                let mut retry_deadline = if args.elevate_wait_pid.is_some() {
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(3))
                } else {
                    None
                };
                loop {
                    match anymacfs::desktop::try_acquire_engine_mutex(
                        anymacfs::desktop::ENGINE_INSTANCE_MUTEX_NAME,
                    ) {
                        Ok(Some(guard)) => {
                            _engine_mutex_guard = Some(guard);
                            break;
                        }
                        Ok(None) => {
                            if is_elevated && !takeover_sent {
                                if let Some(prev) = anymacfs::desktop::read_running_instance_info()
                                    && !prev.elevated
                                    && prev.pid != std::process::id()
                                {
                                    takeover_sent = true;
                                    eprintln!(
                                        "Info: 检测到非管理员旧实例 (PID {})，正在请求其退出并由管理员实例接管",
                                        prev.pid
                                    );
                                    let _ = anymacfs::desktop::signal_existing_instance_takeover_quit();
                                    let _ = anymacfs::desktop::wait_for_elevate_parent_exit(
                                        prev.pid,
                                        std::time::Duration::from_secs(10),
                                    );
                                    retry_deadline = Some(
                                        std::time::Instant::now()
                                            + std::time::Duration::from_secs(2),
                                    );
                                    continue;
                                }
                            }
                            if let Some(deadline) = retry_deadline
                                && std::time::Instant::now() < deadline
                            {
                                std::thread::sleep(std::time::Duration::from_millis(40));
                                continue;
                            }
                            eprintln!("Info: AnyMacFS 已在运行，正在唤醒现有主窗口");
                            let _ = anymacfs::desktop::signal_existing_instance_activate();
                            return std::process::ExitCode::SUCCESS;
                        }
                        Err(code) => {
                            eprintln!(
                                "Warning: 创建 Windows 单实例互斥锁失败 (code={code})，继续启动"
                            );
                            break;
                        }
                    }
                }
            }
            let handle = match anymacfs::NativeEngineHandle::start() {
                Ok(h) => h,
                Err(e) => {
                    let msg = format!("启动内置引擎失败: {e:#}");
                    eprintln!("Error: {msg}");
                    platform::fatal_error(&msg);
                    return std::process::ExitCode::FAILURE;
                }
            };
            let backend = std::sync::Arc::new(native_glue::InProcessBackend::new(handle));
            let hook_backend = std::sync::Arc::clone(&backend);
            anymacfs_ui::backend::register_native_backend(backend);
            anymacfs_ui::backend::set_quit_hook(move || {
                hook_backend.shutdown();
            });
            if single_instance {
                anymacfs::desktop::spawn_instance_event_listener(
                    || {
                        anymacfs_ui::backend::request_window_activate(false);
                        let _ = anymacfs::desktop::focus_own_visible_main_window("AnyMacFS");
                        std::thread::spawn(|| {
                            std::thread::sleep(std::time::Duration::from_millis(250));
                            let _ = anymacfs::desktop::focus_own_visible_main_window("AnyMacFS");
                        });
                    },
                    || {
                        eprintln!("Info: 收到管理员实例接管信号，正在安全退出当前非管理员实例");
                        anymacfs_ui::backend::run_quit_hook();
                        anymacfs::desktop::clear_running_instance_info_if_self();
                        std::process::exit(0);
                    },
                );
            }
        }
    }

    #[cfg(not(feature = "native-engine"))]
    {
        anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
    }

    if let Some(ms) = args.exit_after_ms {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            anymacfs_ui::backend::run_quit_hook();
            std::process::exit(0);
        });
    }

    // Single-instance arbitration, cross-integrity window activation, and Admin takeover are
    // managed explicitly above so secondary launches never conflict with nsh's internal mutex
    // or forcibly unhide nsh's hidden host window.
    let exit = platform::run_app(
        platform::AppSource::Rust(nsh_wpui::with_fonts(
            platform::Root::of::<anymacfs_ui::AnymacfsApp>(),
        )),
        platform::AppOptions {
            app_id: "io.anymacfs.desktop".to_owned(),
            title: "AnyMacFS".to_owned(),
            size: (1060, 720),
            single_instance: false,
            appearance: nsh_core::platform::Appearance::System,
            ..Default::default()
        },
    );
    anymacfs_ui::backend::run_quit_hook();
    std::process::Termination::report(exit)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Run anymacfs desktop binary on Linux or Windows; use `nsh package --target web` for Web.");
