use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anymacfs_proto::control::{decode_json, encode_json, ShellExit, ShellPtyOpen, ShellResize};
use anymacfs_proto::{read_frame, write_frame, FrameHeader, Opcode};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::Deserialize;
use tokio::io::unix::AsyncFd;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit};
use tracing::{debug, warn};

use crate::net::{AgentPool, PooledConn};
use crate::web::{WebAppState, WebPtyGuard};

#[derive(Debug, Deserialize)]
pub struct TerminalQuery {
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
}

const fn default_cols() -> u16 {
    80
}

const fn default_rows() -> u16 {
    24
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientWsControl {
    Resize { cols: u16, rows: u16 },
}

pub async fn ws_terminal(
    ws: WebSocketUpgrade,
    State(state): State<WebAppState>,
    Query(query): Query<TerminalQuery>,
) -> Response {
    let target = query
        .target
        .or(query.mode)
        .unwrap_or_else(|| "container".to_string())
        .to_ascii_lowercase();
    let cols = query.cols.max(1);
    let rows = query.rows.max(1);

    ws.on_upgrade(move |socket| async move {
        if let Err(e) = handle_ws_terminal(socket, state, target, cols, rows).await {
            debug!(error = %e, "Web Terminal 会话结束");
        }
    })
}

async fn send_ws_error_and_close(socket: &mut WebSocket, msg: &str) {
    let payload = serde_json::json!({
        "type": "error",
        "message": msg,
    })
    .to_string();
    let _ = socket.send(Message::Text(payload.into())).await;
    let _ = socket.send(Message::Close(None)).await;
}

async fn handle_ws_terminal(
    mut socket: WebSocket,
    state: WebAppState,
    target: String,
    cols: u16,
    rows: u16,
) -> anyhow::Result<()> {
    match target.as_str() {
        "container" => handle_ws_container_pty(socket, state, cols, rows).await,
        "guest" => handle_ws_guest_pty(socket, state, cols, rows).await,
        other => {
            send_ws_error_and_close(
                &mut socket,
                &format!("不支持的终端目标 '{other}'（仅支持 container 或 guest）"),
            )
            .await;
            Ok(())
        }
    }
}

fn set_cloexec(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn apply_pty_winsize(master_fd: RawFd, cols: u16, rows: u16) -> std::io::Result<()> {
    let ws = libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ as _, &ws) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn spawn_local_pty(
    cols: u16,
    rows: u16,
    cmd: Option<&str>,
) -> std::io::Result<(OwnedFd, std::process::Child)> {
    let mut ws = libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    set_cloexec(master_fd.as_raw_fd())?;
    set_cloexec(slave_fd.as_raw_fd())?;
    let _ = apply_pty_winsize(master_fd.as_raw_fd(), cols, rows);

    let mut command = std::process::Command::new("/bin/sh");
    if let Some(c) = cmd.map(str::trim).filter(|s| !s.is_empty()) {
        command.args(["-c", c]);
    } else {
        command.arg("-i");
    }
    if std::env::var_os("TERM").is_none() {
        command.env("TERM", "xterm-256color");
    }

    let s_raw = slave_fd.as_raw_fd();
    let m_raw = master_fd.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(s_raw, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(s_raw, libc::STDIN_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(s_raw, libc::STDOUT_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(s_raw, libc::STDERR_FILENO) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if s_raw > libc::STDERR_FILENO {
                libc::close(s_raw);
            }
            if m_raw > libc::STDERR_FILENO && m_raw != s_raw {
                libc::close(m_raw);
            }
            Ok(())
        });
    }

    let child = command.spawn()?;
    drop(slave_fd);
    set_nonblocking(master_fd.as_raw_fd())?;
    Ok((master_fd, child))
}

async fn write_all_pty(pty: &AsyncFd<OwnedFd>, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let mut guard = pty.writable().await?;
        match guard.try_io(|inner| {
            let n = unsafe {
                libc::write(
                    inner.as_raw_fd(),
                    data.as_ptr().cast::<libc::c_void>(),
                    data.len(),
                )
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(0)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "PTY master write returned 0",
                ));
            }
            Ok(Ok(n)) => data = &data[n..],
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
    Ok(())
}

fn try_read_pty_nonblocking(fd: RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1))
}

