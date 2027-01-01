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
        #[cfg(all(target_os = "linux", not(feature = "native-engine")))]
        no_spawn_backend,
        tray_minimized,
        exit_after_ms,
    }
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "native-engine"))]
mod native_glue {
    use std::ffi::OsString;
    use std::sync::{Arc, RwLock};

    use anymacfs::{DaemonIpcClient, InProcessRequest, NativeEngineHandle};
    use anymacfs_ui::backend::{BackendMode, BackendReply, NativeBackend};

    const DESKTOP_BOOL_FLAGS: &[&str] = &["--tray", "--minimized", "--no-spawn-backend"];
    const DESKTOP_VALUE_FLAGS: &[&str] = &["--api-url", "--token", "--exit-after-ms"];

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

    enum ActiveNativeBackend {
        Daemon(Arc<DaemonIpcClient>),
        InProcess(Option<NativeEngineHandle>),
    }

    /// Native backend wrapper that starts in Daemon IPC mode when the privileged system daemon
    /// is reachable, or falls back to an unprivileged in-process engine and supports live hot
    /// reconnection to the daemon once started — without restarting the desktop app.
    pub struct SwitchableNativeBackend {
        active: RwLock<ActiveNativeBackend>,
    }

    impl SwitchableNativeBackend {
        pub fn from_daemon(client: Arc<DaemonIpcClient>) -> Self {
            Self {
                active: RwLock::new(ActiveNativeBackend::Daemon(client)),
            }
        }

        pub fn from_in_process(handle: NativeEngineHandle) -> Self {
            Self {
                active: RwLock::new(ActiveNativeBackend::InProcess(Some(handle))),
            }
        }

        pub fn connect_or_start() -> Result<Self, String> {
            if let Some(client) = DaemonIpcClient::connect_default() {
                return Ok(Self::from_daemon(Arc::new(client)));
            }
            let handle =
                NativeEngineHandle::start().map_err(|e| format!("启动内置引擎失败: {e:#}"))?;
            Ok(Self::from_in_process(handle))
        }

        fn swap_to_daemon(&self, client: DaemonIpcClient) -> Result<(), String> {
            let new_client = Arc::new(client);
            let old = {
                let mut guard = self
                    .active
                    .write()
                    .map_err(|_| "引擎状态锁异常".to_owned())?;
                std::mem::replace(&mut *guard, ActiveNativeBackend::Daemon(new_client))
            };
            if let ActiveNativeBackend::InProcess(Some(handle)) = old {
                handle.shutdown();
            }
            Ok(())
        }

        #[cfg(test)]
        fn try_reconnect_endpoint(&self, endpoint: &str) -> Result<bool, String> {
            match DaemonIpcClient::connect_endpoint(endpoint) {
                Ok(client) => {
                    self.swap_to_daemon(client)?;
                    Ok(true)
                }
                Err(_) => Ok(false),
            }
        }
    }

    impl NativeBackend for SwitchableNativeBackend {
        fn request(
            &self,
            method: &str,
            path_and_query: &str,
            body: Vec<u8>,
        ) -> Result<BackendReply, String> {
            let daemon_client = {
                let guard = self
                    .active
                    .read()
                    .map_err(|_| "引擎状态锁异常".to_owned())?;
                match &*guard {
                    ActiveNativeBackend::Daemon(client) => Some(Arc::clone(client)),
                    ActiveNativeBackend::InProcess(Some(handle)) => {
                        let reply = handle.call_in_process_sync(InProcessRequest {
                            method: method.to_owned(),
                            path_and_query: path_and_query.to_owned(),
                            body,
                        });
                        return Ok(BackendReply {
                            status: reply.status,
                            content_type: reply.content_type,
                            body: reply.body,
                        });
                    }
                    ActiveNativeBackend::InProcess(None) => {
                        return Err("引擎已关闭".to_owned());
                    }
                }
            };

            let client = daemon_client.expect("daemon branch");
            match client.call_sync(InProcessRequest {
                method: method.to_owned(),
                path_and_query: path_and_query.to_owned(),
                body: body.clone(),
            }) {
                Ok(reply) => Ok(BackendReply {
                    status: reply.status,
                    content_type: reply.content_type,
                    body: reply.body,
                }),
                Err(first_err) => {
                    if let Some(fresh) = DaemonIpcClient::connect_default() {
                        let fresh_arc = Arc::new(fresh);
                        if let Ok(mut guard) = self.active.write() {
                            *guard = ActiveNativeBackend::Daemon(Arc::clone(&fresh_arc));
                        }
                        if let Ok(reply) = fresh_arc.call_sync(InProcessRequest {
                            method: method.to_owned(),
                            path_and_query: path_and_query.to_owned(),
                            body,
                        }) {
                            return Ok(BackendReply {
                                status: reply.status,
                                content_type: reply.content_type,
                                body: reply.body,
                            });
                        }
                    }
                    Err(first_err)
                }
            }
        }

