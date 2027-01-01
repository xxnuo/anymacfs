#!/usr/bin/env python3
"""
AnyMacFS Cross-Platform Realistic Dataset & Stress Test Suite.

Pure Python 3.10+ standard library implementation (zero third-party dependencies).
Compatible with Linux (`uv run python`) and Windows (`python`).

Stages (--only):
  ro_mode_locked
  rw_premount_partition_ro
  rw_live_rapid_toggle_cycles
  concurrent_io_under_live_toggle
  sleep_wake_preserves_per_volume_access
  multi_disk_soak_and_cross_engine_verify
"""

from __future__ import annotations

import argparse
import concurrent.futures
import ctypes
from dataclasses import dataclass, field
from datetime import datetime, timezone
import errno
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import socket
import stat
import subprocess
import sys
import threading
import time
import traceback
from typing import Any, Callable
import unicodedata
import urllib.error
import urllib.request

for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

REPO_ROOT = Path(__file__).resolve().parent.parent
ALL_STAGES = (
    "ro_mode_locked",
    "rw_premount_partition_ro",
    "rw_live_rapid_toggle_cycles",
    "concurrent_io_under_live_toggle",
    "sleep_wake_preserves_per_volume_access",
    "multi_disk_soak_and_cross_engine_verify",
)

NATIVE_MOUNT_TIMEOUT_SECS = 60.0
# Windows WHPX cold-boot + 1 automatic retry budget (240s + 240s + disk attach margin).
VM_MOUNT_TIMEOUT_SECS = 540.0 if os.name == "nt" else 420.0
UNMOUNT_TIMEOUT_SECS = 90.0
MIB = 1024 * 1024
KIB = 1024


def is_windows() -> bool:
    return os.name == "nt"


def is_linux() -> bool:
    return sys.platform.startswith("linux")


def detect_default_binary() -> Path:
    if is_windows():
        return REPO_ROOT / "dist" / "windows-x64" / "anymacfs-cli.exe"
    rel = REPO_ROOT / "target" / "release" / "anymacfs"
    if rel.is_file():
        return rel
    return REPO_ROOT / "target" / "debug" / "anymacfs"


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def normalize_mount_path(mp: str) -> str:
    p = mp.strip()
    if is_windows() and len(p) == 2 and p[0].isalpha() and p[1] == ":":
        return f"{p}\\"
    return p


def terminate_process_tree(proc: subprocess.Popen[Any], timeout: float = 10.0) -> None:
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
    except Exception:
        pass
    try:
        proc.wait(timeout=timeout)
        return
    except subprocess.TimeoutExpired:
        pass
    if is_windows():
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
            capture_output=True,
            timeout=15,
        )
    else:
        try:
            proc.kill()
        except Exception:
            pass
    try:
        proc.wait(timeout=5.0)
    except Exception:
        pass


def copy_image_to_work(src: Path, dst_dir: Path, dst_name: str) -> Path:
    if not src.is_file():
        raise FileNotFoundError(f"Source disk image missing: {src}")
    dst_dir.mkdir(parents=True, exist_ok=True)
    dst = dst_dir / dst_name
    if dst.exists():
        dst.unlink()
    t0 = time.monotonic()
    shutil.copy2(src, dst)
    dt = max(time.monotonic() - t0, 1e-6)
    size_mib = dst.stat().st_size / MIB
    print(f"    copied {src.name} -> {dst.name} ({size_mib:.1f} MiB in {dt:.2f}s)", flush=True)
    return dst


def sha256_file(path: Path, chunk_size: int = MIB) -> tuple[int, str]:
    h = hashlib.sha256()
    total = 0
    with open(path, "rb") as f:
        while True:
            buf = f.read(chunk_size)
            if not buf:
                break
            total += len(buf)
            h.update(buf)
    return total, h.hexdigest()


def sha256_bytes(data: bytes | bytearray) -> str:
    return hashlib.sha256(data).hexdigest()


def is_ro_or_perm_error(exc: OSError) -> bool:
    if is_windows():
        winerr = getattr(exc, "winerror", None)
        if winerr in (5, 19, 6000):  # ACCESS_DENIED, WRITE_PROTECT, EFS
            return True
    if exc.errno in (errno.EROFS, errno.EACCES, errno.EPERM):
        return True
    return isinstance(exc, PermissionError)


def is_xattr_unsupported(exc: OSError) -> bool:
    unsupported = [getattr(errno, "ENOTSUP", None), getattr(errno, "EOPNOTSUPP", None)]
    return exc.errno in tuple(x for x in unsupported if x is not None)


def assert_ro_rejection(action_desc: str, fn: Callable[[], Any]) -> None:
    try:
        fn()
    except OSError as exc:
        if is_ro_or_perm_error(exc):
            return
        raise AssertionError(
            f"Expected read-only/permission error during [{action_desc}], "
            f"got {type(exc).__name__}(errno={exc.errno}, winerror={getattr(exc, 'winerror', None)}): {exc}"
        ) from exc
    raise AssertionError(f"Expected read-only rejection during [{action_desc}], but operation succeeded")


# ============================================================================
# Platform-specific Helpers (Windows attrs & true-case lookup)
# ============================================================================

if is_windows():
    from ctypes import wintypes

    FILE_ATTRIBUTE_HIDDEN = 0x00000002
    FILE_ATTRIBUTE_ARCHIVE = 0x00000020
    INVALID_FILE_ATTRIBUTES = 0xFFFFFFFF
    INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value

    class _WIN32_FIND_DATAW(ctypes.Structure):
        _fields_ = [
            ("dwFileAttributes", wintypes.DWORD),
            ("ftCreationTime", wintypes.DWORD * 2),
            ("ftLastAccessTime", wintypes.DWORD * 2),
            ("ftLastWriteTime", wintypes.DWORD * 2),
            ("nFileSizeHigh", wintypes.DWORD),
            ("nFileSizeLow", wintypes.DWORD),
            ("dwReserved0", wintypes.DWORD),
            ("dwReserved1", wintypes.DWORD),
            ("cFileName", wintypes.WCHAR * 260),
            ("cAlternateFileName", wintypes.WCHAR * 14),
        ]

    _k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _k32.GetFileAttributesW.argtypes = [wintypes.LPCWSTR]
    _k32.GetFileAttributesW.restype = wintypes.DWORD
    _k32.SetFileAttributesW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
    _k32.SetFileAttributesW.restype = wintypes.BOOL
    _k32.FindFirstFileW.argtypes = [wintypes.LPCWSTR, ctypes.POINTER(_WIN32_FIND_DATAW)]
    _k32.FindFirstFileW.restype = wintypes.HANDLE
    _k32.FindClose.argtypes = [wintypes.HANDLE]
    _k32.FindClose.restype = wintypes.BOOL


def win32_get_file_attrs(path: Path) -> int:
    attrs = int(_k32.GetFileAttributesW(str(path)))
    if attrs == INVALID_FILE_ATTRIBUTES:
        err = ctypes.get_last_error()
        raise OSError(err, f"GetFileAttributesW failed for {path}: winerr={err}")
    return attrs


def win32_set_file_attrs(path: Path, attrs: int) -> None:
    if not _k32.SetFileAttributesW(str(path), attrs):
        err = ctypes.get_last_error()
        raise OSError(err, f"SetFileAttributesW failed for {path}: winerr={err}")


def true_disk_entry_name(path: Path) -> str:
    if is_windows():
        data = _WIN32_FIND_DATAW()
        h = _k32.FindFirstFileW(str(path), ctypes.byref(data))
        if h == INVALID_HANDLE_VALUE or not h:
            err = ctypes.get_last_error()
            raise FileNotFoundError(err, f"FindFirstFileW failed for {path}: winerr={err}")
        try:
            return str(data.cFileName)
        finally:
            _k32.FindClose(h)
    parent = path.parent
    target = path.name
    names = os.listdir(parent)
    if target in names:
        return target
    target_lower = target.lower()
    for n in names:
        if n.lower() == target_lower:
            return n
    raise FileNotFoundError(f"Entry {target!r} not found in {parent}")


# ============================================================================
# HTTP API Client & Server Management
# ============================================================================


def resolve_volume_dir(mount_entry: dict[str, Any], vol: dict[str, Any]) -> Path:
    mp_raw = str(mount_entry.get("mount_point") or "")
    root = Path(normalize_mount_path(mp_raw)) if mp_raw else None
    sub = str(vol.get("mount_subpath") or "/").strip().strip("/\\")
    joined = (
        root.joinpath(*[seg for seg in sub.replace("\\", "/").split("/") if seg])
        if (root is not None and sub)
        else root
    )
    vol_mp_raw = str(vol.get("mount_point") or "").strip()
    if vol_mp_raw:
        vol_mp = Path(normalize_mount_path(vol_mp_raw))
        if joined is not None and sub and vol_mp == root and joined.exists():
            return joined
        if vol_mp.exists():
            return vol_mp
        if joined is None:
            return vol_mp
    if joined is not None:
        return joined
    raise AssertionError(f"Cannot resolve volume dir for entry={mount_entry}, vol={vol}")


def stable_volume_key(vol: dict[str, Any]) -> str:
    uuid = str(vol.get("uuid") or "").strip()
    if uuid:
        return uuid
    name = str(vol.get("name") or "").strip()
    if name:
        return name
    return str(vol.get("dev") or "").strip()


def find_volume(
    mount_entry: dict[str, Any],
    *,
    uuid: str | None = None,
    name: str | None = None,
    vol_id: int | None = None,
    dev: str | None = None,
) -> dict[str, Any]:
    vols = mount_entry.get("volumes") or []
    for v in vols:
        if uuid and str(v.get("uuid") or "") == uuid:
            return v
    for v in vols:
        if name and str(v.get("name") or "") == name:
            return v
    for v in vols:
        if vol_id is not None and v.get("vol_id") == vol_id:
            return v
    for v in vols:
        if dev and str(v.get("dev") or "") == dev:
            return v
    raise AssertionError(
        f"Volume not found (uuid={uuid}, name={name}, vol_id={vol_id}, dev={dev}) in {vols}"
    )


