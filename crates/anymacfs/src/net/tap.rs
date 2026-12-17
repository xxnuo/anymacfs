use std::fs::{self, OpenOptions};
use std::mem;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;

use std::sync::Arc;

use tracing::{debug, info, warn};

use super::netns::{register_route, unregister_route, NetnsParams, PrivateNetns};
use super::vsock::VsockReservation;

pub const DEFAULT_TAP_IFACE: &str = "tap0";
pub const DEFAULT_HOST_IP: &str = "10.99.0.1";
pub const DEFAULT_GUEST_IP: &str = "10.99.0.2";
pub const DEFAULT_NETMASK: &str = "255.255.255.252";
pub const DEFAULT_PREFIX_LEN: u8 = 30;
#[allow(dead_code)]
pub const DEFAULT_AGENT_PORT: u16 = 19999;

const CAP_NET_ADMIN_BIT: u32 = 12;
const CAP_SYS_ADMIN_BIT: u32 = 21;
const NATIVE_TAP_SLOTS: u8 = 16;

// Linux TUN/TAP & netdevice ioctl constants.
// Cast to `libc::Ioctl` for portability across glibc (`c_ulong`) and musl (`c_int`).
const TUNSETIFF: libc::Ioctl = 0x4004_54ca_u32 as libc::Ioctl;
const TUNSETPERSIST: libc::Ioctl = 0x4004_54cb_u32 as libc::Ioctl;

const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;
const IFF_MULTI_QUEUE: libc::c_short = 0x0100;

const SIOCGIFFLAGS: libc::Ioctl = 0x8913_u32 as libc::Ioctl;
const SIOCSIFFLAGS: libc::Ioctl = 0x8914_u32 as libc::Ioctl;
const SIOCSIFADDR: libc::Ioctl = 0x8916_u32 as libc::Ioctl;
const SIOCSIFNETMASK: libc::Ioctl = 0x891c_u32 as libc::Ioctl;
const SIOCSIFMTU: libc::Ioctl = 0x8922_u32 as libc::Ioctl;

#[repr(C)]
#[derive(Copy, Clone)]
union IfReqUnion {
    ifru_addr: libc::sockaddr,
    ifru_flags: libc::c_short,
    ifru_mtu: libc::c_int,
    raw: [u8; 24],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct IfReq {
    ifr_name: [u8; libc::IFNAMSIZ],
    ifr_ifru: IfReqUnion,
}

impl IfReq {
    fn new(ifname: &str) -> Result<Self, String> {
        let bytes = ifname.as_bytes();
        if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ || bytes.contains(&0) {
            return Err(format!(
                "invalid TAP interface name {:?} (must be 1..{} non-NUL bytes)",
                ifname,
                libc::IFNAMSIZ - 1
            ));
        }
        let mut ifr_name = [0u8; libc::IFNAMSIZ];
        ifr_name[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            ifr_name,
            ifr_ifru: IfReqUnion { raw: [0u8; 24] },
        })
    }
}

struct OwnedRawFd(libc::c_int);

impl Drop for OwnedRawFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

fn ipv4_to_sockaddr(ip: Ipv4Addr) -> libc::sockaddr {
    let mut sin: libc::sockaddr_in = unsafe { mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = 0;
    sin.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    };
    let mut sa: libc::sockaddr = unsafe { mem::zeroed() };
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&sin as *const libc::sockaddr_in).cast::<u8>(),
            (&mut sa as *mut libc::sockaddr).cast::<u8>(),
            mem::size_of::<libc::sockaddr_in>(),
        );
    }
    sa
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPref {
    Auto,
    Vsock,
    Tap,
    Slirp,
}

