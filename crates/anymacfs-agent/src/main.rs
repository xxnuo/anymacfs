#[cfg(unix)]
mod diskutil;
#[cfg(unix)]
mod fd_pool;
#[cfg(unix)]
mod fs_ops;
#[cfg(unix)]
mod server;

#[cfg(not(unix))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("anymacfs-agent is the macOS guest daemon and must be built for Unix/macOS targets")
}

#[cfg(unix)]
mod unix_app {
use super::{diskutil, fd_pool, fs_ops, server};
use std::net::SocketAddr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command as StdCommand;
use std::sync::Arc;

use anyhow::{bail, Context};
use tokio::net::TcpListener;
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;
use zeroize::{Zeroize, Zeroizing};

use crate::server::{query_cpu_cores, run_server, AgentState};
#[cfg(target_os = "macos")]
use crate::server::{parse_ifconfig_output, sysctl_int, sysctl_set_i32};

const DEFAULT_BIND: &str = "0.0.0.0:19999";
const DEFAULT_PORT: u16 = 19999;
const DEFAULT_IFACE: &str = "en0";
const DEFAULT_IP: &str = "10.99.0.2";
const DEFAULT_NETMASK: &str = "255.255.255.252";
const DEFAULT_MTU: u32 = 9000;
const TARGET_NOFILE: u64 = 65536;

struct AgentConfig {
    bind_addr: SocketAddr,
    vsock_port: Option<u32>,
    token: Zeroizing<[u8; 32]>,
    iface: String,
    ip: String,
    netmask: String,
    mtu: u32,
    stage_to_ram: bool,
    debug: bool,
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn is_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn resolve_bind_addr(cli_bind: Option<String>) -> anyhow::Result<SocketAddr> {
    if let Some(b) = cli_bind {
        return b
            .parse::<SocketAddr>()
            .with_context(|| format!("invalid --bind address '{b}'"));
    }
    if let Some(b) = env_nonempty("ANYMACFS_BIND") {
        return b
            .parse::<SocketAddr>()
            .with_context(|| format!("invalid ANYMACFS_BIND '{b}'"));
    }
    if let Some(listen) = env_nonempty("ANYMACFS_LISTEN_ADDR") {
        if let Ok(addr) = listen.parse::<SocketAddr>() {
            return Ok(SocketAddr::from(([0, 0, 0, 0], addr.port())));
        }
    }
    if let Some(port_str) = env_nonempty("AGENT_PORT") {
        let port: u16 = port_str
            .parse()
            .with_context(|| format!("invalid AGENT_PORT '{port_str}'"))?;
        return Ok(SocketAddr::from(([0, 0, 0, 0], port)));
    }
    Ok(DEFAULT_BIND
        .parse::<SocketAddr>()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT))))
}

fn decode_token_bytes(raw: &[u8]) -> anyhow::Result<Zeroizing<[u8; 32]>> {
    if raw.len() == 32 {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(raw);
        return Ok(out);
    }

    let trimmed = std::str::from_utf8(raw)
        .context("token must be 32 raw bytes or valid UTF-8 hex/32-byte string")?
        .trim();

    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = Zeroizing::new([0u8; 32]);
        for (i, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
            let s = std::str::from_utf8(chunk)?;
            out[i] = u8::from_str_radix(s, 16)?;
        }
        return Ok(out);
    }

    if trimmed.len() == 32 {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(trimmed.as_bytes());
        return Ok(out);
    }

    bail!(
        "invalid AGENT_TOKEN length ({} bytes): expected 64 hex characters or 32 raw bytes",
        trimmed.len()
    );
}

fn load_token(cli_token_file: Option<PathBuf>) -> anyhow::Result<Zeroizing<[u8; 32]>> {
    if let Some(path) = cli_token_file.or_else(|| env_nonempty("AGENT_TOKEN_FILE").map(PathBuf::from)) {
        let mut raw = Zeroizing::new(
            std::fs::read(&path)
                .with_context(|| format!("failed to read token file {}", path.display()))?,
        );
        let decoded = decode_token_bytes(&raw);
        raw.zeroize();
        return decoded;
    }

    for env_key in ["AGENT_TOKEN", "ANYMACFS_TOKEN"] {
        if let Ok(mut val) = std::env::var(env_key) {
            if !val.trim().is_empty() {
                let decoded = decode_token_bytes(val.as_bytes());
                val.zeroize();
                return decoded;
            }
            val.zeroize();
        }
    }

    for fallback in ["/tmp/anymacfs.token", "/Volumes/anymacfs/token"] {
        let p = Path::new(fallback);
        if p.exists() {
            let mut raw = Zeroizing::new(
                std::fs::read(p)
                    .with_context(|| format!("failed to read fallback token file {}", p.display()))?,
            );
            let decoded = decode_token_bytes(&raw);
            raw.zeroize();
            return decoded;
        }
    }

    bail!("AGENT_TOKEN / ANYMACFS_TOKEN or --token-file is required")
}