class ApiClient:
    def __init__(self, base_url: str) -> None:
        self.base_url = base_url.rstrip("/")

    def request(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        timeout: float = 60.0,
    ) -> tuple[int, dict[str, Any]]:
        url = f"{self.base_url}{path}"
        data: bytes | None = None
        headers: dict[str, str] = {"Accept": "application/json"}
        if payload is not None:
            data = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method.upper())
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
                body = json.loads(raw) if raw.strip() else {}
                return int(resp.status), body
        except urllib.error.HTTPError as exc:
            raw = exc.read().decode("utf-8", errors="replace")
            try:
                body = json.loads(raw) if raw.strip() else {}
            except json.JSONDecodeError:
                body = {"raw": raw}
            return int(exc.code), body

    def get(self, path: str, *, timeout: float = 30.0) -> tuple[int, dict[str, Any]]:
        return self.request("GET", path, None, timeout=timeout)

    def post(
        self,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        timeout: float = 60.0,
    ) -> tuple[int, dict[str, Any]]:
        return self.request("POST", path, payload, timeout=timeout)

    def health(self) -> tuple[int, dict[str, Any]]:
        return self.get("/api/v1/health", timeout=5.0)

    def status(self) -> dict[str, Any]:
        code, body = self.get("/api/v1/status", timeout=15.0)
        if code != 200:
            raise AssertionError(f"GET /api/v1/status failed ({code}): {body}")
        return body

    def find_mount(self, mount_id: str) -> dict[str, Any] | None:
        st = self.status()
        for m in st.get("mounts") or []:
            if m.get("mount_id") == mount_id:
                return m
        return None

    def wait_mount_phase(
        self,
        mount_id: str,
        target_phases: set[str],
        *,
        timeout: float,
    ) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        last_entry: dict[str, Any] | None = None
        while time.monotonic() < deadline:
            st = self.status()
            entry = None
            for m in st.get("mounts") or []:
                if m.get("mount_id") == mount_id:
                    entry = m
                    break
            if entry is not None:
                last_entry = entry
                phase = str(entry.get("phase", ""))
                if phase in target_phases:
                    return entry
                if phase == "error" and "error" not in target_phases:
                    raise AssertionError(
                        f"Mount {mount_id} entered error state: {entry.get('error')} (entry={entry})"
                    )
            time.sleep(0.4)
        raise TimeoutError(
            f"Timed out after {timeout:.0f}s waiting for mount {mount_id} -> "
            f"{sorted(target_phases)}; last={last_entry}"
        )

    def mount_and_wait(
        self,
        params: dict[str, Any],
        *,
        expect_phases: set[str] | None = None,
        timeout: float = VM_MOUNT_TIMEOUT_SECS,
    ) -> tuple[str, dict[str, Any]]:
        code, body = self.post("/api/v1/mount", params, timeout=30.0)
        if code not in (200, 202):
            raise AssertionError(f"POST /api/v1/mount expected 200/202, got {code}: {body}")
        mount_id = str(body.get("mount_id") or "")
        if not mount_id:
            raise AssertionError(f"POST /api/v1/mount missing mount_id: {body}")
        entry = self.wait_mount_phase(mount_id, expect_phases or {"mounted"}, timeout=timeout)
        return mount_id, entry

    def unlock_and_wait(
        self,
        mount_id: str,
        locked_entry: dict[str, Any],
        passphrase: str,
        *,
        timeout: float = VM_MOUNT_TIMEOUT_SECS,
    ) -> dict[str, Any]:
        devs = locked_entry.get("locked_devices") or []
        if not devs:
            raise AssertionError(f"Expected locked_devices in locked mount: {locked_entry}")
        for dev in devs:
            code, body = self.post(
                "/api/v1/unlock",
                {"mount_id": mount_id, "device": str(dev), "passphrase": passphrase},
                timeout=60.0,
            )
            if code != 200 or not body.get("unlocked"):
                raise AssertionError(f"POST /api/v1/unlock failed ({code}): {body}")
        return self.wait_mount_phase(mount_id, {"mounted"}, timeout=timeout)

    def set_volume_access(
        self,
        mount_id: str,
        vol: dict[str, Any],
        read_only: bool,
        *,
        timeout: float = 30.0,
    ) -> tuple[int, dict[str, Any]]:
        payload = {
            "mount_id": mount_id,
            "vol_id": vol.get("vol_id"),
            "device": vol.get("dev"),
            "read_only": bool(read_only),
        }
        return self.post("/api/v1/volumes/access", payload, timeout=timeout)

    def set_volume_access_checked(
        self,
        mount_id: str,
        vol: dict[str, Any],
        read_only: bool,
    ) -> dict[str, Any]:
        t0 = time.monotonic()
        code, body = self.set_volume_access(mount_id, vol, read_only)
        if code != 200 or not body.get("ok"):
            raise AssertionError(
                f"POST /api/v1/volumes/access(mount={mount_id}, vol={vol.get('dev')}, "
                f"ro={read_only}) failed ({code}): {body}"
            )
        if body.get("read_only") is not bool(read_only):
            raise AssertionError(
                f"volumes/access response read_only mismatch: expected {read_only}, got {body}"
            )
        entry = self.find_mount(mount_id)
        if entry is None:
            raise AssertionError(f"Mount {mount_id} disappeared after volumes/access")
        updated = find_volume(
            entry,
            uuid=str(vol.get("uuid") or "") or None,
            name=str(vol.get("name") or "") or None,
            vol_id=vol.get("vol_id"),
            dev=str(vol.get("dev") or "") or None,
        )
        if updated.get("read_only") is not bool(read_only):
            raise AssertionError(
                f"/api/v1/status volume read_only did not update to {read_only}: {updated}"
            )
        updated["_toggle_ms"] = (time.monotonic() - t0) * 1000.0
        return updated

    def unmount_one(
        self,
        mount_id: str,
        *,
        stop_vm: bool = False,
        force: bool = False,
        timeout: float = UNMOUNT_TIMEOUT_SECS,
    ) -> dict[str, Any]:
        code, body = self.post(
            "/api/v1/unmount",
            {"mount_id": mount_id, "stop_vm": stop_vm, "force": force},
            timeout=timeout,
        )
        if code != 200 or not body.get("ok"):
            raise AssertionError(f"POST /api/v1/unmount({mount_id}, force={force}) failed ({code}): {body}")
        return body

    def unmount_all(
        self,
        *,
        stop_vm: bool = True,
        force: bool = True,
        timeout: float = UNMOUNT_TIMEOUT_SECS,
    ) -> tuple[int, dict[str, Any]]:
        return self.post(
            "/api/v1/unmount",
            {"all": True, "stop_vm": stop_vm, "force": force},
            timeout=timeout,
        )


class WebServerHandle:
    def __init__(self, binary: Path, work_dir: Path, name: str) -> None:
        self.binary = binary
        self.work_dir = work_dir
        self.name = name
        self.port = find_free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.api = ApiClient(self.base_url)
        self.mount_base = work_dir / f"mounts-{name}"
        self.run_dir = work_dir / f"run-{name}"
        self.log_path = work_dir / f"backend-{name}.log"
        self.proc: subprocess.Popen[Any] | None = None
        self._log_file: Any = None

    def start(self, startup_timeout: float = 25.0) -> None:
        self.mount_base.mkdir(parents=True, exist_ok=True)
        self.run_dir.mkdir(parents=True, exist_ok=True)
        self._log_file = open(self.log_path, "w", encoding="utf-8", errors="replace")

        env = os.environ.copy()
        env["MOUNT_POINT"] = str(self.mount_base)
        env["RUN_DIR"] = str(self.run_dir)
        env["ANYMACFS_CONFIG_PATH"] = str(self.run_dir / "config.json")
        env["WEB_NO_OPEN"] = "true"
        env["WEB_NO_AUTH"] = "true"

        cmd = [
            str(self.binary),
            "web",
            "--no-open",
            "--no-auth",
            "--bind",
            "127.0.0.1",
            "--port",
            str(self.port),
        ]
        creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) if is_windows() else 0
        self.proc = subprocess.Popen(
            cmd,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            env=env,
            creationflags=creationflags,
        )
        deadline = time.monotonic() + startup_timeout
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"Web server '{self.name}' exited early (rc={self.proc.returncode}):\n"
                    f"{self.read_log_tail(60)}"
                )
            try:
                code, body = self.api.health()
                if code == 200 and body.get("ok"):
                    return
            except Exception:
                pass
            time.sleep(0.25)
        raise TimeoutError(
            f"Timed out starting web server '{self.name}' at {self.base_url}:\n"
            f"{self.read_log_tail(60)}"
        )

    def read_log_tail(self, max_lines: int = 50) -> str:
        try:
            if self._log_file is not None:
                self._log_file.flush()
        except Exception:
            pass
        if not self.log_path.is_file():
            return ""
        try:
            return "\n".join(
                self.log_path.read_text(encoding="utf-8", errors="replace").splitlines()[-max_lines:]
            )
        except Exception:
            return ""

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                self.api.unmount_all(stop_vm=True, force=True, timeout=60.0)
            except Exception:
                pass
            terminate_process_tree(self.proc, timeout=10.0)
        self.proc = None
        if self._log_file is not None:
            try:
                self._log_file.close()
            except Exception:
                pass
            self._log_file = None


# ============================================================================
# (A) RealisticDatasetBuilder: Deterministic Generator + Byte-Level Verifier
# ============================================================================


@dataclass
class ManifestEntry:
    kind: str  # "dir" | "file" | "symlink" | "hardlink"
    rel_path: str  # POSIX relative path inside dataset_root
    size: int = 0
    sha256: str = ""
    target: str | None = None  # symlink target
    hardlink_group: str | None = None
    mtime: float | None = None
    xattrs: dict[str, bytes] = field(default_factory=dict)
    check_true_case: str | None = None
    win_hidden: bool = False


