use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anymacfs_proto::control::{decode_json, encode_json, ShellExit, ShellPtyOpen, ShellResize};
use anymacfs_proto::{read_frame, write_frame, FrameHeader, Opcode};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::unix::AsyncFd;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::net::{AgentPool, PooledConn};
use crate::web::WebAppState;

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
