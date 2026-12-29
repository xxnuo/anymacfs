pub mod usernet;
#[cfg(target_os = "linux")]
pub mod netns;
pub mod pool;
#[cfg(target_os = "linux")]
pub mod tap;
#[cfg(target_os = "linux")]
pub mod vsock;

#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use netns::connect_tcp;
#[allow(unused_imports)]
pub use pool::{AgentEndpoint, AgentPool, PooledConn, RpcError};
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use tap::{
    has_cap_net_admin, has_cap_sys_admin, probe_tun_device, probe_vhost_net, NetMode, TapHandle,
    TransportPref, DEFAULT_AGENT_PORT, DEFAULT_GUEST_IP, DEFAULT_HOST_IP, DEFAULT_NETMASK,
    DEFAULT_PREFIX_LEN, DEFAULT_TAP_IFACE,
};
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use vsock::{
    probe_af_vsock, probe_vhost_vsock_device, VsockReservation, AF_VSOCK, DEFAULT_VSOCK_CID,
};

#[cfg(not(target_os = "linux"))]
pub use non_linux::*;

#[cfg(not(target_os = "linux"))]
mod non_linux {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};

    use tracing::{info, warn};

    use crate::net::usernet::UserNetBridge;

    pub const DEFAULT_AGENT_PORT: u16 = 19999;
    pub const DEFAULT_GUEST_IP: &str = "10.99.0.2";
    pub const DEFAULT_HOST_IP: &str = "10.99.0.1";
    pub const DEFAULT_NETMASK: &str = "255.255.255.0";
    pub const DEFAULT_PREFIX_LEN: u8 = 24;
    pub const DEFAULT_TAP_IFACE: &str = "amfs0";
    pub const DEFAULT_STREAM_MTU: u16 = 9000;
    pub const AF_VSOCK: i32 = 40;
    pub const DEFAULT_VSOCK_CID: u32 = 3;

    pub async fn connect_tcp(addr: SocketAddr) -> std::io::Result<tokio::net::TcpStream> {
        #[cfg(windows)]
        {
            if addr.is_ipv4() && addr.ip().is_loopback() {
                use std::os::windows::io::AsRawSocket;
                if let Ok(sock) = tokio::net::TcpSocket::new_v4() {
                    crate::net::usernet::enable_loopback_fast_path(sock.as_raw_socket() as usize);
                    if let Ok(stream) = sock.connect(addr).await {
                        return Ok(stream);
                    }
                }
            }
        }
        tokio::net::TcpStream::connect(addr).await
    }

    pub fn has_cap_net_admin() -> bool {
        false
    }

    pub fn has_cap_sys_admin() -> bool {
        false
    }

    pub fn probe_tun_device() -> bool {
        false
    }

    pub fn probe_vhost_net() -> bool {
        false
    }

    pub fn probe_af_vsock() -> bool {
        false
    }

    pub fn probe_vhost_vsock_device() -> bool {
        false
    }

    #[derive(Debug)]
    pub struct VsockReservation;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TransportPref {
        Auto,
        Vsock,
        Tap,
        Stream,
        Slirp,
    }

    impl TransportPref {
        pub fn parse(s: &str) -> Self {
            match s.trim().to_ascii_lowercase().as_str() {
                "vsock" | "virtio-vsock" => Self::Vsock,
                "tap" | "vhost" | "vhost-net" | "tcp" => Self::Tap,
                "stream" | "usernet" | "smoltcp" => Self::Stream,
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
        /// High-throughput driverless QEMU `-netdev stream` + in-process `smoltcp` userspace
        /// Ethernet/TCP bridge with MTU 9000 jumbo frames (bypasses single-threaded `libslirp`).
        Stream {
            stream_port: u16,
            host_ip: String,
            host_port: u16,
            guest_ip: String,
            guest_port: u16,
            netmask: String,
            mtu: u32,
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
                Self::Stream {
                    host_ip, host_port, ..
                }
                | Self::Slirp {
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
                Self::Tap { .. } | Self::Stream { .. } | Self::Slirp { .. } => None,
            }
        }

        pub fn is_vsock(&self) -> bool {
            matches!(self, Self::Vsock { .. })
        }

        pub fn guest_ip(&self) -> &str {
            match self {
                Self::Vsock { .. } => "",
                Self::Tap { guest_ip, .. }
                | Self::Stream { guest_ip, .. }
                | Self::Slirp { guest_ip, .. } => guest_ip,
            }
        }

        pub fn netmask(&self) -> &str {
            match self {
                Self::Vsock { .. } => "",
                Self::Tap { netmask, .. }
                | Self::Stream { netmask, .. }
                | Self::Slirp { netmask, .. } => netmask,
            }
        }

        pub fn mtu(&self) -> u32 {
            match self {
                Self::Vsock { .. } => 0,
                Self::Tap { mtu, .. } | Self::Stream { mtu, .. } | Self::Slirp { mtu, .. } => *mtu,
            }
        }

        pub fn label(&self) -> &'static str {
            match self {
                Self::Vsock { .. } => "virtio-vsock",
                Self::Tap { vhost: true, .. } => "tap+vhost-net",
                Self::Tap { vhost: false, .. } => "tap",
                Self::Stream { .. } => "usernet-stream",
                Self::Slirp { .. } => "slirp",
            }
        }
    }

    #[derive(Debug)]
    pub struct TapHandle {
        mode: NetMode,
        bridge: Option<UserNetBridge>,
    }

    impl TapHandle {
        pub fn setup_stream(guest_port: u16, requested_mtu: u32) -> std::io::Result<Self> {
            let mtu = u16::try_from(requested_mtu)
                .unwrap_or(DEFAULT_STREAM_MTU)
                .clamp(1500, 9000);
            let guest_ipv4: Ipv4Addr = DEFAULT_GUEST_IP
                .parse()
                .unwrap_or(Ipv4Addr::new(10, 99, 0, 2));
            let bridge = UserNetBridge::start(guest_ipv4, guest_port, mtu)?;
            let stream_port = bridge.stream_port();
            let host_port = bridge.proxy_port();
            info!(
                stream_port,
                proxy_port = host_port,
                mtu,
                "started driverless userspace Ethernet/TCP bridge (QEMU -netdev stream)"
            );
            Ok(Self {
                mode: NetMode::Stream {
                    stream_port,
                    host_ip: "127.0.0.1".to_string(),
                    host_port,
                    guest_ip: DEFAULT_GUEST_IP.to_string(),
                    guest_port,
                    netmask: DEFAULT_NETMASK.to_string(),
                    mtu: u32::from(mtu),
                },
                bridge: Some(bridge),
            })
        }

        pub fn setup_slirp(guest_port: u16) -> std::io::Result<Self> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let host_port = listener.local_addr()?.port();
            drop(listener);
            Ok(Self {
                mode: NetMode::Slirp {
                    host_ip: "127.0.0.1".to_string(),
                    host_port,
                    guest_ip: DEFAULT_GUEST_IP.to_string(),
                    guest_port,
                    netmask: DEFAULT_NETMASK.to_string(),
                    mtu: 1500,
                },
                bridge: None,
            })
        }

        /// Selects high-throughput `UserNetBridge` (`-netdev stream`, MTU 9000) by default on
        /// Windows, falling back cleanly to SLIRP if `ANYMACFS_TRANSPORT=slirp` is requested or
        /// bridge startup fails.
        pub fn setup_windows_default(guest_port: u16, requested_mtu: u32) -> std::io::Result<Self> {
            if matches!(TransportPref::from_env(), TransportPref::Slirp) {
                return Self::setup_slirp(guest_port);
            }
            let mtu = if requested_mtu >= 1500 {
                requested_mtu
            } else {
                u32::from(DEFAULT_STREAM_MTU)
            };
            match Self::setup_stream(guest_port, mtu) {
                Ok(h) => Ok(h),
                Err(e) => {
                    warn!(
                        error = %e,
                        "UserNetBridge (-netdev stream) failed to start; falling back to QEMU SLIRP"
                    );
                    Self::setup_slirp(guest_port)
                }
            }
        }

        pub fn mode(&self) -> &NetMode {
            &self.mode
        }

        pub fn teardown(&mut self) {
            if let Some(mut b) = self.bridge.take() {
                b.shutdown();
            }
        }
    }
}