class RealisticDatasetBuilder:
    """Builds and byte-verifies a deterministic multi-category dataset inside a mount volume."""

    BOUNDARY_SIZES = (0, 1, 63, 512, 4096, 60 * KIB, 64 * KIB, 128 * KIB)
    MEDIA_SPECS = (
        ("stream_1mib.bin", 1 * MIB),
        ("stream_1mib_37.bin", 1 * MIB + 37),
        ("stream_2mib.bin", 2 * MIB),
        ("stream_2mib_511.bin", 2 * MIB + 511),
        ("stream_16mib.bin", 16 * MIB),
        ("stream_32mib.bin", 32 * MIB),
    )

    def __init__(
        self,
        mount_dir: Path,
        *,
        seed: int = 20261230,
        subdir_name: str = "__anymacfs_dataset__",
    ) -> None:
        self.mount_dir = mount_dir
        self.subdir_name = subdir_name
        self.root = mount_dir / subdir_name
        self.seed = seed
        self.rng = random.Random(seed)
        self.manifest: dict[str, ManifestEntry] = {}
        self.bytes_written = 0
        self.round_files: dict[int, list[str]] = {}
        self._mut_stream_buf: bytearray | None = None
        self._xattr_supported = is_linux() and hasattr(os, "setxattr")
        self._xattr_target_rel = "unicode/简体中文_项目报告_2026.txt"
        self._mtime_files: list[tuple[str, float]] = []

    def _abs(self, rel_path: str) -> Path:
        parts = [p for p in rel_path.split("/") if p]
        return self.root.joinpath(*parts)

    def _ensure_dir(self, rel_path: str) -> Path:
        p = self._abs(rel_path)
        p.mkdir(parents=True, exist_ok=True)
        cur_parts: list[str] = []
        for part in rel_path.split("/"):
            if not part:
                continue
            cur_parts.append(part)
            key = "/".join(cur_parts)
            if key not in self.manifest:
                self.manifest[key] = ManifestEntry(kind="dir", rel_path=key)
        return p

    def _write_bytes_entry(
        self,
        rel_path: str,
        data: bytes | bytearray,
        *,
        mtime: float | None = None,
        check_true_case: str | None = None,
        win_hidden: bool = False,
        fsync: bool = False,
    ) -> Path:
        parent_rel = "/".join(rel_path.split("/")[:-1])
        if parent_rel:
            self._ensure_dir(parent_rel)
        else:
            self.root.mkdir(parents=True, exist_ok=True)
        p = self._abs(rel_path)
        with open(p, "wb") as f:
            f.write(data)
            if fsync:
                f.flush()
                os.fsync(f.fileno())
        if mtime is not None:
            os.utime(p, (mtime, mtime))
        if win_hidden and is_windows():
            attrs = win32_get_file_attrs(p)
            win32_set_file_attrs(p, attrs | FILE_ATTRIBUTE_HIDDEN)
        self.bytes_written += len(data)
        self.manifest[rel_path] = ManifestEntry(
            kind="file",
            rel_path=rel_path,
            size=len(data),
            sha256=sha256_bytes(data),
            mtime=mtime,
            check_true_case=check_true_case,
            win_hidden=win_hidden,
        )
        return p

    def _write_random_stream(self, rel_path: str, size: int, rng: random.Random) -> str:
        parent_rel = "/".join(rel_path.split("/")[:-1])
        self._ensure_dir(parent_rel)
        p = self._abs(rel_path)
        h = hashlib.sha256()
        remaining = size
        with open(p, "wb") as f:
            while remaining > 0:
                chunk_len = min(remaining, MIB)
                chunk = rng.randbytes(chunk_len)
                f.write(chunk)
                h.update(chunk)
                remaining -= chunk_len
        digest = h.hexdigest()
        self.bytes_written += size
        self.manifest[rel_path] = ManifestEntry(
            kind="file",
            rel_path=rel_path,
            size=size,
            sha256=digest,
        )
        return digest

    def _patch_append_truncate(
        self,
        rel_path: str,
        initial_data: bytearray,
        rng: random.Random,
        *,
        overwrite_count: int = 5,
        append_size: int = 7777,
        trunc_extend_by: int = 0,
        trunc_shrink_by: int = 0,
    ) -> None:
        p = self._abs(rel_path)
        buf = bytearray(initial_data)

        with open(p, "r+b") as f:
            for i in range(overwrite_count):
                patch_len = rng.choice((37, 255, 512, 4096))
                if i == 0 and len(buf) > 2 * MIB + 256:
                    # Force an unaligned patch straddling the 2 MiB coalescing boundary
                    off = 2 * MIB - 129
                    patch_len = 512
                else:
                    off = rng.randint(0, max(0, len(buf) - patch_len))
                patch = rng.randbytes(patch_len)
                f.seek(off)
                f.write(patch)
                buf[off : off + patch_len] = patch
            f.flush()

        if append_size > 0:
            tail = rng.randbytes(append_size)
            with open(p, "ab") as f:
                f.write(tail)
                f.flush()
            buf.extend(tail)

        if trunc_extend_by > 0:
            new_len = len(buf) + trunc_extend_by
            with open(p, "r+b") as f:
                f.truncate(new_len)
                f.flush()
            buf.extend(b"\x00" * trunc_extend_by)

        if trunc_shrink_by > 0 and len(buf) > trunc_shrink_by:
            new_len = len(buf) - trunc_shrink_by
            with open(p, "r+b") as f:
                f.truncate(new_len)
                f.flush()
            del buf[new_len:]

        self.bytes_written += append_size + overwrite_count * 512
        self.manifest[rel_path] = ManifestEntry(
            kind="file",
            rel_path=rel_path,
            size=len(buf),
            sha256=sha256_bytes(buf),
        )

    def populate(self) -> dict[str, Any]:
        t0 = time.monotonic()
        self.bytes_written = 0
        self.manifest.clear()
        self.round_files.clear()
        self._mtime_files.clear()
        self.root.mkdir(parents=True, exist_ok=True)
        rng = random.Random(self.seed)

        # 1a. 12-level deeply nested directory tree
        deep_rel = "/".join(["deep"] + [f"l{i:02d}" for i in range(1, 13)])
        self._ensure_dir(deep_rel)
        for lvl in (4, 8, 12):
            lvl_rel = "/".join(["deep"] + [f"l{i:02d}" for i in range(1, lvl + 1)])
            self._write_bytes_entry(
                f"{lvl_rel}/anchor_l{lvl:02d}.txt",
                f"depth={lvl}\n".encode("utf-8") + rng.randbytes(128),
            )

        # 1b. Simulated macOS .app bundle
        app_base = "apps/DemoTool.app/Contents"
        app_files = {
            f"{app_base}/Info.plist": (
                b'<?xml version="1.0" encoding="UTF-8"?>\n'
                b'<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
                b'"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
                b'<plist version="1.0"><dict><key>CFBundleIdentifier</key>'
                b'<string>io.anymacfs.demotool</string></dict></plist>\n'
            ),
            f"{app_base}/PkgInfo": b"APPL????",
            f"{app_base}/MacOS/runner": b"#!/bin/sh\necho demotool\n" + rng.randbytes(2048),
            f"{app_base}/Resources/en.lproj/Localizable.strings": b'"ok" = "OK";\n',
            f"{app_base}/Resources/zh-Hans.lproj/Localizable.strings": (
                '"ok" = "确定";\n'.encode("utf-8")
            ),
            f"{app_base}/Resources/icon.bin": rng.randbytes(64 * KIB),
            f"{app_base}/Frameworks/Helper.framework/Versions/A/Helper": rng.randbytes(16 * KIB),
        }
        for rel, payload in app_files.items():
            self._write_bytes_entry(rel, payload)

        # 1c. Frontend / Rust project tree with 220 scattered small files covering boundary sizes
        proj_dirs = (
            "project/src",
            "project/crates/core/src",
            "project/crates/io/src",
            "project/web/src/components",
            "project/assets",
        )
        for d in proj_dirs:
            self._ensure_dir(d)
        exts = (".rs", ".ts", ".tsx", ".css", ".json", ".toml", ".bin")
        for idx in range(220):
            folder = proj_dirs[idx % len(proj_dirs)]
            ext = exts[idx % len(exts)]
            if idx < len(self.BOUNDARY_SIZES) * 3:
                size = self.BOUNDARY_SIZES[idx % len(self.BOUNDARY_SIZES)]
            else:
                size = rng.choice((*self.BOUNDARY_SIZES, 17, 127, 1025, 4095, 8192))
            data = rng.randbytes(size) if size > 0 else b""
            self._write_bytes_entry(f"{folder}/mod_{idx:03d}{ext}", data)

        # 2. Multilingual & edge filename matrix
        unicode_files = {
            self._xattr_target_rel: "简体中文内容校验 2026\n".encode("utf-8"),
            "unicode/ひらがな_カタカナ_テスト.txt": "日本語テスト\n".encode("utf-8"),
            "unicode/한글_테스트_파일.txt": "한국어 테스트\n".encode("utf-8"),
            "unicode/rocket_🚀_folder/note_📁_🔥.txt": "emoji path ok\n".encode("utf-8"),
            "edges/my file (v1.2-final) 'quote' a..b.c.txt": b"punctuation edge ok\n",
        }
        for rel, payload in unicode_files.items():
            self._write_bytes_entry(rel, payload)

        # Long UTF-8 filename (180+ UTF-8 bytes, safe under 255 UTF-8 bytes & 255 UTF-16 units)
        long_name = "长文件名_" * 14 + "end_0123456789abcdef.txt"
        long_utf8_len = len(long_name.encode("utf-8"))
        assert 180 <= long_utf8_len <= 245, f"Unexpected long name UTF-8 length: {long_utf8_len}"
        self._write_bytes_entry(
            f"edges/{long_name}",
            f"long-utf8-bytes={long_utf8_len}\n".encode("utf-8") + rng.randbytes(256),
        )

        # Case-preservation + case-only rename check
        case_upper_rel = "edges/CaseMixItem.txt"
        case_lower_rel = "edges/casemixitem.txt"
        case_payload = b"case-only-rename-payload-v1"
        self._write_bytes_entry(case_upper_rel, case_payload)
        got_upper = true_disk_entry_name(self._abs(case_upper_rel))
        if got_upper != "CaseMixItem.txt":
            raise AssertionError(f"Expected initial casing 'CaseMixItem.txt', got {got_upper!r}")
        os.replace(self._abs(case_upper_rel), self._abs(case_lower_rel))
        del self.manifest[case_upper_rel]
        got_lower = true_disk_entry_name(self._abs(case_lower_rel))
        if got_lower != "casemixitem.txt":
            raise AssertionError(f"Expected renamed casing 'casemixitem.txt', got {got_lower!r}")
        self.manifest[case_lower_rel] = ManifestEntry(
            kind="file",
            rel_path=case_lower_rel,
            size=len(case_payload),
            sha256=sha256_bytes(case_payload),
            check_true_case="casemixitem.txt",
        )

        # Platform-specific edge checks
        if is_windows():
            for rname in (
                "console.txt",
                "COM10.txt",
                "LPT10.txt",
                "AUX1.txt",
                "NUL_var.txt",
                "PRN_var.txt",
                "sp_@#()[]!+-=.~,;_file.txt",
            ):
                self._write_bytes_entry(f"edges/{rname}", f"win-edge:{rname}".encode("utf-8"))
            self._write_bytes_entry(
                "edges/win_attr_hidden.txt",
                b"windows-hidden-attribute-probe",
                win_hidden=True,
            )
        elif self._xattr_supported:
            xp = self._abs(self._xattr_target_rel)
            try:
                os.setxattr(xp, "user.anymacfs.tag", b"stress-tag-v1")
                os.setxattr(xp, "user.macos.meta", b'{"role":"dataset","v":1}')
                os.setxattr(xp, "user.anymacfs.tag", b"stress-tag-v2")
                os.setxattr(xp, "user.anymacfs.temp", b"to-be-removed")
                assert os.getxattr(xp, "user.anymacfs.tag") == b"stress-tag-v2"
                assert os.getxattr(xp, "user.macos.meta") == b'{"role":"dataset","v":1}'
                names = set(os.listxattr(xp))
                assert {"user.anymacfs.tag", "user.macos.meta", "user.anymacfs.temp"}.issubset(names), names
                os.removexattr(xp, "user.anymacfs.temp")
                names_after = set(os.listxattr(xp))
                assert "user.anymacfs.temp" not in names_after, names_after
                self.manifest[self._xattr_target_rel].xattrs = {
                    "user.anymacfs.tag": b"stress-tag-v2",
                    "user.macos.meta": b'{"role":"dataset","v":1}',
                }
            except OSError as exc:
                if is_xattr_unsupported(exc):
                    self._xattr_supported = False
                else:
                    raise

        # 3. Large incompressible media streams + unaligned block boundaries
        for fname, size in self.MEDIA_SPECS:
            rel = f"media/{fname}"
            if fname in ("stream_1mib_37.bin", "stream_2mib_511.bin"):
                init_buf = bytearray(rng.randbytes(size))
                self._write_bytes_entry(rel, init_buf)
                if fname == "stream_1mib_37.bin":
                    self._patch_append_truncate(
                        rel,
                        init_buf,
                        rng,
                        overwrite_count=4,
                        append_size=7777,
                        trunc_extend_by=4096,
                        trunc_shrink_by=1234,
                    )
                else:
                    self._patch_append_truncate(
                        rel,
                        init_buf,
                        rng,
                        overwrite_count=5,
                        append_size=65537,
                        trunc_extend_by=0,
                        trunc_shrink_by=0,
                    )
            else:
                self._write_random_stream(rel, size, rng)

        # 4a. Explicit second-level timestamps (mtime)
        mtime_specs = (
            ("timestamps/ts_2021.txt", datetime(2021, 6, 15, 8, 30, 0, tzinfo=timezone.utc).timestamp()),
            ("timestamps/ts_2019.txt", datetime(2019, 11, 2, 23, 45, 10, tzinfo=timezone.utc).timestamp()),
            ("timestamps/ts_2024.txt", datetime(2024, 2, 29, 14, 20, 5, tzinfo=timezone.utc).timestamp()),
        )
        for rel, ts in mtime_specs:
            self._write_bytes_entry(
                rel,
                f"mtime-target={int(ts)}\n".encode("utf-8") + rng.randbytes(512),
                mtime=ts,
            )
            self._mtime_files.append((rel, ts))

        # 4b. Links matrix (Linux: symlinks + 3-way hardlink cluster mutation)
        if not is_windows():
            self._ensure_dir("links")
            target_rel = "links/target_file.txt"
            self._write_bytes_entry(target_rel, b"symlink-target-body-ok\n")

            sym_specs = (
                ("links/sym_sibling.txt", "target_file.txt"),
                ("links/sym_deep_dir", "../deep/l01/l02/l03/l04"),
                ("links/sym_dangling", "nonexistent_dangling_target_xyz"),
            )
            for sym_rel, sym_target in sym_specs:
                sp = self._abs(sym_rel)
                if sp.is_symlink() or sp.exists():
                    sp.unlink()
                os.symlink(sym_target, sp)
                self.manifest[sym_rel] = ManifestEntry(
                    kind="symlink",
                    rel_path=sym_rel,
                    target=sym_target,
                )

            # 3-hardlink cluster: write through #2, rename #2, delete #1, verify #2_renamed & #3
            hl1_rel = "links/hl_1.dat"
            hl2_rel = "links/hl_2.dat"
            hl2_new_rel = "links/hl_2_renamed.dat"
            hl3_rel = "links/hl_3.dat"
            hl_init = bytearray(b"HL-INIT-0123456789-" + rng.randbytes(4096))
            hl1_p = self._write_bytes_entry(hl1_rel, hl_init)
            os.link(hl1_p, self._abs(hl2_rel))
            os.link(hl1_p, self._abs(hl3_rel))
            assert os.stat(hl1_p).st_nlink == 3, f"Expected nlink=3, got {os.stat(hl1_p).st_nlink}"

            # Modify through hl_2 (in-place overwrite preserves inode)
            hl_patch = b"HL-MODIFIED-THROUGH-LINK2!"
            with open(self._abs(hl2_rel), "r+b") as f:
                f.seek(0)
                f.write(hl_patch)
                f.flush()
            hl_init[: len(hl_patch)] = hl_patch

            # Rename hl_2 -> hl_2_renamed.dat, delete hl_1
            os.replace(self._abs(hl2_rel), self._abs(hl2_new_rel))
            self._abs(hl1_rel).unlink()
            del self.manifest[hl1_rel]

            hl_sha = sha256_bytes(hl_init)
            for kept_rel in (hl2_new_rel, hl3_rel):
                st = os.stat(self._abs(kept_rel))
                assert st.st_nlink == 2, f"Expected nlink=2 on {kept_rel}, got {st.st_nlink}"
                self.manifest[kept_rel] = ManifestEntry(
                    kind="hardlink",
                    rel_path=kept_rel,
                    size=len(hl_init),
                    sha256=hl_sha,
                    hardlink_group="hl_cluster_1",
                )

        elapsed = max(time.monotonic() - t0, 1e-6)
        file_count = sum(1 for e in self.manifest.values() if e.kind in ("file", "hardlink"))
        dir_count = sum(1 for e in self.manifest.values() if e.kind == "dir")
        return {
            "files": file_count,
            "dirs": dir_count,
            "entries": len(self.manifest),
            "bytes": self.bytes_written,
            "elapsed_s": elapsed,
            "mib_s": (self.bytes_written / MIB) / elapsed,
        }

    def mutate_round(self, round_id: int) -> dict[str, Any]:
        t0 = time.monotonic()
        rng = random.Random(f"{self.seed}:round:{round_id}")
        bytes_mutated = 0

        # 1. Overwrite 12 existing project files with fresh deterministic bytes
        proj_files = sorted(
            k for k, v in self.manifest.items() if v.kind == "file" and k.startswith("project/")
        )
        rng.shuffle(proj_files)
        for rel in proj_files[:12]:
            size = rng.choice((0, 1, 63, 512, 4096, 61440))
            payload = rng.randbytes(size) if size > 0 else b""
            self._write_bytes_entry(rel, payload)
            bytes_mutated += size

        # 2. Create 8 new files for this round
        r_dir = f"rounds/r{round_id:03d}"
        self._ensure_dir(r_dir)
        created: list[str] = []
        for i in range(8):
            rel = f"{r_dir}/f_{i:02d}.bin"
            size = self.BOUNDARY_SIZES[i % len(self.BOUNDARY_SIZES)]
            payload = rng.randbytes(size) if size > 0 else b""
            self._write_bytes_entry(rel, payload)
            created.append(rel)
            bytes_mutated += size

        # 3. Rename 3 files created in this round
        for i in range(min(3, len(created))):
            old_rel = created[i]
            new_rel = f"{r_dir}/ren_{i:02d}.bin"
            os.replace(self._abs(old_rel), self._abs(new_rel))
            entry = self.manifest.pop(old_rel)
            entry.rel_path = new_rel
            self.manifest[new_rel] = entry
            created[i] = new_rel
        self.round_files[round_id] = created

        # 4. Delete files from rounds older than 3 rounds to keep disk usage bounded
        old_round = round_id - 3
        if old_round in self.round_files:
            for rel in self.round_files.pop(old_round):
                if rel in self.manifest:
                    self._abs(rel).unlink()
                    del self.manifest[rel]
            old_dir_rel = f"rounds/r{old_round:03d}"
            old_dir = self._abs(old_dir_rel)
            if old_dir.is_dir():
                try:
                    old_dir.rmdir()
                    self.manifest.pop(old_dir_rel, None)
                except OSError:
                    pass
        elif len(created) >= 2:
            # Remove 2 files from this round to exercise unlink immediately
            for rel in created[-2:]:
                self._abs(rel).unlink()
                del self.manifest[rel]
                created.remove(rel)

        # 5. Rolling patch + append + truncate on media/mut_stream.bin (capped <= 4 MiB)
        mut_rel = "media/mut_stream.bin"
        if self._mut_stream_buf is None:
            self._mut_stream_buf = bytearray(rng.randbytes(1 * MIB + 13))
            self._write_bytes_entry(mut_rel, self._mut_stream_buf)
            bytes_mutated += len(self._mut_stream_buf)
        else:
            p = self._abs(mut_rel)
            buf = self._mut_stream_buf
            off = rng.randint(0, max(0, len(buf) - 4096))
            patch = rng.randbytes(4096)
            with open(p, "r+b") as f:
                f.seek(off)
                f.write(patch)
                if len(buf) < 3 * MIB:
                    tail = rng.randbytes(65536)
                    f.seek(0, os.SEEK_END)
                    f.write(tail)
                    buf.extend(tail)
                    bytes_mutated += len(tail)
                else:
                    new_len = 1 * MIB + 511
                    f.truncate(new_len)
                    del buf[new_len:]
                f.flush()
            buf[off : off + 4096] = patch
            bytes_mutated += 4096
            self.manifest[mut_rel] = ManifestEntry(
                kind="file",
                rel_path=mut_rel,
                size=len(buf),
                sha256=sha256_bytes(buf),
            )

        # 6. Update explicit mtime on one timestamp file
        if self._mtime_files:
            rel, _ = self._mtime_files[0]
            new_ts = datetime(2022, 1, 1 + (round_id % 28), 10, 15, round_id % 60, tzinfo=timezone.utc).timestamp()
            p = self._abs(rel)
            os.utime(p, (new_ts, new_ts))
            self.manifest[rel].mtime = new_ts
            self._mtime_files[0] = (rel, new_ts)

        # 7. Linux xattr live update
        if self._xattr_supported and self._xattr_target_rel in self.manifest:
            tag = f"stress-tag-r{round_id}".encode("ascii")
            os.setxattr(self._abs(self._xattr_target_rel), "user.anymacfs.tag", tag)
            self.manifest[self._xattr_target_rel].xattrs["user.anymacfs.tag"] = tag

        elapsed = max(time.monotonic() - t0, 1e-6)
        return {"round": round_id, "bytes": bytes_mutated, "elapsed_s": elapsed}

    def _resolve_existing_path(self, rel_path: str, allow_nfd_fallback: bool) -> Path:
        p = self._abs(rel_path)
        if p.exists() or p.is_symlink():
            return p
        if not allow_nfd_fallback:
            return p
        cur = self.root
        for seg in rel_path.split("/"):
            if not seg:
                continue
            cand = cur / seg
            if cand.exists() or cand.is_symlink():
                cur = cand
                continue
            if not cur.is_dir():
                return p
            want_nfc = unicodedata.normalize("NFC", seg)
            matched: Path | None = None
            for child in os.listdir(cur):
                if unicodedata.normalize("NFC", child) == want_nfc:
                    matched = cur / child
                    break
            if matched is None:
                return p
            cur = matched
        return cur

    def verify_all(
        self,
        *,
        mount_dir: Path | None = None,
        allow_nfd_fallback: bool = False,
        check_xattrs: bool = True,
        check_win_attrs: bool = True,
        engine_label: str = "",
    ) -> dict[str, Any]:
        orig_mount_dir = self.mount_dir
        orig_root = self.root
        if mount_dir is not None:
            self.mount_dir = mount_dir
            self.root = mount_dir / self.subdir_name

        t0 = time.monotonic()
        verified_files = 0
        verified_dirs = 0
        verified_links = 0
        verified_xattrs = 0
        total_bytes = 0
        hl_groups: dict[str, list[tuple[str, os.stat_result]]] = {}
        xattr_skipped = 0

        try:
            if not self.root.is_dir():
                raise AssertionError(f"Dataset root missing ({engine_label}): {self.root}")

            # Verify directory tree walk completes cleanly without I/O errors
            walked = 0
            for _dirpath, dirnames, filenames in os.walk(self.root, followlinks=False):
                walked += len(dirnames) + len(filenames)

            for rel, entry in sorted(self.manifest.items()):
                p = self._resolve_existing_path(rel, allow_nfd_fallback)
                if entry.kind == "dir":
                    if not p.is_dir() or p.is_symlink():
                        raise AssertionError(f"Missing/invalid directory [{rel}] at {p} ({engine_label})")
                    verified_dirs += 1
                    continue

                if entry.kind == "symlink":
                    if not p.is_symlink():
                        raise AssertionError(f"Expected symlink [{rel}] at {p} ({engine_label})")
                    got_target = os.readlink(p)
                    if got_target != entry.target:
                        raise AssertionError(
                            f"Symlink target mismatch [{rel}]: expected {entry.target!r}, "
                            f"got {got_target!r} ({engine_label})"
                        )
                    verified_links += 1
                    continue

                # Regular file or hardlink
                lst = os.lstat(p)
                if not stat.S_ISREG(lst.st_mode):
                    raise AssertionError(f"Expected regular file [{rel}] at {p}, mode={oct(lst.st_mode)}")
                if lst.st_size != entry.size:
                    raise AssertionError(
                        f"Size mismatch [{rel}] ({engine_label}): expected {entry.size}, got {lst.st_size}"
                    )
                got_size, got_sha = sha256_file(p)
                if got_size != entry.size or got_sha != entry.sha256:
                    raise AssertionError(
                        f"SHA-256 mismatch [{rel}] ({engine_label}): "
                        f"expected ({entry.size}, {entry.sha256}), got ({got_size}, {got_sha})"
                    )
                total_bytes += got_size
                verified_files += 1

                if entry.mtime is not None:
                    diff = abs(lst.st_mtime - entry.mtime)
                    if diff >= 1.0:
                        raise AssertionError(
                            f"mtime drift [{rel}] ({engine_label}): "
                            f"expected {entry.mtime}, got {lst.st_mtime} (diff={diff:.3f}s)"
                        )

                if entry.check_true_case is not None:
                    got_name = true_disk_entry_name(p)
                    if got_name != entry.check_true_case:
                        raise AssertionError(
                            f"True-case mismatch [{rel}] ({engine_label}): "
                            f"expected {entry.check_true_case!r}, got {got_name!r}"
                        )

                if check_win_attrs and is_windows() and entry.win_hidden:
                    attrs = win32_get_file_attrs(p)
                    if not (attrs & FILE_ATTRIBUTE_HIDDEN):
                        raise AssertionError(
                            f"Windows FILE_ATTRIBUTE_HIDDEN lost on [{rel}] ({engine_label}): attrs={hex(attrs)}"
                        )

                if check_xattrs and self._xattr_supported and entry.xattrs:
                    try:
                        for xk, xv in entry.xattrs.items():
                            got_x = os.getxattr(p, xk)
                            if got_x != xv:
                                raise AssertionError(
                                    f"xattr mismatch [{rel}:{xk}] ({engine_label}): "
                                    f"expected {xv!r}, got {got_x!r}"
                                )
                            verified_xattrs += 1
                    except OSError as exc:
                        if is_xattr_unsupported(exc):
                            xattr_skipped += 1
                        else:
                            raise

                if entry.kind == "hardlink" and entry.hardlink_group:
                    hl_groups.setdefault(entry.hardlink_group, []).append((rel, lst))

            for grp, members in hl_groups.items():
                expected_n = len(members)
                inodes = {st.st_ino for _, st in members}
                if len(inodes) != 1:
                    raise AssertionError(
                        f"Hardlink group [{grp}] ({engine_label}) split across inodes: "
                        f"{[(r, s.st_ino) for r, s in members]}"
                    )
                is_native_ro = "native" in engine_label.lower()
                for rel, st in members:
                    if is_native_ro:
                        # `atlas-fs-core::Metadata` does not expose raw link count (`nlink` is 1),
                        # while `st_ino` identity and byte-exact SHA-256 are strictly verified.
                        if st.st_nlink < 1:
                            raise AssertionError(
                                f"Hardlink nlink invalid [{grp}:{rel}] ({engine_label}): got {st.st_nlink}"
                            )
                    elif st.st_nlink != expected_n:
                        raise AssertionError(
                            f"Hardlink nlink mismatch [{grp}:{rel}] ({engine_label}): "
                            f"expected {expected_n}, got {st.st_nlink}"
                        )
                verified_links += expected_n
        finally:
            self.mount_dir = orig_mount_dir
            self.root = orig_root

        elapsed = max(time.monotonic() - t0, 1e-6)
        return {
            "files": verified_files,
            "dirs": verified_dirs,
            "links": verified_links,
            "xattrs": verified_xattrs,
            "xattr_skipped": xattr_skipped,
            "bytes": total_bytes,
            "elapsed_s": elapsed,
            "mib_s": (total_bytes / MIB) / elapsed,
        }

    @staticmethod
    def assert_strictly_read_only(volume_dir: Path, existing_file: Path | None = None) -> dict[str, Any]:
        """Verify create/mkdir/modify/truncate/unlink/rename/utime are all rejected on a RO volume."""
        probe_file = volume_dir / f".__ro_probe_{os.getpid()}_{time.monotonic_ns()}.tmp"
        probe_dir = volume_dir / f".__ro_dir_{os.getpid()}_{time.monotonic_ns()}"
        renamed_dst = volume_dir / f".__ro_ren_{os.getpid()}_{time.monotonic_ns()}.tmp"

        assert_ro_rejection("create_file", lambda: open(probe_file, "wb").close())
        assert_ro_rejection("mkdir", lambda: os.mkdir(probe_dir))

        target = existing_file
        if target is None:
            for root_s, _dirs, files in os.walk(volume_dir, followlinks=False):
                for fn in files:
                    cand = Path(root_s) / fn
                    try:
                        if stat.S_ISREG(os.lstat(cand).st_mode):
                            target = cand
                            break
                    except OSError:
                        continue
                if target is not None:
                    break

        checked_existing = False
        if target is not None and target.is_file():
            checked_existing = True
            orig_size, orig_sha = sha256_file(target)

            def _modify() -> None:
                with open(target, "r+b", buffering=0) as f:
                    f.seek(0)
                    f.write(b"X")
                    os.fsync(f.fileno())

            def _truncate() -> None:
                os.truncate(target, 0)

            def _unlink() -> None:
                os.unlink(target)

            def _rename() -> None:
                os.replace(target, renamed_dst)

            def _utime() -> None:
                os.utime(target, (1700000000, 1700000000))

            assert_ro_rejection(f"modify({target.name})", _modify)
            assert_ro_rejection(f"truncate({target.name})", _truncate)
            assert_ro_rejection(f"unlink({target.name})", _unlink)
            assert_ro_rejection(f"rename({target.name})", _rename)
            assert_ro_rejection(f"utime({target.name})", _utime)

            after_size, after_sha = sha256_file(target)
            if after_size != orig_size or after_sha != orig_sha:
                raise AssertionError(
                    f"Existing file {target} was modified despite RO rejection! "
                    f"before=({orig_size}, {orig_sha}) after=({after_size}, {after_sha})"
                )

        return {"checked_existing": checked_existing, "target": str(target) if target else None}


