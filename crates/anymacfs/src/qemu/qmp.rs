use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::tcp::{OwnedReadHalf as TcpReadHalf, OwnedWriteHalf as TcpWriteHalf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf as UnixReadHalf, OwnedWriteHalf as UnixWriteHalf};
#[cfg(unix)]
use tokio::net::UnixStream;
use tracing::{debug, trace};

#[derive(Debug, Error)]
pub enum QmpError {
    #[error("QMP I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("QMP JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("QMP command error ({class}): {desc}")]
    Command { class: String, desc: String },

    #[error("QMP protocol error: {0}")]
    Protocol(String),

    #[error("QMP timed out: {0}")]
    Timeout(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct QmpStatus {
    pub running: bool,
    pub status: String,
    #[serde(default)]
    pub singlestep: bool,
}

enum QmpReadHalf {
    Tcp(TcpReadHalf),
    #[cfg(unix)]
    Unix(UnixReadHalf),
}

impl AsyncRead for QmpReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(r) => Pin::new(r).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(r) => Pin::new(r).poll_read(cx, buf),
        }
    }
}

enum QmpWriteHalf {
    Tcp(TcpWriteHalf),
    #[cfg(unix)]
    Unix(UnixWriteHalf),
}

impl AsyncWrite for QmpWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_write(cx, buf),
            #[cfg(unix)]
            Self::Unix(w) => Pin::new(w).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(w) => Pin::new(w).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(w) => Pin::new(w).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(w) => Pin::new(w).poll_shutdown(cx),
        }
    }
}

pub struct QmpClient {
    reader: BufReader<QmpReadHalf>,
    writer: QmpWriteHalf,
}

impl std::fmt::Debug for QmpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QmpClient").finish_non_exhaustive()
    }
}

#[allow(dead_code)]
impl QmpClient {
    /// Connects to a QEMU QMP endpoint (Unix socket path on Unix, or `tcp:host:port` on any OS)
    /// and completes `qmp_capabilities` negotiation.
    pub async fn connect(sock_path: &Path, timeout: Duration) -> Result<Self, QmpError> {
        if let Some(addr_str) = sock_path.to_str().and_then(|s| s.strip_prefix("tcp:")) {
            let addr: SocketAddr = addr_str.parse().map_err(|e| {
                QmpError::Protocol(format!("invalid QMP tcp address '{addr_str}': {e}"))
            })?;
            return Self::connect_tcp(addr, timeout).await;
        }

        #[cfg(unix)]
        {
            let start = Instant::now();
            let stream = loop {
                match UnixStream::connect(sock_path).await {
                    Ok(s) => break s,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        if start.elapsed() >= timeout {
                            return Err(QmpError::Timeout(format!(
                                "connecting to QMP socket {} timed out: {e}",
                                sock_path.display()
                            )));
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(e) => return Err(QmpError::Io(e)),
                }
            };
            let (rd, wr) = stream.into_split();
            Self::finish_handshake(
                QmpReadHalf::Unix(rd),
                QmpWriteHalf::Unix(wr),
                timeout,
                &sock_path.display().to_string(),
            )
            .await
        }
        #[cfg(not(unix))]
        {
            Err(QmpError::Protocol(format!(
                "Unix QMP socket '{}' is not supported on this platform (use tcp:host:port)",
                sock_path.display()
            )))
        }
    }

    /// Connects to a QEMU QMP TCP loopback endpoint and completes `qmp_capabilities` negotiation.
    pub async fn connect_tcp(addr: SocketAddr, timeout: Duration) -> Result<Self, QmpError> {
        let start = Instant::now();
        let stream = loop {
            match TcpStream::connect(addr).await {
                Ok(s) => break s,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if start.elapsed() >= timeout {
                        return Err(QmpError::Timeout(format!(
                            "connecting to QMP TCP {addr} timed out: {e}"
                        )));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return Err(QmpError::Io(e)),
            }
        };
        let _ = stream.set_nodelay(true);
        let (rd, wr) = stream.into_split();
        Self::finish_handshake(
            QmpReadHalf::Tcp(rd),
            QmpWriteHalf::Tcp(wr),
            timeout,
            &format!("tcp:{addr}"),
        )
        .await
    }

    async fn finish_handshake(
        rd: QmpReadHalf,
        wr: QmpWriteHalf,
        timeout: Duration,
        label: &str,
    ) -> Result<Self, QmpError> {
        let mut client = Self {
            reader: BufReader::new(rd),
            writer: wr,
        };

        let greeting = tokio::time::timeout(timeout, client.read_json_line())
            .await
            .map_err(|_| QmpError::Timeout("waiting for QMP greeting".into()))??;

        if greeting.get("QMP").is_none() {
            return Err(QmpError::Protocol(format!(
                "expected QMP greeting, got: {greeting}"
            )));
        }
        trace!(greeting = %greeting, "received QMP greeting");

        client.execute("qmp_capabilities", None).await?;
        debug!(endpoint = %label, "QMP session negotiated");
        Ok(client)
    }

    async fn read_json_line(&mut self) -> Result<Value, QmpError> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(QmpError::Protocol("QMP socket closed (EOF)".into()));
        }
        Ok(serde_json::from_str(&line)?)
    }

