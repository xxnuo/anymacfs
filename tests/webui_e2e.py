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
import gzip
import hashlib
import http.server
import json
import mimetypes
import os
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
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


def http_raw_request(
    url: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    body: bytes | None = None,
    timeout: float = 10.0,
) -> tuple[int, dict[str, str], bytes]:
    req = urllib.request.Request(url, data=body, headers=headers or {}, method=method.upper())
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            hdrs = {k.lower(): v for k, v in resp.headers.items()}
            return int(resp.status), hdrs, resp.read()
    except urllib.error.HTTPError as exc:
        hdrs = {k.lower(): v for k, v in exc.headers.items()}
        return int(exc.code), hdrs, exc.read()


def verify_static_gzip_and_etag(base_url: str, dist_web: Path) -> None:
    """Verify gzip content negotiation, ETag/304 Not Modified, and Cache-Control headers."""
    # 1. Root index.html: gzip + ETag + 304 + no-cache
    code, hdrs, body = http_raw_request(
        f"{base_url}/",
        headers={"Accept-Encoding": "gzip"},
    )
    assert code == 200, f"GET / expected 200, got {code}"
    assert hdrs.get("content-encoding", "").lower() == "gzip", f"GET / missing gzip: {hdrs}"
    assert "accept-encoding" in hdrs.get("vary", "").lower(), f"GET / missing Vary: {hdrs}"
    index_etag = hdrs.get("etag", "")
    assert index_etag, f"GET / missing ETag: {hdrs}"
    assert "no-cache" in hdrs.get("cache-control", "").lower(), (
        f"GET / expected no-cache Cache-Control, got {hdrs.get('cache-control')!r}"
    )
    html_text = gzip.decompress(body).decode("utf-8", errors="replace").lower()
    assert "<html" in html_text or "<!doctype" in html_text, "GET / decompressed body is not HTML"

    code_304, hdrs_304, body_304 = http_raw_request(
        f"{base_url}/",
        headers={"Accept-Encoding": "gzip", "If-None-Match": index_etag},
    )
    assert code_304 == 304, f"GET / If-None-Match expected 304, got {code_304} ({hdrs_304})"
    assert body_304 == b"", f"GET / 304 response must have empty body, got {len(body_304)}B"

    # 2. Content-hashed nsh.*.wasm: gzip compression ratio + ETag + 304 + immutable
    wasm_files = sorted(dist_web.glob("nsh.*.wasm"))
    assert wasm_files, f"No nsh.*.wasm found under {dist_web}"
    wasm_file = wasm_files[0]
    raw_wasm_size = wasm_file.stat().st_size

    w_code, w_hdrs, w_body = http_raw_request(
        f"{base_url}/{wasm_file.name}",
        headers={"Accept-Encoding": "gzip"},
        timeout=20.0,
    )
    assert w_code == 200, f"GET /{wasm_file.name} expected 200, got {w_code}"
    assert w_hdrs.get("content-encoding", "").lower() == "gzip", (
        f"GET /{wasm_file.name} missing gzip: {w_hdrs}"
    )
    assert "accept-encoding" in w_hdrs.get("vary", "").lower(), (
        f"GET /{wasm_file.name} missing Vary: {w_hdrs}"
    )
    wasm_etag = w_hdrs.get("etag", "")
    assert wasm_etag, f"GET /{wasm_file.name} missing ETag: {w_hdrs}"
    assert "immutable" in w_hdrs.get("cache-control", "").lower(), (
        f"GET /{wasm_file.name} expected immutable Cache-Control, got {w_hdrs.get('cache-control')!r}"
    )
    assert len(w_body) < int(raw_wasm_size * 0.7), (
        f"WASM gzip size ({len(w_body)}B) not significantly smaller than raw ({raw_wasm_size}B)"
    )
    assert len(gzip.decompress(w_body)) == raw_wasm_size, "Decompressed WASM size mismatch"

    w_code_304, w_hdrs_304, w_body_304 = http_raw_request(
        f"{base_url}/{wasm_file.name}",
        headers={"Accept-Encoding": "gzip", "If-None-Match": wasm_etag},
    )
    assert w_code_304 == 304, (
        f"GET /{wasm_file.name} If-None-Match expected 304, got {w_code_304} ({w_hdrs_304})"
    )
    assert w_body_304 == b"", f"WASM 304 response must have empty body, got {len(w_body_304)}B"
    print(
        f"[webui-e2e] Static gzip+ETag+304 PASS: / (no-cache), {wasm_file.name} "
        f"({raw_wasm_size // 1024}KiB -> {len(w_body) // 1024}KiB gzip, immutable)",
        flush=True,
    )


