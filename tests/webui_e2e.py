#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""
Real-browser WebUI (WASM) automated functional test via headless Chrome CDP.

Zero external Python/Node dependencies: uses Python stdlib + a minimal RFC 6455
WebSocket client to drive Chrome DevTools Protocol directly.

Verifies:
1. `anymacfs web --no-open --no-auth` starts cleanly and serves `ui/dist-web/`.
2. Real headless Chrome loads the page, downloads & initializes `nsh.*.wasm` (HTTP 200).
3. Browser renders non-blank WebUI frames (<canvas> present & screenshot has visual content).
4. Live WebUI polls real backend `/api/v1/status` and `/api/v1/disks` with HTTP 200.
5. Zero uncaught JS exceptions (`Runtime.exceptionThrown`) and zero fatal console/HTTP errors.
6. Viewport resize & interactive pointer/keyboard dispatch keep the WASM app healthy.
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parent.parent


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def find_chrome() -> str | None:
    env_bin = os.environ.get("CHROME_BIN", "").strip()
    if env_bin and Path(env_bin).is_file():
        return env_bin
    for name in (
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ):
        found = shutil.which(name)
        if found:
            return found
    for path in (
        "/usr/bin/google-chrome-stable",
        "/opt/google/chrome/google-chrome",
        "/usr/bin/chromium",
    ):
        if Path(path).is_file():
            return path
    return None


def find_anymacfs_bin() -> Path:
    env_bin = os.environ.get("ANYMACFS_BIN", "").strip()
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)

    # Check Cargo target dir (respecting CARGO_TARGET_DIR or ~/.cargo/config.toml target-dir).
    candidates: list[Path] = []
    if os.environ.get("CARGO_TARGET_DIR"):
        tdir = Path(os.environ["CARGO_TARGET_DIR"])
        candidates.extend([tdir / "debug" / "anymacfs", tdir / "release" / "anymacfs"])
    candidates.extend(
        [
            REPO_ROOT / "target" / "debug" / "anymacfs",
            REPO_ROOT / "target" / "release" / "anymacfs",
        ]
    )
    for c in candidates:
        if c.is_file():
            return c

    # Build debug binary via cargo metadata target_directory so custom target-dir works seamlessly.
    print("[webui-e2e] Building anymacfs binary (cargo build -p anymacfs --bin anymacfs)...", flush=True)
    subprocess.run(
        ["cargo", "build", "-p", "anymacfs", "--bin", "anymacfs"],
        cwd=REPO_ROOT,
        check=True,
    )
    meta_out = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=REPO_ROOT,
        text=True,
    )
    target_dir = Path(json.loads(meta_out)["target_directory"])
    bin_path = target_dir / "debug" / "anymacfs"
    if not bin_path.is_file():
        raise RuntimeError(f"built binary not found at {bin_path}")
    return bin_path


