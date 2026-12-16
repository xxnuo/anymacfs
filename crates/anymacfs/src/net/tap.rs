use std::fs::{self, OpenOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Command;

use tracing::{debug, info, warn};

pub const DEFAULT_TAP_IFACE: &str = "tap0";
pub const DEFAULT_HOST_IP: &str = "10.99.0.1";
pub const DEFAULT_GUEST_IP: &str = "10.99.0.2";
pub const DEFAULT_NETMASK: &str = "255.255.255.252";
pub const DEFAULT_PREFIX_LEN: u8 = 30;
#[allow(dead_code)]
pub const DEFAULT_AGENT_PORT: u16 = 19999;

const CAP_NET_ADMIN_BIT: u32 = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetMode {
    Tap {
        ifname: String,
        host_ip: String,
        guest_ip: String,
        netmask: String,
        prefix_len: u8,
        mtu: u32,
        multi_queue: bool,
        vhost: bool,
    },
    Slirp {
        host_ip: String,
        host_port: u16,
        guest_ip: String,
        guest_port: u16,
        netmask: String,
        mtu: u32,
    },
}

impl NetMode {
    pub fn agent_addr(&self, port: u16) -> SocketAddr {
        match self {
            Self::Tap { guest_ip, .. } => {
                let ip: IpAddr = guest_ip
                    .parse()
                    .unwrap_or(IpAddr::V4(Ipv4Addr::new(10, 99, 0, 2)));
                SocketAddr::new(ip, port)
            }
            Self::Slirp {
                host_ip, host_port, ..
            } => {
                let ip: IpAddr = host_ip
                    .parse()
                    .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                SocketAddr::new(ip, *host_port)
            }
        }
    }

    pub fn guest_ip(&self) -> &str {
        match self {
            Self::Tap { guest_ip, .. } | Self::Slirp { guest_ip, .. } => guest_ip,
        }
    }

    pub fn netmask(&self) -> &str {
        match self {
            Self::Tap { netmask, .. } | Self::Slirp { netmask, .. } => netmask,
        }
    }

    pub fn mtu(&self) -> u32 {
        match self {
            Self::Tap { mtu, .. } | Self::Slirp { mtu, .. } => *mtu,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Tap { vhost: true, .. } => "tap+vhost-net",
            Self::Tap { vhost: false, .. } => "tap",
            Self::Slirp { .. } => "slirp",
        }
    }
}

/// Probes whether `/dev/net/tun` is present and accessible for `O_RDWR`.
pub fn probe_tun_device() -> bool {
    let p = Path::new("/dev/net/tun");
    if !p.exists() {
        return false;
    }
    OpenOptions::new().read(true).write(true).open(p).is_ok()
}

/// Probes whether `/dev/vhost-net` is present and accessible for `O_RDWR`.
pub fn probe_vhost_net() -> bool {
    let p = Path::new("/dev/vhost-net");
    if !p.exists() {
        return false;
    }
    OpenOptions::new().read(true).write(true).open(p).is_ok()
}

/// Checks `CapEff` in `/proc/self/status` for `CAP_NET_ADMIN` (bit 12).
pub fn has_cap_net_admin() -> bool {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    parse_cap_eff_net_admin(&status)
}

fn parse_cap_eff_net_admin(proc_status: &str) -> bool {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            let hex_str = rest.trim();
            if let Ok(mask) = u128::from_str_radix(hex_str, 16) {
                return (mask & (1u128 << CAP_NET_ADMIN_BIT)) != 0;
            }
        }
    }
    false
}

/// Owns a container/host-private TAP interface (`tap0`) and tears it down cleanly on drop.
#[derive(Debug)]
pub struct TapHandle {
    pub mode: NetMode,
    created_tap: Option<String>,
}

impl TapHandle {
    /// Sets up `tap0` (`10.99.0.1/30`, requested MTU) if `/dev/net/tun` and `CAP_NET_ADMIN` are
    /// available; otherwise falls back gracefully to QEMU `user` (SLIRP) networking.
    pub fn setup(ifname: &str, requested_mtu: u32, agent_port: u16) -> Self {
        let has_tun = probe_tun_device();
        let has_net_admin = has_cap_net_admin();

        if !has_tun || !has_net_admin {
            warn!(
                has_tun,
                has_net_admin,
                port = agent_port,
                "TAP networking unavailable (requires /dev/net/tun and CAP_NET_ADMIN); falling back to QEMU SLIRP (127.0.0.1:{agent_port} -> guest:{agent_port}). Throughput will be reduced compared to TAP+vhost-net."
            );
            return Self::slirp_fallback(agent_port, requested_mtu);
        }

        match try_create_tap(ifname, requested_mtu) {
            Ok((mtu, multi_queue, vhost)) => {
                info!(
                    ifname,
                    host_ip = DEFAULT_HOST_IP,
                    guest_ip = DEFAULT_GUEST_IP,
                    mtu,
                    multi_queue,
                    vhost,
                    "configured container-private TAP interface"
                );
                Self {
                    mode: NetMode::Tap {
                        ifname: ifname.to_string(),
                        host_ip: DEFAULT_HOST_IP.to_string(),
                        guest_ip: DEFAULT_GUEST_IP.to_string(),
                        netmask: DEFAULT_NETMASK.to_string(),
                        prefix_len: DEFAULT_PREFIX_LEN,
                        mtu,
                        multi_queue,
                        vhost,
                    },
                    created_tap: Some(ifname.to_string()),
                }
            }
            Err(reason) => {
                warn!(
                    ifname,
                    reason = %reason,
                    "failed to configure TAP interface; falling back to QEMU SLIRP networking"
                );
                Self::slirp_fallback(agent_port, requested_mtu)
            }
        }
    }