# ============================================================================
# (B) Six Stress & Real-World Scenario Stages
# ============================================================================


@dataclass
class SuiteConfig:
    binary: Path
    disks_dir: Path
    work_dir: Path
    rounds: int
    threads: int
    seed: int
    keep_logs: bool


def stage_ro_mode_locked(cfg: SuiteConfig, api: ApiClient) -> str:
    img = copy_image_to_work(cfg.disks_dir / "apfs_multivol.img", cfg.work_dir / "images", "s1_ro_multivol.img")
    mid: str | None = None
    try:
        mid, entry = api.mount_and_wait(
            {"target": str(img), "engine": "auto", "read_only": True},
            timeout=NATIVE_MOUNT_TIMEOUT_SECS,
        )
        assert entry.get("read_only") is True, f"Expected mount read_only=True: {entry}"
        vols = entry.get("volumes") or []
        if len(vols) < 2:
            raise AssertionError(f"Expected >=2 volumes in apfs_multivol.img, got {vols}")

        for v in vols:
            if v.get("read_only") is not True:
                raise AssertionError(f"Volume expected read_only=True: {v}")
            if v.get("can_toggle_read_only") is not False:
                raise AssertionError(f"Volume expected can_toggle_read_only=False in RO mode: {v}")
            code, body = api.set_volume_access(mid, v, False)
            if code != 409 or body.get("error") != "read_only_locked":
                raise AssertionError(
                    f"Expected 409/read_only_locked on RO mount volume {v.get('dev')}, got {code}: {body}"
                )
            vdir = resolve_volume_dir(entry, v)
            RealisticDatasetBuilder.assert_strictly_read_only(vdir)

        api.unmount_one(mid, stop_vm=False)
        mid = None
        return f"vols={len(vols)} locked(can_toggle=False, unlock->409 read_only_locked, writes rejected)"
    finally:
        if mid:
            api.unmount_one(mid, stop_vm=False, force=True)