    pub async fn execute(
        &mut self,
        command: &str,
        arguments: Option<Value>,
    ) -> Result<Value, QmpError> {
        let cmd_obj = match arguments {
            Some(args) => json!({ "execute": command, "arguments": args }),
            None => json!({ "execute": command }),
        };
        let mut line = serde_json::to_string(&cmd_obj)?;
        line.push('\n');

        trace!(cmd = %command, "sending QMP command");
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;

        loop {
            let msg = self.read_json_line().await?;
            if let Some(event) = msg.get("event") {
                trace!(event = %event, "ignoring async QMP event");
                continue;
            }
            if let Some(err) = msg.get("error") {
                let class = err
                    .get("class")
                    .and_then(|v| v.as_str())
                    .unwrap_or("GenericError")
                    .to_string();
                let desc = err
                    .get("desc")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown QMP error")
                    .to_string();
                return Err(QmpError::Command { class, desc });
            }
            if let Some(ret) = msg.get("return") {
                return Ok(ret.clone());
            }
            return Err(QmpError::Protocol(format!(
                "unexpected QMP message: {msg}"
            )));
        }
    }

    pub async fn query_status(&mut self) -> Result<QmpStatus, QmpError> {
        let val = self.execute("query-status", None).await?;
        Ok(serde_json::from_value(val)?)
    }

    pub async fn system_powerdown(&mut self) -> Result<(), QmpError> {
        self.execute("system_powerdown", None).await?;
        Ok(())
    }