async fn handle_ws_container_pty(
    mut socket: WebSocket,
    state: WebAppState,
    cols: u16,
    rows: u16,
) -> anyhow::Result<()> {
    let Ok(_permit) = state.pty_slots.clone().try_acquire_owned() else {
        send_ws_error_and_close(&mut socket, "容器网页终端并发会话数已达上限").await;
        return Ok(());
    };
    let _pty_guard = state.track_web_pty();

    let (master_fd, mut child) = match spawn_local_pty(cols, rows, None) {
        Ok(pair) => pair,
        Err(e) => {
            send_ws_error_and_close(&mut socket, &format!("创建容器 PTY 失败: {e}")).await;
            return Ok(());
        }
    };

    #[allow(deprecated)]
    let pty = AsyncFd::new(master_fd)?;
    let (mut ws_tx, mut ws_rx) = socket.split();

    let mut read_buf = vec![0u8; 32 * 1024];
    let mut exit_code: Option<i32> = None;
    let mut ws_closed = false;
    let mut poll_child = tokio::time::interval(Duration::from_millis(150));
    poll_child.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;

            ws_msg = ws_rx.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(ClientWsControl::Resize { cols, rows }) = serde_json::from_str::<ClientWsControl>(&txt) {
                            let _ = apply_pty_winsize(pty.as_raw_fd(), cols, rows);
                        } else if !txt.is_empty() && write_all_pty(&pty, txt.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bin))) => {
                        if !bin.is_empty() && write_all_pty(&pty, &bin).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        ws_closed = true;
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        debug!(error = %e, "WebSocket 读取失败");
                        ws_closed = true;
                        break;
                    }
                }
            }

            ready_res = pty.readable() => {
                let mut guard = match ready_res {
                    Ok(g) => g,
                    Err(_) => break,
                };
                let mut pty_eof = false;
                loop {
                    match guard.try_io(|inner| try_read_pty_nonblocking(inner.as_raw_fd(), &mut read_buf)) {
                        Ok(Ok(0)) => {
                            pty_eof = true;
                            break;
                        }
                        Ok(Ok(n)) => {
                            if ws_tx
                                .send(Message::Binary(Bytes::copy_from_slice(&read_buf[..n])))
                                .await
                                .is_err()
                            {
                                ws_closed = true;
                                break;
                            }
                        }
                        Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => {
                            pty_eof = true;
                            break;
                        }
                        Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            break;
                        }
                        Ok(Err(_)) => {
                            pty_eof = true;
                            break;
                        }
                        Err(_would_block) => break,
                    }
                }
                if ws_closed || pty_eof {
                    break;
                }
            }

            _ = poll_child.tick() => {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_code = Some(exit_status_code(status));
                        loop {
                            match try_read_pty_nonblocking(pty.as_raw_fd(), &mut read_buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if ws_tx
                                        .send(Message::Binary(Bytes::copy_from_slice(&read_buf[..n])))
                                        .await
                                        .is_err()
                                    {
                                        ws_closed = true;
                                        break;
                                    }
                                }
                            }
                        }
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        }
    }

    if ws_closed {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGHUP);
            }
        }
        let _ = tokio::task::spawn_blocking(move || {
            for _ in 0..10 {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        })
        .await;
    } else {
        let code = match exit_code {
            Some(c) => c,
            None => tokio::task::spawn_blocking(move || {
                match child.wait() {
                    Ok(st) => exit_status_code(st),
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        1
                    }
                }
            })
            .await
            .unwrap_or(1),
        };
        let exit_json = serde_json::json!({
            "type": "exit",
            "code": code,
        })
        .to_string();
        let _ = ws_tx.send(Message::Text(exit_json.into())).await;
        let _ = ws_tx.send(Message::Close(None)).await;
    }

    Ok(())
}

async fn open_and_start_guest_shell(
    conn: &PooledConn,
    cols: u16,
    rows: u16,
    cmd: Option<&str>,
) -> anyhow::Result<()> {
    let open_payload = encode_json(&ShellPtyOpen {
        cols: cols.max(1),
        rows: rows.max(1),
        cmd: cmd.map(str::to_string),
    })?;
    let (hdr, _) = conn.call(Opcode::ShellPty, 0, &open_payload).await?;
    if hdr.is_error() {
        anyhow::bail!("Guest OP_SHELL_PTY 返回错误码 {}", hdr.status_or_aux);
    }
    Ok(())
}