def stage_rw_premount_partition_ro(cfg: SuiteConfig, api: ApiClient) -> str:
    img = copy_image_to_work(cfg.disks_dir / "apfs_multivol.img", cfg.work_dir / "images", "s2_premount_multivol.img")

    # Probe stable volume identities via fast native RO mount
    probe_mid, probe_entry = api.mount_and_wait(
        {"target": str(img), "engine": "native", "read_only": True},
        timeout=NATIVE_MOUNT_TIMEOUT_SECS,
    )
    try:
        probe_vols = probe_entry.get("volumes") or []
        if len(probe_vols) < 2:
            raise AssertionError(f"Expected >=2 volumes in apfs_multivol.img, got {probe_vols}")
        vol0_key = stable_volume_key(probe_vols[0])
        vol1_key = stable_volume_key(probe_vols[1])
        vol0_name = str(probe_vols[0].get("name") or "")
        vol1_name = str(probe_vols[1].get("name") or "")
        vol0_uuid = str(probe_vols[0].get("uuid") or "")
        vol1_uuid = str(probe_vols[1].get("uuid") or "")
    finally:
        api.unmount_one(probe_mid, stop_vm=False, force=True)

    # 2a. Preset read_only_volumes=[vol1] -> vol0 RW, vol1 RO
    mid: str | None = None
    builder: RealisticDatasetBuilder | None = None
    try:
        mid, entry = api.mount_and_wait(
            {
                "target": str(img),
                "engine": "vm",
                "read_only": False,
                "read_only_volumes": [vol1_key],
            },
            timeout=VM_MOUNT_TIMEOUT_SECS,
        )
        v0 = find_volume(entry, uuid=vol0_uuid or None, name=vol0_name or None)
        v1 = find_volume(entry, uuid=vol1_uuid or None, name=vol1_name or None)
        if v0.get("read_only") is not False:
            raise AssertionError(f"Expected vol0 RW, got {v0}")
        if v1.get("read_only") is not True:
            raise AssertionError(f"Expected vol1 RO via read_only_volumes=[{vol1_key!r}], got {v1}")
        if v1.get("can_toggle_read_only") is not True:
            raise AssertionError(f"Expected vol1 can_toggle_read_only=True in RW mode: {v1}")

        v0_dir = resolve_volume_dir(entry, v0)
        v1_dir = resolve_volume_dir(entry, v1)
        builder = RealisticDatasetBuilder(v0_dir, seed=cfg.seed + 20)
        pop_stats = builder.populate()
        ver_stats = builder.verify_all(engine_label="s2a-vm-rw")
        RealisticDatasetBuilder.assert_strictly_read_only(v1_dir)
        api.unmount_one(mid, stop_vm=False)
        mid = None
    finally:
        if mid:
            api.unmount_one(mid, stop_vm=False, force=True)

    # 2b. Preset read_only_partitions=[1] -> all logical volumes start RO -> toggle vol0 to RW
    try:
        mid, entry = api.mount_and_wait(
            {
                "target": str(img),
                "engine": "vm",
                "read_only": False,
                "read_only_partitions": [1],
            },
            timeout=VM_MOUNT_TIMEOUT_SECS,
        )
        vols = entry.get("volumes") or []
        if len(vols) < 2:
            raise AssertionError(f"Expected >=2 volumes, got {vols}")
        for v in vols:
            if v.get("read_only") is not True:
                raise AssertionError(
                    f"Expected all logical volumes RO with read_only_partitions=[1], got {v}"
                )
            if v.get("can_toggle_read_only") is not True:
                raise AssertionError(f"Expected can_toggle_read_only=True: {v}")
            RealisticDatasetBuilder.assert_strictly_read_only(resolve_volume_dir(entry, v))

        v0 = find_volume(entry, uuid=vol0_uuid or None, name=vol0_name or None)
        v1 = find_volume(entry, uuid=vol1_uuid or None, name=vol1_name or None)
        api.set_volume_access_checked(mid, v0, False)

        # Confirm vol0 dataset survived remount and vol0 is writable while vol1 remains RO
        v0_dir = resolve_volume_dir(entry, v0)
        v1_dir = resolve_volume_dir(entry, v1)
        assert builder is not None
        builder.verify_all(mount_dir=v0_dir, engine_label="s2b-remount-after-toggle")
        probe = v0_dir / "__s2b_rw_ok.txt"
        probe.write_bytes(b"vol0-unlocked-rw")
        assert probe.read_bytes() == b"vol0-unlocked-rw"
        probe.unlink()
        RealisticDatasetBuilder.assert_strictly_read_only(v1_dir)

        api.unmount_one(mid, stop_vm=False)
        mid = None
        return (
            f"vol0({vol0_key}) populated {pop_stats['files']} files/{pop_stats['bytes']/MIB:.1f}MiB "
            f"({pop_stats['mib_s']:.1f} MiB/s write, {ver_stats['mib_s']:.1f} MiB/s read), "
            f"read_only_volumes + read_only_partitions=[1] -> live unlock verified"
        )
    finally:
        if mid:
            api.unmount_one(mid, stop_vm=False, force=True)