impl TransportPref {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "vsock" | "virtio-vsock" => Self::Vsock,
            "tap" | "vhost" | "vhost-net" | "tcp" => Self::Tap,
            "slirp" | "user" => Self::Slirp,
            _ => Self::Auto,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("ANYMACFS_TRANSPORT")
            .ok()
            .map(|v| Self::parse(&v))
            .unwrap_or(Self::Auto)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetMode {
    Vsock {
        cid: u32,
        port: u32,
    },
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
            Self::Vsock { .. } => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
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

    pub fn vsock_endpoint(&self) -> Option<(u32, u32)> {
        match self {
            Self::Vsock { cid, port } => Some((*cid, *port)),
            Self::Tap { .. } | Self::Slirp { .. } => None,
        }
    }

    pub fn is_vsock(&self) -> bool {
        matches!(self, Self::Vsock { .. })
    }

    pub fn guest_ip(&self) -> &str {
        match self {
            Self::Vsock { .. } => "",
            Self::Tap { guest_ip, .. } | Self::Slirp { guest_ip, .. } => guest_ip,
        }
    }

    pub fn netmask(&self) -> &str {
        match self {
            Self::Vsock { .. } => "",
            Self::Tap { netmask, .. } | Self::Slirp { netmask, .. } => netmask,
        }
    }

    pub fn mtu(&self) -> u32 {
        match self {
            Self::Vsock { .. } => 0,
            Self::Tap { mtu, .. } | Self::Slirp { mtu, .. } => *mtu,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Vsock { .. } => "virtio-vsock",
            Self::Tap { vhost: true, .. } => "tap+vhost-net",
            Self::Tap { vhost: false, .. } => "tap",
            Self::Slirp { .. } => "slirp",
        }
    }
}

/// `ANYMACFS_NETNS=0` disables the private-netns data path (debugging escape hatch).
fn netns_enabled() -> bool {
    !matches!(
        std::env::var("ANYMACFS_NETNS").ok().as_deref().map(str::trim),
        Some("0") | Some("false") | Some("off") | Some("no")
    )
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

/// Checks `CapEff` for `CAP_SYS_ADMIN` (bit 21), required to `unshare(CLONE_NEWNET)` without a userns.
pub fn has_cap_sys_admin() -> bool {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    parse_cap_eff_bit(&status, CAP_SYS_ADMIN_BIT)
}

fn parse_cap_eff_net_admin(proc_status: &str) -> bool {
    parse_cap_eff_bit(proc_status, CAP_NET_ADMIN_BIT)
}

fn parse_cap_eff_bit(proc_status: &str, bit: u32) -> bool {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            let hex_str = rest.trim();
            if let Ok(mask) = u128::from_str_radix(hex_str, 16) {
                return (mask & (1u128 << bit)) != 0;
            }
        }
    }
    false
}

/// Owns the active VM transport resources (vsock CID reservation, private netns, or TAP interface)
/// and tears them down cleanly on drop.
#[derive(Debug)]
pub struct TapHandle {
    pub mode: NetMode,
    created_tap: Option<String>,
    netns: Option<Arc<PrivateNetns>>,
    vsock: Option<VsockReservation>,
}

impl TapHandle {
    /// Sets up `ifname` (`10.99.0.1/30`, requested MTU) if `/dev/net/tun` and `CAP_NET_ADMIN` are
    /// available; otherwise falls back gracefully to QEMU `user` (SLIRP) networking.
    /// Deletes any leftover `ifname` before recreating (intended for isolated container namespaces).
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

        let host_ip: Ipv4Addr = DEFAULT_HOST_IP.parse().expect("valid DEFAULT_HOST_IP");
        let netmask: Ipv4Addr = DEFAULT_NETMASK.parse().expect("valid DEFAULT_NETMASK");