fn parse_config() -> anyhow::Result<AgentConfig> {
    let mut cli_bind: Option<String> = None;
    let mut cli_vsock_port: Option<u32> = None;
    let mut cli_token_file: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => {
                cli_bind = Some(args.next().context("--bind requires an address argument")?);
            }
            "--vsock-port" => {
                let raw = args
                    .next()
                    .context("--vsock-port requires a numeric port argument")?;
                cli_vsock_port = Some(
                    raw.parse::<u32>()
                        .with_context(|| format!("invalid --vsock-port '{raw}'"))?,
                );
            }
            "--token-file" => {
                cli_token_file = Some(PathBuf::from(
                    args.next().context("--token-file requires a path argument")?,
                ));
            }
            "--help" | "-h" => {
                eprintln!(
                    "anymacfs-agent [--bind ADDR] [--vsock-port PORT] [--token-file PATH]\n\
                     Env: ANYMACFS_LISTEN_VSOCK, ANYMACFS_BIND, AGENT_TOKEN, ANYMACFS_TOKEN, AGENT_IFACE, AGENT_IP, AGENT_NETMASK, AGENT_MTU, STAGE_TO_RAM, DEBUG"
                );
                std::process::exit(0);
            }
            other => {
                bail!("unknown argument: {other}");
            }
        }
    }

    let vsock_port = match cli_vsock_port {
        Some(p) => Some(p),
        None => match env_nonempty("ANYMACFS_LISTEN_VSOCK") {
            Some(raw) => Some(
                raw.parse::<u32>()
                    .with_context(|| format!("invalid ANYMACFS_LISTEN_VSOCK '{raw}'"))?,
            ),
            None => None,
        },
    };
    let bind_addr = resolve_bind_addr(cli_bind)?;
    let token = load_token(cli_token_file)?;
    let iface = env_nonempty("AGENT_IFACE").unwrap_or_else(|| DEFAULT_IFACE.to_string());
    let ip = env_nonempty("AGENT_IP").unwrap_or_else(|| DEFAULT_IP.to_string());
    let netmask = env_nonempty("AGENT_NETMASK").unwrap_or_else(|| DEFAULT_NETMASK.to_string());
    let mtu = env_nonempty("AGENT_MTU")
        .or_else(|| env_nonempty("MTU"))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&m| m >= 576)
        .unwrap_or(DEFAULT_MTU);
    let stage_to_ram = env_nonempty("STAGE_TO_RAM").is_some_and(|v| is_truthy(&v));
    let debug = env_nonempty("DEBUG")
        .or_else(|| env_nonempty("ANYMACFS_DEBUG"))
        .is_some_and(|v| is_truthy(&v));

    Ok(AgentConfig {
        bind_addr,
        vsock_port,
        token,
        iface,
        ip,
        netmask,
        mtu,
        stage_to_ram,
        debug,
    })
}

/// Darwin sysctls applied (in order) to let the agent TCP/vsock streams run at full speed.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn tcp_sysctl_plan() -> [(&'static str, i32); 12] {
    [
        ("kern.ipc.maxsockbuf", 33_554_432),
        ("net.inet.tcp.sendspace", 8_388_608),
        ("net.inet.tcp.recvspace", 8_388_608),
        ("net.inet.tcp.autorcvbufmax", 16_777_216),
        ("net.inet.tcp.autosndbufmax", 16_777_216),
        ("net.inet.tcp.rfc1323", 1),
        ("net.inet.tcp.delayed_ack", 0),
        ("net.inet.tcp.sack", 1),
        ("net.inet.tcp.slowstart_flightsize", 16),
        ("net.inet.tcp.local_slowstart_flightsize", 16),
        // AppleVirtIOSocket credit window is capped at 256 KiB; matching recvspace prevents H->G stalls.
        ("net.vsock.recvspace", 262_144),
        ("net.vsock.sendspace", 2_097_152),
    ]
}

