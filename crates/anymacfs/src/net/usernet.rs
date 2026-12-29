//! Pure-Rust, driver-free, unprivileged high-throughput userspace Ethernet/TCP bridge
//! (`UserNetBridge`) for QEMU `-netdev stream`.
//!
//! Replaces QEMU's `libslirp` (~36 MB/s cap) by bridging QEMU's length-prefixed raw
//! Ethernet stream directly into an embedded `smoltcp` TCP/IPv4 stack running on a
//! dedicated single-threaded OS event loop, exposing a transparent local TCP proxy
//! port (`127.0.0.1:{proxy_port}`) compatible with [`crate::net::AgentPool`].

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use tracing::{debug, trace, warn};

/// Ethernet header length (dst MAC + src MAC + EtherType, without FCS).
pub const ETHERNET_HEADER_LEN: usize = 14;
/// Minimum valid Ethernet frame length on the QEMU stream wire (header only).
pub const MIN_FRAME_LEN: usize = ETHERNET_HEADER_LEN;
/// Maximum valid Ethernet frame length accepted on the QEMU stream wire.
pub const MAX_FRAME_LEN: usize = 16_384;
/// Default Jumbo MTU matching QEMU `-device virtio-net-pci,...,host_mtu=9000`.
pub const DEFAULT_MTU: u16 = 9000;

/// Host-side virtual NIC MAC address (`52:54:00:12:34:01`).
const HOST_MAC: EthernetAddress = EthernetAddress([0x52, 0x54, 0x00, 0x12, 0x34, 0x01]);

/// Socket kernel buffer target (4 MiB, best-effort).
const SOCKET_BUF_BYTES: i32 = 4 * 1024 * 1024;
/// Per-connection smoltcp TCP receive buffer (1 MiB -> window scaling enabled, L3-cache friendly).
const TCP_RX_BUF_SIZE: usize = 1024 * 1024;
/// Per-connection smoltcp TCP send buffer (1 MiB).
const TCP_TX_BUF_SIZE: usize = 1024 * 1024;
/// TCP retransmission/liveness timeout for smoltcp sockets (paired with 10s keep-alive
/// so long-running macOS Recovery control RPCs like mounting large physical exFAT/APFS
/// volumes or waiting for interactive FileVault unlock are never killed with early EOF).
const TCP_TIMEOUT_SECS: u64 = 120;
/// Periodic TCP keep-alive probe interval for idle or slow-RPC connections.
const TCP_KEEPALIVE_SECS: u64 = 10;

/// Maximum concurrent proxied `AgentPool` connections.
const MAX_PROXY_CONNS: usize = 64;
/// Ephemeral local port range for smoltcp outbound TCP connections to guest.
const EPHEMERAL_PORT_MIN: u16 = 40_000;
const EPHEMERAL_PORT_MAX: u16 = 60_000;

/// Batch read chunk size from the QEMU stream socket.
const STREAM_READ_CHUNK: usize = 256 * 1024;
/// Soft cap on queued RX frames waiting for `iface.poll()`.
const MAX_RX_QUEUE_FRAMES: usize = 512;
/// Soft cap on queued TX frames before applying backpressure to `smoltcp`.
const MAX_TX_QUEUE_FRAMES: usize = 512;
/// High-water mark for buffered wire bytes waiting to flush to the QEMU stream.
const MAX_TX_WIRE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum cached frame buffers kept in the single-threaded pool.
const MAX_POOLED_FRAMES: usize = 1024;
/// Maximum iterations per connection per event loop tick to ensure fairness.
const MAX_CHUNKS_PER_CONN_TICK: usize = 32;
/// Upper bound on `poll` / `WSAPoll` sleep duration in milliseconds.
const MAX_POLL_WAIT_MS: u32 = 2;

/// Pure-Rust userspace Ethernet/TCP bridge for QEMU `-netdev stream`.
pub struct UserNetBridge {
    stream_port: u16,
    proxy_port: u16,
    mtu: u16,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for UserNetBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserNetBridge")
            .field("stream_port", &self.stream_port)
            .field("proxy_port", &self.proxy_port)
            .field("mtu", &self.mtu)
            .field("running", &self.worker.is_some())
            .finish()
    }
}

impl UserNetBridge {
    /// Starts the userspace Ethernet/TCP bridge on a dedicated high-throughput OS thread.
    ///
    /// - Binds `stream_listener` on `127.0.0.1:0` for QEMU `-netdev stream,server=off,...`.
    /// - Binds `proxy_listener` on `127.0.0.1:0` for transparent `AgentPool` connections.
    /// - Configures the virtual Ethernet interface with `mtu` (IP payload MTU, e.g. 9000 or 1500).
    pub fn start(guest_ip: Ipv4Addr, guest_port: u16, mtu: u16) -> io::Result<Self> {
        if (mtu as usize) < 68 || (mtu as usize) + ETHERNET_HEADER_LEN > MAX_FRAME_LEN {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "invalid usernet MTU {mtu}: must be in 68..={}",
                    MAX_FRAME_LEN - ETHERNET_HEADER_LEN
                ),
            ));
        }
        if guest_port == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid usernet guest_port 0",
            ));
        }

        let stream_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let stream_port = stream_listener.local_addr()?.port();
        stream_listener.set_nonblocking(true)?;

        let proxy_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let proxy_port = proxy_listener.local_addr()?.port();
        proxy_listener.set_nonblocking(true)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_worker = Arc::clone(&shutdown);

        let worker = thread::Builder::new()
            .name("anymacfs-usernet".to_string())
            .spawn(move || {
                let mut engine = BridgeEngine::new(
                    stream_listener,
                    proxy_listener,
                    guest_ip,
                    guest_port,
                    mtu,
                    shutdown_worker,
                );
                engine.run();
            })?;

        debug!(
            stream_port,
            proxy_port,
            %guest_ip,
            guest_port,
            mtu,
            "UserNetBridge started"
        );

        Ok(Self {
            stream_port,
            proxy_port,
            mtu,
            shutdown,
            worker: Some(worker),
        })
    }

    /// Local TCP port where QEMU `-netdev stream,server=off` should connect.
    #[inline]
    pub fn stream_port(&self) -> u16 {
        self.stream_port
    }

    /// Local TCP proxy port where `AgentPool` connects (`127.0.0.1:{proxy_port}`).
    #[inline]
    pub fn proxy_port(&self) -> u16 {
        self.proxy_port
    }

    /// Configured IP MTU of the virtual Ethernet link.
    #[allow(dead_code)]
    #[inline]
    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    /// Signals the background bridge thread to exit cleanly and joins it.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            // Best-effort loopback poke to wake the worker immediately if blocked in poll/WSAPoll.
            let _ = TcpStream::connect_timeout(
                &SocketAddr::from((Ipv4Addr::LOCALHOST, self.proxy_port)),
                Duration::from_millis(20),
            );
            let _ = handle.join();
        }
    }
}

