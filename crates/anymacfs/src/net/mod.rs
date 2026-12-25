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

    pub const DEFAULT_AGENT_PORT: u16 = 19999;
    pub const DEFAULT_GUEST_IP: &str = "10.99.0.2";
    pub const DEFAULT_HOST_IP: &str = "10.99.0.1";
    pub const DEFAULT_NETMASK: &str = "255.255.255.0";
    pub const DEFAULT_PREFIX_LEN: u8 = 24;
    pub const DEFAULT_TAP_IFACE: &str = "amfs0";
    pub const AF_VSOCK: i32 = 40;
    pub const DEFAULT_VSOCK_CID: u32 = 3;

    pub async fn connect_tcp(addr: SocketAddr) -> std::io::Result<tokio::net::TcpStream> {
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

    #[derive(Debug)]
    pub struct TapHandle {
        mode: NetMode,
    }

    impl TapHandle {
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
            })
        }

        pub fn mode(&self) -> &NetMode {
            &self.mode
        }
    }
}
