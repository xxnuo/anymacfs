//! Private network namespace for the VM's TAP + vhost-net data path.
//!
//! The main process keeps the FUSE mount / WebUI in the host netns. A forked helper process
//! (root: `unshare(CLONE_NEWNET)`; non-root: `unshare(CLONE_NEWUSER|CLONE_NEWNET)` with the
//! caller mapped to in-namespace root) creates `tap0` + `10.99.0.1/30` inside the new
//! namespace and hands the namespace fds back over a `SOCK_SEQPACKET` socketpair. From then on:
//!
//! * QEMU is spawned with a `pre_exec` hook that `setns()`es into the user/net namespaces, so
//!   packets between guest and host never traverse the host's iptables/conntrack hooks and no
//!   `amfs*` device exists in the host netns.
//! * Agent TCP sockets are created by the helper (inside the namespace) and passed to the main
//!   process with `SCM_RIGHTS`; the main process then `connect()`s them itself. A socket stays
//!   bound to the namespace it was created in, so data flows host-process <-> guest with zero
//!   proxy copies.
//!
//! Everything executed in the forked helper (`helper_main`) uses raw Linux syscalls and stack
//! buffers exclusively — zero heap allocations, zero locks, zero `tracing` calls — so `fork()`
//! from a multi-threaded Tokio process can never deadlock.
//!
//! Cleanup is implicit: the namespace (and its tap) disappears once the last fd/process
//! referencing it is gone; the helper exits on EOF of the control socket (parent crash included).

use std::io;
use std::mem;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, OnceLock};

use tracing::debug;

use super::tap::try_create_tap_raw;

const REQ_NEW_SOCKET: u8 = b'S';
const MAX_MSG: usize = 64;

// Error stage codes returned by the allocation-free forked helper.
const STAGE_UNSHARE: u8 = 10;
const STAGE_SETGROUPS: u8 = 11;
const STAGE_UID_MAP: u8 = 12;
const STAGE_GID_MAP: u8 = 13;
const STAGE_NS_FD: u8 = 14;
const STAGE_SOCKET: u8 = 15;

fn stage_label(code: u8) -> &'static str {
    match code {
        1 => "open(/dev/net/tun)",
        2 => "ioctl(TUNSETIFF)",
        3 => "ioctl(TUNSETPERSIST)",
        4 => "socket(AF_INET, SOCK_DGRAM)",
        5 => "ioctl(SIOCSIFADDR)",
        6 => "ioctl(SIOCSIFNETMASK)",
        7 => "ioctl(SIOCSIFMTU)",
        8 => "ioctl(SIOCGIFFLAGS)",
        9 => "ioctl(SIOCSIFFLAGS)",
        STAGE_UNSHARE => "unshare",
        STAGE_SETGROUPS => "write(/proc/self/setgroups)",
        STAGE_UID_MAP => "write(/proc/self/uid_map)",
        STAGE_GID_MAP => "write(/proc/self/gid_map)",
        STAGE_NS_FD => "open(/proc/self/ns/*)",
        STAGE_SOCKET => "socket(AF_INET, SOCK_STREAM)",
        _ => "unknown",
    }
}

/// Parameters of the private tap, fixed before `fork()`.
#[derive(Debug, Clone)]
pub struct NetnsParams {
    pub ifname: String,
    pub host_ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub mtu: u32,
}

/// Result of the in-namespace tap setup.
#[derive(Debug, Clone, Copy)]
pub struct NetnsTapInfo {
    pub mtu: u32,
    pub multi_queue: bool,
    pub vhost: bool,
}

#[derive(Debug)]
pub struct PrivateNetns {
    ctl: Mutex<OwnedFd>,
    user_fd: Option<OwnedFd>,
    net_fd: OwnedFd,
    helper_pid: libc::pid_t,
    pub rootless: bool,
    pub tap: NetnsTapInfo,
}

/// Raw fds a spawned child must `setns()` into; plain integers so a `pre_exec` closure stays
/// async-signal-safe.
#[derive(Debug, Clone, Copy)]
pub struct NetnsEnter {
    user_fd: RawFd,
    net_fd: RawFd,
}