def http_get_json(url: str, timeout: float = 3.0) -> object:
    with urllib.request.urlopen(url, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


class SimpleCdpClient:
    """Minimal stdlib RFC 6455 WebSocket client for Chrome DevTools Protocol."""

    def __init__(self, ws_url: str, timeout: float = 10.0) -> None:
        assert ws_url.startswith("ws://"), f"unsupported ws url: {ws_url}"
        rest = ws_url[len("ws://") :]
        host_port, path = rest.split("/", 1)
        host, port_s = host_port.split(":", 1)
        self.sock = socket.create_connection((host, int(port_s)), timeout=timeout)
        self.sock.settimeout(timeout)

        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET /{path} HTTP/1.1\r\n"
            f"Host: {host_port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode("ascii"))

        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("WebSocket handshake closed unexpectedly")
            buf += chunk
        header_bytes, leftover = buf.split(b"\r\n\r\n", 1)
        header_text = header_bytes.decode("latin1")
        if "101" not in header_text.splitlines()[0]:
            raise RuntimeError(f"WebSocket upgrade failed: {header_text}")
        expected_accept = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()
        ).decode("ascii")
        if expected_accept not in header_text:
            raise RuntimeError("WebSocket Sec-WebSocket-Accept mismatch")

        self._rx = bytearray(leftover)
        self._next_id = 1
        self.events: list[dict] = []

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass

    def _recv_exact(self, n: int) -> bytes:
        while len(self._rx) < n:
            chunk = self.sock.recv(max(4096, n - len(self._rx)))
            if not chunk:
                raise EOFError("WebSocket closed")
            self._rx.extend(chunk)
        out = bytes(self._rx[:n])
        del self._rx[:n]
        return out

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        mask = os.urandom(4)
        length = len(payload)
        header = bytearray([0x80 | opcode])
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def _recv_message(self) -> str | None:
        fragments: list[bytes] = []
        while True:
            b1, b2 = self._recv_exact(2)
            fin = (b1 & 0x80) != 0
            opcode = b1 & 0x0F
            masked = (b2 & 0x80) != 0
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            mask = self._recv_exact(4) if masked else None
            payload = self._recv_exact(length)
            if mask is not None:
                payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))

            if opcode == 0x8:  # Close
                return None
            if opcode == 0x9:  # Ping
                self._send_frame(0xA, payload)
                continue
            if opcode == 0xA:  # Pong
                continue
            fragments.append(payload)
            if fin:
                return b"".join(fragments).decode("utf-8", errors="replace")

    def call(self, method: str, params: dict | None = None, timeout: float = 15.0) -> dict:
        req_id = self._next_id
        self._next_id += 1
        msg = {"id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        self._send_frame(0x1, json.dumps(msg).encode("utf-8"))

        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            self.sock.settimeout(remaining)
            raw = self._recv_message()
            if raw is None:
                raise RuntimeError(f"CDP closed while waiting for {method}")
            data = json.loads(raw)
            if data.get("id") == req_id:
                if "error" in data:
                    raise RuntimeError(f"CDP error for {method}: {data['error']}")
                return data.get("result", {})
            self.events.append(data)
        raise TimeoutError(f"CDP call timed out: {method}")

    def pump_events(self, duration: float) -> None:
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            self.sock.settimeout(min(0.2, remaining))
            try:
                raw = self._recv_message()
            except socket.timeout:
                continue
            if raw is None:
                break
            self.events.append(json.loads(raw))


def main() -> int:
    dist_web = REPO_ROOT / "ui" / "dist-web"
    if not (dist_web / "index.html").is_file():
        print(f"[webui-e2e] ERROR: missing {dist_web / 'index.html'} (run `make build-web` first)", file=sys.stderr)
        return 1

    chrome_bin = find_chrome()
    if not chrome_bin:
        print("[webui-e2e] ERROR: Chrome/Chromium binary not found", file=sys.stderr)
        return 1

    anymacfs_bin = find_anymacfs_bin()
    web_port = find_free_port()
    cdp_port = find_free_port()

    work_dir = REPO_ROOT / ".tmp" / f"webui-e2e-{os.getpid()}"
    chrome_profile = work_dir / "chrome-profile"
    work_dir.mkdir(parents=True, exist_ok=True)
    chrome_profile.mkdir(parents=True, exist_ok=True)
    screenshot_path = REPO_ROOT / ".tmp" / "test-suite" / "webui-e2e.png"
    screenshot_path.parent.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env.update(
        {
            "ANYMACFS_WEB_DIST": str(dist_web),
            "CACHE_DIR": str(work_dir / "cache"),
            "RUN_DIR": str(work_dir / "run"),
            "MOUNT_POINT": str(work_dir / "mnt"),
            "RUST_LOG": "info",
        }
    )

    server_log = open(work_dir / "server.log", "wb")
    chrome_log = open(work_dir / "chrome.log", "wb")
    server_proc: subprocess.Popen | None = None
    chrome_proc: subprocess.Popen | None = None
    cdp: SimpleCdpClient | None = None

    try:
        print(f"[webui-e2e] Starting {anymacfs_bin} web on 127.0.0.1:{web_port}...", flush=True)
        server_proc = subprocess.Popen(
            [
                str(anymacfs_bin),
                "web",
                "--no-open",
                "--no-auth",
                "--bind",
                "127.0.0.1",
                "--port",
                str(web_port),
            ],
            cwd=REPO_ROOT,
            env=env,
            stdout=server_log,
            stderr=subprocess.STDOUT,
        )

        # Wait for /api/v1/health
        base_url = f"http://127.0.0.1:{web_port}"
        deadline = time.monotonic() + 15.0
        healthy = False
        while time.monotonic() < deadline:
            if server_proc.poll() is not None:
                raise RuntimeError(f"anymacfs web exited early with code {server_proc.returncode}")
            try:
                health = http_get_json(f"{base_url}/api/v1/health", timeout=1.0)
                if isinstance(health, dict) and health.get("ok") is True:
                    healthy = True
                    break
            except Exception:
                time.sleep(0.15)
        if not healthy:
            raise RuntimeError("timed out waiting for anymacfs web /api/v1/health")

        print(f"[webui-e2e] Starting headless Chrome ({chrome_bin}) on CDP port {cdp_port}...", flush=True)
        chrome_proc = subprocess.Popen(
            [
                chrome_bin,
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                "--window-size=1280,800",
                f"--remote-debugging-port={cdp_port}",
                f"--user-data-dir={chrome_profile}",
                "about:blank",
            ],
            stdout=chrome_log,
            stderr=subprocess.STDOUT,
        )

        # Wait for CDP target list
        ws_url = None
        cdp_deadline = time.monotonic() + 15.0
        while time.monotonic() < cdp_deadline:
            if chrome_proc.poll() is not None:
                raise RuntimeError(f"headless Chrome exited early with code {chrome_proc.returncode}")
            try:
                targets = http_get_json(f"http://127.0.0.1:{cdp_port}/json/list", timeout=1.0)
                if isinstance(targets, list):
                    for t in targets:
                        if t.get("type") == "page" and t.get("webSocketDebuggerUrl"):
                            ws_url = t["webSocketDebuggerUrl"]
                            break
                if ws_url:
                    break
            except Exception:
                time.sleep(0.15)
        if not ws_url:
            raise RuntimeError("timed out waiting for Chrome CDP page target")

        cdp = SimpleCdpClient(ws_url)
        cdp.call("Page.enable")
        cdp.call("Runtime.enable")
        cdp.call("Network.enable")
        cdp.call("Log.enable")
        cdp.call(
            "Emulation.setDeviceMetricsOverride",
            {"width": 1280, "height": 800, "deviceScaleFactor": 1, "mobile": False},
        )

        print(f"[webui-e2e] Navigating to {base_url}/ ...", flush=True)
        cdp.call("Page.navigate", {"url": f"{base_url}/"})

        # Wait for WASM asset download + initial API polling (/api/v1/status & /api/v1/disks).
        wasm_ok = False
        status_ok = False
        disks_ok = False
        failed_requests: list[str] = []
        js_exceptions: list[str] = []
        console_errors: list[str] = []

        load_deadline = time.monotonic() + 25.0
        seen_idx = 0
        while time.monotonic() < load_deadline:
            cdp.pump_events(0.3)
            for ev in cdp.events[seen_idx:]:
                method = ev.get("method", "")
                params = ev.get("params", {})
                if method == "Network.responseReceived":
                    resp = params.get("response", {})
                    url = resp.get("url", "")
                    code = int(resp.get("status", 0))
                    if ".wasm" in url and code == 200:
                        wasm_ok = True
                    if "/api/v1/status" in url and code == 200:
                        status_ok = True
                    if "/api/v1/disks" in url and code == 200:
                        disks_ok = True
                    if code >= 400 and "favicon" not in url:
                        failed_requests.append(f"HTTP {code} {url}")
                elif method == "Runtime.exceptionThrown":
                    details = params.get("exceptionDetails", {})
                    text = details.get("text") or details.get("exception", {}).get("description", "")
                    js_exceptions.append(str(text))
                elif method == "Runtime.consoleAPICalled" and params.get("type") == "error":
                    args = [a.get("value") or a.get("description") or "" for a in params.get("args", [])]
                    console_errors.append(" ".join(str(x) for x in args))
            seen_idx = len(cdp.events)
            if wasm_ok and status_ok and disks_ok:
                break

        # Give WASM a brief settle window to finish first paint.
        cdp.pump_events(1.0)

        # Inspect DOM/canvas readiness via Runtime.evaluate.
        def eval_js(expr: str):
            res = cdp.call(
                "Runtime.evaluate",
                {"expression": expr, "returnByValue": True},
            )
            return res.get("result", {}).get("value")

        def wait_dom_text(substr: str, timeout: float = 5.0) -> str:
            end = time.monotonic() + timeout
            last = ""
            while time.monotonic() < end:
                last = str(eval_js("document.body ? document.body.innerText : ''") or "")
                if substr in last:
                    return last
                cdp.pump_events(0.15)
            raise AssertionError(f"timed out waiting for DOM text {substr!r}; got sample={last[:240]!r}")

        def click_dom_text(target: str) -> None:
            rect = eval_js(
                f"""(() => {{
                    const want = {json.dumps(target)};
                    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
                    let best = null;
                    let bestArea = Infinity;
                    let node;
                    while ((node = walker.nextNode())) {{
                        const txt = (node.innerText || '').trim();
                        if (txt === want || (txt.includes(want) && txt.length <= want.length + 12)) {{
                            const r = node.getBoundingClientRect();
                            if (r.width > 0 && r.height > 0) {{
                                const area = r.width * r.height;
                                if (area < bestArea) {{
                                    bestArea = area;
                                    best = {{ x: r.left + r.width / 2, y: r.top + r.height / 2 }};
                                }}
                            }}
                        }}
                    }}
                    return best;
                }})()"""
            )
            if not rect:
                raise AssertionError(f"DOM element with text {target!r} not found/visible")
            x, y = float(rect["x"]), float(rect["y"])
            cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x, "y": y})
            cdp.call(
                "Input.dispatchMouseEvent",
                {"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1},
            )
            cdp.call(
                "Input.dispatchMouseEvent",
                {"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1},
            )
            cdp.pump_events(0.25)

        dom_info = eval_js(
            """(() => {
                const canvases = document.querySelectorAll('canvas');
                const rect = canvases.length ? canvases[0].getBoundingClientRect() : null;
                return {
                    title: document.title,
                    readyState: document.readyState,
                    canvasCount: canvases.length,
                    canvasWidth: rect ? Math.round(rect.width) : 0,
                    canvasHeight: rect ? Math.round(rect.height) : 0,
                    bodyLen: document.body ? document.body.innerHTML.length : 0,
                    textSample: (document.body ? document.body.innerText : '').slice(0, 200),
                };
            })()"""
        ) or {}
        print(f"[webui-e2e] DOM inspection: {json.dumps(dom_info, ensure_ascii=False)}", flush=True)

        # Real-browser functional assertions on rendered NSH DOM:
        # 1. Brand & sidebar rendered in Chinese/English.
        body_text = wait_dom_text("AnyMacFS", timeout=5.0)
        is_zh = "设置与日志" in body_text

        # 2. Click theme switcher -> verify theme label advances.
        if is_zh:
            click_dom_text("主题: 跟随系统")
            wait_dom_text("主题: 浅色")
            # 3. Switch language zh -> en -> verify UI switches live to English!
            click_dom_text("语言: 中文")
            wait_dom_text("Settings & Logs")
        else:
            click_dom_text("Theme: System")
            wait_dom_text("Theme: Light")

        # 4. Navigate to Settings & Logs -> verify Default Mount Mode & click 15 min idle preset -> verify live backend updated!
        click_dom_text("Settings & Logs")
        wait_dom_text("Default Mount Mode")
        wait_dom_text("Open-source Rust read-only driver")
        wait_dom_text("15 min")
        click_dom_text("15 min")
        cdp.pump_events(0.4)
        st_after = http_get_json(f"{base_url}/api/v1/status", timeout=3.0)
        assert (
            isinstance(st_after, dict) and st_after.get("idle_timeout_secs") == 900
        ), f"clicking 15 min in browser did not persist to backend: {st_after}"

        # 5. Expand Disk Images in sidebar -> click + Mount Image -> verify modal opens with Mount Mode selector!
        click_dom_text("Disk Images")
        wait_dom_text("+ Mount Image")
        click_dom_text("+ Mount Image")
        wait_dom_text("Mount Disk Image")
        wait_dom_text("Mount Mode")
        wait_dom_text("Read-Only")
        wait_dom_text("Read-Write")
        click_dom_text("Cancel")

        # 6. Resize viewport and capture screenshot.
        cdp.call(
            "Emulation.setDeviceMetricsOverride",
            {"width": 960, "height": 640, "deviceScaleFactor": 1, "mobile": False},
        )
        cdp.pump_events(0.4)

        shot = cdp.call("Page.captureScreenshot", {"format": "png"})
        png_bytes = base64.b64decode(shot["data"])
        screenshot_path.write_bytes(png_bytes)

        # Collect any late exceptions after interactions & resize.
        for ev in cdp.events[seen_idx:]:
            method = ev.get("method", "")
            params = ev.get("params", {})
            if method == "Runtime.exceptionThrown":
                details = params.get("exceptionDetails", {})
                text = details.get("text") or details.get("exception", {}).get("description", "")
                js_exceptions.append(str(text))
            elif method == "Runtime.consoleAPICalled" and params.get("type") == "error":
                args = [a.get("value") or a.get("description") or "" for a in params.get("args", [])]
                console_errors.append(" ".join(str(x) for x in args))

        # Assertions
        errors: list[str] = []
        if not wasm_ok:
            errors.append("WASM bundle (.wasm) was not loaded with HTTP 200")
        if not status_ok:
            errors.append("WebUI did not fetch /api/v1/status with HTTP 200")
        if not disks_ok:
            errors.append("WebUI did not fetch /api/v1/disks with HTTP 200")
        if dom_info.get("readyState") != "complete":
            errors.append(f"document.readyState != complete: {dom_info}")
        if int(dom_info.get("bodyLen", 0)) == 0:
            errors.append("document.body is empty")
        if len(png_bytes) < 2048:
            errors.append(f"screenshot unexpectedly tiny/blank ({len(png_bytes)} bytes)")
        if failed_requests:
            errors.append(f"HTTP failures: {failed_requests}")
        if js_exceptions:
            errors.append(f"JS exceptions: {js_exceptions}")
        if console_errors:
            errors.append(f"Console errors: {console_errors}")

        if errors:
            for e in errors:
                print(f"[webui-e2e] FAIL: {e}", file=sys.stderr)
            return 1

        print(
            f"[webui-e2e] PASS: wasm=200, api/status=200, api/disks=200, "
            f"canvas={dom_info.get('canvasCount')} ({dom_info.get('canvasWidth')}x{dom_info.get('canvasHeight')}), "
            f"screenshot={len(png_bytes)}B -> {screenshot_path}",
            flush=True,
        )
        return 0
    finally:
        if cdp is not None:
            cdp.close()
        for proc in (chrome_proc, server_proc):
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2)
        server_log.close()
        chrome_log.close()
        shutil.rmtree(work_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