async fn handle_ws_guest_pty(
    mut socket: WebSocket,
    state: WebAppState,
    cols: u16,
    rows: u16,
) -> anyhow::Result<()> {
    let conn = match state.controller.open_guest_shell().await {
        Ok(c) => c,
        Err(e) => {
            send_ws_error_and_close(&mut socket, &e.to_string()).await;
            return Ok(());
        }
    };

    if let Err(e) = open_and_start_guest_shell(&conn, cols, rows, None).await {
        send_ws_error_and_close(&mut socket, &format!("启动 Guest PTY 失败: {e}")).await;
        return Ok(());
    }
    let _pty_guard = state.track_web_pty();

    let PooledConn {
        reader,
        writer,
        ..
    } = conn;
    let mut tcp_rd = reader.into_inner();
    let mut tcp_wr = writer.into_inner();

    let (tx_agent, mut rx_agent) = mpsc::channel::<Result<(FrameHeader, Bytes), anymacfs_proto::ProtoError>>(64);
    let agent_reader_task = tokio::spawn(async move {
        loop {
            let res = read_frame(&mut tcp_rd).await;
            let stop = res.is_err();
            if tx_agent.send(res).await.is_err() || stop {
                break;
            }
        }
    });

    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut seq: u64 = 10;
    let mut ws_closed = false;

    loop {
        tokio::select! {
            biased;

            agent_frame = rx_agent.recv() => {
                match agent_frame {
                    Some(Ok((hdr, body))) => {
                        match hdr.opcode {
                            Opcode::ShellPty => {
                                if !body.is_empty()
                                    && ws_tx.send(Message::Binary(body)).await.is_err()
                                {
                                    ws_closed = true;
                                    break;
                                }
                            }
                            Opcode::ShellExit => {
                                let code = decode_json::<ShellExit>(&body)
                                    .map(|e| e.code)
                                    .unwrap_or(hdr.status_or_aux);
                                let exit_json = serde_json::json!({
                                    "type": "exit",
                                    "code": code,
                                })
                                .to_string();
                                let _ = ws_tx.send(Message::Text(exit_json.into())).await;
                                let _ = ws_tx.send(Message::Close(None)).await;
                                break;
                            }
                            other => {
                                debug!(opcode = ?other, "收到非预期 Guest Shell 帧");
                            }
                        }
                    }
                    Some(Err(e)) => {
                        let err_json = serde_json::json!({
                            "type": "error",
                            "message": format!("Guest 终端连接断开: {e}"),
                        })
                        .to_string();
                        let _ = ws_tx.send(Message::Text(err_json.into())).await;
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    None => {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                }
            }

            ws_msg = ws_rx.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(ClientWsControl::Resize { cols, rows }) = serde_json::from_str::<ClientWsControl>(&txt) {
                            seq += 1;
                            let payload = ShellResize {
                                cols: cols.max(1),
                                rows: rows.max(1),
                            }
                            .encode();
                            let hdr = FrameHeader::request(Opcode::ShellResize, seq, payload.len() as u32, 0);
                            if write_frame(&mut tcp_wr, &hdr, &payload).await.is_err() {
                                break;
                            }
                            let _ = tcp_wr.flush().await;
                        } else if !txt.is_empty() {
                            seq += 1;
                            let bytes = txt.as_bytes();
                            let hdr = FrameHeader::request(Opcode::ShellPty, seq, bytes.len() as u32, 0);
                            if write_frame(&mut tcp_wr, &hdr, bytes).await.is_err() {
                                break;
                            }
                            let _ = tcp_wr.flush().await;
                        }
                    }
                    Some(Ok(Message::Binary(bin))) => {
                        if !bin.is_empty() {
                            seq += 1;
                            let hdr = FrameHeader::request(Opcode::ShellPty, seq, bin.len() as u32, 0);
                            if write_frame(&mut tcp_wr, &hdr, &bin).await.is_err() {
                                break;
                            }
                            let _ = tcp_wr.flush().await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        ws_closed = true;
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => {
                        ws_closed = true;
                        break;
                    }
                }
            }
        }
    }

    if ws_closed {
        seq += 1;
        let hdr = FrameHeader::request(Opcode::ShellExit, seq, 0, 0);
        let _ = write_frame(&mut tcp_wr, &hdr, &[]).await;
        let _ = tcp_wr.flush().await;
    }

    let _ = tcp_wr.shutdown().await;
    agent_reader_task.abort();
    Ok(())
}

// ============================================================================
// HTTP REST PTY Session API (`/api/v1/terminal/*`)
// ============================================================================

const HTTP_PTY_MAX_BUFFER_BYTES: usize = 1024 * 1024;
const HTTP_PTY_MAX_POLL_BYTES: usize = 64 * 1024;
const HTTP_PTY_MAX_TIMEOUT_MS: u64 = 25_000;
const HTTP_PTY_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const HTTP_PTY_REAP_INTERVAL: Duration = Duration::from_secs(15);

fn default_container_target() -> String {
    "container".to_string()
}

const fn default_poll_timeout_ms() -> u64 {
    12_000
}

#[derive(Debug, Deserialize)]
pub struct TerminalOpenRequest {
    #[serde(default = "default_container_target")]
    pub target: String,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
}

#[derive(Debug, Deserialize)]
pub struct TerminalPollQuery {
    pub session_id: String,
    #[serde(default = "default_poll_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
pub struct TerminalInputRequest {
    pub session_id: String,
    pub data_hex: String,
}

#[derive(Debug, Deserialize)]
pub struct TerminalResizeRequest {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Deserialize)]
pub struct TerminalCloseRequest {
    pub session_id: String,
}

enum HttpPtyCmd {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

struct HttpPtyBuffer {
    chunks: VecDeque<Vec<u8>>,
    total_bytes: usize,
    exited: Option<i32>,
}

impl HttpPtyBuffer {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            total_bytes: 0,
            exited: None,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let slice = if data.len() > HTTP_PTY_MAX_BUFFER_BYTES {
            &data[data.len() - HTTP_PTY_MAX_BUFFER_BYTES..]
        } else {
            data
        };
        while self.total_bytes + slice.len() > HTTP_PTY_MAX_BUFFER_BYTES {
            let overflow = (self.total_bytes + slice.len()) - HTTP_PTY_MAX_BUFFER_BYTES;
            let Some(front) = self.chunks.front_mut() else {
                self.total_bytes = 0;
                break;
            };
            if front.len() <= overflow {
                self.total_bytes -= front.len();
                self.chunks.pop_front();
            } else {
                front.drain(..overflow);
                self.total_bytes -= overflow;
            }
        }
        self.chunks.push_back(slice.to_vec());
        self.total_bytes += slice.len();
    }

    fn take_up_to(&mut self, max_bytes: usize) -> (Vec<u8>, Option<i32>) {
        let mut out = Vec::with_capacity(self.total_bytes.min(max_bytes));
        while out.len() < max_bytes {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let need = max_bytes - out.len();
            if front.len() <= need {
                out.extend_from_slice(front);
                self.total_bytes -= front.len();
                self.chunks.pop_front();
            } else {
                out.extend_from_slice(&front[..need]);
                front.drain(..need);
                self.total_bytes -= need;
            }
        }
        let exited = if self.chunks.is_empty() {
            self.exited
        } else {
            None
        };
        (out, exited)
    }
}

pub struct HttpPtySession {
    pub id: String,
    pub target: String,
    buffer: std::sync::Mutex<HttpPtyBuffer>,
    notify: Notify,
    last_activity: std::sync::Mutex<Instant>,
    cmd_tx: mpsc::Sender<HttpPtyCmd>,
    closed: AtomicBool,
    close_notify: Notify,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl HttpPtySession {
    fn new(id: String, target: String, cmd_tx: mpsc::Sender<HttpPtyCmd>) -> Arc<Self> {
        Arc::new(Self {
            id,
            target,
            buffer: std::sync::Mutex::new(HttpPtyBuffer::new()),
            notify: Notify::new(),
            last_activity: std::sync::Mutex::new(Instant::now()),
            cmd_tx,
            closed: AtomicBool::new(false),
            close_notify: Notify::new(),
            task: tokio::sync::Mutex::new(None),
        })
    }

    fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_elapsed(&self) -> Duration {
        self.last_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    fn push_output(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(data);
        self.notify.notify_waiters();
    }

    fn set_exited(&self, code: i32) {
        let mut buf = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        if buf.exited.is_none() {
            buf.exited = Some(code);
        }
        drop(buf);
        self.notify.notify_waiters();
    }

    fn take_output(&self, max_bytes: usize) -> (Vec<u8>, Option<i32>) {
        self.buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_up_to(max_bytes)
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.close_notify.notify_waiters();
        let handle = self.task.lock().await.take();
        if let Some(h) = handle {
            let _ = h.await;
        }
        self.set_exited(0);
    }
}

fn terminal_error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({
            "ok": false,
            "error": code,
            "message": message.into(),
        })),
    )
        .into_response()
}