    pub async fn quit(&mut self) -> Result<(), QmpError> {
        match self.execute("quit", None).await {
            Ok(_) => Ok(()),
            Err(QmpError::Protocol(msg)) if msg.contains("EOF") => Ok(()),
            Err(QmpError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub async fn stop(&mut self) -> Result<(), QmpError> {
        self.execute("stop", None).await?;
        Ok(())
    }

    pub async fn cont(&mut self) -> Result<(), QmpError> {
        self.execute("cont", None).await?;
        Ok(())
    }

    pub async fn migrate(&mut self, uri: &str) -> Result<(), QmpError> {
        self.execute("migrate", Some(json!({ "uri": uri }))).await?;
        Ok(())
    }

    pub async fn migrate_incoming(&mut self, uri: &str) -> Result<(), QmpError> {
        self.execute("migrate-incoming", Some(json!({ "uri": uri })))
            .await?;
        Ok(())
    }

    pub async fn migrate_set_capabilities(
        &mut self,
        capabilities: &[(&str, bool)],
    ) -> Result<(), QmpError> {
        let caps: Vec<Value> = capabilities
            .iter()
            .map(|(cap, state)| json!({ "capability": cap, "state": state }))
            .collect();
        self.execute(
            "migrate-set-capabilities",
            Some(json!({ "capabilities": caps })),
        )
        .await?;
        Ok(())
    }

    pub async fn query_migrate(&mut self) -> Result<Value, QmpError> {
        self.execute("query-migrate", None).await
    }

    pub async fn blockdev_add(&mut self, options: Value) -> Result<(), QmpError> {
        self.execute("blockdev-add", Some(options)).await?;
        Ok(())
    }

    pub async fn blockdev_del(&mut self, node_name: &str) -> Result<(), QmpError> {
        self.execute("blockdev-del", Some(json!({ "node-name": node_name })))
            .await?;
        Ok(())
    }

    pub async fn blockdev_reopen(&mut self, options: Vec<Value>) -> Result<(), QmpError> {
        self.execute("blockdev-reopen", Some(json!({ "options": options })))
            .await?;
        Ok(())
    }

    pub async fn block_resize(&mut self, node_name: &str, size: u64) -> Result<(), QmpError> {
        self.execute(
            "block_resize",
            Some(json!({ "node-name": node_name, "size": size })),
        )
        .await?;
        Ok(())
    }

    pub async fn device_add(&mut self, options: Value) -> Result<(), QmpError> {
        self.execute("device_add", Some(options)).await?;
        Ok(())
    }

    pub async fn device_del(&mut self, id: &str) -> Result<(), QmpError> {
        self.execute("device_del", Some(json!({ "id": id }))).await?;
        Ok(())
    }

    pub async fn query_named_block_nodes(&mut self) -> Result<Vec<Value>, QmpError> {
        let val = self.execute("query-named-block-nodes", None).await?;
        match val {
            Value::Array(items) => Ok(items),
            other => Err(QmpError::Protocol(format!(
                "expected array from query-named-block-nodes, got: {other}"
            ))),
        }
    }

    pub async fn query_block_node_virtual_size(
        &mut self,
        node_name: &str,
    ) -> Result<Option<u64>, QmpError> {
        let nodes = self.query_named_block_nodes().await?;
        Ok(extract_block_node_virtual_size(&nodes, node_name))
    }
}

pub fn extract_block_node_virtual_size(nodes: &[Value], node_name: &str) -> Option<u64> {
    nodes.iter().find_map(|node| {
        if node.get("node-name").and_then(|v| v.as_str()) != Some(node_name) {
            return None;
        }
        node.get("image")
            .and_then(|img| img.get("virtual-size"))
            .and_then(|v| v.as_u64())
            .filter(|&sz| sz > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn qmp_client_connect_tcp_negotiates_skips_events_and_handles_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n")
                .await
                .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("qmp_capabilities"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("query-status"));
            wr.write_all(b"{\"event\":\"RESUME\",\"timestamp\":{\"seconds\":1,\"microseconds\":0}}\n")
                .await
                .unwrap();
            wr.write_all(b"{\"return\":{\"running\":true,\"singlestep\":false,\"status\":\"running\"}}\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("blockdev-del"));
            wr.write_all(b"{\"error\":{\"class\":\"GenericError\",\"desc\":\"Node is busy\"}}\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("quit"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
        });

        let mut client = QmpClient::connect_tcp(addr, Duration::from_secs(2))
            .await
            .unwrap();
        let st = client.query_status().await.unwrap();
        assert!(st.running);
        assert_eq!(st.status, "running");

        let err = client.blockdev_del("busy_node").await.unwrap_err();
        match err {
            QmpError::Command { class, desc } => {
                assert_eq!(class, "GenericError");
                assert_eq!(desc, "Node is busy");
            }
            other => panic!("expected QmpError::Command, got {other:?}"),
        }

        client.quit().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn qmp_client_connect_parses_tcp_prefix_path() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n")
                .await
                .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("qmp_capabilities"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("query-status"));
            wr.write_all(b"{\"return\":{\"running\":false,\"singlestep\":false,\"status\":\"paused\"}}\n")
                .await
                .unwrap();
        });

        let tcp_path = std::path::PathBuf::from(format!("tcp:{addr}"));
        let mut client = QmpClient::connect(&tcp_path, Duration::from_secs(2))
            .await
            .unwrap();
        let st = client.query_status().await.unwrap();
        assert!(!st.running);
        assert_eq!(st.status, "paused");
        server.await.unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_unix_tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn qmp_client_negotiates_and_skips_events() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qmp")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Deep worktree paths exceed SUN_LEN (108); address the socket through an open dir fd.
        let dir_fd = std::fs::File::open(&dir).unwrap();
        let sock = PathBuf::from(format!(
            "/proc/self/fd/{}/qmp.sock",
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd)
        ));
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":9,\"minor\":2,\"micro\":0}},\"capabilities\":[]}}\n")
                .await
                .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("qmp_capabilities"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("query-status"));
            // Send an async event first, then the actual return
            wr.write_all(b"{\"event\":\"RESUME\",\"timestamp\":{\"seconds\":1,\"microseconds\":0}}\n")
                .await
                .unwrap();
            wr.write_all(b"{\"return\":{\"running\":true,\"singlestep\":false,\"status\":\"running\"}}\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("quit"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
        });

        let mut client = QmpClient::connect(&sock, Duration::from_secs(2))
            .await
            .unwrap();
        let st = client.query_status().await.unwrap();
        assert!(st.running);
        assert_eq!(st.status, "running");
        client.quit().await.unwrap();
        server.await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qmp_client_migrate_capabilities_and_incoming_wire_format() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qmp-mig")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_fd = std::fs::File::open(&dir).unwrap();
        let sock = PathBuf::from(format!(
            "/proc/self/fd/{}/qmp.sock",
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd)
        ));
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n")
                .await
                .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("qmp_capabilities"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "migrate-set-capabilities");
            assert_eq!(v["arguments"]["capabilities"][0]["capability"], "x-ignore-shared");
            assert_eq!(v["arguments"]["capabilities"][0]["state"], true);
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "migrate-incoming");
            assert_eq!(v["arguments"]["uri"], "file:/cache/snap/vmstate.bin");
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
        });

        let mut client = QmpClient::connect(&sock, Duration::from_secs(2))
            .await
            .unwrap();
        client
            .migrate_set_capabilities(&[("x-ignore-shared", true)])
            .await
            .unwrap();
        client
            .migrate_incoming("file:/cache/snap/vmstate.bin")
            .await
            .unwrap();
        server.await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qmp_client_blockdev_reopen_wire_format() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qmp-reopen")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_fd = std::fs::File::open(&dir).unwrap();
        let sock = PathBuf::from(format!(
            "/proc/self/fd/{}/qmp.sock",
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd)
        ));
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n")
                .await
                .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains("qmp_capabilities"));
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "blockdev-reopen");
            assert_eq!(v["arguments"]["options"][0]["node-name"], "slot_s0");
            assert_eq!(v["arguments"]["options"][0]["driver"], "raw");
            assert_eq!(v["arguments"]["options"][0]["file"], "d_fmt_1");
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();
        });

        let mut client = QmpClient::connect(&sock, Duration::from_secs(2))
            .await
            .unwrap();
        client
            .blockdev_reopen(vec![json!({
                "node-name": "slot_s0",
                "driver": "raw",
                "file": "d_fmt_1"
            })])
            .await
            .unwrap();
        server.await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qmp_client_query_named_block_nodes_extracts_virtual_size() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.tmp/test-qmp-nodes")
            .join(format!("{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_fd = std::fs::File::open(&dir).unwrap();
        let sock = PathBuf::from(format!(
            "/proc/self/fd/{}/qmp.sock",
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd)
        ));
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":10,\"minor\":2,\"micro\":4}},\"capabilities\":[]}}\n")
                .await
                .unwrap();

            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            wr.write_all(b"{\"return\":{}}\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["execute"], "query-named-block-nodes");
            wr.write_all(
                br#"{"return":[{"node-name":"other","image":{"virtual-size":1024}},{"node-name":"d_fmt_7","image":{"virtual-size":16781312}}]}"#,
            )
            .await
            .unwrap();
            wr.write_all(b"\n").await.unwrap();
        });

        let mut client = QmpClient::connect(&sock, Duration::from_secs(2))
            .await
            .unwrap();
        let vsize = client.query_block_node_virtual_size("d_fmt_7").await.unwrap();
        assert_eq!(vsize, Some(16_781_312));
        server.await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