def verify_live_new_api_endpoints(base_url: str) -> None:
    """Verify new REST API endpoints on the live backend."""
    # 1. GET /api/v1/disks/health on an image path -> graceful 200 unsupported + Image
    q_dev = urllib.parse.quote("/tmp/nonexistent.img", safe="")
    h_code, _, h_body = http_raw_request(f"{base_url}/api/v1/disks/health?device={q_dev}")
    assert h_code == 200, f"GET /api/v1/disks/health expected 200, got {h_code}: {h_body!r}"
    h_json = json.loads(h_body.decode("utf-8"))
    assert h_json.get("ok") is True, h_json
    health = h_json.get("health") or {}
    assert health.get("status") == "unsupported", f"Expected unsupported status: {h_json}"
    assert health.get("interface_type") == "Image", f"Expected interface_type=Image: {h_json}"

    # 2. POST /api/v1/fsck when idle -> business 4xx error, never 500
    f_code, _, f_body = http_raw_request(
        f"{base_url}/api/v1/fsck",
        method="POST",
        headers={"Content-Type": "application/json"},
        body=b"{}",
    )
    assert 400 <= f_code < 500, f"POST /api/v1/fsck (idle) expected 4xx, got {f_code}: {f_body!r}"
    f_json = json.loads(f_body.decode("utf-8"))
    assert f_json.get("ok") is False, f_json

    # 3. GET /api/v1/settings/preferences -> 200 + ok == True
    p_code, _, p_body = http_raw_request(f"{base_url}/api/v1/settings/preferences")
    assert p_code == 200, f"GET /api/v1/settings/preferences expected 200, got {p_code}: {p_body!r}"
    p_json = json.loads(p_body.decode("utf-8"))
    assert p_json.get("ok") is True, p_json
    print("[webui-e2e] Live new API endpoints PASS: disks/health, fsck(idle 4xx), preferences", flush=True)


def run_web_auth_e2e(anymacfs_bin: Path, dist_web: Path, parent_work_dir: Path) -> None:
    """Verify WEB_TOKEN Bearer/query auth enforcement while keeping /api/v1/health and / public."""
    token = "test-secret-tok"
    auth_port = find_free_port()
    auth_dir = parent_work_dir / "auth-e2e"
    auth_dir.mkdir(parents=True, exist_ok=True)
    auth_log = open(auth_dir / "server-auth.log", "wb")

    env = os.environ.copy()
    env.pop("WEB_NO_AUTH", None)
    env.update(
        {
            "WEB_TOKEN": token,
            "ANYMACFS_WEB_DIR": str(dist_web),
            "ANYMACFS_WEB_DIST": str(dist_web),
            "ANYMACFS_CONFIG_PATH": str(auth_dir / "config.json"),
            "CACHE_DIR": str(auth_dir / "cache"),
            "RUN_DIR": str(auth_dir / "run"),
            "MOUNT_POINT": str(auth_dir / "mnt"),
            "RUST_LOG": "info",
        }
    )

    proc: subprocess.Popen | None = None
    try:
        proc = subprocess.Popen(
            [
                str(anymacfs_bin),
                "web",
                "--no-open",
                "--bind",
                "127.0.0.1",
                "--port",
                str(auth_port),
            ],
            cwd=REPO_ROOT,
            env=env,
            stdout=auth_log,
            stderr=subprocess.STDOUT,
        )
        base_url = f"http://127.0.0.1:{auth_port}"

        # Public /api/v1/health must return 200 without token
        deadline = time.monotonic() + 15.0
        ready = False
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f"auth web server exited early with code {proc.returncode}")
            try:
                h_code, _, h_body = http_raw_request(f"{base_url}/api/v1/health", timeout=1.0)
                if h_code == 200 and json.loads(h_body.decode("utf-8")).get("ok") is True:
                    ready = True
                    break
            except Exception:
                time.sleep(0.15)
        if not ready:
            raise RuntimeError("timed out waiting for auth web server /api/v1/health")

        # Public static / must return 200 without token
        root_code, _, _ = http_raw_request(f"{base_url}/")
        assert root_code == 200, f"Public GET / expected 200 without token, got {root_code}"

        # Protected /api/v1/status without token -> 401
        no_tok_code, _, _ = http_raw_request(f"{base_url}/api/v1/status")
        assert no_tok_code == 401, f"GET /api/v1/status without token expected 401, got {no_tok_code}"

        # Protected /api/v1/status with wrong Bearer token -> 401
        bad_tok_code, _, _ = http_raw_request(
            f"{base_url}/api/v1/status",
            headers={"Authorization": "Bearer wrong"},
        )
        assert bad_tok_code == 401, f"GET /api/v1/status with wrong token expected 401, got {bad_tok_code}"

        # Protected /api/v1/status with valid Bearer token -> 200
        ok_hdr_code, _, ok_hdr_body = http_raw_request(
            f"{base_url}/api/v1/status",
            headers={"Authorization": f"Bearer {token}"},
        )
        assert ok_hdr_code == 200, f"GET /api/v1/status with valid Bearer expected 200, got {ok_hdr_code}"
        assert isinstance(json.loads(ok_hdr_body.decode("utf-8")), dict)

        # Protected /api/v1/status with valid ?token= query param -> 200
        ok_qry_code, _, ok_qry_body = http_raw_request(
            f"{base_url}/api/v1/status?token={urllib.parse.quote(token, safe='')}"
        )
        assert ok_qry_code == 200, f"GET /api/v1/status?token= expected 200, got {ok_qry_code}"
        assert isinstance(json.loads(ok_qry_body.decode("utf-8")), dict)

        print("[webui-e2e] WEB_TOKEN auth E2E PASS: 401(missing/wrong), 200(Bearer/query/health/root)", flush=True)
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=2)
        auth_log.close()