fn raise_nofile_limit() {
    unsafe {
        let mut rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            warn!("getrlimit(RLIMIT_NOFILE) failed: {}", std::io::Error::last_os_error());
            return;
        }

        let target = TARGET_NOFILE as libc::rlim_t;
        if rl.rlim_cur >= target {
            debug!("RLIMIT_NOFILE already {} (max {})", rl.rlim_cur, rl.rlim_max);
            return;
        }

        let candidates = [
            target,
            rl.rlim_max.min(target),
            10240 as libc::rlim_t,
        ];
        for cand in candidates {
            if cand <= rl.rlim_cur {
                continue;
            }
            let new_rl = libc::rlimit {
                rlim_cur: cand,
                rlim_max: rl.rlim_max.max(cand),
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &new_rl) == 0 {
                info!("raised RLIMIT_NOFILE to {}", cand);
                return;
            }
        }
        warn!(
            "could not raise RLIMIT_NOFILE from {} (max {}): {}",
            rl.rlim_cur,
            rl.rlim_max,
            std::io::Error::last_os_error()
        );
    }
}

fn configure_network_and_sysctls(cfg: &AgentConfig) {
    #[cfg(target_os = "macos")]
    {
        // Configure interface IP/MTU only when using TCP (skip in vsock-only mode where no NIC exists).
        let need_ip_cfg = if cfg.vsock_port.is_some() {
            debug!("vsock transport active; skipping ifconfig on {}", cfg.iface);
            false
        } else {
            match StdCommand::new("/sbin/ifconfig").arg(&cfg.iface).output() {
                Ok(out) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let (cur_mtu, cur_ip) = parse_ifconfig_output(&text);
                    let ip_matches = cur_ip.as_deref() == Some(cfg.ip.as_str());
                    let up = text.contains("<UP,") || text.contains(",UP,") || text.contains(",UP>");
                    if ip_matches && up {
                        debug!(
                            "interface {} already configured (ip={}, mtu={})",
                            cfg.iface, cfg.ip, cur_mtu
                        );
                        false
                    } else {
                        true
                    }
                }
                _ => true,
            }
        };

        if need_ip_cfg {
            match StdCommand::new("/sbin/ifconfig")
                .args([&cfg.iface, &cfg.ip, "netmask", &cfg.netmask, "up"])
                .status()
            {
                Ok(st) if st.success() => {
                    info!("configured {} at {}/{}", cfg.iface, cfg.ip, cfg.netmask);
                }
                Ok(st) => {
                    warn!("ifconfig {} {} failed with status {:?}", cfg.iface, cfg.ip, st.code());
                }
                Err(e) => {
                    warn!("failed to run ifconfig {}: {}", cfg.iface, e);
                }
            }

            let mut mtu_set = false;
            for try_mtu in [cfg.mtu, 4096, 1500] {
                let mtu_s = try_mtu.to_string();
                if let Ok(st) = StdCommand::new("/sbin/ifconfig")
                    .args([&cfg.iface, "mtu", &mtu_s])
                    .status()
                {
                    if st.success() {
                        info!("set {} MTU to {}", cfg.iface, try_mtu);
                        mtu_set = true;
                        break;
                    }
                }
            }
            if !mtu_set {
                warn!("failed to set MTU on {} (tried {}, 4096, 1500)", cfg.iface, cfg.mtu);
            }
        }

        // High-throughput TCP sysctls. Order matters: kern.ipc.maxsockbuf first, then the buffer
        // sizes that are clamped by it. Failures are never fatal (debug-level only).
        for (key, target) in tcp_sysctl_plan() {
            if sysctl_int(key) == Some(target as i64) {
                continue;
            }
            match sysctl_set_i32(key, target) {
                Ok(()) => debug!("applied sysctl {}={}", key, target),
                Err(e) => debug!("sysctl {}={} failed (continuing): {}", key, target, e),
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        debug!("non-macOS build: skipping Darwin ifconfig/sysctl tuning");
    }
}

const AF_VSOCK: libc::c_int = 40;
const VMADDR_CID_ANY: u32 = 0xFFFF_FFFF;

#[cfg(target_os = "macos")]
#[repr(C)]
struct SockaddrVm {
    svm_len: u8,
    svm_family: u8,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_zero: [u8; 4],
}

#[cfg(not(target_os = "macos"))]
#[repr(C)]
struct SockaddrVm {
    svm_family: u16,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_flags: u8,
    svm_zero: [u8; 3],
}

fn make_sockaddr_vm(cid: u32, port: u32) -> SockaddrVm {
    #[cfg(target_os = "macos")]
    {
        SockaddrVm {
            svm_len: std::mem::size_of::<SockaddrVm>() as u8,
            svm_family: AF_VSOCK as u8,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
            svm_zero: [0; 4],
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        SockaddrVm {
            svm_family: AF_VSOCK as u16,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
            svm_flags: 0,
            svm_zero: [0; 3],
        }
    }
}

/// Binds a non-blocking `AF_VSOCK` stream listener on `(VMADDR_CID_ANY, port)`.
fn bind_vsock_listener(port: u32) -> anyhow::Result<OwnedFd> {
    let raw = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        bail!(
            "socket(AF_VSOCK, SOCK_STREAM) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: `raw` is a freshly created socket fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    unsafe {
        let _ = libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(raw, libc::F_GETFL, 0);
        if flags < 0 || libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            bail!(
                "fcntl(O_NONBLOCK) on AF_VSOCK listener failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let one: libc::c_int = 1;
        let _ = libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }

    let sa = make_sockaddr_vm(VMADDR_CID_ANY, port);
    let rc = unsafe {
        libc::bind(
            raw,
            (&sa as *const SockaddrVm).cast::<libc::sockaddr>(),
            std::mem::size_of::<SockaddrVm>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        bail!(
            "bind(AF_VSOCK, port={port}) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    if unsafe { libc::listen(raw, 128) } < 0 {
        bail!(
            "listen(AF_VSOCK, port={port}) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    Ok(fd)
}

/// Dispatches an already-bound `AF_VSOCK` listener fd into the agent server.
async fn dispatch_vsock_server(listener_fd: OwnedFd, state: Arc<AgentState>) -> anyhow::Result<()> {
    crate::server::run_vsock_server(listener_fd, state).await
}

pub fn run() -> anyhow::Result<()> {
    let cfg = parse_config()?;

    let default_level = if cfg.debug { "debug" } else { "info" };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    info!(
        "anymacfs-agent v{} starting (bind={}, vsock_port={:?}, iface={}, stage_to_ram={})",
        env!("CARGO_PKG_VERSION"),
        cfg.bind_addr,
        cfg.vsock_port,
        cfg.iface,
        cfg.stage_to_ram
    );

    raise_nofile_limit();
    configure_network_and_sysctls(&cfg);

    let worker_threads = query_cpu_cores().max(1) as usize;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
        .context("failed to build Tokio multi-threaded runtime")?;

    let state = Arc::new(AgentState::new(cfg.token, cfg.iface));
    let bind_addr = cfg.bind_addr;
    let vsock_port = cfg.vsock_port;

    runtime.block_on(async move {
        if let Some(port) = vsock_port {
            let listener_fd = bind_vsock_listener(port)
                .with_context(|| format!("failed to bind AF_VSOCK listener on port {port}"))?;
            info!("listening on AF_VSOCK port {}", port);
            return dispatch_vsock_server(listener_fd, state).await;
        }
        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("failed to bind TCP listener on {bind_addr}"))?;
        run_server(listener, state).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockaddr_vm_layout_is_16_bytes() {
        assert_eq!(std::mem::size_of::<SockaddrVm>(), 16);
        let sa = make_sockaddr_vm(VMADDR_CID_ANY, 19999);
        assert_eq!(sa.svm_port, 19999);
        assert_eq!(sa.svm_cid, VMADDR_CID_ANY);
    }

    #[test]
    fn tcp_sysctl_plan_orders_maxsockbuf_first_and_fits_limits() {
        let plan = tcp_sysctl_plan();
        assert_eq!(plan[0].0, "kern.ipc.maxsockbuf");
        let max = plan[0].1;
        for (k, v) in plan.iter().skip(1) {
            if k.ends_with("space") || k.ends_with("bufmax") {
                assert!(*v <= max, "{k} exceeds maxsockbuf");
            }
        }
    }

    #[test]
    fn decode_hex_and_raw_tokens() {
        let hex_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
        let decoded = decode_token_bytes(hex_token.as_bytes()).unwrap();
        assert_eq!(decoded[0], 0x01);
        assert_eq!(decoded[1], 0x23);
        assert_eq!(decoded[31], 0xef);

        let raw_32 = [0x5Au8; 32];
        let decoded_raw = decode_token_bytes(&raw_32).unwrap();
        assert_eq!(*decoded_raw, raw_32);

        assert!(decode_token_bytes(b"too-short").is_err());
    }
}
}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    unix_app::run()
}