impl Drop for UserNetBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ============================================================================
// QEMU -netdev stream framing codec ([u32 BE len][raw ethernet frame])
// ============================================================================

/// Error returned when decoding QEMU `-netdev stream` length-prefixed frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameDecodeError {
    /// Declared frame length is outside `[MIN_FRAME_LEN, MAX_FRAME_LEN]`.
    InvalidLength(u32),
}

impl fmt::Display for FrameDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidLength(len) => write!(
                f,
                "invalid QEMU stream frame length {len} (valid range {MIN_FRAME_LEN}..={MAX_FRAME_LEN})"
            ),
        }
    }
}

impl std::error::Error for FrameDecodeError {}

/// Single-threaded reusable buffer pool for Ethernet frames to avoid hot-path allocations.
#[derive(Debug, Default)]
struct FramePool {
    free: Vec<Vec<u8>>,
}

impl FramePool {
    fn new() -> Self {
        Self {
            free: Vec::with_capacity(128),
        }
    }

    #[inline]
    fn take(&mut self, len: usize) -> Vec<u8> {
        let mut buf = self
            .free
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(len.max(2048)));
        buf.clear();
        if buf.capacity() < len {
            buf.reserve(len - buf.capacity());
        }
        buf
    }

    #[inline]
    fn recycle(&mut self, mut buf: Vec<u8>) {
        if self.free.len() < MAX_POOLED_FRAMES && buf.capacity() <= MAX_FRAME_LEN * 2 {
            buf.clear();
            self.free.push(buf);
        }
    }
}

/// Incremental decoder for QEMU `-netdev stream` frames (`[u32 BE len][frame]`).
pub(crate) struct FrameDecoder {
    buf: Vec<u8>,
    head: usize,
}

impl FrameDecoder {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(STREAM_READ_CHUNK * 2),
            head: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.buf.clear();
        self.head = 0;
    }

    #[inline]
    pub(crate) fn buffered_len(&self) -> usize {
        self.buf.len() - self.head
    }

    /// Appends raw wire bytes into the decoder buffer.
    pub(crate) fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.maybe_compact(data.len());
        self.buf.extend_from_slice(data);
    }

    /// Reads available bytes from a non-blocking stream directly into the decoder buffer.
    pub(crate) fn read_from(&mut self, stream: &mut impl Read) -> io::Result<usize> {
        self.maybe_compact(STREAM_READ_CHUNK);
        let old_len = self.buf.len();
        self.buf.resize(old_len + STREAM_READ_CHUNK, 0);
        match stream.read(&mut self.buf[old_len..]) {
            Ok(n) => {
                self.buf.truncate(old_len + n);
                Ok(n)
            }
            Err(e) => {
                self.buf.truncate(old_len);
                Err(e)
            }
        }
    }

    /// Pops the next complete Ethernet frame, recycling a buffer from `pool` if provided.
    fn next_frame_with_pool(
        &mut self,
        pool: Option<&mut FramePool>,
    ) -> Result<Option<Vec<u8>>, FrameDecodeError> {
        let avail = self.buf.len() - self.head;
        if avail < 4 {
            return Ok(None);
        }
        let len_bytes: [u8; 4] = [
            self.buf[self.head],
            self.buf[self.head + 1],
            self.buf[self.head + 2],
            self.buf[self.head + 3],
        ];
        let frame_len = u32::from_be_bytes(len_bytes);
        let frame_len_usize = frame_len as usize;
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&frame_len_usize) {
            return Err(FrameDecodeError::InvalidLength(frame_len));
        }
        if avail < 4 + frame_len_usize {
            return Ok(None);
        }

        let start = self.head + 4;
        let end = start + frame_len_usize;
        let mut frame = match pool {
            Some(p) => p.take(frame_len_usize),
            None => Vec::with_capacity(frame_len_usize),
        };
        frame.extend_from_slice(&self.buf[start..end]);
        self.head = end;
        if self.head == self.buf.len() {
            self.buf.clear();
            self.head = 0;
        }
        Ok(Some(frame))
    }

    /// Pops the next complete Ethernet frame without an external buffer pool.
    #[cfg(test)]
    pub(crate) fn next_frame(&mut self) -> Result<Option<Vec<u8>>, FrameDecodeError> {
        self.next_frame_with_pool(None)
    }

    #[inline]
    fn maybe_compact(&mut self, needed: usize) {
        if self.head == self.buf.len() {
            self.buf.clear();
            self.head = 0;
            return;
        }
        if self.head > 0
            && (self.head >= 64 * 1024 || self.buf.capacity() - self.buf.len() < needed)
        {
            let remaining = self.buf.len() - self.head;
            self.buf.copy_within(self.head.., 0);
            self.buf.truncate(remaining);
            self.head = 0;
        }
    }
}

/// Encodes a raw Ethernet frame into QEMU `-netdev stream` wire format (`[u32 BE len][frame]`).
#[inline]
pub(crate) fn encode_frame_into(frame: &[u8], out: &mut Vec<u8>) {
    debug_assert!(
        (MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&frame.len()),
        "encoded frame length {} out of valid range",
        frame.len()
    );
    out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
    out.extend_from_slice(frame);
}

// ============================================================================
// smoltcp Virtual Ethernet Device
// ============================================================================

struct VirtualEthernetDevice {
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
    pool: Rc<RefCell<FramePool>>,
    max_eth_frame_size: usize,
    tx_backpressure: bool,
    tx_throttled: bool,
}

impl VirtualEthernetDevice {
    fn new(mtu: u16, pool: Rc<RefCell<FramePool>>) -> Self {
        Self {
            rx_queue: VecDeque::with_capacity(256),
            tx_queue: VecDeque::with_capacity(256),
            pool,
            max_eth_frame_size: mtu as usize + ETHERNET_HEADER_LEN,
            tx_backpressure: false,
            tx_throttled: false,
        }
    }

    fn clear_queues(&mut self) {
        let mut pool = self.pool.borrow_mut();
        while let Some(buf) = self.rx_queue.pop_front() {
            pool.recycle(buf);
        }
        while let Some(buf) = self.tx_queue.pop_front() {
            pool.recycle(buf);
        }
        self.tx_backpressure = false;
        self.tx_throttled = false;
    }
}

struct VirtualRxToken {
    buf: Vec<u8>,
    pool: Rc<RefCell<FramePool>>,
}

impl RxToken for VirtualRxToken {
    fn consume<R, F>(mut self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        let res = f(&self.buf);
        let buf = std::mem::take(&mut self.buf);
        self.pool.borrow_mut().recycle(buf);
        res
    }
}

struct VirtualTxToken<'a> {
    tx_queue: &'a mut VecDeque<Vec<u8>>,
    pool: Rc<RefCell<FramePool>>,
}

impl<'a> TxToken for VirtualTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = self.pool.borrow_mut().take(len);
        buf.resize(len, 0);
        let res = f(&mut buf);
        self.tx_queue.push_back(buf);
        res
    }
}

