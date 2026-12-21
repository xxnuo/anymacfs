#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;

#[cfg(target_os = "linux")]
struct DesktopArgs {
    api_url: String,
    token: Option<String>,
    no_spawn_backend: bool,
    exit_after_ms: Option<u64>,
}

#[cfg(target_os = "linux")]
struct BackendChildGuard(Option<std::process::Child>);

#[cfg(target_os = "linux")]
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
    let mut api_url = std::env::var("ANYMACFS_API_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8080".to_owned());
    let mut token = std::env::var("ANYMACFS_API_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut no_spawn_backend = false;
    let mut exit_after_ms = std::env::var("ANYMACFS_DESKTOP_EXIT_AFTER_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--api-url=") {
            if !val.trim().is_empty() {
                api_url = val.trim().to_owned();
            }
        } else if arg == "--api-url" {
            if let Some(val) = args.next()
                && !val.trim().is_empty()
            {
                api_url = val.trim().to_owned();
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
            no_spawn_backend = true;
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
        token,
        no_spawn_backend,
        exit_after_ms,
    }
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn can_rw_device(path: &str) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .is_ok()
}

#[cfg(target_os = "linux")]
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
    if !backend_bin.is_file() {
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

#[cfg(target_os = "linux")]
static BACKEND_GUARD: std::sync::Mutex<Option<BackendChildGuard>> = std::sync::Mutex::new(None);

#[cfg(target_os = "linux")]
fn release_backend_guard() {
    if let Ok(mut slot) = BACKEND_GUARD.lock() {
        drop(slot.take());
    }
}

#[cfg(target_os = "linux")]
fn main() -> impl std::process::Termination {
    env_logger::init();
    let args = parse_args();
    anymacfs_ui::api::configure_desktop_endpoint(args.api_url.clone(), args.token.clone());
    let guard = maybe_spawn_backend(&args);
    if let Ok(mut slot) = BACKEND_GUARD.lock() {
        *slot = Some(guard);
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
            ..Default::default()
        },
    );
    anymacfs_ui::backend::run_quit_hook();
    release_backend_guard();
    exit
}

#[cfg(not(target_os = "linux"))]
compile_error!("Run anymacfs-desktop on Linux; use `nsh package --target web` for Web.");