        fn open_path(&self, path: &str) -> Result<(), String> {
            anymacfs::desktop::open_in_desktop_session(path)
        }

        fn backend_mode(&self) -> BackendMode {
            match self.active.read().ok().as_deref() {
                Some(ActiveNativeBackend::Daemon(_)) => BackendMode::Daemon,
                _ => BackendMode::InProcess,
            }
        }

        fn try_reconnect_daemon(&self) -> Result<bool, String> {
            let Some(client) = DaemonIpcClient::connect_default() else {
                return Ok(false);
            };
            self.swap_to_daemon(client)?;
            Ok(true)
        }

        fn shutdown(&self) {
            let in_proc = self.active.write().ok().and_then(|mut guard| match &mut *guard {
                ActiveNativeBackend::InProcess(slot) => slot.take(),
                // Closing or quitting the desktop UI intentionally leaves the background daemon running.
                ActiveNativeBackend::Daemon(_) => None,
            });
            if let Some(handle) = in_proc {
                handle.shutdown();
            }
        }
    }

    /// Connects to the running privileged background daemon over local IPC if available;
    /// otherwise falls back to an unprivileged in-process engine (portable/image-only mode)
    /// that can hot-switch to the daemon later via `try_reconnect_daemon`.
    pub fn connect_or_start_native_backend() -> Result<(), String> {
        let backend = Arc::new(SwitchableNativeBackend::connect_or_start()?);
        let hook_backend = Arc::clone(&backend);
        anymacfs_ui::backend::register_native_backend(backend);
        anymacfs_ui::backend::set_quit_hook(move || {
            hook_backend.shutdown();
        });
        Ok(())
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
                build_cli_delegation_args(&to_os(&["anymacfs", "daemon"])),
                Some(to_os(&["anymacfs", "daemon"]))
            );
            assert_eq!(
                build_cli_delegation_args(&to_os(&["anymacfs", "daemon", "--windows-service"])),
                Some(to_os(&["anymacfs", "daemon", "--windows-service"]))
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
                build_cli_delegation_args(&to_os(&[
                    "anymacfs",
                    "__internal-zstd",
                    "--compress",
                    "a"
                ])),
                Some(to_os(&["anymacfs", "__internal-zstd", "--compress", "a"]))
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

        #[test]
        fn daemon_ipc_backend_roundtrips_and_ui_shutdown_keeps_daemon_alive() {
            use anymacfs::{NativeEngineOptions, RunningDaemonServer};
            use std::path::PathBuf;

            let sandbox = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../.tmp")
                .join(format!("ui-daemon-ipc-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&sandbox);
            for sub in ["cache", "run", "mnt"] {
                std::fs::create_dir_all(sandbox.join(sub)).unwrap();
            }
            #[cfg(unix)]
            let sock_path = {
                let p = format!("/tmp/amfs-ui-dtest-{}.sock", std::process::id());
                let _ = std::fs::remove_file(&p);
                p
            };
            #[cfg(target_os = "windows")]
            let sock_path = format!(r"\\.\pipe\io.anymacfs.ui.dtest.{}", std::process::id());

            let handle = NativeEngineHandle::start_daemon_with_options(NativeEngineOptions {
                cache_dir: Some(sandbox.join("cache")),
                run_dir: Some(sandbox.join("run")),
                mount_point: Some(sandbox.join("mnt")),
                assets_dir: None,
                idle_timeout_secs: Some(300),
            })
            .expect("start daemon engine");
            let mut server = RunningDaemonServer::start_with_engine(sock_path.clone(), handle)
                .expect("start daemon server");

            let client =
                Arc::new(DaemonIpcClient::connect_endpoint(&sock_path).expect("connect daemon"));
            let backend = SwitchableNativeBackend::from_daemon(client);
            assert_eq!(backend.backend_mode(), BackendMode::Daemon);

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

            // Shutting down and dropping the UI backend must NOT stop the background daemon.
            backend.shutdown();
            drop(backend);

            // Also verify hot-switching from InProcess to Daemon shuts down the in-process engine
            // and routes subsequent requests to the privileged daemon.
            let inproc_sandbox = sandbox.join("inproc");
            for sub in ["cache", "run", "mnt"] {
                std::fs::create_dir_all(inproc_sandbox.join(sub)).unwrap();
            }
            let inproc_handle = NativeEngineHandle::start_with_options(NativeEngineOptions {
                cache_dir: Some(inproc_sandbox.join("cache")),
                run_dir: Some(inproc_sandbox.join("run")),
                mount_point: Some(inproc_sandbox.join("mnt")),
                assets_dir: None,
                idle_timeout_secs: Some(60),
            })
            .expect("start in-process engine");
            let switchable = SwitchableNativeBackend::from_in_process(inproc_handle);
            assert_eq!(switchable.backend_mode(), BackendMode::InProcess);
            let st_before = switchable
                .request("GET", "/api/v1/status", Vec::new())
                .expect("inproc status");
            let sb_json: serde_json::Value = serde_json::from_slice(&st_before.body).unwrap();
            assert_eq!(
                sb_json.get("idle_timeout_secs").and_then(|v| v.as_u64()),
                Some(60)
            );

            assert!(
                switchable
                    .try_reconnect_endpoint(&sock_path)
                    .expect("hot switch to daemon")
            );
            assert_eq!(switchable.backend_mode(), BackendMode::Daemon);
            let st_after = switchable
                .request("GET", "/api/v1/status", Vec::new())
                .expect("daemon status after switch");
            let sa_json: serde_json::Value = serde_json::from_slice(&st_after.body).unwrap();
            assert_eq!(
                sa_json.get("idle_timeout_secs").and_then(|v| v.as_u64()),
                Some(300)
            );
            switchable.shutdown();
            drop(switchable);

            let client2 = DaemonIpcClient::connect_endpoint(&sock_path)
                .expect("daemon remains alive after UI shutdown");
            let h2 = client2
                .call_sync(InProcessRequest {
                    method: "GET".into(),
                    path_and_query: "/api/v1/health".into(),
                    body: Vec::new(),
                })
                .unwrap();
            assert_eq!(h2.status, 200);
            drop(client2);

            server.shutdown();
            let _ = std::fs::remove_dir_all(&sandbox);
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
        #[cfg_attr(not(test), allow(dead_code))]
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

    #[cfg(test)]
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
        for widget in gtk4::Window::list_toplevels() {
            if let Ok(win) = widget.downcast::<gtk4::Window>()
                && win.title().as_deref().is_some_and(|t| {
                    if show_tray {
                        anymacfs_ui::tray::is_tray_popup_title(t)
                    } else {
                        t == "AnyMacFS"
                    }
                })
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

    #[cfg(feature = "native-engine")]
    {
        if args.has_explicit_api_url {
            anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        } else if let Err(msg) = native_glue::connect_or_start_native_backend() {
            eprintln!("Error: {msg}");
            return std::process::ExitCode::FAILURE;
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
            appearance: nsh_core::platform::Appearance::System,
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
        if args.has_explicit_api_url {
            anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
        } else {
            if single_instance {
                match anymacfs::desktop::try_acquire_engine_mutex(
                    anymacfs::desktop::ENGINE_INSTANCE_MUTEX_NAME,
                ) {
                    Ok(Some(guard)) => {
                        _engine_mutex_guard = Some(guard);
                    }
                    Ok(None) => {
                        eprintln!("Info: AnyMacFS 已在运行，正在唤醒现有主窗口");
                        let _ = anymacfs::desktop::signal_existing_instance_activate();
                        return std::process::ExitCode::SUCCESS;
                    }
                    Err(code) => {
                        eprintln!(
                            "Warning: 创建 Windows 单实例互斥锁失败 (code={code})，继续启动"
                        );
                    }
                }
            }
            if let Err(msg) = native_glue::connect_or_start_native_backend() {
                eprintln!("Error: {msg}");
                platform::fatal_error(&msg);
                return std::process::ExitCode::FAILURE;
            }
            if single_instance {
                anymacfs::desktop::spawn_instance_activate_listener(|| {
                    anymacfs_ui::backend::request_window_activate(false);
                    let _ = anymacfs::desktop::focus_own_visible_main_window("AnyMacFS");
                    std::thread::spawn(|| {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                        let _ = anymacfs::desktop::focus_own_visible_main_window("AnyMacFS");
                    });
                });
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

    let exit = platform::run_app(
        platform::AppSource::Rust(nsh_wpui::with_fonts(
            platform::Root::of::<anymacfs_ui::AnymacfsApp>(),
        )),
        platform::AppOptions {
            app_id: "io.anymacfs.desktop".to_owned(),
            title: "AnyMacFS".to_owned(),
            size: (1060, 680),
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