fn generate_session_id() -> String {
    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    hex::encode(raw)
}

async fn run_http_container_pty(
    session: Arc<HttpPtySession>,
    pty: AsyncFd<OwnedFd>,
    mut child: std::process::Child,
    mut cmd_rx: mpsc::Receiver<HttpPtyCmd>,
    permit: OwnedSemaphorePermit,
    pty_guard: WebPtyGuard,
) {
    let mut read_buf = vec![0u8; 32 * 1024];
    let mut exit_code: Option<i32> = None;
    let mut closed_by_request = session.closed.load(Ordering::SeqCst);
    let mut poll_child = tokio::time::interval(Duration::from_millis(100));
    poll_child.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let close_fut = session.close_notify.notified();
    tokio::pin!(close_fut);

    if !closed_by_request {
        loop {
            tokio::select! {
                biased;

                _ = &mut close_fut => {
                    closed_by_request = true;
                    break;
                }

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(HttpPtyCmd::Input(bytes)) => {
                            if !bytes.is_empty() && write_all_pty(&pty, &bytes).await.is_err() {
                                break;
                            }
                        }
                        Some(HttpPtyCmd::Resize { cols, rows }) => {
                            let _ = apply_pty_winsize(pty.as_raw_fd(), cols, rows);
                        }
                        None => break,
                    }
                }

                ready_res = pty.readable() => {
                    let mut guard = match ready_res {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    let mut pty_eof = false;
                    loop {
                        match guard.try_io(|inner| try_read_pty_nonblocking(inner.as_raw_fd(), &mut read_buf)) {
                            Ok(Ok(0)) => {
                                pty_eof = true;
                                break;
                            }
                            Ok(Ok(n)) => {
                                session.push_output(&read_buf[..n]);
                            }
                            Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => {
                                pty_eof = true;
                                break;
                            }
                            Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                break;
                            }
                            Ok(Err(_)) => {
                                pty_eof = true;
                                break;
                            }
                            Err(_would_block) => break,
                        }
                    }
                    if pty_eof {
                        break;
                    }
                }

                _ = poll_child.tick() => {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            exit_code = Some(exit_status_code(status));
                            loop {
                                match try_read_pty_nonblocking(pty.as_raw_fd(), &mut read_buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => session.push_output(&read_buf[..n]),
                                }
                            }
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            }
        }
    }

    let final_code = if closed_by_request || session.closed.load(Ordering::SeqCst) {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGHUP);
            }
        }
        tokio::task::spawn_blocking(move || {
            for _ in 0..10 {
                if let Ok(Some(st)) = child.try_wait() {
                    return exit_status_code(st);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            child.wait().map(exit_status_code).unwrap_or(0)
        })
        .await
        .unwrap_or(0)
    } else {
        match exit_code {
            Some(c) => c,
            None => tokio::task::spawn_blocking(move || match child.wait() {
                Ok(st) => exit_status_code(st),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    1
                }
            })
            .await
            .unwrap_or(1),
        }
    };

    drop(pty);
    drop(pty_guard);
    drop(permit);
    session.set_exited(final_code);
}