    pub fn slirp_fallback(agent_port: u16, requested_mtu: u32) -> Self {
        Self {
            mode: NetMode::Slirp {
                host_ip: "127.0.0.1".to_string(),
                host_port: agent_port,
                guest_ip: DEFAULT_GUEST_IP.to_string(),
                guest_port: agent_port,
                netmask: "255.255.255.0".to_string(),
                mtu: requested_mtu.min(1500),
            },
            created_tap: None,
        }
    }

    pub fn teardown(&mut self) {
        let Some(ifname) = self.created_tap.take() else {
            return;
        };
        debug!(ifname = %ifname, "tearing down TAP interface");
        delete_tap(&ifname);
    }
}

impl Drop for TapHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn try_create_tap(ifname: &str, requested_mtu: u32) -> Result<(u32, bool, bool), String> {
    // Clean up any leftover interface from an abruptly terminated previous run in this namespace.
    if Path::new(&format!("/sys/class/net/{ifname}")).exists() {
        debug!(ifname, "removing pre-existing TAP interface before recreating");
        delete_tap(ifname);
    }

    let multi_queue = match run_ip(&["tuntap", "add", "dev", ifname, "mode", "tap", "multi_queue"]) {
        Ok(()) => true,
        Err(mq_err) => {
            debug!(ifname, error = %mq_err, "multi_queue TAP creation failed, trying single-queue");
            run_ip(&["tuntap", "add", "dev", ifname, "mode", "tap"])?;
            false
        }
    };

    let cleanup_on_err = || {
        delete_tap(ifname);
    };

    let cidr = format!("{DEFAULT_HOST_IP}/{DEFAULT_PREFIX_LEN}");
    if let Err(e) = run_ip(&["addr", "replace", &cidr, "dev", ifname]) {
        cleanup_on_err();
        return Err(format!("failed assigning {cidr} to {ifname}: {e}"));
    }

    let mtu = if run_ip(&[
        "link",
        "set",
        "dev",
        ifname,
        "mtu",
        &requested_mtu.to_string(),
        "up",
    ])
    .is_ok()
    {
        requested_mtu
    } else if requested_mtu != 1500
        && run_ip(&["link", "set", "dev", ifname, "mtu", "1500", "up"]).is_ok()
    {
        warn!(
            ifname,
            requested_mtu,
            "TAP interface rejected requested MTU; fell back to 1500"
        );
        1500
    } else {
        cleanup_on_err();
        return Err(format!("failed bringing {ifname} up"));
    };

    let vhost = probe_vhost_net();
    Ok((mtu, multi_queue, vhost))
}

fn delete_tap(ifname: &str) {
    let _ = run_ip(&["link", "set", "dev", ifname, "down"]);
    if let Err(e) = run_ip(&["link", "delete", "dev", ifname]) {
        debug!(ifname, error = %e, "ip link delete failed, trying ip tuntap del fallback");
        if let Err(e2) = run_ip(&["tuntap", "del", "dev", ifname, "mode", "tap"]) {
            debug!(ifname, error = %e2, "ip tuntap del returned non-zero");
        }
    }
}

fn run_ip(args: &[&str]) -> Result<(), String> {
    let out = Command::new("ip")
        .args(args)
        .output()
        .map_err(|e| format!("failed spawning `ip {}`: {e}", args.join(" ")))?;

    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!(
            "`ip {}` exited with {}: {}",
            args.join(" "),
            out.status,
            stderr.trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cap_eff_detects_net_admin() {
        let with_admin = "Name:\tbash\nCapPrm:\t0000000000001000\nCapEff:\t0000000000001000\n";
        assert!(parse_cap_eff_net_admin(with_admin));

        let without_admin = "Name:\tbash\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\n";
        assert!(!parse_cap_eff_net_admin(without_admin));

        let full_root = "CapEff:\t000001ffffffffff\n";
        assert!(parse_cap_eff_net_admin(full_root));
    }

    #[test]
    fn net_mode_agent_addr_resolution() {
        let tap = NetMode::Tap {
            ifname: "tap0".into(),
            host_ip: DEFAULT_HOST_IP.into(),
            guest_ip: DEFAULT_GUEST_IP.into(),
            netmask: DEFAULT_NETMASK.into(),
            prefix_len: 30,
            mtu: 9000,
            multi_queue: true,
            vhost: true,
        };
        assert_eq!(
            tap.agent_addr(19999),
            "10.99.0.2:19999".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(tap.label(), "tap+vhost-net");

        let slirp = TapHandle::slirp_fallback(19999, 9000);
        assert_eq!(
            slirp.mode.agent_addr(19999),
            "127.0.0.1:19999".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(slirp.mode.label(), "slirp");
        assert_eq!(slirp.mode.mtu(), 1500);
    }
}