impl Device for VirtualEthernetDevice {
    type RxToken<'a> = VirtualRxToken where Self: 'a;
    type TxToken<'a> = VirtualTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        // Allow RX processing (and any resulting ACKs/ARP replies) even when outbound data TX
        // is throttled by `tx_backpressure`, preventing bidirectional stream deadlocks.
        if self.tx_queue.len() >= MAX_TX_QUEUE_FRAMES * 2 {
            self.tx_throttled = true;
            return None;
        }
        let buf = self.rx_queue.pop_front()?;
        let rx = VirtualRxToken {
            buf,
            pool: Rc::clone(&self.pool),
        };
        let tx = VirtualTxToken {
            tx_queue: &mut self.tx_queue,
            pool: Rc::clone(&self.pool),
        };
        Some((rx, tx))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        if self.tx_backpressure || self.tx_queue.len() >= MAX_TX_QUEUE_FRAMES {
            self.tx_throttled = true;
            return None;
        }
        Some(VirtualTxToken {
            tx_queue: &mut self.tx_queue,
            pool: Rc::clone(&self.pool),
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.max_eth_frame_size;
        // Skip RX checksum verification (loopback is lossless), always compute TX checksums
        // because QEMU virtio-net runs with csum=off.
        let mut csum = ChecksumCapabilities::ignored();
        csum.ipv4 = Checksum::Tx;
        csum.tcp = Checksum::Tx;
        csum.udp = Checksum::Tx;
        csum.icmpv4 = Checksum::Tx;
        caps.checksum = csum;
        caps
    }
}

// ============================================================================
// Bridge Event Loop Engine
// ============================================================================

struct ProxyConn {
    stream: TcpStream,
    handle: SocketHandle,
    local_port: u16,
    local_read_eof: bool,
    local_write_shutdown: bool,
    want_local_write: bool,
    aborting: bool,
}

struct BridgeEngine {
    stream_listener: TcpListener,
    proxy_listener: TcpListener,
    qemu_stream: Option<TcpStream>,
    guest_ip: Ipv4Address,
    guest_port: u16,
    shutdown: Arc<AtomicBool>,

    start_time: Instant,
    pool: Rc<RefCell<FramePool>>,
    device: VirtualEthernetDevice,
    iface: Interface,
    sockets: SocketSet<'static>,

    decoder: FrameDecoder,
    tx_wire_buf: Vec<u8>,
    tx_wire_head: usize,