async fn run_http_guest_pty(
    session: Arc<HttpPtySession>,
    conn: PooledConn,
    mut cmd_rx: mpsc::Receiver<HttpPtyCmd>,
    permit: OwnedSemaphorePermit,
    pty_guard: WebPtyGuard,
) {
    let PooledConn { reader, writer, .. } = conn;
    let mut tcp_rd = reader.into_inner();
    let mut tcp_wr = writer.into_inner();

    let (tx_agent, mut rx_agent) =
        mpsc::channel::<Result<(FrameHeader, Bytes), anymacfs_proto::ProtoError>>(64);
    let agent_reader_task = tokio::spawn(async move {
        loop {
            let res = read_frame(&mut tcp_rd).await;
            let stop = res.is_err();
            if tx_agent.send(res).await.is_err() || stop {
                break;
            }
        }
    });

    let mut seq: u64 = 10;
    let mut closed_by_request = session.closed.load(Ordering::SeqCst);
    let mut final_code: i32 = 0;

    let close_fut = session.close_notify.notified();
    tokio::pin!(close_fut);

    if !closed_by_request {
        loop {
            tokio::select! {
                biased;

                _ = &mut close_fut => {
                    closed_by_request = true;
                    break;
                }

                agent_frame = rx_agent.recv() => {
                    match agent_frame {
                        Some(Ok((hdr, body))) => match hdr.opcode {
                            Opcode::ShellPty => {
                                session.push_output(&body);
                            }
                            Opcode::ShellExit => {
                                final_code = decode_json::<ShellExit>(&body)
                                    .map(|e| e.code)
                                    .unwrap_or(hdr.status_or_aux);
                                break;
                            }
                            other => {
                                debug!(opcode = ?other, "收到非预期 HTTP Guest Shell 帧");
                            }
                        },
                        Some(Err(e)) => {
                            debug!(error = %e, "HTTP Guest Shell 连接断开");
                            final_code = 1;
                            break;
                        }
                        None => {
                            break;
                        }
                    }
                }

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(HttpPtyCmd::Input(bytes)) => {
                            if !bytes.is_empty() {
                                seq += 1;
                                let hdr = FrameHeader::request(Opcode::ShellPty, seq, bytes.len() as u32, 0);
                                if write_frame(&mut tcp_wr, &hdr, &bytes).await.is_err() {
                                    final_code = 1;
                                    break;
                                }
                                let _ = tcp_wr.flush().await;
                            }
                        }
                        Some(HttpPtyCmd::Resize { cols, rows }) => {
                            seq += 1;
                            let payload = ShellResize {
                                cols: cols.max(1),
                                rows: rows.max(1),
                            }
                            .encode();
                            let hdr = FrameHeader::request(Opcode::ShellResize, seq, payload.len() as u32, 0);
                            if write_frame(&mut tcp_wr, &hdr, &payload).await.is_err() {
                                final_code = 1;
                                break;
                            }
                            let _ = tcp_wr.flush().await;
                        }
                        None => break,
                    }
                }
            }
        }
    }

    if closed_by_request || session.closed.load(Ordering::SeqCst) {
        seq += 1;
        let hdr = FrameHeader::request(Opcode::ShellExit, seq, 0, 0);
        let _ = write_frame(&mut tcp_wr, &hdr, &[]).await;
        let _ = tcp_wr.flush().await;
    }

    let _ = tcp_wr.shutdown().await;
    agent_reader_task.abort();
    drop(pty_guard);
    drop(permit);
    session.set_exited(final_code);
}

pub(crate) async fn reap_idle_http_ptys(state: &WebAppState, max_idle: Duration) {
    let expired: Vec<Arc<HttpPtySession>> = {
        let mut map = state.http_ptys.lock().await;
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, sess)| sess.idle_elapsed() >= max_idle)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter().filter_map(|id| map.remove(&id)).collect()
    };
    for sess in expired {
        debug!(session_id = %sess.id, target = %sess.target, "HTTP PTY 会话闲置超时，自动回收");
        sess.close().await;
    }
}