impl NetnsEnter {
    /// Joins the namespaces. Only raw syscalls; safe to call between `fork` and `exec`.
    pub fn enter(&self) -> io::Result<()> {
        unsafe {
            if self.user_fd >= 0 && libc::setns(self.user_fd, libc::CLONE_NEWUSER) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setns(self.net_fd, libc::CLONE_NEWNET) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[inline]
fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Allocation-free `sendmsg` usable both in parent and post-`fork` child.
unsafe fn send_msg_raw(sock: RawFd, payload: &[u8], fds: &[RawFd]) -> i32 {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let mut cbuf = [0u64; 8];
    let mut msg: libc::msghdr = mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let fd_bytes = mem::size_of_val(fds);
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(fd_bytes as u32) as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fd_bytes);
    }
    loop {
        let n = libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL);
        if n >= 0 {
            return 0;
        }
        let e = errno();
        if e != libc::EINTR {
            return e;
        }
    }
}

fn send_msg(sock: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let e = unsafe { send_msg_raw(sock, payload, fds) };
    if e == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(e))
    }
}

/// Receives one message; returns (payload length, received fds). `Ok((0, []))` means EOF.
fn recv_msg(sock: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    unsafe {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let mut cbuf = [0u64; 8];
        let mut msg: libc::msghdr = mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = mem::size_of_val(&cbuf) as _;
        let n = loop {
            let n = libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC);
            if n >= 0 {
                break n as usize;
            }
            if errno() != libc::EINTR {
                return Err(io::Error::last_os_error());
            }
        };
        let mut fds = Vec::new();
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let count = data_len / mem::size_of::<RawFd>();
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..count {
                    fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i))));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
        Ok((n, fds))
    }
}

/// Allocation-free raw file write for `/proc/self/{setgroups,uid_map,gid_map}`.
unsafe fn write_file_raw(path: &[u8], data: &[u8]) -> Result<(), i32> {
    let fd = libc::open(path.as_ptr().cast(), libc::O_WRONLY | libc::O_CLOEXEC);
    if fd < 0 {
        return Err(errno());
    }
    let n = libc::write(fd, data.as_ptr().cast(), data.len());
    let e = errno();
    libc::close(fd);
    if n as usize != data.len() {
        return Err(e);
    }
    Ok(())
}

/// Pre-encoded parameters for the forked child so `helper_main` performs zero allocations.
struct ChildPlan {
    rootless: bool,
    ifname_buf: [u8; libc::IFNAMSIZ],
    host_ip: Ipv4Addr,
    netmask: Ipv4Addr,
    mtu: u32,
    uid_map: [u8; 48],
    uid_map_len: usize,
    gid_map: [u8; 48],
    gid_map_len: usize,
}

unsafe fn child_fail(ctl: RawFd, stage: u8, err: i32) -> ! {
    let mut msg = [0u8; 6];
    msg[0] = 1;
    msg[1] = stage;
    msg[2..6].copy_from_slice(&err.to_le_bytes());
    let _ = send_msg_raw(ctl, &msg, &[]);
    libc::_exit(1)
}