def stage_rw_live_rapid_toggle_cycles(cfg: SuiteConfig, api: ApiClient) -> str:
    img = copy_image_to_work(cfg.disks_dir / "apfs_multivol.img", cfg.work_dir / "images", "s3_toggle_multivol.img")
    cycles = max(1, cfg.rounds) * 3
    mid: str | None = None
    try:
        mid, entry = api.mount_and_wait(
            {"target": str(img), "engine": "vm", "read_only": False},
            timeout=VM_MOUNT_TIMEOUT_SECS,
        )
        vol_a = (entry.get("volumes") or [])[0]
        va_dir = resolve_volume_dir(entry, vol_a)
        work_sub = va_dir / "__s3_live_toggle__"
        work_sub.mkdir(parents=True, exist_ok=True)
        rng = random.Random(cfg.seed + 30)
        toggle_ms: list[float] = []

        for cyc in range(cycles):
            batch: dict[Path, tuple[int, str]] = {}
            # Write small batch WITHOUT explicit fsync to verify cache flush on RW->RO transition
            for i in range(6):
                p = work_sub / f"cyc_{cyc:02d}_f{i:02d}.dat"
                payload = rng.randbytes(4096 if i % 2 == 0 else 61440)
                with open(p, "wb") as f:
                    f.write(payload)
                batch[p] = (len(payload), sha256_bytes(payload))

            live_file = work_sub / f"live_open_{cyc:02d}.dat"
            initial_bytes = b"BEFORE-RO-" + rng.randbytes(8192)
            open_fh = open(live_file, "w+b", buffering=0)
            try:
                open_fh.write(initial_bytes)
                os.fsync(open_fh.fileno())

                # Live switch RW -> RO while open_fh stays open for writing
                updated_ro = api.set_volume_access_checked(mid, vol_a, True)
                toggle_ms.append(float(updated_ro.get("_toggle_ms", 0.0)))

                # 1. All pre-toggle files (including un-fsynced small files) readable & exact SHA-256
                for p, (exp_sz, exp_sha) in batch.items():
                    got_sz, got_sha = sha256_file(p)
                    if got_sz != exp_sz or got_sha != exp_sha:
                        raise AssertionError(f"Cycle {cyc}: data lost/corrupted on RW->RO for {p.name}")

                # 2. Already-open writable handle MUST reject subsequent writes immediately
                def _write_on_open_fh() -> None:
                    open_fh.seek(0, os.SEEK_END)
                    open_fh.write(b"SHOULD-FAIL-WHILE-RO")
                    os.fsync(open_fh.fileno())

                assert_ro_rejection(f"cycle{cyc}:open_fh_write_after_ro", _write_on_open_fh)

                # 3. Fresh create/modify/truncate/unlink/rename/utime all rejected
                RealisticDatasetBuilder.assert_strictly_read_only(work_sub, existing_file=live_file)
            finally:
                try:
                    open_fh.close()
                except OSError:
                    pass

            # Confirm live_file unchanged after rejected open_fh write
            if live_file.read_bytes() != initial_bytes:
                raise AssertionError(f"Cycle {cyc}: live_file contents mutated despite RO toggle!")

            # Live switch RO -> RW and confirm immediate recovery
            updated_rw = api.set_volume_access_checked(mid, vol_a, False)
            toggle_ms.append(float(updated_rw.get("_toggle_ms", 0.0)))

            rec_a = work_sub / f"rec_{cyc:02d}_a.txt"
            rec_b = work_sub / f"rec_{cyc:02d}_b.txt"
            rec_a.write_bytes(b"recovered-1-")
            with open(rec_a, "ab") as f:
                f.write(b"recovered-2")
            assert rec_a.read_bytes() == b"recovered-1-recovered-2"
            os.replace(rec_a, rec_b)
            assert not rec_a.exists() and rec_b.read_bytes() == b"recovered-1-recovered-2"
            rec_b.unlink()
            live_file.unlink()
            for p in batch:
                p.unlink()

        api.unmount_one(mid, stop_vm=False)
        mid = None
        avg_ms = sum(toggle_ms) / max(1, len(toggle_ms))
        return (
            f"{cycles} cycles ({len(toggle_ms)} toggles), "
            f"latency avg={avg_ms:.1f}ms max={max(toggle_ms):.1f}ms, open_fh intercepted every cycle"
        )
    finally:
        if mid:
            api.unmount_one(mid, stop_vm=False, force=True)