pub(crate) fn spawn_http_pty_reaper(state: WebAppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(HTTP_PTY_REAP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            reap_idle_http_ptys(&state, HTTP_PTY_IDLE_TIMEOUT).await;
        }
    })
}

pub async fn post_terminal_open(
    State(state): State<WebAppState>,
    Json(req): Json<TerminalOpenRequest>,
) -> Response {
    let target = req.target.trim().to_ascii_lowercase();
    if target != "container" && target != "guest" {
        return terminal_error_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("不支持的终端目标 '{target}'（仅支持 container 或 guest）"),
        );
    }
    let cols = req.cols.max(1);
    let rows = req.rows.max(1);

    let Ok(permit) = state.pty_slots.clone().try_acquire_owned() else {
        return terminal_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_sessions",
            "终端并发会话数已达上限",
        );
    };

    let session_id = generate_session_id();
    let (cmd_tx, cmd_rx) = mpsc::channel::<HttpPtyCmd>(64);
    let session = HttpPtySession::new(session_id.clone(), target.clone(), cmd_tx);

    let task = if target == "container" {
        let (master_fd, child) = match spawn_local_pty(cols, rows, None) {
            Ok(pair) => pair,
            Err(e) => {
                return terminal_error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "pty_spawn_failed",
                    format!("创建容器 PTY 失败: {e}"),
                );
            }
        };
        #[allow(deprecated)]
        let pty = match AsyncFd::new(master_fd) {
            Ok(p) => p,
            Err(e) => {
                return terminal_error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "pty_init_failed",
                    format!("初始化容器 PTY 失败: {e}"),
                );
            }
        };
        let pty_guard = state.track_web_pty();
        let sess_bg = Arc::clone(&session);
        tokio::spawn(run_http_container_pty(
            sess_bg, pty, child, cmd_rx, permit, pty_guard,
        ))
    } else {
        let conn = match state.controller.open_guest_shell().await {
            Ok(c) => c,
            Err(e) => {
                return terminal_error_response(e.status_code(), e.error_code(), e.to_string());
            }
        };
        if let Err(e) = open_and_start_guest_shell(&conn, cols, rows, None).await {
            return terminal_error_response(
                StatusCode::BAD_GATEWAY,
                "guest_pty_failed",
                format!("启动 Guest PTY 失败: {e}"),
            );
        }
        let pty_guard = state.track_web_pty();
        let sess_bg = Arc::clone(&session);
        tokio::spawn(run_http_guest_pty(
            sess_bg, conn, cmd_rx, permit, pty_guard,
        ))
    };

    *session.task.lock().await = Some(task);
    state
        .http_ptys
        .lock()
        .await
        .insert(session_id.clone(), session);

    Json(serde_json::json!({
        "ok": true,
        "session_id": session_id,
        "target": target,
    }))
    .into_response()
}

pub async fn get_terminal_poll(
    State(state): State<WebAppState>,
    Query(query): Query<TerminalPollQuery>,
) -> Response {
    let session = {
        let map = state.http_ptys.lock().await;
        map.get(&query.session_id).cloned()
    };
    let Some(session) = session else {
        return terminal_error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "终端会话不存在或已关闭",
        );
    };

    session.touch();
    let wait = Duration::from_millis(query.timeout_ms.clamp(0, HTTP_PTY_MAX_TIMEOUT_MS));
    let (mut data, mut exited) = session.take_output(HTTP_PTY_MAX_POLL_BYTES);

    if data.is_empty() && exited.is_none() && !wait.is_zero() {
        let notified = session.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let (d2, e2) = session.take_output(HTTP_PTY_MAX_POLL_BYTES);
        if !d2.is_empty() || e2.is_some() {
            data = d2;
            exited = e2;
        } else {
            let _ = tokio::time::timeout(wait, notified).await;
            let (d3, e3) = session.take_output(HTTP_PTY_MAX_POLL_BYTES);
            data = d3;
            exited = e3;
        }
    }

    session.touch();
    Json(serde_json::json!({
        "ok": true,
        "data_hex": hex::encode(&data),
        "exited": exited,
    }))
    .into_response()
}

pub async fn post_terminal_input(
    State(state): State<WebAppState>,
    Json(req): Json<TerminalInputRequest>,
) -> Response {
    let bytes = match hex::decode(req.data_hex.trim()) {
        Ok(b) => b,
        Err(e) => {
            return terminal_error_response(
                StatusCode::BAD_REQUEST,
                "bad_request",
                format!("无效的十六进制输入 data_hex: {e}"),
            );
        }
    };

    let session = {
        let map = state.http_ptys.lock().await;
        map.get(&req.session_id).cloned()
    };
    let Some(session) = session else {
        return terminal_error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "终端会话不存在或已关闭",
        );
    };

    session.touch();
    if !bytes.is_empty() && session.cmd_tx.send(HttpPtyCmd::Input(bytes)).await.is_err() {
        return terminal_error_response(
            StatusCode::CONFLICT,
            "session_exited",
            "终端会话已退出",
        );
    }

    Json(serde_json::json!({ "ok": true })).into_response()
}