/// Runs in the forked child. Strictly async-signal-safe (raw syscalls + stack buffers only).
unsafe fn helper_main(ctl: RawFd, plan: &ChildPlan) -> ! {
    // Drop every inherited fd (FUSE, sockets, ...) except the control socket, so a parent
    // crash cannot leave a /dev/fuse connection pinned by this helper.
    if ctl > 3 {
        libc::syscall(libc::SYS_close_range, 3u32, (ctl - 1) as u32, 0u32);
    }
    libc::syscall(libc::SYS_close_range, (ctl + 1) as u32, u32::MAX, 0u32);

    // Parent's async runtime handlers would write to closed/reused fds; make signals inert.
    for sig in [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGPIPE,
    ] {
        libc::signal(sig, libc::SIG_IGN);
    }
    libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    let mut set: libc::sigset_t = mem::zeroed();
    libc::sigemptyset(&mut set);
    libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());

    let flags = if plan.rootless {
        libc::CLONE_NEWUSER | libc::CLONE_NEWNET
    } else {
        libc::CLONE_NEWNET
    };
    if libc::unshare(flags) != 0 {
        child_fail(ctl, STAGE_UNSHARE, errno());
    }
    if plan.rootless {
        if let Err(e) = write_file_raw(b"/proc/self/setgroups\0", b"deny") {
            child_fail(ctl, STAGE_SETGROUPS, e);
        }
        if let Err(e) = write_file_raw(b"/proc/self/uid_map\0", &plan.uid_map[..plan.uid_map_len]) {
            child_fail(ctl, STAGE_UID_MAP, e);
        }
        if let Err(e) = write_file_raw(b"/proc/self/gid_map\0", &plan.gid_map[..plan.gid_map_len]) {
            child_fail(ctl, STAGE_GID_MAP, e);
        }
    }

    let tap = match try_create_tap_raw(&plan.ifname_buf, plan.host_ip, plan.netmask, plan.mtu) {
        Ok(t) => t,
        Err((stage, e)) => child_fail(ctl, stage, e),
    };

    let user_fd = if plan.rootless {
        libc::open(
            b"/proc/self/ns/user\0".as_ptr().cast(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    } else {
        -1
    };
    let net_fd = libc::open(
        b"/proc/self/ns/net\0".as_ptr().cast(),
        libc::O_RDONLY | libc::O_CLOEXEC,
    );
    if net_fd < 0 || (plan.rootless && user_fd < 0) {
        child_fail(ctl, STAGE_NS_FD, errno());
    }

    let mut ok = [0u8; 7];
    ok[0] = 0;
    ok[1..5].copy_from_slice(&tap.0.to_le_bytes());
    ok[5] = tap.1 as u8;
    ok[6] = tap.2 as u8;
    let mut fds = [0 as RawFd; 2];
    let n_fds = if plan.rootless {
        fds[0] = user_fd;
        fds[1] = net_fd;
        2
    } else {
        fds[0] = net_fd;
        1
    };
    if send_msg_raw(ctl, &ok, &fds[..n_fds]) != 0 {
        libc::_exit(1);
    }
    libc::close(net_fd);
    if user_fd >= 0 {
        libc::close(user_fd);
    }

    // Serve socket-creation requests until the parent closes the control socket.
    let mut buf = [0u8; 16];
    loop {
        let n = libc::recv(ctl, buf.as_mut_ptr().cast(), buf.len(), 0);
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n <= 0 {
            libc::_exit(0);
        }
        if buf[0] == REQ_NEW_SOCKET {
            let fd = libc::socket(
                libc::AF_INET,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            );
            if fd < 0 {
                let mut m = [0u8; 6];
                m[0] = 1;
                m[1] = STAGE_SOCKET;
                m[2..6].copy_from_slice(&errno().to_le_bytes());
                let _ = send_msg_raw(ctl, &m, &[]);
            } else {
                let _ = send_msg_raw(ctl, &[0u8], &[fd]);
                libc::close(fd);
            }
        } else {
            let _ = send_msg_raw(ctl, &[1u8, 0, 0, 0, 0, 0], &[]);
        }
    }
}

fn decode_child_error(buf: &[u8]) -> String {
    if buf.len() >= 6 {
        let stage = stage_label(buf[1]);
        let code = i32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
        format!("{stage}: {}", io::Error::from_raw_os_error(code))
    } else {
        "netns helper reported an error".into()
    }
}

impl PrivateNetns {
    /// Forks the namespace helper and waits for it to report the tap setup result.
    /// `rootless == true` additionally creates a user namespace (needs unprivileged userns).
    pub fn create(rootless: bool, params: NetnsParams) -> Result<Arc<Self>, String> {
        let if_bytes = params.ifname.as_bytes();
        if if_bytes.is_empty() || if_bytes.len() >= libc::IFNAMSIZ || if_bytes.contains(&0) {
            return Err(format!("invalid TAP interface name {:?}", params.ifname));
        }
        let mut ifname_buf = [0u8; libc::IFNAMSIZ];
        ifname_buf[..if_bytes.len()].copy_from_slice(if_bytes);

        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let uid_s = format!("0 {uid} 1\n");
        let gid_s = format!("0 {gid} 1\n");
        let mut uid_map = [0u8; 48];
        let mut gid_map = [0u8; 48];
        uid_map[..uid_s.len()].copy_from_slice(uid_s.as_bytes());
        gid_map[..gid_s.len()].copy_from_slice(gid_s.as_bytes());

        let plan = ChildPlan {
            rootless,
            ifname_buf,
            host_ip: params.host_ip,
            netmask: params.netmask,
            mtu: params.mtu,
            uid_map,
            uid_map_len: uid_s.len(),
            gid_map,
            gid_map_len: gid_s.len(),
        };

        let mut sv = [0 as RawFd; 2];
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        } != 0
        {
            return Err(format!("socketpair failed: {}", io::Error::last_os_error()));
        }
        let (parent_end, child_end) = (sv[0], sv[1]);

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let e = io::Error::last_os_error();
            unsafe {
                libc::close(parent_end);
                libc::close(child_end);
            }
            return Err(format!("fork failed: {e}"));
        }
        if pid == 0 {
            unsafe {
                libc::close(parent_end);
                helper_main(child_end, &plan);
            }
        }

        unsafe { libc::close(child_end) };
        let ctl = unsafe { OwnedFd::from_raw_fd(parent_end) };
        let tv = libc::timeval {
            tv_sec: 15,
            tv_usec: 0,
        };
        unsafe {
            libc::setsockopt(
                ctl.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&tv as *const libc::timeval).cast(),
                mem::size_of::<libc::timeval>() as u32,
            );
        }

        let reap = |pid: libc::pid_t| unsafe {
            libc::kill(pid, libc::SIGKILL);
            let mut st = 0;
            while libc::waitpid(pid, &mut st, 0) < 0 && errno() == libc::EINTR {}
        };

        let mut buf = [0u8; MAX_MSG];
        let (n, mut fds) = match recv_msg(ctl.as_raw_fd(), &mut buf) {
            Ok(v) => v,
            Err(e) => {
                reap(pid);
                return Err(format!("netns helper did not answer: {e}"));
            }
        };
        if n == 0 {
            reap(pid);
            return Err("netns helper exited before reporting".into());
        }
        if buf[0] != 0 {
            reap(pid);
            return Err(decode_child_error(&buf[..n]));
        }
        let want = if rootless { 2 } else { 1 };
        if n < 7 || fds.len() != want {
            reap(pid);
            return Err("malformed netns helper reply".into());
        }
        let tap = NetnsTapInfo {
            mtu: u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]),
            multi_queue: buf[5] != 0,
            vhost: buf[6] != 0,
        };
        let net_fd = fds.pop().expect("net fd");
        let user_fd = fds.pop();

        debug!(pid, rootless, mtu = tap.mtu, "private netns helper ready");
        Ok(Arc::new(Self {
            ctl: Mutex::new(ctl),
            user_fd,
            net_fd,
            helper_pid: pid,
            rootless,
            tap,
        }))
    }

    pub fn enter_handle(&self) -> NetnsEnter {
        NetnsEnter {
            user_fd: self.user_fd.as_ref().map_or(-1, |f| f.as_raw_fd()),
            net_fd: self.net_fd.as_raw_fd(),
        }
    }

    /// Creates a non-blocking `AF_INET` stream socket inside the namespace.
    pub fn new_socket(&self) -> io::Result<OwnedFd> {
        let ctl = self.ctl.lock().unwrap_or_else(|e| e.into_inner());
        send_msg(ctl.as_raw_fd(), &[REQ_NEW_SOCKET], &[])?;
        let mut buf = [0u8; MAX_MSG];
        let (n, mut fds) = recv_msg(ctl.as_raw_fd(), &mut buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "netns helper exited",
            ));
        }
        match fds.pop() {
            Some(fd) if buf[0] == 0 => Ok(fd),
            _ => Err(io::Error::other(decode_child_error(&buf[..n]))),
        }
    }
}