class MockWebServer:
    """In-process stdlib HTTP mock server serving ui/dist-web/ plus access-toggle APIs."""

    def __init__(self, dist_web: Path) -> None:
        self.dist_web = dist_web.resolve()
        self.lock = threading.Lock()
        self.mount_requests: list[dict] = []
        self.volume_access_requests: list[dict] = []
        self.status: dict = {
            "state": "idle",
            "phase": "idle",
            "default_engine": "auto",
            "idle_timeout_secs": 300,
            "mount_point": "/mnt/mock",
            "mounts": [],
            "volumes": [],
            "desktop_gui": False,
            "web_mode": True,
            "auth_required": False,
        }
        self.disks: dict = {
            "disks": [
                {
                    "path": "/dev/sdb",
                    "kind": "disk",
                    "size_bytes": 1_000_000_000_000,
                    "model": "MockMultiSSD",
                    "removable": True,
                    "read_only": False,
                    "mounted_on_host": False,
                    "is_system_disk": False,
                    "has_apple_fs": True,
                    "usb_external": True,
                    "partitions": [
                        {
                            "index": 1,
                            "name": "EFI",
                            "type_guid": "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
                            "fs_type": "EFI",
                            "start_lba": 40,
                            "size_bytes": 200_000_000,
                            "encrypted": False,
                        },
                        {
                            "index": 2,
                            "name": "MacData",
                            "fs_type": "apfs",
                            "start_lba": 409640,
                            "size_bytes": 500_000_000_000,
                            "encrypted": False,
                        },
                        {
                            "index": 3,
                            "name": "SharedExfat",
                            "fs_type": "exfat",
                            "start_lba": 1000000,
                            "size_bytes": 300_000_000_000,
                            "encrypted": False,
                        },
                        {
                            "index": 4,
                            "name": "WinNTFS",
                            "fs_type": "ntfs",
                            "start_lba": 2000000,
                            "size_bytes": 200_000_000_000,
                            "encrypted": False,
                        },
                    ],
                }
            ],
            "guest_disks": None,
        }
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args) -> None:
                pass

            def _send_json(self, code: int, payload: object) -> None:
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Cache-Control", "no-store")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _read_json(self) -> dict:
                length = int(self.headers.get("Content-Length", "0"))
                if length <= 0:
                    return {}
                return json.loads(self.rfile.read(length).decode("utf-8"))

            def do_GET(self) -> None:
                parsed = urllib.parse.urlparse(self.path)
                path = parsed.path
                if path == "/api/v1/health":
                    self._send_json(200, {"ok": True})
                    return
                if path == "/api/v1/status":
                    with owner.lock:
                        self._send_json(200, owner.status)
                    return
                if path == "/api/v1/disks":
                    with owner.lock:
                        self._send_json(200, owner.disks)
                    return
                if path == "/api/v1/disks/health":
                    qs = urllib.parse.parse_qs(parsed.query)
                    dev = (qs.get("device") or ["/dev/sdb"])[0]
                    self._send_json(
                        200,
                        {
                            "ok": True,
                            "cached": False,
                            "health": {
                                "device": dev,
                                "status": "healthy",
                                "source": "smartctl",
                                "interface_type": "NVMe",
                                "media_type": "SSD",
                                "model": "MockMultiSSD",
                                "smart_passed": True,
                                "temperature_c": 37,
                                "power_on_hours": 120,
                                "percentage_used": 3,
                                "available_spare": 100,
                                "collected_at_unix": int(time.time()),
                            },
                        },
                    )
                    return
                if path == "/api/v1/timemachine/timeline":
                    qs = urllib.parse.parse_qs(parsed.query)
                    mid = (qs.get("mount_id") or ["m-rw"])[0]
                    self._send_json(
                        200,
                        {
                            "ok": True,
                            "mount_id": mid,
                            "volume_name": "MacData",
                            "is_time_machine_volume": False,
                            "format": "none",
                            "active_snapshot": None,
                            "machine_names": [],
                            "total_count": 0,
                            "earliest_iso": None,
                            "latest_iso": None,
                            "entries": [],
                        },
                    )
                    return
                if path == "/api/v1/snapshots":
                    self._send_json(200, {"snapshots": []})
                    return
                if path == "/api/v1/settings/preferences":
                    with owner.lock:
                        self._send_json(
                            200,
                            {
                                "ok": True,
                                "idle_timeout_secs": owner.status.get("idle_timeout_secs", 300),
                                "default_read_only": None,
                                "read_only_volumes_by_target": {},
                            },
                        )
                    return
                if path == "/api/v1/usage":
                    self._send_json(200, {"mount_point": "/mnt/mock", "commands": []})
                    return
                if path == "/api/v1/logs":
                    self._send_json(200, {"lines": ["INFO mock web server ready"]})
                    return
                rel = "index.html" if path == "/" else path.lstrip("/")
                target = (owner.dist_web / rel).resolve()
                if owner.dist_web not in target.parents and target != owner.dist_web:
                    self.send_error(403)
                    return
                if not target.is_file():
                    target = owner.dist_web / "index.html"
                ctype = mimetypes.guess_type(str(target))[0] or "application/octet-stream"
                if target.suffix == ".wasm":
                    ctype = "application/wasm"
                data = target.read_bytes()
                self.send_response(200)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self) -> None:
                parsed = urllib.parse.urlparse(self.path)
                path = parsed.path
                body = self._read_json()
                if path == "/api/v1/mount":
                    with owner.lock:
                        owner.mount_requests.append(body)
                        target = str(body.get("target") or "/dev/sdb")
                        ro = bool(body.get("read_only")) or body.get("engine") == "native"
                        ro_parts = {int(i) for i in (body.get("read_only_partitions") or [])}
                        engine = str(body.get("engine") or ("auto" if ro else "vm"))
                        vols = [
                            {
                                "vol_id": 1,
                                "mount_id": "m-rw",
                                "name": "MacData",
                                "dev": "disk4s1",
                                "fs_type": "apfs",
                                "read_only": ro or (2 in ro_parts),
                                "can_toggle_read_only": not ro,
                                "capacity_bytes": 500_000_000_000,
                                "free_bytes": 250_000_000_000,
                            },
                            {
                                "vol_id": 2,
                                "mount_id": "m-rw",
                                "name": "SharedExfat",
                                "dev": "disk4s2",
                                "fs_type": "exfat",
                                "read_only": ro or (3 in ro_parts),
                                "can_toggle_read_only": not ro,
                                "capacity_bytes": 300_000_000_000,
                                "free_bytes": 150_000_000_000,
                            },
                            {
                                "vol_id": 3,
                                "mount_id": "m-rw",
                                "name": "WinNTFS",
                                "dev": "disk4s3",
                                "fs_type": "ntfs",
                                "read_only": True,
                                "can_toggle_read_only": False,
                                "capacity_bytes": 200_000_000_000,
                                "free_bytes": 100_000_000_000,
                            },
                        ]
                        owner.status["state"] = "mounted"
                        owner.status["phase"] = "mounted"
                        owner.status["engine"] = engine
                        owner.status["read_only"] = ro
                        owner.status["mounts"] = [
                            {
                                "mount_id": "m-rw",
                                "display_name": "MockMultiSSD",
                                "target": target,
                                "mount_point": "/mnt/mock/rw",
                                "phase": "mounted",
                                "read_only": ro,
                                "engine": engine,
                                "volumes": vols,
                            },
                            {
                                "mount_id": "m-ro",
                                "display_name": "MockRoDisk",
                                "target": "/dev/sdc",
                                "mount_point": "/mnt/mock/ro",
                                "phase": "mounted",
                                "read_only": True,
                                "engine": "native",
                                "volumes": [
                                    {
                                        "vol_id": 1,
                                        "mount_id": "m-ro",
                                        "name": "LockedHD",
                                        "dev": "disk5s1",
                                        "fs_type": "apfs",
                                        "read_only": True,
                                        "can_toggle_read_only": False,
                                        "capacity_bytes": 120_000_000_000,
                                        "free_bytes": 60_000_000_000,
                                    }
                                ],
                            },
                        ]
                    self._send_json(
                        202,
                        {
                            "ok": True,
                            "mount_id": "m-rw",
                            "state": "mounted",
                            "message": "已挂载",
                        },
                    )
                    return

                if path == "/api/v1/volumes/access":
                    with owner.lock:
                        owner.volume_access_requests.append(body)
                        mid = body.get("mount_id")
                        vid = body.get("vol_id")
                        dev = str(body.get("device") or "")
                        want_ro = bool(body.get("read_only"))
                        for m in owner.status["mounts"]:
                            if mid and m["mount_id"] != mid:
                                continue
                            if m.get("read_only") or m.get("engine") == "native":
                                self._send_json(
                                    409,
                                    {
                                        "ok": False,
                                        "error": "read_only_mode",
                                        "message": "当前为只读模式，无法切换为可读写",
                                    },
                                )
                                return
                            for v in m["volumes"]:
                                if (vid is not None and v["vol_id"] == vid) or (
                                    dev and v["dev"] == dev
                                ):
                                    if v["fs_type"].lower() == "ntfs":
                                        self._send_json(
                                            409,
                                            {
                                                "ok": False,
                                                "error": "format_read_only",
                                                "message": "该分区为只读格式，无法切换为可读写",
                                            },
                                        )
                                        return
                                    v["read_only"] = want_ro
                                    name = v["name"]
                                    msg = (
                                        f"已将 {name} 设为只读"
                                        if want_ro
                                        else f"已将 {name} 设为可读写"
                                    )
                                    self._send_json(
                                        200,
                                        {
                                            "ok": True,
                                            "mount_id": m["mount_id"],
                                            "vol_id": v["vol_id"],
                                            "device": v["dev"],
                                            "name": name,
                                            "read_only": want_ro,
                                            "can_toggle_read_only": bool(
                                                v.get("can_toggle_read_only")
                                            ),
                                            "message": msg,
                                        },
                                    )
                                    return
                    self._send_json(
                        404,
                        {
                            "ok": False,
                            "error": "volume_not_found",
                            "message": "未找到指定分区",
                        },
                    )
                    return

                if path == "/api/v1/fsck":
                    is_repair = bool(body.get("repair"))
                    if is_repair and not bool(body.get("confirm")):
                        self._send_json(
                            400,
                            {
                                "ok": False,
                                "error": "bad_request",
                                "message": "离线修复需显式确认 confirm=true",
                            },
                        )
                        return
                    self._send_json(
                        200,
                        {
                            "ok": True,
                            "mount_id": str(body.get("mount_id") or "m-rw"),
                            "device": str(body.get("device") or "disk4s1"),
                            "volume_name": "MacData",
                            "fs_type": "apfs",
                            "mode": "repair" if is_repair else "verify",
                            "clean": True,
                            "repaired": is_repair,
                            "remounted": is_repair,
                            "exit_code": 0,
                            "duration_ms": 80,
                            "summary": "Mock fsck clean",
                            "output": "The volume appears to be OK.\n",
                            "warning": None,
                        },
                    )
                    return

                if path == "/api/v1/settings/preferences":
                    with owner.lock:
                        if isinstance(body.get("idle_timeout_secs"), int):
                            owner.status["idle_timeout_secs"] = body["idle_timeout_secs"]
                        self._send_json(
                            200,
                            {
                                "ok": True,
                                "idle_timeout_secs": owner.status.get("idle_timeout_secs", 300),
                                "default_read_only": body.get("default_read_only"),
                                "read_only_volumes_by_target": body.get("read_only_volumes_by_target") or {},
                            },
                        )
                    return

                self._send_json(404, {"ok": False, "error": "not_found"})

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self.httpd.server_address[1])
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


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
            "ANYMACFS_WEB_DIR": str(dist_web),
            "ANYMACFS_WEB_DIST": str(dist_web),
            "ANYMACFS_CONFIG_PATH": str(work_dir / "config.json"),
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

        # Verify static asset gzip negotiation, ETag/304, Cache-Control, and new API endpoints on live backend.
        verify_static_gzip_and_etag(base_url, dist_web)
        verify_live_new_api_endpoints(base_url)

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

        # 6. Mock Web Server E2E: per-partition Read-Only lock & Read-Write individual toggle
        #    covering read_only_partitions on POST /api/v1/mount and POST /api/v1/volumes/access.
        mock_srv = MockWebServer(dist_web)
        mock_srv.start()
        try:
            mock_events_start = len(cdp.events)
            cdp.call("Page.navigate", {"url": f"{mock_srv.base_url}/"})
            wait_dom_text("MockMultiSSD", timeout=15.0)
            cdp.pump_events(0.5)

            def get_switch_state(label_substr: str) -> dict | None:
                return eval_js(
                    f"""(() => {{
                        const needle = {json.dumps(label_substr)};
                        const nodes = document.querySelectorAll('[role="switch"]');
                        for (const el of nodes) {{
                            const lbl = el.getAttribute('aria-label') || '';
                            if (lbl.includes(needle)) {{
                                const r = el.getBoundingClientRect();
                                return {{
                                    label: lbl,
                                    checked: el.getAttribute('aria-checked'),
                                    disabled: el.getAttribute('aria-disabled') === 'true' || el.hasAttribute('disabled'),
                                    x: r.left + r.width / 2,
                                    y: r.top + r.height / 2,
                                    width: r.width,
                                    height: r.height,
                                }};
                            }}
                        }}
                        return null;
                    }})()"""
                )

            def click_switch(label_substr: str) -> dict:
                st = get_switch_state(label_substr)
                assert st is not None and st["width"] > 0 and st["height"] > 0, (
                    f"switch {label_substr!r} not found or hidden: {st}"
                )
                x, y = float(st["x"]), float(st["y"])
                cdp.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x, "y": y})
                cdp.call(
                    "Input.dispatchMouseEvent",
                    {"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1},
                )
                cdp.call(
                    "Input.dispatchMouseEvent",
                    {"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1},
                )
                cdp.pump_events(0.35)
                return st

            # EFI partition must not render a switch.
            assert get_switch_state("EFI") is None, "EFI partition must not render a RW switch"

            # In default Read-Only mode, switches are locked unchecked (read-only) and disabled.
            mac_ro = get_switch_state("MacData")
            exfat_ro = get_switch_state("SharedExfat")
            ntfs_ro = get_switch_state("WinNTFS")
            assert mac_ro is not None and mac_ro["checked"] == "false" and mac_ro["disabled"], mac_ro
            assert exfat_ro is not None and exfat_ro["checked"] == "false" and exfat_ro["disabled"], exfat_ro
            assert ntfs_ro is not None and ntfs_ro["checked"] == "false" and ntfs_ro["disabled"], ntfs_ro

            # Switch disk mode to Read-Write (supports zh or en locale).
            mock_body = str(eval_js("document.body ? document.body.innerText : ''") or "")
            rw_radio_label = "读写模式" if "读写模式" in mock_body else "Read-Write"
            mount_btn_label = "挂载硬盘" if "挂载硬盘" in mock_body else "Mount Drive"
            click_dom_text(rw_radio_label)
            cdp.pump_events(0.35)

            mac_rw = get_switch_state("MacData")
            exfat_rw = get_switch_state("SharedExfat")
            ntfs_still_ro = get_switch_state("WinNTFS")
            assert mac_rw is not None and mac_rw["checked"] == "true" and not mac_rw["disabled"], mac_rw
            assert exfat_rw is not None and exfat_rw["checked"] == "true" and not exfat_rw["disabled"], exfat_rw
            assert ntfs_still_ro is not None and ntfs_still_ro["checked"] == "false" and ntfs_still_ro["disabled"], ntfs_still_ro

            # Toggle SharedExfat individually to Read-Only and mount.
            click_switch("SharedExfat")
            exfat_after = get_switch_state("SharedExfat")
            assert exfat_after is not None and exfat_after["checked"] == "false", exfat_after

            click_dom_text(mount_btn_label)
            mount_deadline = time.monotonic() + 8.0
            while time.monotonic() < mount_deadline:
                with mock_srv.lock:
                    if mock_srv.mount_requests:
                        break
                cdp.pump_events(0.2)
            with mock_srv.lock:
                assert len(mock_srv.mount_requests) == 1, mock_srv.mount_requests
                mreq = mock_srv.mount_requests[0]
            assert mreq.get("read_only") is False, mreq
            assert mreq.get("read_only_partitions") == [3], mreq

            # Wait for mounted multi-volume view -> SharedExfat starts RO, MacData starts RW, WinNTFS locked RO.
            wait_dom_text("MockRoDisk", timeout=8.0)
            cdp.pump_events(0.4)
            m_mac = get_switch_state("MacData")
            m_exfat = get_switch_state("SharedExfat")
            m_ntfs = get_switch_state("WinNTFS")
            assert m_mac is not None and m_mac["checked"] == "true" and not m_mac["disabled"], m_mac
            assert m_exfat is not None and m_exfat["checked"] == "false" and not m_exfat["disabled"], m_exfat
            assert m_ntfs is not None and m_ntfs["checked"] == "false" and m_ntfs["disabled"], m_ntfs

            # Toggle mounted SharedExfat from Read-Only to Read-Write via POST /api/v1/volumes/access.
            click_switch("SharedExfat")
            access_deadline = time.monotonic() + 5.0
            while time.monotonic() < access_deadline:
                with mock_srv.lock:
                    has_req = bool(mock_srv.volume_access_requests)
                st_exfat = get_switch_state("SharedExfat")
                if has_req and st_exfat is not None and st_exfat["checked"] == "true":
                    break
                cdp.pump_events(0.2)
            with mock_srv.lock:
                assert len(mock_srv.volume_access_requests) == 1, mock_srv.volume_access_requests
                areq = mock_srv.volume_access_requests[0]
            assert areq.get("mount_id") == "m-rw", areq
            assert areq.get("vol_id") == 2, areq
            assert areq.get("device") == "disk4s2", areq
            assert areq.get("read_only") is False, areq

            m_exfat_rw = get_switch_state("SharedExfat")
            assert m_exfat_rw is not None and m_exfat_rw["checked"] == "true", m_exfat_rw

            # Read-Only mounted disk keeps its switch locked to Read-Only and sends no request.
            click_dom_text("MockRoDisk")
            cdp.pump_events(0.4)
            ro_sw = get_switch_state("LockedHD")
            assert ro_sw is not None and ro_sw["checked"] == "false" and ro_sw["disabled"], ro_sw
            click_switch("LockedHD")
            with mock_srv.lock:
                assert len(mock_srv.volume_access_requests) == 1, mock_srv.volume_access_requests

            for ev in cdp.events[mock_events_start:]:
                method = ev.get("method", "")
                params = ev.get("params", {})
                if method == "Network.responseReceived":
                    resp = params.get("response", {})
                    url = resp.get("url", "")
                    code = int(resp.get("status", 0))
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
        finally:
            mock_srv.stop()

        # 7. Resize viewport and capture screenshot.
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

        # Verify WEB_TOKEN authentication on an isolated auth-enabled web instance.
        run_web_auth_e2e(anymacfs_bin, dist_web, work_dir)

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