        match try_create_tap(ifname, host_ip, netmask, requested_mtu, true) {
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
                    netns: None,
                    vsock: None,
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

    /// Environment-aware transport setup (honors `ANYMACFS_TRANSPORT=vsock|tap|slirp|auto`):
    /// 1. `virtio-vsock` (`vhost-vsock-pci`, zero TCP/IP stack, zero privilege) when `/dev/vhost-vsock`
    ///    and `AF_VSOCK` are available.
    /// 2. Container `tap0` (when `container_mode == true`), or private-netns/userns `tap0` -> host `amfs0..15`.
    /// 3. QEMU `user` (SLIRP) as last-resort fallback.
    pub fn setup_for_env(container_mode: bool, requested_mtu: u32, agent_port: u16) -> Self {
        Self::setup_for_env_with_cid(container_mode, requested_mtu, agent_port, None)
    }

    /// Like [`Self::setup_for_env`], preferring `preferred_cid` when allocating a `vhost-vsock` CID
    /// (used by `FAST_BOOT` snapshot restore to keep the saved guest CID).
    pub fn setup_for_env_with_cid(
        container_mode: bool,
        requested_mtu: u32,
        agent_port: u16,
        preferred_cid: Option<u32>,
    ) -> Self {
        let pref = TransportPref::from_env();
        if pref == TransportPref::Slirp {
            info!(
                port = agent_port,
                "ANYMACFS_TRANSPORT=slirp; using QEMU SLIRP transport"
            );
            return Self::slirp_fallback(agent_port, requested_mtu);
        }

        if matches!(pref, TransportPref::Auto | TransportPref::Vsock) {
            match Self::setup_vsock(agent_port, preferred_cid) {
                Ok(h) => return h,
                Err(reason) => {
                    if pref == TransportPref::Vsock {
                        warn!(
                            reason = %reason,
                            "ANYMACFS_TRANSPORT=vsock requested but unavailable; falling back to TAP/SLIRP"
                        );
                    } else {
                        info!(
                            reason = %reason,
                            "virtio-vsock unavailable; falling back to TAP/SLIRP transport"
                        );
                    }
                }
            }
        }

        if container_mode {
            return Self::setup(DEFAULT_TAP_IFACE, requested_mtu, agent_port);
        }

        if netns_enabled() {
            let privileged = has_cap_net_admin() && has_cap_sys_admin();
            match Self::setup_private_netns(!privileged, requested_mtu) {
                Ok(h) => return h,
                Err(reason) => {
                    if privileged {
                        warn!(reason = %reason, "private network namespace unavailable; using host-netns TAP");
                    } else {
                        info!(reason = %reason, "unprivileged user+net namespace unavailable; using QEMU SLIRP");
                    }
                }
            }
        }

        let has_tun = probe_tun_device();
        let has_net_admin = has_cap_net_admin();

        if !has_tun || !has_net_admin {
            warn!(
                has_tun,
                has_net_admin,
                port = agent_port,
                "TAP networking unavailable in native mode (requires /dev/net/tun and CAP_NET_ADMIN); falling back to QEMU SLIRP"
            );
            return Self::slirp_fallback(agent_port, requested_mtu);
        }

        let routes = read_proc_net_route();
        let Some(slot) = select_native_tap_slot(
            |name| Path::new(&format!("/sys/class/net/{name}")).exists(),
            &routes,
        ) else {
            warn!(
                port = agent_port,
                "no free amfs0..amfs15 interface or non-colliding 10.99.1..16.0/30 subnet found; falling back to QEMU SLIRP"
            );
            return Self::slirp_fallback(agent_port, requested_mtu);
        };

        let host_ip_str = slot.host_ip.to_string();
        let guest_ip_str = slot.guest_ip.to_string();
        let netmask_str = slot.netmask.to_string();

        match try_create_tap(&slot.ifname, slot.host_ip, slot.netmask, requested_mtu, false) {
            Ok((mtu, multi_queue, vhost)) => {
                info!(
                    ifname = %slot.ifname,
                    host_ip = %host_ip_str,
                    guest_ip = %guest_ip_str,
                    mtu,
                    multi_queue,
                    vhost,
                    "configured native host TAP interface"
                );
                Self {
                    mode: NetMode::Tap {
                        ifname: slot.ifname.clone(),
                        host_ip: host_ip_str,
                        guest_ip: guest_ip_str,
                        netmask: netmask_str,
                        prefix_len: slot.prefix_len,
                        mtu,
                        multi_queue,
                        vhost,
                    },
                    created_tap: Some(slot.ifname),
                    netns: None,
                    vsock: None,
                }
            }
            Err(reason) => {
                warn!(
                    ifname = %slot.ifname,
                    reason = %reason,
                    "failed to configure native TAP interface; falling back to QEMU SLIRP networking"
                );
                Self::slirp_fallback(agent_port, requested_mtu)
            }
        }
    }

    /// Creates `tap0` (`10.99.0.1/30`) inside a private network namespace (see `net::netns`).
    /// `rootless` additionally unshares a user namespace so no privileges are needed.
    pub fn setup_private_netns(rootless: bool, requested_mtu: u32) -> Result<Self, String> {
        if !probe_tun_device() {
            return Err("/dev/net/tun not accessible".into());
        }
        let host_ip: Ipv4Addr = DEFAULT_HOST_IP.parse().expect("valid DEFAULT_HOST_IP");
        let netmask: Ipv4Addr = DEFAULT_NETMASK.parse().expect("valid DEFAULT_NETMASK");
        let ns = PrivateNetns::create(
            rootless,
            NetnsParams {
                ifname: DEFAULT_TAP_IFACE.to_string(),
                host_ip,
                netmask,
                mtu: requested_mtu,
            },
        )?;
        let guest_ip: Ipv4Addr = DEFAULT_GUEST_IP.parse().expect("valid DEFAULT_GUEST_IP");
        register_route(IpAddr::V4(guest_ip), &ns);
        info!(
            rootless,
            mtu = ns.tap.mtu,
            multi_queue = ns.tap.multi_queue,
            vhost = ns.tap.vhost,
            "configured private-netns TAP interface (no host iptables/conntrack in path)"
        );
        Ok(Self {
            mode: NetMode::Tap {
                ifname: DEFAULT_TAP_IFACE.to_string(),
                host_ip: DEFAULT_HOST_IP.to_string(),
                guest_ip: DEFAULT_GUEST_IP.to_string(),
                netmask: DEFAULT_NETMASK.to_string(),
                prefix_len: DEFAULT_PREFIX_LEN,
                mtu: ns.tap.mtu,
                multi_queue: ns.tap.multi_queue,
                vhost: ns.tap.vhost,
            },
            created_tap: None,
            netns: Some(ns),
            vsock: None,
        })
    }

    /// Probes `AF_VSOCK` + `/dev/vhost-vsock` and reserves a free host-global CID.
    pub fn setup_vsock(agent_port: u16, preferred_cid: Option<u32>) -> Result<Self, String> {
        let res = VsockReservation::allocate(preferred_cid)?;
        let cid = res.cid();
        info!(
            cid,
            port = agent_port,
            "configured zero-TCP virtio-vsock DMA transport"
        );
        Ok(Self {
            mode: NetMode::Vsock {
                cid,
                port: u32::from(agent_port),
            },
            created_tap: None,
            netns: None,
            vsock: Some(res),
        })
    }

    /// Releases the `/dev/vhost-vsock` CID reservation immediately before spawning QEMU so QEMU's
    /// `vhost-vsock-pci` can claim the same CID without `EADDRINUSE`.
    pub fn release_vsock_reservation(&mut self) {
        if let Some(ref mut res) = self.vsock {
            res.release();
        }
    }

    /// Namespaces QEMU must join (None for host-netns/container/SLIRP modes).
    pub fn netns_enter(&self) -> Option<super::netns::NetnsEnter> {
        self.netns.as_ref().map(|n| n.enter_handle())
    }

    pub fn slirp_fallback(agent_port: u16, requested_mtu: u32) -> Self {
        let host_port = match TcpListener::bind(("127.0.0.1", agent_port)) {
            Ok(listener) => {
                drop(listener);
                agent_port
            }
            Err(bind_err) => match TcpListener::bind(("127.0.0.1", 0)) {
                Ok(ephemeral) => {
                    let port = ephemeral.local_addr().map(|a| a.port()).unwrap_or(agent_port);
                    drop(ephemeral);
                    warn!(
                        requested_port = agent_port,
                        allocated_port = port,
                        error = %bind_err,
                        "127.0.0.1:{agent_port} is busy; allocated dynamic SLIRP hostfwd port 127.0.0.1:{port} -> guest:{agent_port}"
                    );
                    port
                }
                Err(ephem_err) => {
                    warn!(
                        requested_port = agent_port,
                        error = %ephem_err,
                        "failed probing ephemeral SLIRP host port; keeping configured agent_port"
                    );
                    agent_port
                }
            },
        };
        Self::slirp_fallback_with_ports(host_port, agent_port, requested_mtu)
    }

    pub fn slirp_fallback_with_ports(host_port: u16, guest_port: u16, requested_mtu: u32) -> Self {
        Self {
            mode: NetMode::Slirp {
                host_ip: "127.0.0.1".to_string(),
                host_port,
                guest_ip: DEFAULT_GUEST_IP.to_string(),
                guest_port,
                netmask: "255.255.255.0".to_string(),
                mtu: requested_mtu.min(1500),
            },
            created_tap: None,
            netns: None,
            vsock: None,
        }
    }

    pub fn teardown(&mut self) {
        self.vsock = None;
        if let Some(ns) = self.netns.take() {
            unregister_route(&ns);
        }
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteEntry {
    dest: u32,
    mask: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeTapSlot {
    ifname: String,
    host_ip: Ipv4Addr,
    guest_ip: Ipv4Addr,
    netmask: Ipv4Addr,
    prefix_len: u8,
}

fn read_proc_net_route() -> Vec<RouteEntry> {
    match fs::read_to_string("/proc/net/route") {
        Ok(content) => parse_proc_net_route(&content),
        Err(e) => {
            debug!(error = %e, "could not read /proc/net/route; proceeding without route table filter");
            Vec::new()
        }
    }
}

/// Parses `/proc/net/route` `Destination` and `Mask` 8-char little-endian hex columns.
/// Example on x86_64: `0001630A` -> `10.99.1.0`, `FCFFFFFF` -> `255.255.255.252`.
fn parse_proc_net_route(content: &str) -> Vec<RouteEntry> {
    let mut entries = Vec::new();
    for (line_idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if line_idx == 0 && cols.first().copied() == Some("Iface") {
            continue;
        }
        if cols.len() < 8 {
            continue;
        }
        let Some(dest_ip) = parse_proc_route_le_hex(cols[1]) else {
            continue;
        };
        let Some(mask_ip) = parse_proc_route_le_hex(cols[7]) else {
            continue;
        };
        let dest = u32::from(dest_ip);
        let mask = u32::from(mask_ip);
        if mask == 0 {
            // Skip default route (0.0.0.0/0).
            continue;
        }
        entries.push(RouteEntry { dest, mask });
    }
    entries
}

fn parse_proc_route_le_hex(hex_str: &str) -> Option<Ipv4Addr> {
    if hex_str.len() != 8 {
        return None;
    }
    let val = u32::from_str_radix(hex_str, 16).ok()?;
    Some(Ipv4Addr::from(val.to_le_bytes()))
}

fn subnets_collide(net1: Ipv4Addr, mask1: Ipv4Addr, route: &RouteEntry) -> bool {
    if route.mask == 0 {
        return false;
    }
    let m1 = u32::from(mask1);
    if m1 == 0 {
        return false;
    }
    let common_mask = m1 & route.mask;
    (u32::from(net1) & common_mask) == (route.dest & common_mask)
}

fn select_native_tap_slot<F>(mut iface_exists: F, routes: &[RouteEntry]) -> Option<NativeTapSlot>
where
    F: FnMut(&str) -> bool,
{
    let netmask = Ipv4Addr::new(255, 255, 255, 252);
    for idx in 0..NATIVE_TAP_SLOTS {
        let ifname = format!("amfs{idx}");
        if iface_exists(&ifname) {
            continue;
        }
        let third_octet = idx + 1;
        let network_ip = Ipv4Addr::new(10, 99, third_octet, 0);
        if routes
            .iter()
            .any(|route| subnets_collide(network_ip, netmask, route))
        {
            continue;
        }
        return Some(NativeTapSlot {
            ifname,
            host_ip: Ipv4Addr::new(10, 99, third_octet, 1),
            guest_ip: Ipv4Addr::new(10, 99, third_octet, 2),
            netmask,
            prefix_len: DEFAULT_PREFIX_LEN,
        });
    }
    None
}

fn open_tun_device() -> Result<OwnedRawFd, String> {
    let fd = unsafe {
        libc::open(
            b"/dev/net/tun\0".as_ptr().cast::<libc::c_char>(),
            libc::O_RDWR | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "open(/dev/net/tun) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(OwnedRawFd(fd))
}

fn open_inet_dgram_socket() -> Result<OwnedRawFd, String> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!(
            "socket(AF_INET, SOCK_DGRAM) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(OwnedRawFd(fd))
}

fn set_if_addr_ioctl(
    sock_fd: libc::c_int,
    ifname: &str,
    req_code: libc::Ioctl,
    ip: Ipv4Addr,
    label: &str,
) -> Result<(), String> {
    let mut ifr = IfReq::new(ifname)?;
    ifr.ifr_ifru.ifru_addr = ipv4_to_sockaddr(ip);
    let rc = unsafe { libc::ioctl(sock_fd, req_code, &mut ifr) };
    if rc < 0 {
        return Err(format!(
            "{label} ({ip}) on {ifname} failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn set_if_mtu_ioctl(sock_fd: libc::c_int, ifname: &str, mtu: u32) -> Result<(), String> {
    let mut ifr = IfReq::new(ifname)?;
    ifr.ifr_ifru.ifru_mtu = mtu as libc::c_int;
    let rc = unsafe { libc::ioctl(sock_fd, SIOCSIFMTU, &mut ifr) };
    if rc < 0 {
        return Err(format!(
            "SIOCSIFMTU ({mtu}) on {ifname} failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn set_if_up_ioctl(sock_fd: libc::c_int, ifname: &str, up: bool) -> Result<(), String> {
    let mut ifr = IfReq::new(ifname)?;
    let rc_get = unsafe { libc::ioctl(sock_fd, SIOCGIFFLAGS, &mut ifr) };
    if rc_get < 0 {
        return Err(format!(
            "SIOCGIFFLAGS on {ifname} failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let up_flag = libc::IFF_UP as libc::c_short;
    unsafe {
        if up {
            ifr.ifr_ifru.ifru_flags |= up_flag;
        } else {
            ifr.ifr_ifru.ifru_flags &= !up_flag;
        }
    }
    let rc_set = unsafe { libc::ioctl(sock_fd, SIOCSIFFLAGS, &mut ifr) };
    if rc_set < 0 {
        return Err(format!(
            "SIOCSIFFLAGS on {ifname} failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Async-signal-safe, allocation-free TAP creation for use in the forked private-netns helper.
/// Returns `Ok((effective_mtu, multi_queue, vhost_available))` or `Err((stage_code, raw_errno))`.
pub(super) unsafe fn try_create_tap_raw(
    ifname_buf: &[u8; libc::IFNAMSIZ],
    host_ip: Ipv4Addr,
    netmask: Ipv4Addr,
    requested_mtu: u32,
) -> Result<(u32, bool, bool), (u8, i32)> {
    let raw_errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    let make_ifr = || IfReq {
        ifr_name: *ifname_buf,
        ifr_ifru: IfReqUnion { raw: [0u8; 24] },
    };

    let tun_fd = libc::open(
        b"/dev/net/tun\0".as_ptr().cast::<libc::c_char>(),
        libc::O_RDWR | libc::O_CLOEXEC,
    );
    if tun_fd < 0 {
        return Err((1, raw_errno()));
    }

    let mut ifr_mq = make_ifr();
    ifr_mq.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI | IFF_MULTI_QUEUE;
    let multi_queue = if libc::ioctl(tun_fd, TUNSETIFF, &mut ifr_mq) == 0 {
        true
    } else {
        let mut ifr_sq = make_ifr();
        ifr_sq.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI;
        if libc::ioctl(tun_fd, TUNSETIFF, &mut ifr_sq) < 0 {
            let e = raw_errno();
            libc::close(tun_fd);
            return Err((2, e));
        }
        false
    };

    if libc::ioctl(tun_fd, TUNSETPERSIST, 1 as libc::c_int) < 0 {
        let e = raw_errno();
        libc::close(tun_fd);
        return Err((3, e));
    }
    libc::close(tun_fd);

    let sock_fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
    if sock_fd < 0 {
        return Err((4, raw_errno()));
    }

    let mut ifr_addr = make_ifr();
    ifr_addr.ifr_ifru.ifru_addr = ipv4_to_sockaddr(host_ip);
    if libc::ioctl(sock_fd, SIOCSIFADDR, &mut ifr_addr) < 0 {
        let e = raw_errno();
        libc::close(sock_fd);
        return Err((5, e));
    }

    let mut ifr_mask = make_ifr();
    ifr_mask.ifr_ifru.ifru_addr = ipv4_to_sockaddr(netmask);
    if libc::ioctl(sock_fd, SIOCSIFNETMASK, &mut ifr_mask) < 0 {
        let e = raw_errno();
        libc::close(sock_fd);
        return Err((6, e));
    }

    let mut ifr_mtu = make_ifr();
    ifr_mtu.ifr_ifru.ifru_mtu = requested_mtu as libc::c_int;
    let mtu = if libc::ioctl(sock_fd, SIOCSIFMTU, &mut ifr_mtu) == 0 {
        requested_mtu
    } else if requested_mtu != 1500 {
        let mut ifr_fb = make_ifr();
        ifr_fb.ifr_ifru.ifru_mtu = 1500;
        if libc::ioctl(sock_fd, SIOCSIFMTU, &mut ifr_fb) == 0 {
            1500
        } else {
            let e = raw_errno();
            libc::close(sock_fd);
            return Err((7, e));
        }
    } else {
        let e = raw_errno();
        libc::close(sock_fd);
        return Err((7, e));
    };

    let mut ifr_flags = make_ifr();
    if libc::ioctl(sock_fd, SIOCGIFFLAGS, &mut ifr_flags) < 0 {
        let e = raw_errno();
        libc::close(sock_fd);
        return Err((8, e));
    }
    ifr_flags.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
    if libc::ioctl(sock_fd, SIOCSIFFLAGS, &mut ifr_flags) < 0 {
        let e = raw_errno();
        libc::close(sock_fd);
        return Err((9, e));
    }

    // Best-effort bring `lo` up inside the private netns so local binds/self-connects work.
    let mut lo_name = [0u8; libc::IFNAMSIZ];
    lo_name[0] = b'l';
    lo_name[1] = b'o';
    let mut ifr_lo = IfReq {
        ifr_name: lo_name,
        ifr_ifru: IfReqUnion { raw: [0u8; 24] },
    };
    if libc::ioctl(sock_fd, SIOCGIFFLAGS, &mut ifr_lo) == 0 {
        ifr_lo.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        let _ = libc::ioctl(sock_fd, SIOCSIFFLAGS, &mut ifr_lo);
    }

    libc::close(sock_fd);

    let vhost_fd = libc::open(
        b"/dev/vhost-net\0".as_ptr().cast::<libc::c_char>(),
        libc::O_RDWR | libc::O_CLOEXEC,
    );
    let vhost = if vhost_fd >= 0 {
        libc::close(vhost_fd);
        true
    } else {
        false
    };

    Ok((mtu, multi_queue, vhost))
}

fn try_create_tap(
    ifname: &str,
    host_ip: Ipv4Addr,
    netmask: Ipv4Addr,
    requested_mtu: u32,
    delete_existing: bool,
) -> Result<(u32, bool, bool), String> {
    if delete_existing && Path::new(&format!("/sys/class/net/{ifname}")).exists() {
        debug!(ifname, "removing pre-existing TAP interface before recreating");
        delete_tap(ifname);
    }

    let tun_fd = open_tun_device()?;
    let mut ifr_mq = IfReq::new(ifname)?;
    ifr_mq.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI | IFF_MULTI_QUEUE;
    let multi_queue = if unsafe { libc::ioctl(tun_fd.0, TUNSETIFF, &mut ifr_mq) } == 0 {
        true
    } else {
        let mq_err = std::io::Error::last_os_error();
        debug!(
            ifname,
            error = %mq_err,
            "TUNSETIFF with IFF_MULTI_QUEUE failed, retrying single-queue"
        );
        let mut ifr_sq = IfReq::new(ifname)?;
        ifr_sq.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI;
        if unsafe { libc::ioctl(tun_fd.0, TUNSETIFF, &mut ifr_sq) } < 0 {
            return Err(format!(
                "TUNSETIFF on {ifname} failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        false
    };

    if unsafe { libc::ioctl(tun_fd.0, TUNSETPERSIST, 1 as libc::c_int) } < 0 {
        return Err(format!(
            "TUNSETPERSIST(1) on {ifname} failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // Interface is now persistent; close tun_fd before socket ioctls / error cleanup.
    drop(tun_fd);

    let config_res = (|| -> Result<u32, String> {
        let sock_fd = open_inet_dgram_socket()?;
        set_if_addr_ioctl(sock_fd.0, ifname, SIOCSIFADDR, host_ip, "SIOCSIFADDR")?;
        set_if_addr_ioctl(sock_fd.0, ifname, SIOCSIFNETMASK, netmask, "SIOCSIFNETMASK")?;

        let mtu = if set_if_mtu_ioctl(sock_fd.0, ifname, requested_mtu).is_ok() {
            requested_mtu
        } else if requested_mtu != 1500 && set_if_mtu_ioctl(sock_fd.0, ifname, 1500).is_ok() {
            warn!(
                ifname,
                requested_mtu,
                "TAP interface rejected requested MTU; fell back to 1500"
            );
            1500
        } else {
            return Err(format!("SIOCSIFMTU failed on {ifname} for {requested_mtu} and fallback 1500"));
        };

        set_if_up_ioctl(sock_fd.0, ifname, true)?;
        Ok(mtu)
    })();

    let mtu = match config_res {
        Ok(mtu) => mtu,
        Err(e) => {
            delete_tap(ifname);
            return Err(e);
        }
    };

    let vhost = probe_vhost_net();
    Ok((mtu, multi_queue, vhost))
}

fn delete_tap(ifname: &str) {
    if let Ok(sock_fd) = open_inet_dgram_socket() {
        let _ = set_if_up_ioctl(sock_fd.0, ifname, false);
    }

    let Ok(tun_fd) = open_tun_device() else {
        debug!(ifname, "cannot open /dev/net/tun during TAP teardown");
        return;
    };

    let Ok(mut ifr) = IfReq::new(ifname) else {
        return;
    };
    ifr.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI;
    let mut attached = unsafe { libc::ioctl(tun_fd.0, TUNSETIFF, &mut ifr) } == 0;
    if !attached && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        if let Ok(mut ifr_mq) = IfReq::new(ifname) {
            ifr_mq.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI | IFF_MULTI_QUEUE;
            attached = unsafe { libc::ioctl(tun_fd.0, TUNSETIFF, &mut ifr_mq) } == 0;
        }
    }

    if attached {
        if unsafe { libc::ioctl(tun_fd.0, TUNSETPERSIST, 0 as libc::c_int) } < 0 {
            debug!(
                ifname,
                error = %std::io::Error::last_os_error(),
                "TUNSETPERSIST(0) failed during TAP teardown"
            );
        }
    } else {
        debug!(
            ifname,
            error = %std::io::Error::last_os_error(),
            "TUNSETIFF failed during TAP teardown"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ifreq_layout_and_sockaddr_bytes() {
        assert_eq!(mem::size_of::<IfReqUnion>(), 24);
        assert_eq!(mem::size_of::<IfReq>(), 40);
        assert!(mem::align_of::<IfReq>() >= mem::align_of::<libc::sockaddr>());

        assert!(IfReq::new("").is_err());
        assert!(IfReq::new("0123456789abcdef").is_err()); // 16 bytes >= IFNAMSIZ
        assert!(IfReq::new("tap\0x").is_err());
        let ok = IfReq::new("amfs15").unwrap();
        assert_eq!(&ok.ifr_name[..7], b"amfs15\0");

        let sa = ipv4_to_sockaddr(Ipv4Addr::new(10, 99, 1, 1));
        assert_eq!(sa.sa_family, libc::AF_INET as libc::sa_family_t);
        let sin = unsafe { *(&sa as *const libc::sockaddr).cast::<libc::sockaddr_in>() };
        assert_eq!(sin.sin_addr.s_addr, u32::from_ne_bytes([10, 99, 1, 1]));
    }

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
    fn parse_proc_net_route_and_collision_detection() {
        let sample = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
enp3s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
tap0\t0000630A\t00000000\t0001\t0\t0\t0\tFCFFFFFF\t0\t0\t0
amfs1\t0001630A\t00000000\t0001\t0\t0\t0\tFCFFFFFF\t0\t0\t0
corp\t0003630A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";
        let routes = parse_proc_net_route(sample);
        // Default route (00000000 / 00000000) must be skipped.
        assert_eq!(routes.len(), 3);
        assert_eq!(Ipv4Addr::from(routes[0].dest), Ipv4Addr::new(10, 99, 0, 0));
        assert_eq!(
            Ipv4Addr::from(routes[0].mask),
            Ipv4Addr::new(255, 255, 255, 252)
        );
        assert_eq!(Ipv4Addr::from(routes[1].dest), Ipv4Addr::new(10, 99, 1, 0));
        assert_eq!(Ipv4Addr::from(routes[2].dest), Ipv4Addr::new(10, 99, 3, 0));
        assert_eq!(
            Ipv4Addr::from(routes[2].mask),
            Ipv4Addr::new(255, 255, 255, 0)
        );

        let mask30 = Ipv4Addr::new(255, 255, 255, 252);
        // 10.99.1.0/30 collides with route[1]
        assert!(routes
            .iter()
            .any(|r| subnets_collide(Ipv4Addr::new(10, 99, 1, 0), mask30, r)));
        // 10.99.2.0/30 does not collide
        assert!(!routes
            .iter()
            .any(|r| subnets_collide(Ipv4Addr::new(10, 99, 2, 0), mask30, r)));
        // 10.99.3.0/30 collides with /24 route[2]
        assert!(routes
            .iter()
            .any(|r| subnets_collide(Ipv4Addr::new(10, 99, 3, 0), mask30, r)));
    }

    #[test]
    fn select_native_tap_slot_skips_busy_and_colliding() {
        let route_table = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
tap0\t0000630A\t00000000\t0001\t0\t0\t0\tFCFFFFFF\t0\t0\t0
other\t0002630A\t00000000\t0001\t0\t0\t0\tFCFFFFFF\t0\t0\t0
";
        let routes = parse_proc_net_route(route_table);
        // tap0 exists, amfs0 exists -> idx 0 skipped;
        // idx 1 -> amfs1 uses 10.99.2.0/30 which collides with `other` -> skipped;
        // idx 2 -> amfs2 uses 10.99.3.0/30 -> selected!
        let slot = select_native_tap_slot(|name| name == "tap0" || name == "amfs0", &routes)
            .expect("should pick amfs2");
        assert_eq!(slot.ifname, "amfs2");
        assert_eq!(slot.host_ip, Ipv4Addr::new(10, 99, 3, 1));
        assert_eq!(slot.guest_ip, Ipv4Addr::new(10, 99, 3, 2));
        assert_eq!(slot.netmask, Ipv4Addr::new(255, 255, 255, 252));
        assert_eq!(slot.prefix_len, 30);

        // When all amfs0..15 exist, returns None so caller falls back to SLIRP.
        let none = select_native_tap_slot(|name| name.starts_with("amfs"), &routes);
        assert!(none.is_none());
    }

    #[test]
    fn slirp_fallback_allocates_dynamic_port_when_busy() {
        let busy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let busy_port = busy.local_addr().unwrap().port();

        let slirp = TapHandle::slirp_fallback(busy_port, 9000);
        match &slirp.mode {
            NetMode::Slirp {
                host_ip,
                host_port,
                guest_ip,
                guest_port,
                netmask,
                mtu,
            } => {
                assert_eq!(host_ip, "127.0.0.1");
                assert_ne!(*host_port, busy_port);
                assert_ne!(*host_port, 0);
                assert_eq!(guest_ip, DEFAULT_GUEST_IP);
                assert_eq!(*guest_port, busy_port);
                assert_eq!(netmask, "255.255.255.0");
                assert_eq!(*mtu, 1500);
            }
            other => panic!("expected SLIRP mode, got {other:?}"),
        }
        assert_eq!(
            slirp.mode.agent_addr(busy_port).port(),
            match slirp.mode {
                NetMode::Slirp { host_port, .. } => host_port,
                _ => unreachable!(),
            }
        );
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

        let slirp = TapHandle::slirp_fallback_with_ports(19999, 19999, 9000);
        assert_eq!(
            slirp.mode.agent_addr(19999),
            "127.0.0.1:19999".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(slirp.mode.label(), "slirp");
        assert_eq!(slirp.mode.mtu(), 1500);

        let vsock = NetMode::Vsock {
            cid: 100,
            port: 19999,
        };
        assert_eq!(vsock.label(), "virtio-vsock");
        assert_eq!(vsock.vsock_endpoint(), Some((100, 19999)));
        assert!(vsock.is_vsock());
        assert_eq!(vsock.mtu(), 0);
        assert_eq!(TransportPref::parse("vsock"), TransportPref::Vsock);
        assert_eq!(TransportPref::parse("TAP"), TransportPref::Tap);
        assert_eq!(TransportPref::parse("slirp"), TransportPref::Slirp);
        assert_eq!(TransportPref::parse("auto"), TransportPref::Auto);
    }
}