    conns: Vec<ProxyConn>,
    next_ephemeral_port: u16,
    poll_fds: Vec<RawPollEntry>,
}

impl BridgeEngine {
    fn new(
        stream_listener: TcpListener,
        proxy_listener: TcpListener,
        guest_ip: Ipv4Addr,
        guest_port: u16,
        mtu: u16,
        shutdown: Arc<AtomicBool>,
    ) -> Self {
        let start_time = Instant::now();
        let now = SmolInstant::from_micros(0);
        let pool = Rc::new(RefCell::new(FramePool::new()));
        let mut device = VirtualEthernetDevice::new(mtu, Rc::clone(&pool));

        let g = guest_ip.octets();
        let host_ip = derive_host_ip(guest_ip);
        let host_cidr = Ipv4Cidr::new(host_ip, 24);
        let guest_ip_smol = Ipv4Address::new(g[0], g[1], g[2], g[3]);

        let mut config = Config::new(HOST_MAC.into());
        config.random_seed = rand::random::<u64>().max(1);
        let mut iface = Interface::new(config, &mut device, now);
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::Ipv4(host_cidr))
                .expect("smoltcp interface IP address table has capacity");
        });

        let sockets = SocketSet::new(Vec::with_capacity(MAX_PROXY_CONNS));

        Self {
            stream_listener,
            proxy_listener,
            qemu_stream: None,
            guest_ip: guest_ip_smol,
            guest_port,
            shutdown,
            start_time,
            pool,
            device,
            iface,
            sockets,
            decoder: FrameDecoder::new(),
            tx_wire_buf: Vec::with_capacity(STREAM_READ_CHUNK * 2),
            tx_wire_head: 0,
            conns: Vec::with_capacity(MAX_PROXY_CONNS),
            next_ephemeral_port: EPHEMERAL_PORT_MIN,
            poll_fds: Vec::with_capacity(MAX_PROXY_CONNS + 2),
        }
    }

    #[inline]
    fn now(&self) -> SmolInstant {
        SmolInstant::from_micros(self.start_time.elapsed().as_micros() as i64)
    }

    fn run(&mut self) {
        let mut idle_yields: u32 = 0;

        while !self.shutdown.load(Ordering::Acquire) {
            let mut progress = false;

            // 1. Accept QEMU stream connection if not currently connected.
            if self.qemu_stream.is_none() {
                if self.accept_qemu_stream() {
                    progress = true;
                }
            }

            // 2. Accept incoming local proxy connections.
            if self.accept_proxy_conns() {
                progress = true;
            }

            // 3. If QEMU stream is active, run the full RX -> smoltcp -> proxy -> smoltcp -> TX pass.
            if self.qemu_stream.is_some() {
                if self.read_qemu_stream() {
                    progress = true;
                }

                // Update TX backpressure status before polling smoltcp.
                let pending_wire = self.tx_wire_buf.len() - self.tx_wire_head;
                self.device.tx_backpressure = pending_wire >= MAX_TX_WIRE_BYTES;
                self.device.tx_throttled = false;

                let now = self.now();
                if !self.device.rx_queue.is_empty() {
                    if self.iface.poll(now, &mut self.device, &mut self.sockets)
                        == PollResult::SocketStateChanged
                    {
                        progress = true;
                    }
                }

                if self.pump_proxy_conns() {
                    progress = true;
                }

                let now = self.now();
                if self.iface.poll(now, &mut self.device, &mut self.sockets)
                    == PollResult::SocketStateChanged
                {
                    progress = true;
                }

                if self.flush_qemu_stream() {
                    progress = true;
                }

                // If smoltcp wanted to emit more frames and we freed wire space, keep spinning.
                let pending_wire_after = self.tx_wire_buf.len() - self.tx_wire_head;
                if self.device.tx_throttled
                    && pending_wire_after < MAX_TX_WIRE_BYTES
                    && self.device.tx_queue.len() < MAX_TX_QUEUE_FRAMES
                {
                    progress = true;
                }
            }

            if progress {
                idle_yields = 0;
                continue;
            }

            // Check whether smoltcp needs an immediate timer poll.
            let now = self.now();
            let smol_delay = if self.qemu_stream.is_some() {
                self.iface.poll_delay(now, &self.sockets)
            } else {
                None
            };
            if smol_delay == Some(SmolDuration::ZERO) && !self.device.tx_throttled {
                continue;
            }

            // Brief cooperative yield before sleeping in OS poll to absorb micro-bursts.
            if idle_yields < 2 {
                idle_yields += 1;
                thread::yield_now();
                continue;
            }

            let wait_ms = match smol_delay {
                Some(d) => {
                    let ms = (d.total_micros().saturating_add(999) / 1000) as u32;
                    ms.clamp(1, MAX_POLL_WAIT_MS)
                }
                None => MAX_POLL_WAIT_MS,
            };

            self.wait_for_events(wait_ms);
            idle_yields = 0;
        }

        self.cleanup_all_conns();
        self.qemu_stream = None;
        self.device.clear_queues();
        debug!("UserNetBridge worker exited cleanly");
    }

    fn accept_qemu_stream(&mut self) -> bool {
        match self.stream_listener.accept() {
            Ok((stream, peer)) => {
                if let Err(e) = configure_fast_tcp(&stream) {
                    warn!(error = %e, "failed to configure QEMU stream socket");
                }
                self.decoder.clear();
                self.tx_wire_buf.clear();
                self.tx_wire_head = 0;
                self.device.clear_queues();
                self.qemu_stream = Some(stream);
                debug!(%peer, "QEMU -netdev stream connected to UserNetBridge");
                true
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => false,
            Err(e) if e.kind() == ErrorKind::Interrupted => true,
            Err(e) => {
                warn!(error = %e, "error accepting QEMU stream connection");
                false
            }
        }
    }

    fn accept_proxy_conns(&mut self) -> bool {
        let mut accepted_any = false;
        loop {
            if self.qemu_stream.is_some() && self.conns.len() >= MAX_PROXY_CONNS {
                break;
            }
            match self.proxy_listener.accept() {
                Ok((stream, _peer)) => {
                    accepted_any = true;
                    if self.qemu_stream.is_none() {
                        // QEMU has not attached yet; close immediately so AgentPool retries.
                        drop(stream);
                        continue;
                    }
                    if let Err(e) = configure_fast_tcp(&stream) {
                        warn!(error = %e, "failed to configure proxy client socket");
                        drop(stream);
                        continue;
                    }
                    let Some(local_port) = self.alloc_ephemeral_port() else {
                        warn!("no ephemeral port available for proxy connection");
                        drop(stream);
                        continue;
                    };

                    let rx_buf = tcp::SocketBuffer::new(vec![0u8; TCP_RX_BUF_SIZE]);
                    let tx_buf = tcp::SocketBuffer::new(vec![0u8; TCP_TX_BUF_SIZE]);
                    let mut sock = tcp::Socket::new(rx_buf, tx_buf);
                    sock.set_nagle_enabled(false);
                    sock.set_ack_delay(None);
                    sock.set_congestion_control(tcp::CongestionControl::Cubic);
                    sock.set_keep_alive(Some(SmolDuration::from_secs(TCP_KEEPALIVE_SECS)));
                    sock.set_timeout(Some(SmolDuration::from_secs(TCP_TIMEOUT_SECS)));

                    if let Err(e) = sock.connect(
                        self.iface.context(),
                        (IpAddress::Ipv4(self.guest_ip), self.guest_port),
                        local_port,
                    ) {
                        warn!(error = ?e, local_port, "smoltcp connect failed");
                        drop(stream);
                        continue;
                    }

                    let handle = self.sockets.add(sock);
                    trace!(local_port, active = self.conns.len() + 1, "accepted proxy conn");
                    self.conns.push(ProxyConn {
                        stream,
                        handle,
                        local_port,
                        local_read_eof: false,
                        local_write_shutdown: false,
                        want_local_write: false,
                        aborting: false,
                    });
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    warn!(error = %e, "error accepting proxy connection");
                    break;
                }
            }
        }
        accepted_any
    }

    fn alloc_ephemeral_port(&mut self) -> Option<u16> {
        let range_len = (EPHEMERAL_PORT_MAX - EPHEMERAL_PORT_MIN) as usize + 1;
        for _ in 0..range_len {
            let port = self.next_ephemeral_port;
            self.next_ephemeral_port = if port >= EPHEMERAL_PORT_MAX {
                EPHEMERAL_PORT_MIN
            } else {
                port + 1
            };
            if !self.conns.iter().any(|c| c.local_port == port) {
                return Some(port);
            }
        }
        None
    }

    fn read_qemu_stream(&mut self) -> bool {
        let mut progress = false;
        let mut disconnect = false;

        // Read batches from QEMU stream while RX queue has room.
        if let Some(stream) = self.qemu_stream.as_mut() {
            while self.device.rx_queue.len() < MAX_RX_QUEUE_FRAMES {
                match self.decoder.read_from(stream) {
                    Ok(0) => {
                        debug!("QEMU -netdev stream closed (EOF)");
                        disconnect = true;
                        break;
                    }
                    Ok(_) => {
                        progress = true;
                        // Drain decoded frames immediately so decoder stays compact.
                        let mut pool = self.pool.borrow_mut();
                        while self.device.rx_queue.len() < MAX_RX_QUEUE_FRAMES {
                            match self.decoder.next_frame_with_pool(Some(&mut pool)) {
                                Ok(Some(frame)) => {
                                    self.device.rx_queue.push_back(frame);
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    warn!(error = %e, "QEMU stream frame decode error; dropping stream");
                                    disconnect = true;
                                    break;
                                }
                            }
                        }
                        if disconnect {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        debug!(error = %e, "QEMU stream read error; dropping stream");
                        disconnect = true;
                        break;
                    }
                }
            }
        }

        // Also drain any previously buffered complete frames if RX queue freed up.
        if !disconnect && self.decoder.buffered_len() >= 4 {
            let mut pool = self.pool.borrow_mut();
            while self.device.rx_queue.len() < MAX_RX_QUEUE_FRAMES {
                match self.decoder.next_frame_with_pool(Some(&mut pool)) {
                    Ok(Some(frame)) => {
                        self.device.rx_queue.push_back(frame);
                        progress = true;
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!(error = %e, "QEMU stream frame decode error; dropping stream");
                        disconnect = true;
                        break;
                    }
                }
            }
        }

        if disconnect {
            self.drop_qemu_stream();
            return true;
        }

        progress
    }

    fn flush_qemu_stream(&mut self) -> bool {
        let mut progress = false;

        // Pack all frames produced by smoltcp into one contiguous wire buffer.
        if !self.device.tx_queue.is_empty() {
            let mut pool = self.pool.borrow_mut();
            while let Some(frame) = self.device.tx_queue.pop_front() {
                encode_frame_into(&frame, &mut self.tx_wire_buf);
                pool.recycle(frame);
                progress = true;
            }
        }

        if self.tx_wire_head >= self.tx_wire_buf.len() {
            return progress;
        }

        let mut disconnect = false;
        if let Some(stream) = self.qemu_stream.as_mut() {
            while self.tx_wire_head < self.tx_wire_buf.len() {
                match stream.write(&self.tx_wire_buf[self.tx_wire_head..]) {
                    Ok(0) => {
                        disconnect = true;
                        break;
                    }
                    Ok(n) => {
                        self.tx_wire_head += n;
                        progress = true;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        debug!(error = %e, "QEMU stream write error; dropping stream");
                        disconnect = true;
                        break;
                    }
                }
            }
        }

        if self.tx_wire_head == self.tx_wire_buf.len() {
            self.tx_wire_buf.clear();
            self.tx_wire_head = 0;
        } else if self.tx_wire_head >= 64 * 1024
            && self.tx_wire_head * 2 >= self.tx_wire_buf.len()
        {
            let rem = self.tx_wire_buf.len() - self.tx_wire_head;
            self.tx_wire_buf.copy_within(self.tx_wire_head.., 0);
            self.tx_wire_buf.truncate(rem);
            self.tx_wire_head = 0;
        }

        if disconnect {
            self.drop_qemu_stream();
            return true;
        }

        progress
    }

    fn drop_qemu_stream(&mut self) {
        self.qemu_stream = None;
        self.decoder.clear();
        self.tx_wire_buf.clear();
        self.tx_wire_head = 0;
        self.device.clear_queues();
        self.cleanup_all_conns();
    }

    fn cleanup_all_conns(&mut self) {
        for conn in self.conns.drain(..) {
            self.sockets.remove(conn.handle);
            drop(conn.stream);
        }
    }

    fn pump_proxy_conns(&mut self) -> bool {
        let mut progress = false;
        let mut i = 0;

        while i < self.conns.len() {
            let mut remove = false;
            {
                let conn = &mut self.conns[i];
                let sock = self.sockets.get_mut::<tcp::Socket>(conn.handle);

                // Direction 1: Guest (smoltcp RX ring) -> Local proxy TcpStream (zero-copy).
                conn.want_local_write = false;
                if !conn.aborting {
                    for _ in 0..MAX_CHUNKS_PER_CONN_TICK {
                        if !sock.can_recv() {
                            break;
                        }
                        let write_res = sock.recv(|data| {
                            if data.is_empty() {
                                return (0, Ok(0usize));
                            }
                            match conn.stream.write(data) {
                                Ok(n) => (n, Ok(n)),
                                Err(e) => (0, Err(e)),
                            }
                        });
                        match write_res {
                            Ok(Ok(0)) => {
                                // WriteZero on local stream -> abort connection.
                                conn.aborting = true;
                                sock.abort();
                                progress = true;
                                break;
                            }
                            Ok(Ok(_n)) => {
                                progress = true;
                            }
                            Ok(Err(e)) if e.kind() == ErrorKind::WouldBlock => {
                                conn.want_local_write = true;
                                break;
                            }
                            Ok(Err(e)) if e.kind() == ErrorKind::Interrupted => continue,
                            Ok(Err(_e)) => {
                                conn.aborting = true;
                                sock.abort();
                                progress = true;
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                }

                // Propagate guest-side FIN to local proxy stream once all RX data is flushed.
                let state = sock.state();
                let guest_closed_tx = matches!(
                    state,
                    tcp::State::CloseWait
                        | tcp::State::Closing
                        | tcp::State::LastAck
                        | tcp::State::TimeWait
                        | tcp::State::Closed
                );
                if guest_closed_tx && sock.recv_queue() == 0 && !conn.local_write_shutdown {
                    let _ = conn.stream.shutdown(Shutdown::Write);
                    conn.local_write_shutdown = true;
                    progress = true;
                }

                // Direction 2: Local proxy TcpStream -> Guest (smoltcp TX ring, zero-copy).
                if !conn.local_read_eof && !conn.aborting {
                    for _ in 0..MAX_CHUNKS_PER_CONN_TICK {
                        if !sock.can_send() {
                            break;
                        }
                        let read_res = sock.send(|buf| {
                            if buf.is_empty() {
                                return (0, Ok(0usize));
                            }
                            match conn.stream.read(buf) {
                                Ok(n) => (n, Ok(n)),
                                Err(e) => (0, Err(e)),
                            }
                        });
                        match read_res {
                            Ok(Ok(0)) => {
                                // Local client closed its write half (EOF).
                                conn.local_read_eof = true;
                                sock.close();
                                progress = true;
                                break;
                            }
                            Ok(Ok(_n)) => {
                                progress = true;
                            }
                            Ok(Err(e)) if e.kind() == ErrorKind::WouldBlock => break,
                            Ok(Err(e)) if e.kind() == ErrorKind::Interrupted => continue,
                            Ok(Err(_e)) => {
                                conn.local_read_eof = true;
                                conn.aborting = true;
                                sock.abort();
                                progress = true;
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                }

                // Reclaim finished sockets immediately (including TimeWait once both sides closed)
                // so 2 MiB socket buffers are not held for 2*MSL.
                let final_state = sock.state();
                if (final_state == tcp::State::Closed && sock.recv_queue() == 0)
                    || (final_state == tcp::State::TimeWait
                        && sock.recv_queue() == 0
                        && conn.local_write_shutdown
                        && conn.local_read_eof)
                {
                    remove = true;
                }
            }

            if remove {
                let conn = self.conns.swap_remove(i);
                self.sockets.remove(conn.handle);
                drop(conn.stream);
                progress = true;
            } else {
                i += 1;
            }
        }

        progress
    }

    fn wait_for_events(&mut self, timeout_ms: u32) {
        self.poll_fds.clear();

        if self.qemu_stream.is_none() {
            self.poll_fds
                .push(RawPollEntry::listener(&self.stream_listener));
        }

        if self.qemu_stream.is_none() || self.conns.len() < MAX_PROXY_CONNS {
            self.poll_fds
                .push(RawPollEntry::listener(&self.proxy_listener));
        }

        if let Some(ref stream) = self.qemu_stream {
            let want_read = self.device.rx_queue.len() < MAX_RX_QUEUE_FRAMES;
            let want_write = self.tx_wire_head < self.tx_wire_buf.len()
                || !self.device.tx_queue.is_empty();
            if want_read || want_write {
                self.poll_fds
                    .push(RawPollEntry::stream(stream, want_read, want_write));
            }
        }

        for conn in &self.conns {
            let sock = self.sockets.get::<tcp::Socket>(conn.handle);
            let want_read = !conn.local_read_eof && !conn.aborting && sock.can_send();
            let want_write = !conn.aborting && (conn.want_local_write || sock.can_recv());
            if want_read || want_write {
                self.poll_fds
                    .push(RawPollEntry::stream(&conn.stream, want_read, want_write));
            }
        }

        poll_wait(&mut self.poll_fds, timeout_ms);
    }
}

// ============================================================================
// Cross-platform socket tuning & zero-CPU OS poll (Unix poll / Windows WSAPoll)
// ============================================================================

/// Derives the virtual host IP in the same `/24` subnet as `guest_ip`,
/// picking `.2` when the guest uses `.1` and `.1` otherwise.
#[allow(dead_code)]
#[inline]
pub(crate) fn derive_host_ip(guest_ip: Ipv4Addr) -> Ipv4Address {
    let g = guest_ip.octets();
    let host_last = if g[3] == 1 { 2 } else { 1 };
    Ipv4Address::new(g[0], g[1], g[2], host_last)
}

fn configure_fast_tcp(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_nonblocking(true)?;
    tune_socket_buffers(stream, SOCKET_BUF_BYTES);
    Ok(())
}

#[cfg(unix)]
mod sys_poll {
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    #[repr(transparent)]
    pub(super) struct RawPollEntry(libc::pollfd);

    impl RawPollEntry {
        #[inline]
        pub(super) fn listener(listener: &TcpListener) -> Self {
            Self(libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
        }

        #[inline]
        pub(super) fn stream(stream: &TcpStream, read: bool, write: bool) -> Self {
            let mut events = 0;
            if read {
                events |= libc::POLLIN;
            }
            if write {
                events |= libc::POLLOUT;
            }
            Self(libc::pollfd {
                fd: stream.as_raw_fd(),
                events,
                revents: 0,
            })
        }
    }

    pub(super) fn poll_wait(entries: &mut [RawPollEntry], timeout_ms: u32) {
        if entries.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
            return;
        }
        // SAFETY: `RawPollEntry` is `#[repr(transparent)]` over `libc::pollfd`, guaranteeing
        // identical layout; `entries.as_mut_ptr()` points to `entries.len()` valid `libc::pollfd`
        // structs whose raw fds remain owned and open for the duration of this synchronous `poll` call.
        unsafe {
            let ptr = entries.as_mut_ptr() as *mut libc::pollfd;
            let _ = libc::poll(ptr, entries.len() as libc::nfds_t, timeout_ms as libc::c_int);
        }
    }

    pub(super) fn tune_socket_buffers(stream: &TcpStream, bytes: i32) {
        let fd = stream.as_raw_fd();
        let val: libc::c_int = bytes as libc::c_int;
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `fd` is a valid open socket owned by `stream`; `val` is a valid `c_int` buffer
        // of size `len` for `SO_SNDBUF` and `SO_RCVBUF`. Failure is non-fatal (best-effort tuning).
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &val as *const libc::c_int as *const libc::c_void,
                len,
            );
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &val as *const libc::c_int as *const libc::c_void,
                len,
            );
        }
    }
}

#[cfg(windows)]
mod sys_poll {
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::AsRawSocket;

    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;
    const SO_RCVBUF: i32 = 0x1002;

    const POLLRDNORM: i16 = 0x0100;
    const POLLWRNORM: i16 = 0x0010;

    #[repr(C)]
    struct WsaPollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAPoll(fd_array: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const i8, optlen: i32) -> i32;
    }

    #[repr(transparent)]
    pub(super) struct RawPollEntry(WsaPollFd);

    impl RawPollEntry {
        #[inline]
        pub(super) fn listener(listener: &TcpListener) -> Self {
            Self(WsaPollFd {
                fd: listener.as_raw_socket() as usize,
                events: POLLRDNORM,
                revents: 0,
            })
        }

        #[inline]
        pub(super) fn stream(stream: &TcpStream, read: bool, write: bool) -> Self {
            let mut events = 0;
            if read {
                events |= POLLRDNORM;
            }
            if write {
                events |= POLLWRNORM;
            }
            Self(WsaPollFd {
                fd: stream.as_raw_socket() as usize,
                events,
                revents: 0,
            })
        }
    }

    pub(super) fn poll_wait(entries: &mut [RawPollEntry], timeout_ms: u32) {
        if entries.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
            return;
        }
        // SAFETY: `RawPollEntry` is `#[repr(transparent)]` over `#[repr(C)] WsaPollFd`, matching
        // Winsock's `WSAPOLLFD` ABI. All socket handles remain owned and open for the duration of
        // the synchronous `WSAPoll` call, and `entries.len() >= 1`.
        unsafe {
            let ptr = entries.as_mut_ptr() as *mut WsaPollFd;
            let _ = WSAPoll(ptr, entries.len() as u32, timeout_ms as i32);
        }
    }

    pub(super) fn tune_socket_buffers(stream: &TcpStream, bytes: i32) {
        let sock = stream.as_raw_socket() as usize;
        let val: i32 = bytes;
        let len = std::mem::size_of::<i32>() as i32;
        // SAFETY: `sock` is a valid Winsock handle owned by `stream`; `val` points to a valid
        // `i32` of `len` bytes for `SO_SNDBUF`/`SO_RCVBUF`. Failure is non-fatal.
        unsafe {
            let _ = setsockopt(
                sock,
                SOL_SOCKET,
                SO_SNDBUF,
                &val as *const i32 as *const i8,
                len,
            );
            let _ = setsockopt(
                sock,
                SOL_SOCKET,
                SO_RCVBUF,
                &val as *const i32 as *const i8,
                len,
            );
        }
    }
}

use sys_poll::{poll_wait, tune_socket_buffers, RawPollEntry};

// ============================================================================
// Unit & End-to-End Loopback Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn frame_codec_handles_fragmentation_coalescing_and_invalid_lengths() {
        let frame_a = vec![0xAAu8; 64];
        let frame_b = vec![0xBBu8; 9014]; // MTU 9000 + 14-byte Ethernet header
        let frame_c = vec![0xCCu8; MIN_FRAME_LEN];

        let mut wire = Vec::new();
        encode_frame_into(&frame_a, &mut wire);
        encode_frame_into(&frame_b, &mut wire);
        encode_frame_into(&frame_c, &mut wire);

        // Feed fragmented chunks (1, 2, 3, 7, 13, 1024 bytes...) to verify reassembly.
        let mut decoder = FrameDecoder::new();
        let mut decoded = Vec::new();
        let chunk_sizes = [1usize, 2, 3, 5, 7, 11, 13, 19, 128, 1024, 4096];
        let mut pos = 0;
        let mut step = 0;
        while pos < wire.len() {
            let take = chunk_sizes[step % chunk_sizes.len()].min(wire.len() - pos);
            decoder.push_bytes(&wire[pos..pos + take]);
            pos += take;
            step += 1;
            while let Some(frame) = decoder.next_frame().expect("valid frame") {
                decoded.push(frame);
            }
        }
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], frame_a);
        assert_eq!(decoded[1], frame_b);
        assert_eq!(decoded[2], frame_c);
        assert_eq!(decoder.buffered_len(), 0);

        // Coalesced single-push batch of multiple frames.
        decoder.push_bytes(&wire);
        assert_eq!(decoder.next_frame().unwrap().unwrap(), frame_a);
        assert_eq!(decoder.next_frame().unwrap().unwrap(), frame_b);
        assert_eq!(decoder.next_frame().unwrap().unwrap(), frame_c);
        assert!(decoder.next_frame().unwrap().is_none());

        // Reject undersized frame (< 14 bytes).
        let mut bad_small = FrameDecoder::new();
        bad_small.push_bytes(&(13u32).to_be_bytes());
        bad_small.push_bytes(&[0u8; 13]);
        assert_eq!(
            bad_small.next_frame(),
            Err(FrameDecodeError::InvalidLength(13))
        );

        // Reject zero-length frame.
        let mut bad_zero = FrameDecoder::new();
        bad_zero.push_bytes(&(0u32).to_be_bytes());
        assert_eq!(
            bad_zero.next_frame(),
            Err(FrameDecodeError::InvalidLength(0))
        );

        // Reject oversized frame (> MAX_FRAME_LEN).
        let mut bad_large = FrameDecoder::new();
        let too_big = (MAX_FRAME_LEN as u32) + 1;
        bad_large.push_bytes(&too_big.to_be_bytes());
        assert_eq!(
            bad_large.next_frame(),
            Err(FrameDecodeError::InvalidLength(too_big))
        );
    }

    #[test]
    fn proxy_closes_early_connections_before_qemu_attaches() {
        let mut bridge = UserNetBridge::start(Ipv4Addr::new(10, 99, 0, 2), 19999, DEFAULT_MTU)
            .expect("UserNetBridge::start");

        let mut client =
            TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.proxy_port())).expect("connect proxy");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 16];
        match client.read(&mut buf) {
            Ok(0) => {} // Cleanly closed immediately as expected.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("expected immediate close before QEMU stream attaches, got {other:?}"),
        }

        bridge.shutdown();
    }

    #[test]
    fn end_to_end_jumbo_mtu_9000_bidirectional_and_concurrent() {
        const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 99, 0, 2);
        const GUEST_PORT: u16 = 19999;
        const TEST_MTU: u16 = 9000;
        const NUM_CONNS: usize = 4;
        const BYTES_PER_CONN: usize = 1024 * 1024; // 4 x 1 MiB = 4 MiB bidirectional echo

        let mut bridge = UserNetBridge::start(GUEST_IP, GUEST_PORT, TEST_MTU)
            .expect("UserNetBridge::start");
        assert_eq!(bridge.mtu(), TEST_MTU);
        assert_ne!(bridge.stream_port(), 0);
        assert_ne!(bridge.proxy_port(), 0);

        let guest_stop = Arc::new(AtomicBool::new(false));
        let guest_stop_clone = Arc::clone(&guest_stop);
        let max_seen_frame_len = Arc::new(AtomicUsize::new(0));
        let max_seen_clone = Arc::clone(&max_seen_frame_len);
        let stream_port = bridge.stream_port();

        // Spawn simulated macOS Guest running a second smoltcp stack over the QEMU stream socket.
        let guest_thread = thread::Builder::new()
            .name("test-guest-smoltcp".to_string())
            .spawn(move || {
                let mut stream =
                    TcpStream::connect((Ipv4Addr::LOCALHOST, stream_port)).expect("guest connect");
                stream.set_nodelay(true).unwrap();
                stream.set_nonblocking(true).unwrap();

                let start = Instant::now();
                let pool = Rc::new(RefCell::new(FramePool::new()));
                let mut dev = VirtualEthernetDevice::new(TEST_MTU, Rc::clone(&pool));
                let mut cfg = Config::new(EthernetAddress([0x52, 0x54, 0x00, 0xAA, 0xBB, 0xCC]).into());
                cfg.random_seed = 0x1234_5678_9ABC_DEF0;
                let mut iface = Interface::new(cfg, &mut dev, SmolInstant::from_micros(0));
                iface.update_ip_addrs(|addrs| {
                    addrs
                        .push(IpCidr::Ipv4(Ipv4Cidr::new(
                            Ipv4Address::new(10, 99, 0, 2),
                            24,
                        )))
                        .unwrap();
                });

                let mut sockets = SocketSet::new(Vec::new());
                let mut handles = Vec::new();
                for _ in 0..(NUM_CONNS + 2) {
                    let mut s = tcp::Socket::new(
                        tcp::SocketBuffer::new(vec![0u8; 512 * 1024]),
                        tcp::SocketBuffer::new(vec![0u8; 512 * 1024]),
                    );
                    s.set_nagle_enabled(false);
                    s.set_ack_delay(None);
                    s.listen(GUEST_PORT).unwrap();
                    handles.push(sockets.add(s));
                }

                let mut decoder = FrameDecoder::new();
                let mut tx_wire = Vec::with_capacity(256 * 1024);
                let mut tx_head = 0usize;
                let mut scratch = vec![0u8; 64 * 1024];

                while !guest_stop_clone.load(Ordering::Acquire) {
                    let mut active = false;

                    match decoder.read_from(&mut stream) {
                        Ok(0) => break,
                        Ok(_) => {
                            active = true;
                            let mut p = pool.borrow_mut();
                            while let Ok(Some(frame)) = decoder.next_frame_with_pool(Some(&mut p)) {
                                max_seen_clone.fetch_max(frame.len(), Ordering::Relaxed);
                                dev.rx_queue.push_back(frame);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }

                    let now = SmolInstant::from_micros(start.elapsed().as_micros() as i64);
                    if iface.poll(now, &mut dev, &mut sockets) == PollResult::SocketStateChanged {
                        active = true;
                    }

                    // Echo server on all listening guest TCP sockets.
                    for &h in &handles {
                        let sock = sockets.get_mut::<tcp::Socket>(h);
                        loop {
                            if !sock.can_recv() || !sock.can_send() {
                                break;
                            }
                            let max_send = sock.send_capacity() - sock.send_queue();
                            if max_send == 0 {
                                break;
                            }
                            let cap = max_send.min(scratch.len());
                            let n = sock
                                .recv_slice(&mut scratch[..cap])
                                .unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            let sent = sock.send_slice(&scratch[..n]).unwrap_or(0);
                            assert_eq!(sent, n);
                            active = true;
                        }

                        if sock.state() == tcp::State::CloseWait && sock.recv_queue() == 0 {
                            sock.close();
                            active = true;
                        } else if sock.state() == tcp::State::Closed {
                            let _ = sock.listen(GUEST_PORT);
                        }
                    }

                    let now = SmolInstant::from_micros(start.elapsed().as_micros() as i64);
                    if iface.poll(now, &mut dev, &mut sockets) == PollResult::SocketStateChanged {
                        active = true;
                    }

                    {
                        let mut p = pool.borrow_mut();
                        while let Some(frame) = dev.tx_queue.pop_front() {
                            max_seen_clone.fetch_max(frame.len(), Ordering::Relaxed);
                            encode_frame_into(&frame, &mut tx_wire);
                            p.recycle(frame);
                            active = true;
                        }
                    }

                    while tx_head < tx_wire.len() {
                        match stream.write(&tx_wire[tx_head..]) {
                            Ok(0) => break,
                            Ok(n) => {
                                tx_head += n;
                                active = true;
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                    if tx_head == tx_wire.len() {
                        tx_wire.clear();
                        tx_head = 0;
                    }

                    if !active {
                        thread::sleep(Duration::from_micros(200));
                    }
                }
            })
            .expect("spawn guest thread");

        // Give the simulated guest a brief moment to attach to stream_port.
        thread::sleep(Duration::from_millis(20));

        // Launch concurrent standard TCP clients against bridge.proxy_port().
        let proxy_port = bridge.proxy_port();
        let mut client_handles = Vec::with_capacity(NUM_CONNS);
        for conn_id in 0..NUM_CONNS {
            client_handles.push(thread::spawn(move || {
                // Retry briefly in case guest stream attachment is still racing.
                let mut stream = loop {
                    match TcpStream::connect((Ipv4Addr::LOCALHOST, proxy_port)) {
                        Ok(s) => break s,
                        Err(_) => thread::sleep(Duration::from_millis(5)),
                    }
                };
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(15)))
                    .unwrap();

                let mut payload = vec![0u8; BYTES_PER_CONN];
                for (idx, b) in payload.iter_mut().enumerate() {
                    *b = ((idx.wrapping_mul(31).wrapping_add(conn_id * 17)) & 0xFF) as u8;
                }

                // Full-duplex concurrent write and read on the same connection.
                let mut reader = stream.try_clone().expect("try_clone");
                let expected = payload.clone();
                let read_handle = thread::spawn(move || {
                    let mut received = vec![0u8; BYTES_PER_CONN];
                    reader
                        .read_exact(&mut received)
                        .expect("read_exact echoed bytes");
                    assert_eq!(received, expected, "echo mismatch on conn {conn_id}");
                });

                stream.write_all(&payload).expect("write_all payload");
                stream.shutdown(Shutdown::Write).expect("shutdown write");
                read_handle.join().expect("reader thread");
            }));
        }

        for h in client_handles {
            h.join().expect("client thread succeeded");
        }

        // Verify Jumbo frames (> 1514 bytes) actually traversed the bridge at MTU 9000!
        let max_frame = max_seen_frame_len.load(Ordering::Relaxed);
        assert!(
            max_frame > 1514 && max_frame <= (TEST_MTU as usize + ETHERNET_HEADER_LEN),
            "expected Jumbo Ethernet frames (> 1514 bytes) for MTU 9000, observed max {max_frame}"
        );

        // Clean shutdown of both bridge and simulated guest.
        bridge.shutdown();
        guest_stop.store(true, Ordering::Release);
        guest_thread.join().expect("guest thread clean exit");
    }

    #[test]
    fn derive_host_ip_edge_cases_and_start_validation() {
        // Normal guest (.2) -> host gets .1
        assert_eq!(
            derive_host_ip(Ipv4Addr::new(10, 99, 0, 2)),
            Ipv4Address::new(10, 99, 0, 1)
        );
        // Guest occupies .1 -> host shifts to .2 to avoid IP collision
        assert_eq!(
            derive_host_ip(Ipv4Addr::new(10, 99, 0, 1)),
            Ipv4Address::new(10, 99, 0, 2)
        );
        // Boundary octets (.0, .254, .255) -> host gets .1
        assert_eq!(
            derive_host_ip(Ipv4Addr::new(172, 16, 5, 0)),
            Ipv4Address::new(172, 16, 5, 1)
        );
        assert_eq!(
            derive_host_ip(Ipv4Addr::new(192, 168, 42, 254)),
            Ipv4Address::new(192, 168, 42, 1)
        );
        assert_eq!(
            derive_host_ip(Ipv4Addr::new(10, 0, 0, 255)),
            Ipv4Address::new(10, 0, 0, 1)
        );

        // Start validation rejects invalid MTU (< 68 or > MAX_FRAME_LEN - 14) and port 0.
        assert_eq!(
            UserNetBridge::start(Ipv4Addr::new(10, 99, 0, 2), 19999, 67)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        let too_large_mtu = (MAX_FRAME_LEN - ETHERNET_HEADER_LEN + 1) as u16;
        assert_eq!(
            UserNetBridge::start(Ipv4Addr::new(10, 99, 0, 2), 19999, too_large_mtu)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            UserNetBridge::start(Ipv4Addr::new(10, 99, 0, 2), 0, DEFAULT_MTU)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn proxy_stream_disconnect_and_qemu_stream_drop_cleanup() {
        let mut bridge = UserNetBridge::start(Ipv4Addr::new(10, 99, 0, 2), 19999, DEFAULT_MTU)
            .expect("UserNetBridge::start");

        // 1. Attach a mock QEMU stream, connect two proxy clients, then drop the QEMU stream.
        let mut qemu_stream =
            TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.stream_port())).expect("attach qemu");
        qemu_stream.set_nodelay(true).unwrap();
        thread::sleep(Duration::from_millis(25));

        let proxy_a =
            TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.proxy_port())).expect("proxy_a");
        let mut proxy_b =
            TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.proxy_port())).expect("proxy_b");
        proxy_a
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        proxy_b
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Give the bridge loop a moment to accept both proxy sockets and emit SYN frames.
        thread::sleep(Duration::from_millis(30));

        // Drop proxy_a abruptly from the client side first to exercise client-side disconnect cleanup.
        drop(proxy_a);
        thread::sleep(Duration::from_millis(20));

        // Now send a corrupted frame length on the QEMU stream to force `drop_qemu_stream()`,
        // which must clean up all remaining proxy connections (including proxy_b).
        let _ = qemu_stream.write_all(&0u32.to_be_bytes());
        drop(qemu_stream);

        let mut buf = [0u8; 16];
        match proxy_b.read(&mut buf) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                ) => {}
            other => panic!("expected proxy_b to be closed after QEMU stream drop, got {other:?}"),
        }

        // 2. Verify a new QEMU stream can reconnect cleanly after cleanup and accept new proxy conns.
        let mut qemu_stream_2 =
            TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.stream_port())).expect("reattach qemu");
        qemu_stream_2
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        thread::sleep(Duration::from_millis(25));

        let proxy_c =
            TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.proxy_port())).expect("proxy_c");
        // Connecting proxy_c should cause smoltcp to emit an ARP/SYN Ethernet frame onto qemu_stream_2.
        let mut hdr = [0u8; 4];
        qemu_stream_2
            .read_exact(&mut hdr)
            .expect("expected outgoing Ethernet frame length after reconnect");
        let frame_len = u32::from_be_bytes(hdr) as usize;
        assert!(
            (MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&frame_len),
            "unexpected frame length {frame_len}"
        );
        let mut frame = vec![0u8; frame_len];
        qemu_stream_2
            .read_exact(&mut frame)
            .expect("expected full outgoing Ethernet frame");

        drop(proxy_c);
        drop(qemu_stream_2);
        bridge.shutdown();
    }
}