pub async fn post_terminal_resize(
    State(state): State<WebAppState>,
    Json(req): Json<TerminalResizeRequest>,
) -> Response {
    let session = {
        let map = state.http_ptys.lock().await;
        map.get(&req.session_id).cloned()
    };
    let Some(session) = session else {
        return terminal_error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "终端会话不存在或已关闭",
        );
    };

    let cols = req.cols.max(1);
    let rows = req.rows.max(1);
    if session
        .cmd_tx
        .send(HttpPtyCmd::Resize { cols, rows })
        .await
        .is_err()
    {
        return terminal_error_response(
            StatusCode::CONFLICT,
            "session_exited",
            "终端会话已退出",
        );
    }

    Json(serde_json::json!({ "ok": true })).into_response()
}

pub async fn post_terminal_close(
    State(state): State<WebAppState>,
    Json(req): Json<TerminalCloseRequest>,
) -> Response {
    let session = state.http_ptys.lock().await.remove(&req.session_id);
    let Some(session) = session else {
        return terminal_error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "终端会话不存在或已关闭",
        );
    };

    session.close().await;
    Json(serde_json::json!({ "ok": true })).into_response()
}

// ============================================================================
// CLI Interactive Shell Helpers (`anymacfs shell`)
// ============================================================================

struct RawTermiosGuard {
    fd: libc::c_int,
    original: libc::termios,
    active: bool,
}

impl RawTermiosGuard {
    fn try_enter(fd: libc::c_int) -> Option<Self> {
        if unsafe { libc::isatty(fd) } != 1 {
            return None;
        }
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return None;
        }
        let mut raw = original;
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return None;
        }
        Some(Self {
            fd,
            original,
            active: true,
        })
    }

    fn restore(&mut self) {
        if self.active {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
            }
            self.active = false;
        }
    }
}

impl Drop for RawTermiosGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn current_tty_winsize() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ as _, &mut ws) } == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            return (ws.ws_col, ws.ws_row);
        }
    }
    (80, 24)
}