impl Drop for PrivateNetns {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.helper_pid, libc::SIGKILL);
            let mut st = 0;
            while libc::waitpid(self.helper_pid, &mut st, 0) < 0 && errno() == libc::EINTR {}
        }
    }
}

// --- connect routing -------------------------------------------------------------------------

static ROUTES: OnceLock<Mutex<Vec<(IpAddr, Arc<PrivateNetns>)>>> = OnceLock::new();

fn routes() -> &'static Mutex<Vec<(IpAddr, Arc<PrivateNetns>)>> {
    ROUTES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Routes `connect_tcp()` calls whose destination IP is `guest_ip` through `ns`.
pub fn register_route(guest_ip: IpAddr, ns: &Arc<PrivateNetns>) {
    let mut r = routes().lock().unwrap_or_else(|e| e.into_inner());
    r.retain(|(ip, _)| *ip != guest_ip);
    r.push((guest_ip, Arc::clone(ns)));
}

pub fn unregister_route(ns: &Arc<PrivateNetns>) {
    let mut r = routes().lock().unwrap_or_else(|e| e.into_inner());
    r.retain(|(_, n)| !Arc::ptr_eq(n, ns));
}

fn route_for(ip: IpAddr) -> Option<Arc<PrivateNetns>> {
    let r = routes().lock().unwrap_or_else(|e| e.into_inner());
    r.iter().find(|(i, _)| *i == ip).map(|(_, n)| Arc::clone(n))
}