def stage_concurrent_io_under_live_toggle(cfg: SuiteConfig, api: ApiClient) -> str:
    img = copy_image_to_work(
        cfg.disks_dir / "apfs_multivol.img", cfg.work_dir / "images", "s4_concurrent_multivol.img"
    )
    mid: str | None = None
    try:
        mid, entry = api.mount_and_wait(
            {"target": str(img), "engine": "vm", "read_only": False},
            timeout=VM_MOUNT_TIMEOUT_SECS,
        )
        vols = entry.get("volumes") or []
        if len(vols) < 2:
            raise AssertionError(f"Expected >=2 volumes, got {vols}")
        vol_a, vol_b = vols[0], vols[1]
        va_dir = resolve_volume_dir(entry, vol_a) / "__s4_vol_a__"
        vb_dir = resolve_volume_dir(entry, vol_b) / "__s4_vol_b__"
        va_dir.mkdir(parents=True, exist_ok=True)
        vb_dir.mkdir(parents=True, exist_ok=True)

        stop_event = threading.Event()
        errors: list[str] = []
        err_lock = threading.Lock()
        total_bytes = 0
        total_ops = 0
        stat_lock = threading.Lock()

        def _record_err(msg: str) -> None:
            with err_lock:
                errors.append(msg)

        def _add_stats(b: int, ops: int) -> None:
            nonlocal total_bytes, total_ops
            with stat_lock:
                total_bytes += b
                total_ops += ops

        def _worker_seq_rw(tid: int) -> None:
            rng = random.Random(f"{cfg.seed}:s4:seq:{tid}")
            tdir = va_dir / f"seq_{tid}"
            tdir.mkdir(parents=True, exist_ok=True)
            it = 0
            try:
                while not stop_event.is_set() or it < 2:
                    p = tdir / f"big_{it % 3}.bin"
                    size = 2 * MIB if it % 2 == 0 else (2 * MIB + 511)
                    data = rng.randbytes(size)
                    exp = sha256_bytes(data)
                    with open(p, "wb") as f:
                        f.write(data)
                        f.flush()
                    got_sz, got_sha = sha256_file(p)
                    if got_sz != size or got_sha != exp:
                        raise AssertionError(f"seq worker {tid} iter {it} SHA mismatch")
                    _add_stats(size * 2, 2)
                    it += 1
            except BaseException as exc:
                _record_err(f"seq_{tid}: {type(exc).__name__}: {exc}")

        def _worker_rand_patch(tid: int) -> None:
            rng = random.Random(f"{cfg.seed}:s4:rand:{tid}")
            p = va_dir / f"rand_{tid}.bin"
            buf = bytearray(rng.randbytes(512 * KIB))
            try:
                with open(p, "wb") as f:
                    f.write(buf)
                it = 0
                while not stop_event.is_set() or it < 6:
                    plen = 64 * KIB if it % 3 == 0 else 4096
                    off = rng.randint(0, len(buf) - plen)
                    patch = rng.randbytes(plen)
                    with open(p, "r+b") as f:
                        f.seek(off)
                        f.write(patch)
                        f.flush()
                    buf[off : off + plen] = patch
                    _add_stats(plen, 1)
                    it += 1
                got_sz, got_sha = sha256_file(p)
                if got_sz != len(buf) or got_sha != sha256_bytes(buf):
                    raise AssertionError(f"rand worker {tid} final SHA mismatch")
                _add_stats(got_sz, 1)
            except BaseException as exc:
                _record_err(f"rand_{tid}: {type(exc).__name__}: {exc}")

        def _worker_small_churn(tid: int) -> None:
            rng = random.Random(f"{cfg.seed}:s4:small:{tid}")
            tdir = va_dir / f"small_{tid}"
            tdir.mkdir(parents=True, exist_ok=True)
            it = 0
            try:
                while not stop_event.is_set() or it < 15:
                    a = tdir / f"f_{it}.tmp"
                    b = tdir / f"f_{it}.ok"
                    payload = rng.randbytes(61440 if it % 5 == 0 else 512)
                    a.write_bytes(payload)
                    os.replace(a, b)
                    if b.read_bytes() != payload:
                        raise AssertionError(f"small worker {tid} iter {it} content mismatch")
                    b.unlink()
                    _add_stats(len(payload) * 2, 4)
                    it += 1
            except BaseException as exc:
                _record_err(f"small_{tid}: {type(exc).__name__}: {exc}")

        def _worker_walker(tid: int) -> None:
            it = 0
            try:
                while not stop_event.is_set() or it < 10:
                    for _root, _dirs, files in os.walk(va_dir, followlinks=False):
                        for fn in files[:20]:
                            try:
                                _ = os.stat(Path(_root) / fn).st_size
                            except FileNotFoundError:
                                # Concurrent churn worker may unlink files mid-walk
                                pass
                    _add_stats(0, 1)
                    time.sleep(0.01)
                    it += 1
            except BaseException as exc:
                _record_err(f"walker_{tid}: {type(exc).__name__}: {exc}")

        t0 = time.monotonic()
        workers: list[threading.Thread] = []
        n_threads = max(1, cfg.threads)
        for tid in range(n_threads):
            role = tid % 4
            target_fn = (
                _worker_seq_rw
                if role == 0
                else _worker_rand_patch
                if role == 1
                else _worker_small_churn
                if role == 2
                else _worker_walker
            )
            th = threading.Thread(target=target_fn, args=(tid,), daemon=True)
            workers.append(th)
            th.start()

        # Simultaneously toggle Volume B RO <-> RW 10 times on main thread
        rng_b = random.Random(cfg.seed + 40)
        try:
            for cyc in range(10):
                api.set_volume_access_checked(mid, vol_b, False)
                marker = vb_dir / f"vb_cyc_{cyc:02d}.dat"
                payload = rng_b.randbytes(4096)
                marker.write_bytes(payload)
                assert sha256_file(marker)[1] == sha256_bytes(payload)

                api.set_volume_access_checked(mid, vol_b, True)
                assert sha256_file(marker)[1] == sha256_bytes(payload)
                RealisticDatasetBuilder.assert_strictly_read_only(vb_dir, existing_file=marker)
        finally:
            stop_event.set()
            for th in workers:
                th.join(timeout=60.0)

        if errors:
            raise AssertionError(f"Volume A concurrent worker failure(s): {errors[:5]}")
        for th in workers:
            if th.is_alive():
                raise AssertionError("Volume A worker thread failed to finish cleanly")

        elapsed = max(time.monotonic() - t0, 1e-6)
        api.unmount_one(mid, stop_vm=False)
        mid = None
        return (
            f"threads={n_threads}, volA ops={total_ops} bytes={total_bytes/MIB:.1f}MiB "
            f"({(total_bytes/MIB)/elapsed:.1f} MiB/s), 0 errors; volB 10x RO<->RW isolated"
        )
    finally:
        if mid:
            api.unmount_one(mid, stop_vm=False, force=True)


def stage_sleep_wake_preserves_per_volume_access(cfg: SuiteConfig, api: ApiClient) -> str:
    img = copy_image_to_work(
        cfg.disks_dir / "apfs_multivol.img", cfg.work_dir / "images", "s5_sleep_wake_multivol.img"
    )
    mid: str | None = None
    try:
        mid, entry = api.mount_and_wait(
            {"target": str(img), "engine": "vm", "read_only": False},
            timeout=VM_MOUNT_TIMEOUT_SECS,
        )
        vols = entry.get("volumes") or []
        if len(vols) < 2:
            raise AssertionError(f"Expected >=2 volumes, got {vols}")
        va, vb = vols[0], vols[1]
        va_uuid, va_name = str(va.get("uuid") or ""), str(va.get("name") or "")
        vb_uuid, vb_name = str(vb.get("uuid") or ""), str(vb.get("name") or "")

        va_dir = resolve_volume_dir(entry, va)
        vb_dir = resolve_volume_dir(entry, vb)

        builder = RealisticDatasetBuilder(va_dir, seed=cfg.seed + 50)
        pop_stats = builder.populate()

        vb_sentinel = vb_dir / "__s5_ro_sentinel.dat"
        vb_sentinel.write_bytes(b"vol-b-stays-ro-across-sleep-wake")

        # Keep A=RW, switch B=RO
        api.set_volume_access_checked(mid, vb, True)
        RealisticDatasetBuilder.assert_strictly_read_only(vb_dir, existing_file=vb_sentinel)

        # Sleep VM
        sl_code, sl_body = api.post("/api/v1/idle/sleep", {}, timeout=90.0)
        if sl_code != 200 or not sl_body.get("ok"):
            raise AssertionError(f"POST /api/v1/idle/sleep failed ({sl_code}): {sl_body}")
        st_slept = api.status()
        if st_slept.get("auto_slept") is not True:
            raise AssertionError(f"Expected auto_slept=True after sleep, got {st_slept}")

        # Wake VM
        wk_code, wk_body = api.post("/api/v1/wake", {}, timeout=60.0)
        if wk_code not in (200, 202) or not wk_body.get("ok"):
            raise AssertionError(f"POST /api/v1/wake failed ({wk_code}): {wk_body}")
        wake_mid = str(wk_body.get("mount_id") or "")
        if not wake_mid:
            raise AssertionError(f"POST /api/v1/wake missing mount_id: {wk_body}")
        mid = wake_mid
        woke_entry = api.wait_mount_phase(mid, {"mounted"}, timeout=VM_MOUNT_TIMEOUT_SECS)

        va_after = find_volume(woke_entry, uuid=va_uuid or None, name=va_name or None)
        vb_after = find_volume(woke_entry, uuid=vb_uuid or None, name=vb_name or None)
        if va_after.get("read_only") is not False:
            raise AssertionError(f"REGRESSION: vol A lost RW after wake: {va_after}")
        if vb_after.get("read_only") is not True:
            raise AssertionError(f"REGRESSION: vol B lost RO after wake: {vb_after}")

        va_dir_after = resolve_volume_dir(woke_entry, va_after)
        vb_dir_after = resolve_volume_dir(woke_entry, vb_after)
        ver_stats = builder.verify_all(mount_dir=va_dir_after, engine_label="s5-after-wake")

        # Vol A remains writable
        post_wake = va_dir_after / "__s5_post_wake_rw.txt"
        post_wake.write_bytes(b"post-wake-rw-ok")
        assert post_wake.read_bytes() == b"post-wake-rw-ok"
        post_wake.unlink()

        # Vol B remains strictly read-only
        vb_sentinel_after = vb_dir_after / "__s5_ro_sentinel.dat"
        assert vb_sentinel_after.read_bytes() == b"vol-b-stays-ro-across-sleep-wake"
        RealisticDatasetBuilder.assert_strictly_read_only(vb_dir_after, existing_file=vb_sentinel_after)

        api.unmount_one(mid, stop_vm=False)
        mid = None
        return (
            f"sleep->wake preserved A=RW/B=RO; volA {pop_stats['files']} files verified "
            f"({ver_stats['mib_s']:.1f} MiB/s), volB still strictly RO"
        )
    finally:
        if mid:
            api.unmount_one(mid, stop_vm=False, force=True)