fn spawn_stdin_forwarder(stop: Arc<AtomicBool>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(32);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        while !stop.load(Ordering::SeqCst) {
            let mut pfd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue;
            }
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

/// Runs an interactive (or `-c cmd`) container PTY shell for `anymacfs shell --container`.
pub async fn run_cli_container_shell(cmd: Option<&str>) -> anyhow::Result<i32> {
    let (cols, rows) = current_tty_winsize();
    let (master_fd, mut child) = spawn_local_pty(cols, rows, cmd)?;
    #[allow(deprecated)]
    let pty = AsyncFd::new(master_fd)?;

    let mut term_guard = RawTermiosGuard::try_enter(libc::STDIN_FILENO);
    let stop_stdin = Arc::new(AtomicBool::new(false));
    let mut rx_stdin = spawn_stdin_forwarder(Arc::clone(&stop_stdin));

    let mut sigwinch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
    let mut stdin_closed = false;
    let mut read_buf = vec![0u8; 32 * 1024];
    let mut exit_code: Option<i32> = None;
    let mut poll_child = tokio::time::interval(Duration::from_millis(100));
    poll_child.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;

            stdin_chunk = rx_stdin.recv(), if !stdin_closed => {
                match stdin_chunk {
                    Some(data) => {
                        if write_all_pty(&pty, &data).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        // Stdin closed (e.g. /dev/null); disable branch without busy-looping.
                        stdin_closed = true;
                        rx_stdin.close();
                    }
                }
            }

            sig_res = async {
                if let Some(ref mut s) = sigwinch {
                    s.recv().await
                } else {
                    std::future::pending::<Option<()>>().await
                }
            } => {
                if sig_res.is_some() {
                    let (c, r) = current_tty_winsize();
                    let _ = apply_pty_winsize(pty.as_raw_fd(), c, r);
                } else {
                    sigwinch = None;
                }
            }

            ready_res = pty.readable() => {
                let mut guard = match ready_res {
                    Ok(g) => g,
                    Err(_) => break,
                };
                let mut pty_eof = false;
                loop {
                    match guard.try_io(|inner| try_read_pty_nonblocking(inner.as_raw_fd(), &mut read_buf)) {
                        Ok(Ok(0)) => {
                            pty_eof = true;
                            break;
                        }
                        Ok(Ok(n)) => {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(&read_buf[..n]);
                            let _ = out.flush();
                        }
                        Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => {
                            pty_eof = true;
                            break;
                        }
                        Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Ok(Err(_)) => {
                            pty_eof = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if pty_eof {
                    break;
                }
            }

            _ = poll_child.tick() => {
                if let Ok(Some(status)) = child.try_wait() {
                    exit_code = Some(exit_status_code(status));
                    loop {
                        match try_read_pty_nonblocking(pty.as_raw_fd(), &mut read_buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut out = std::io::stdout().lock();
                                let _ = out.write_all(&read_buf[..n]);
                                let _ = out.flush();
                            }
                        }
                    }
                    break;
                }
            }
        }
    }

    stop_stdin.store(true, Ordering::SeqCst);
    let code = match exit_code {
        Some(c) => c,
        None => tokio::task::spawn_blocking(move || match child.wait() {
            Ok(st) => exit_status_code(st),
            Err(_) => 1,
        })
        .await
        .unwrap_or(1),
    };

    if let Some(ref mut g) = term_guard {
        g.restore();
    }
    Ok(code)
}

/// Runs an interactive (or `-c cmd`) macOS Recovery Guest PTY shell via `OP_SHELL_PTY`
/// for `anymacfs shell`.
pub async fn run_cli_guest_shell(pool: &AgentPool, cmd: Option<&str>) -> anyhow::Result<i32> {
    let conn = pool.open_shell_conn(Duration::from_secs(10)).await?;
    run_cli_guest_shell_with_conn(conn, cmd).await
}

/// Runs an interactive (or `-c cmd`) macOS Recovery Guest PTY shell using an already
/// authenticated `ChannelRole::Shell` connection.
pub async fn run_cli_guest_shell_with_conn(
    conn: PooledConn,
    cmd: Option<&str>,
) -> anyhow::Result<i32> {
    let (cols, rows) = current_tty_winsize();
    open_and_start_guest_shell(&conn, cols, rows, cmd).await?;

    let PooledConn { reader, writer, .. } = conn;
    let mut tcp_rd = reader.into_inner();
    let mut tcp_wr = writer.into_inner();

    let mut term_guard = RawTermiosGuard::try_enter(libc::STDIN_FILENO);
    let stop_stdin = Arc::new(AtomicBool::new(false));
    let mut rx_stdin = spawn_stdin_forwarder(Arc::clone(&stop_stdin));

    let (tx_agent, mut rx_agent) = mpsc::channel::<Result<(FrameHeader, Bytes), anymacfs_proto::ProtoError>>(64);
    let agent_reader_task = tokio::spawn(async move {
        loop {
            let res = read_frame(&mut tcp_rd).await;
            let stop = res.is_err();
            if tx_agent.send(res).await.is_err() || stop {
                break;
            }
        }
    });

    let mut sigwinch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
    let mut stdin_closed = false;
    let mut seq: u64 = 10;
    let mut exit_code: i32 = 0;

    loop {
        tokio::select! {
            biased;

            agent_frame = rx_agent.recv() => {
                match agent_frame {
                    Some(Ok((hdr, body))) => {
                        match hdr.opcode {
                            Opcode::ShellPty => {
                                if !body.is_empty() {
                                    let mut out = std::io::stdout().lock();
                                    let _ = out.write_all(&body);
                                    let _ = out.flush();
                                }
                            }
                            Opcode::ShellExit => {
                                exit_code = decode_json::<ShellExit>(&body)
                                    .map(|e| e.code)
                                    .unwrap_or(hdr.status_or_aux);
                                break;
                            }
                            _ => {}
                        }
                    }
                    Some(Err(e)) => {
                        warn!(error = %e, "Guest Shell 连接中断");
                        exit_code = 1;
                        break;
                    }
                    None => break,
                }
            }

            sig_res = async {
                if let Some(ref mut s) = sigwinch {
                    s.recv().await
                } else {
                    std::future::pending::<Option<()>>().await
                }
            } => {
                if sig_res.is_some() {
                    let (c, r) = current_tty_winsize();
                    seq += 1;
                    let payload = ShellResize {
                        cols: c.max(1),
                        rows: r.max(1),
                    }
                    .encode();
                    let hdr = FrameHeader::request(Opcode::ShellResize, seq, payload.len() as u32, 0);
                    if write_frame(&mut tcp_wr, &hdr, &payload).await.is_err() {
                        break;
                    }
                    let _ = tcp_wr.flush().await;
                } else {
                    sigwinch = None;
                }
            }

            stdin_chunk = rx_stdin.recv(), if !stdin_closed => {
                match stdin_chunk {
                    Some(data) => {
                        if !data.is_empty() {
                            seq += 1;
                            let hdr = FrameHeader::request(Opcode::ShellPty, seq, data.len() as u32, 0);
                            if write_frame(&mut tcp_wr, &hdr, &data).await.is_err() {
                                break;
                            }
                            let _ = tcp_wr.flush().await;
                        }
                    }
                    None => {
                        stdin_closed = true;
                        rx_stdin.close();
                    }
                }
            }
        }
    }

    stop_stdin.store(true, Ordering::SeqCst);
    let _ = tcp_wr.shutdown().await;
    agent_reader_task.abort();

    if let Some(ref mut g) = term_guard {
        g.restore();
    }
    Ok(exit_code)
}