/// Drop-in replacement for `tokio::net::TcpStream::connect(addr)` that creates the socket in the
/// VM's private network namespace when `addr` belongs to one; otherwise a plain connect.
#[allow(dead_code)]
pub async fn connect_tcp(addr: SocketAddr) -> io::Result<tokio::net::TcpStream> {
    if let Some(ns) = route_for(addr.ip()) {
        let fd = ns.new_socket()?;
        // SAFETY: `fd` is a fresh, owned, non-blocking TCP socket.
        let sock = unsafe { tokio::net::TcpSocket::from_raw_fd(fd.into_raw_fd()) };
        return sock.connect(addr).await;
    }
    tokio::net::TcpStream::connect(addr).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> NetnsParams {
        NetnsParams {
            ifname: "tap0".into(),
            host_ip: Ipv4Addr::new(10, 99, 0, 1),
            netmask: Ipv4Addr::new(255, 255, 255, 252),
            mtu: 9000,
        }
    }

    #[test]
    fn decode_child_error_formats_stage_and_errno() {
        let mut msg = [0u8; 6];
        msg[0] = 1;
        msg[1] = STAGE_UNSHARE;
        msg[2..6].copy_from_slice(&libc::EPERM.to_le_bytes());
        let text = decode_child_error(&msg);
        assert!(text.contains("unshare"));
        assert!(text.contains("Permission denied") || text.contains("Operation not permitted"));
    }

    /// Exercises the real helper when the host allows unprivileged user namespaces + /dev/net/tun;
    /// silently skipped otherwise (CI sandboxes).
    #[test]
    fn rootless_helper_roundtrip_or_skip() {
        let rootless = unsafe { libc::geteuid() } != 0;
        let ns = match PrivateNetns::create(rootless, params()) {
            Ok(ns) => ns,
            Err(e) => {
                eprintln!("skipping private netns test: {e}");
                return;
            }
        };
        assert_eq!(ns.tap.mtu, 9000);
        let fd = ns.new_socket().expect("socket in netns");
        let mut st: libc::stat = unsafe { mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) }, 0);
        let enter = ns.enter_handle();
        assert!(enter.net_fd >= 0);
    }

    #[tokio::test]
    async fn connect_tcp_routes_to_private_netns_and_cleans_up() {
        let rootless = unsafe { libc::geteuid() } != 0;
        let ns = match PrivateNetns::create(rootless, params()) {
            Ok(ns) => ns,
            Err(_) => return,
        };
        let ip = Ipv4Addr::new(10, 99, 0, 1);
        register_route(IpAddr::V4(ip), &ns);
        // Bind a TCP listener inside the private netns using a socket from the helper.
        let lfd = ns.new_socket().expect("listener fd");
        let lsock = unsafe { tokio::net::TcpSocket::from_raw_fd(lfd.into_raw_fd()) };
        lsock.bind(SocketAddr::from((ip, 0))).expect("bind in netns");
        let listener = lsock.listen(4).expect("listen in netns");
        let addr = listener.local_addr().unwrap();

        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let client = connect_tcp(addr).await.expect("connect_tcp into private netns");
        let (_srv, peer) = accept.await.unwrap();
        assert_eq!(peer.ip(), IpAddr::V4(ip));
        drop(client);
        unregister_route(&ns);
        assert!(route_for(IpAddr::V4(ip)).is_none());
    }
}