def stage_multi_disk_soak_and_cross_engine_verify(cfg: SuiteConfig, api: ApiClient) -> str:
    img_dir = cfg.work_dir / "images"
    specs: list[dict[str, Any]] = [
        {
            "label": "apfs_multivol",
            "src": cfg.disks_dir / "apfs_multivol.img",
            "dst": copy_image_to_work(cfg.disks_dir / "apfs_multivol.img", img_dir, "s6_apfs_multivol.img"),
            "fv_pass": None,
            "is_hfs": False,
        },
        {
            "label": "hfs_plain",
            "src": cfg.disks_dir / "hfs_plain.img",
            "dst": copy_image_to_work(cfg.disks_dir / "hfs_plain.img", img_dir, "s6_hfs_plain.img"),
            "fv_pass": None,
            "is_hfs": True,
        },
    ]
    fv_img = cfg.disks_dir / "apfs_fv.img"
    fv_key = cfg.disks_dir / "fv.keyfile"
    if fv_img.is_file() and fv_key.is_file():
        specs.append(
            {
                "label": "apfs_fv",
                "src": fv_img,
                "dst": copy_image_to_work(fv_img, img_dir, "s6_apfs_fv.img"),
                "fv_pass": fv_key.read_text(encoding="utf-8").strip(),
                "is_hfs": False,
            }
        )

    mounted_mids: list[str] = []
    # Map (spec_label, stable_vol_key) -> (vol_meta, builder)
    builders: dict[tuple[str, str], tuple[dict[str, Any], RealisticDatasetBuilder]] = {}

    try:
        # 1. Mount all disks concurrently in VM RW mode
        for spec in specs:
            expect = {"locked", "mounted"} if spec["fv_pass"] else {"mounted"}
            mid, entry = api.mount_and_wait(
                {"target": str(spec["dst"]), "engine": "vm", "read_only": False},
                expect_phases=expect,
                timeout=VM_MOUNT_TIMEOUT_SECS,
            )
            mounted_mids.append(mid)
            if entry.get("phase") == "locked":
                entry = api.unlock_and_wait(mid, entry, spec["fv_pass"], timeout=VM_MOUNT_TIMEOUT_SECS)
            spec["mid"] = mid
            spec["entry"] = entry
            vols = entry.get("volumes") or []
            for idx, v in enumerate(vols):
                vkey = stable_volume_key(v)
                vdir = resolve_volume_dir(entry, v)
                seed_val = cfg.seed + 6000 + len(builders) * 97 + idx
                builders[(spec["label"], vkey)] = (
                    {
                        "uuid": str(v.get("uuid") or ""),
                        "name": str(v.get("name") or ""),
                        "is_hfs": spec["is_hfs"],
                        "vol_count": len(vols),
                    },
                    RealisticDatasetBuilder(vdir, seed=seed_val),
                )

        # 2. Multi-threaded dataset populate + N rounds of mutations across all volumes
        def _run_volume_workload(item: tuple[tuple[str, str], tuple[dict[str, Any], RealisticDatasetBuilder]]) -> tuple[str, int]:
            (label, vkey), (_meta, b) = item
            pop = b.populate()
            total_b = int(pop["bytes"])
            for r in range(1, max(1, cfg.rounds) + 1):
                mr = b.mutate_round(r)
                total_b += int(mr["bytes"])
            b.verify_all(engine_label=f"vm:{label}:{vkey}")
            return f"{label}/{vkey}", total_b

        items = list(builders.items())
        workers = max(1, min(cfg.threads, len(items)))
        total_written = 0
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(_run_volume_workload, it) for it in items]
            for fut in futs:
                _name, bcount = fut.result()
                total_written += bcount

        # 3. Safe normal unmount WITHOUT force (verifies zero leaked handles / no 409 mount_busy)
        for i, spec in enumerate(specs):
            mid = spec["mid"]
            stop_vm = i == len(specs) - 1
            api.unmount_one(mid, stop_vm=stop_vm, force=False, timeout=UNMOUNT_TIMEOUT_SECS)
            mounted_mids.remove(mid)

        # 4. Cross-engine ultimate verification via open-source Rust `native` RO driver (no macOS VM!)
        verified_vols = 0
        verified_bytes = 0
        xattr_skipped_total = 0
        for spec in specs:
            expect = {"locked", "mounted"} if spec["fv_pass"] else {"mounted"}
            ro_mid, ro_entry = api.mount_and_wait(
                {"target": str(spec["dst"]), "engine": "native", "read_only": True},
                expect_phases=expect,
                timeout=NATIVE_MOUNT_TIMEOUT_SECS,
            )
            mounted_mids.append(ro_mid)
            try:
                if ro_entry.get("phase") == "locked":
                    ro_entry = api.unlock_and_wait(
                        ro_mid, ro_entry, spec["fv_pass"], timeout=NATIVE_MOUNT_TIMEOUT_SECS
                    )
                ro_vols = ro_entry.get("volumes") or []
                for (label, _vkey), (meta, b) in builders.items():
                    if label != spec["label"]:
                        continue
                    try:
                        v_ro = find_volume(
                            ro_entry,
                            uuid=meta["uuid"] or None,
                            name=meta["name"] or None,
                        )
                    except AssertionError:
                        # macOS `hfs.kext` derives an MD5 UUID v3 from the 64-bit HFS+ FinderInfo ID,
                        # whereas `atlas-fs-core` exposes the raw 64-bit FinderInfo hex UUID.
                        if meta["is_hfs"] and meta.get("vol_count") == 1 and len(ro_vols) == 1:
                            v_ro = ro_vols[0]
                        else:
                            raise
                    v_ro_dir = resolve_volume_dir(ro_entry, v_ro)
                    vs = b.verify_all(
                        mount_dir=v_ro_dir,
                        allow_nfd_fallback=bool(meta["is_hfs"]),
                        check_xattrs=True,
                        check_win_attrs=False,
                        engine_label=f"native-ro:{label}:{meta['name'] or meta['uuid']}",
                    )
                    verified_vols += 1
                    verified_bytes += int(vs["bytes"])
                    xattr_skipped_total += int(vs["xattr_skipped"])
            finally:
                api.unmount_one(ro_mid, stop_vm=False, force=False)
                mounted_mids.remove(ro_mid)

        extra = f", xattr_unsupported_skipped={xattr_skipped_total}" if xattr_skipped_total else ""
        return (
            f"disks={len(specs)}, vols={verified_vols}, rounds={cfg.rounds}, "
            f"vm_written={total_written/MIB:.1f}MiB, native_ro_verified={verified_bytes/MIB:.1f}MiB, "
            f"non-force unmount ok{extra}"
        )
    finally:
        for mid in list(mounted_mids):
            try:
                api.unmount_one(mid, stop_vm=False, force=True)
            except Exception:
                pass
        try:
            api.unmount_all(stop_vm=True, force=True, timeout=60.0)
        except Exception:
            pass


STAGE_HANDLERS: dict[str, Callable[[SuiteConfig, ApiClient], str]] = {
    "ro_mode_locked": stage_ro_mode_locked,
    "rw_premount_partition_ro": stage_rw_premount_partition_ro,
    "rw_live_rapid_toggle_cycles": stage_rw_live_rapid_toggle_cycles,
    "concurrent_io_under_live_toggle": stage_concurrent_io_under_live_toggle,
    "sleep_wake_preserves_per_volume_access": stage_sleep_wake_preserves_per_volume_access,
    "multi_disk_soak_and_cross_engine_verify": stage_multi_disk_soak_and_cross_engine_verify,
}


# ============================================================================
# CLI Entry Point
# ============================================================================


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="AnyMacFS cross-platform realistic dataset & stress test suite (stdlib only)."
    )
    parser.add_argument(
        "--binary",
        default=str(detect_default_binary()),
        help="Path to anymacfs binary (default: auto-detect release/debug or dist/windows-x64)",
    )
    parser.add_argument(
        "--disks-dir",
        default=str(REPO_ROOT / ".tmp" / "test-disks"),
        help="Directory containing source test disk images (default: .tmp/test-disks)",
    )
    parser.add_argument(
        "--work-dir",
        default=str(REPO_ROOT / ".tmp" / "stress-suite"),
        help="Sandbox working directory (default: .tmp/stress-suite; /tmp is forbidden)",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=3,
        help="Stress loop rounds (default: 3)",
    )
    parser.add_argument(
        "--threads",
        type=int,
        default=8,
        help="Concurrent worker threads (default: 8)",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=20261230,
        help="Deterministic random seed (default: 20261230)",
    )
    parser.add_argument(
        "--only",
        default=None,
        help=f"Comma-separated subset of stages: {','.join(ALL_STAGES)}",
    )
    parser.add_argument(
        "--keep-logs",
        action="store_true",
        help="Preserve backend log files in work-dir after exit",
    )
    return parser.parse_args(argv)


def cleanup_work_dir(work_dir: Path, keep_logs: bool) -> None:
    if not work_dir.exists():
        return
    if keep_logs:
        for child in list(work_dir.iterdir()):
            if child.is_file() and child.suffix == ".log":
                continue
            if child.is_dir():
                shutil.rmtree(child, ignore_errors=True)
            else:
                try:
                    child.unlink(missing_ok=True)
                except OSError:
                    pass
        return
    shutil.rmtree(work_dir, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    work_dir = Path(args.work_dir).resolve()
    if not is_windows() and (work_dir == Path("/tmp") or Path("/tmp") in work_dir.parents):
        raise SystemExit(f"Refusing to use /tmp as --work-dir ({work_dir}); use project .tmp/ instead.")

    if args.rounds < 1:
        raise SystemExit("--rounds must be >= 1")
    if args.threads < 1:
        raise SystemExit("--threads must be >= 1")

    if args.only:
        requested = [s.strip() for s in str(args.only).split(",") if s.strip()]
        invalid = [s for s in requested if s not in ALL_STAGES]
        if invalid:
            raise SystemExit(
                f"Unknown stage(s) in --only: {', '.join(invalid)}. Valid: {', '.join(ALL_STAGES)}"
            )
        selected = [s for s in ALL_STAGES if s in requested]
    else:
        selected = list(ALL_STAGES)

    cfg = SuiteConfig(
        binary=Path(args.binary).resolve(),
        disks_dir=Path(args.disks_dir).resolve(),
        work_dir=work_dir,
        rounds=int(args.rounds),
        threads=int(args.threads),
        seed=int(args.seed),
        keep_logs=bool(args.keep_logs),
    )

    if not cfg.binary.is_file():
        raise SystemExit(f"AnyMacFS binary not found: {cfg.binary}")
    if not cfg.disks_dir.is_dir():
        raise SystemExit(f"Disks directory not found: {cfg.disks_dir}")

    cfg.work_dir.mkdir(parents=True, exist_ok=True)
    print(f"AnyMacFS Stress & Dataset Suite | Stages: {', '.join(selected)}", flush=True)
    print(f"  Binary   : {cfg.binary}", flush=True)
    print(f"  Disks    : {cfg.disks_dir}", flush=True)
    print(f"  Work Dir : {cfg.work_dir}", flush=True)
    print(f"  Rounds   : {cfg.rounds} | Threads: {cfg.threads} | Seed: {cfg.seed}", flush=True)

    server = WebServerHandle(cfg.binary, cfg.work_dir, "stress")
    results: list[tuple[str, str, float, str]] = []
    failed = 0

    try:
        server.start()
        for stage in selected:
            print(f"\n=== Stage: {stage} ===", flush=True)
            t0 = time.monotonic()
            try:
                note = STAGE_HANDLERS[stage](cfg, server.api)
                dt = time.monotonic() - t0
                results.append((stage, "PASS", dt, note))
                print(f"  [PASS] {stage} ({dt:.2f}s) - {note}", flush=True)
            except BaseException as exc:
                if isinstance(exc, KeyboardInterrupt):
                    raise
                dt = time.monotonic() - t0
                failed += 1
                msg = f"{type(exc).__name__}: {exc}"
                results.append((stage, "FAIL", dt, msg))
                print(f"  [FAIL] {stage} ({dt:.2f}s) - {msg}", flush=True)
                for line in traceback.format_exc().strip().splitlines()[-12:]:
                    print(f"      | {line}", flush=True)
                tail = server.read_log_tail(40)
                if tail:
                    print("      --- Backend log tail ---", flush=True)
                    for line in tail.splitlines():
                        print(f"      | {line}", flush=True)
                    print("      ------------------------", flush=True)
                # Ensure no leftover mounts poison subsequent stages
                try:
                    server.api.unmount_all(stop_vm=False, force=True, timeout=60.0)
                except Exception:
                    pass
    finally:
        server.stop()
        cleanup_work_dir(cfg.work_dir, keep_logs=cfg.keep_logs)

    print("\n" + "=" * 96, flush=True)
    print("Stress Dataset Suite Summary", flush=True)
    print("=" * 96, flush=True)
    total_time = 0.0
    for stage, status, dt, note in results:
        total_time += dt
        print(f"{stage:<42} {status:<6} {dt:>8.2f}s  {note}", flush=True)
    print("-" * 96, flush=True)
    passed = len(results) - failed
    print(f"Total: {len(results)} | PASS: {passed} | FAIL: {failed} | Elapsed: {total_time:.2f}s", flush=True)
    print("=" * 96, flush=True)
    return 1 if failed > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
