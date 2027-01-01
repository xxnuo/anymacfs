#!/usr/bin/env python3
"""
AnyMacFS Windows Full-Feature Automated E2E Test Suite.

Pure Python 3.10+ standard library implementation (no third-party dependencies).
Designed for repeated validation on Windows 10/11 hosts with WinFsp + WHPX.

Modules (--only):
  cargo,cli,native_ro,vm_rw_fs,vm_snapshots,vm_advanced,physical_rw,gui_smoke
"""

from __future__ import annotations

import argparse
import concurrent.futures
import csv
import ctypes
from dataclasses import dataclass
from datetime import datetime, timezone
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import threading
import time
import traceback
from typing import Any, Callable
import urllib.error
import urllib.parse
import urllib.request

# Ensure UTF-8 console output on Windows
for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

ALL_MODULES = (
    "cargo",
    "cli",
    "native_ro",
    "vm_rw_fs",
    "vm_snapshots",
    "vm_advanced",
    "physical_rw",
    "gui_smoke",
)

DEFAULT_RUNTIME_MODULES = (
    "cli",
    "native_ro",
    "vm_rw_fs",
    "vm_snapshots",
    "vm_advanced",
    "physical_rw",
    "gui_smoke",
)

REPO_ROOT = Path(__file__).resolve().parent.parent
VM_MOUNT_TIMEOUT_SECS = 540.0
NATIVE_MOUNT_TIMEOUT_SECS = 45.0
UNMOUNT_TIMEOUT_SECS = 60.0
SNAPSHOT_SWITCH_TIMEOUT_SECS = 120.0


# ============================================================================
# Test Result & Runner Infrastructure
# ============================================================================


class SkipTest(Exception):
    """Raised when a test case should be recorded as SKIP."""


@dataclass
class CaseResult:
    module: str
    name: str
    status: str  # "PASS" | "FAIL" | "SKIP"
    duration_s: float
    note: str = ""


class TestRunner:
    def __init__(self, keep_vm_logs: bool = False) -> None:
        self.results: list[CaseResult] = []
        self.keep_vm_logs = keep_vm_logs
        self._active_log_provider: Callable[[], str] | None = None

    def set_log_provider(self, provider: Callable[[], str] | None) -> None:
        self._active_log_provider = provider

    def record(self, module: str, name: str, status: str, duration_s: float, note: str = "") -> None:
        self.results.append(CaseResult(module, name, status, duration_s, note))
        tag = f"[{status}]"
        suffix = f" - {note}" if note else ""
        print(f"  {tag:6s} {module}::{name} ({duration_s:.2f}s){suffix}", flush=True)

    def run_case(
        self,
        module: str,
        name: str,
        fn: Callable[[], str | None],
    ) -> bool:
        t0 = time.monotonic()
        try:
            note = fn() or ""
            self.record(module, name, "PASS", time.monotonic() - t0, note)
            return True
        except SkipTest as exc:
            self.record(module, name, "SKIP", time.monotonic() - t0, str(exc))
            return True
        except BaseException as exc:
            if isinstance(exc, KeyboardInterrupt):
                raise
            dur = time.monotonic() - t0
            err_msg = f"{type(exc).__name__}: {exc}"
            self.record(module, name, "FAIL", dur, err_msg)
            tb = traceback.format_exc()
            for line in tb.strip().splitlines()[-12:]:
                print(f"      | {line}", flush=True)
            if self._active_log_provider is not None:
                tail = self._active_log_provider()
                if tail:
                    print("      --- Backend log tail ---", flush=True)
                    for line in tail.splitlines()[-40:]:
                        print(f"      | {line}", flush=True)
                    print("      ------------------------", flush=True)
            return False

    def print_summary(self) -> int:
        print("\n" + "=" * 96, flush=True)
        print("Windows E2E Test Summary", flush=True)
        print("=" * 96, flush=True)
        header = f"{'Case':<48} {'Status':<8} {'Time':>8}  {'Note'}"
        print(header, flush=True)
        print("-" * 96, flush=True)

        passed = failed = skipped = 0
        total_time = 0.0
        for r in self.results:
            full_name = f"{r.module}::{r.name}"
            if len(full_name) > 47:
                full_name = full_name[:44] + "..."
            note = r.note.replace("\r", " ").replace("\n", " ")
            if len(note) > 64:
                note = note[:61] + "..."
            print(f"{full_name:<48} {r.status:<8} {r.duration_s:>7.2f}s  {note}", flush=True)
            total_time += r.duration_s
            if r.status == "PASS":
                passed += 1
            elif r.status == "FAIL":
                failed += 1
            else:
                skipped += 1

        print("-" * 96, flush=True)
        print(
            f"Total: {len(self.results)} | PASS: {passed} | FAIL: {failed} | SKIP: {skipped} | "
            f"Elapsed: {total_time:.2f}s",
            flush=True,
        )
        print("=" * 96, flush=True)
        return 1 if failed > 0 else 0


# ============================================================================
# Windows / OS Helpers
# ============================================================================


def is_windows() -> bool:
    return os.name == "nt"


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def normalize_drive_root(drive: str) -> str:
    d = drive.strip()
    if len(d) == 1 and d.isalpha():
        return f"{d.upper()}:\\"
    if len(d) == 2 and d[0].isalpha() and d[1] == ":":
        return f"{d[0].upper()}:\\"
    return d


def normalize_mount_path(mp: str) -> str:
    p = mp.strip()
    if is_windows() and len(p) == 2 and p[0].isalpha() and p[1] == ":":
        return f"{p}\\"
    return p


def pick_free_drive_letter() -> str:
    preferred = ("W", "M", "V", "U", "T", "S", "R", "Q", "P", "N", "K", "J", "Y", "Z")
    used_mask = 0
    if is_windows():
        kernel32 = ctypes.windll.kernel32
        kernel32.GetLogicalDrives.restype = ctypes.c_uint32
        used_mask = int(kernel32.GetLogicalDrives())
    for letter in preferred:
        bit = 1 << (ord(letter) - ord("A"))
        if used_mask and (used_mask & bit):
            continue
        if not os.path.exists(f"{letter}:\\"):
            return f"{letter}:"
    raise RuntimeError("No free Windows drive letter available")


def list_windows_processes(image_name: str) -> list[int]:
    """Return list of PIDs matching image_name (e.g. 'anymacfs.exe') via tasklist."""
    if not is_windows():
        return []
    proc = subprocess.run(
        ["tasklist", "/FI", f"IMAGENAME eq {image_name}", "/FO", "CSV", "/NH"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=15,
    )
    pids: list[int] = []
    if proc.returncode != 0:
        return pids
    for row in csv.reader(io.StringIO(proc.stdout)):
        if len(row) >= 2 and row[0].strip().lower() == image_name.lower():
            try:
                pids.append(int(row[1].strip()))
            except ValueError:
                pass
    return pids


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


def run_cmd(
    args: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: float = 600.0,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        args,
        cwd=str(cwd) if cwd else None,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )


def assert_write_rejected(directory: Path, probe_name: str = ".e2e_ro_probe.tmp") -> None:
    """Assert that creating/writing a file inside a read-only mount fails with PermissionError/OSError."""
    probe = directory / probe_name
    try:
        with open(probe, "wb") as f:
            f.write(b"should-fail")
            f.flush()
    except (PermissionError, OSError):
        return
    # Clean up if it unexpectedly succeeded before failing
    try:
        probe.unlink(missing_ok=True)
    except OSError:
        pass
    raise AssertionError(f"Expected read-only write rejection, but creating {probe} succeeded")


def copy_image_to_work(src: Path, dst_dir: Path, dst_name: str | None = None) -> Path:
    if not src.is_file():
        raise SkipTest(f"Image not found: {src}")
    dst_dir.mkdir(parents=True, exist_ok=True)
    dst = dst_dir / (dst_name or src.name)
    if dst.exists():
        dst.unlink()
    shutil.copy2(src, dst)
    return dst


def resolve_single_volume_dir(mount_entry: dict[str, Any], vol: dict[str, Any]) -> Path:
    """Resolve accessible host directory for one specific volume entry."""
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
    raise AssertionError(f"Mount entry missing mount_point: {mount_entry}")


def resolve_volume_dirs(mount_entry: dict[str, Any]) -> list[Path]:
    """Resolve accessible host directories for all mounted volumes in a mount entry."""
    mp_raw = str(mount_entry.get("mount_point") or "")
    if not mp_raw:
        raise AssertionError(f"Mount entry missing mount_point: {mount_entry}")
    root = Path(normalize_mount_path(mp_raw))
    vols = mount_entry.get("volumes") or []
    dirs: list[Path] = []
    seen: set[str] = set()
    for v in vols:
        p = resolve_single_volume_dir(mount_entry, v)
        key = str(p).lower()
        if key not in seen:
            seen.add(key)
            dirs.append(p)
    if not dirs:
        dirs.append(root)
    return dirs


def pick_primary_volume_dir(mount_entry: dict[str, Any]) -> Path:
    dirs = resolve_volume_dirs(mount_entry)
    for d in dirs:
        if d.exists():
            return d
    return dirs[0]


def pick_apfs_device_from_entry(mount_entry: dict[str, Any]) -> str:
    vols = mount_entry.get("volumes") or []
    for v in vols:
        if str(v.get("fs_type", "")).lower() == "apfs" and v.get("dev"):
            return str(v["dev"])
    for v in vols:
        if v.get("dev"):
            return str(v["dev"])
    raise AssertionError(f"No volume device found in mount entry: {mount_entry}")


# ============================================================================
# Win32 ctypes Helpers (SetFileTime + FindFirstFileW)
# ============================================================================

if is_windows():
    from ctypes import wintypes

    GENERIC_READ = 0x80000000
    GENERIC_WRITE = 0x40000000
    FILE_SHARE_READ = 0x00000001
    FILE_SHARE_WRITE = 0x00000002
    CREATE_ALWAYS = 2
    FILE_ATTRIBUTE_NORMAL = 0x80
    INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
    WINDOWS_EPOCH_DIFF_100NS = 11644473600 * 10_000_000

    class FILETIME(ctypes.Structure):
        _fields_ = [
            ("dwLowDateTime", wintypes.DWORD),
            ("dwHighDateTime", wintypes.DWORD),
        ]

    class WIN32_FIND_DATAW(ctypes.Structure):
        _fields_ = [
            ("dwFileAttributes", wintypes.DWORD),
            ("ftCreationTime", FILETIME),
            ("ftLastAccessTime", FILETIME),
            ("ftLastWriteTime", FILETIME),
            ("nFileSizeHigh", wintypes.DWORD),
            ("nFileSizeLow", wintypes.DWORD),
            ("dwReserved0", wintypes.DWORD),
            ("dwReserved1", wintypes.DWORD),
            ("cFileName", wintypes.WCHAR * 260),
            ("cAlternateFileName", wintypes.WCHAR * 14),
        ]

    _k32 = ctypes.WinDLL("kernel32", use_last_error=True)

    _k32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    _k32.CreateFileW.restype = wintypes.HANDLE

    _k32.WriteFile.argtypes = [
        wintypes.HANDLE,
        wintypes.LPCVOID,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPVOID,
    ]
    _k32.WriteFile.restype = wintypes.BOOL

    _k32.SetFileTime.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(FILETIME),
        ctypes.POINTER(FILETIME),
        ctypes.POINTER(FILETIME),
    ]
    _k32.SetFileTime.restype = wintypes.BOOL

    _k32.CloseHandle.argtypes = [wintypes.HANDLE]
    _k32.CloseHandle.restype = wintypes.BOOL

    _k32.FindFirstFileW.argtypes = [wintypes.LPCWSTR, ctypes.POINTER(WIN32_FIND_DATAW)]
    _k32.FindFirstFileW.restype = wintypes.HANDLE

    _k32.FindClose.argtypes = [wintypes.HANDLE]
    _k32.FindClose.restype = wintypes.BOOL


def win32_write_and_set_mtime(path: Path, data: bytes, target_unix_ts: float) -> None:
    if not is_windows():
        raise SkipTest("Win32 SetFileTime test requires Windows")
    h = _k32.CreateFileW(
        str(path),
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        None,
        CREATE_ALWAYS,
        FILE_ATTRIBUTE_NORMAL,
        None,
    )
    if h == INVALID_HANDLE_VALUE or not h:
        err = ctypes.get_last_error()
        raise OSError(err, f"CreateFileW failed for {path}: winerr={err}")
    try:
        written = wintypes.DWORD(0)
        ok = _k32.WriteFile(h, data, len(data), ctypes.byref(written), None)
        if not ok or written.value != len(data):
            err = ctypes.get_last_error()
            raise OSError(err, f"WriteFile failed for {path}: winerr={err}, written={written.value}")

        ft_100ns = int(target_unix_ts * 10_000_000) + WINDOWS_EPOCH_DIFF_100NS
        ft = FILETIME(
            dwLowDateTime=ft_100ns & 0xFFFFFFFF,
            dwHighDateTime=(ft_100ns >> 32) & 0xFFFFFFFF,
        )
        ok_ft = _k32.SetFileTime(h, None, None, ctypes.byref(ft))
        if not ok_ft:
            err = ctypes.get_last_error()
            raise OSError(err, f"SetFileTime failed for {path}: winerr={err}")
    finally:
        _k32.CloseHandle(h)


def win32_find_first_filename(query_path: Path) -> str:
    if not is_windows():
        raise SkipTest("Win32 FindFirstFileW test requires Windows")
    data = WIN32_FIND_DATAW()
    h = _k32.FindFirstFileW(str(query_path), ctypes.byref(data))
    if h == INVALID_HANDLE_VALUE or not h:
        err = ctypes.get_last_error()
        raise FileNotFoundError(err, f"FindFirstFileW failed for {query_path}: winerr={err}")
    try:
        return str(data.cFileName)
    finally:
        _k32.FindClose(h)


# ============================================================================
# HTTP Client & Web Server Manager
# ============================================================================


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
            time.sleep(0.5)
        raise TimeoutError(
            f"Timed out after {timeout:.0f}s waiting for mount {mount_id} to reach "
            f"{sorted(target_phases)}; last={last_entry}"
        )

    def mount_and_wait(
        self,
        params: dict[str, Any],
        *,
        expect_phases: set[str] | None = None,
        timeout: float = NATIVE_MOUNT_TIMEOUT_SECS,
    ) -> tuple[str, dict[str, Any]]:
        code, body = self.post("/api/v1/mount", params, timeout=30.0)
        if code not in (200, 202):
            raise AssertionError(f"POST /api/v1/mount expected 202, got {code}: {body}")
        mount_id = str(body.get("mount_id") or "")
        if not mount_id:
            raise AssertionError(f"POST /api/v1/mount missing mount_id: {body}")
        phases = expect_phases or {"mounted"}
        entry = self.wait_mount_phase(mount_id, phases, timeout=timeout)
        return mount_id, entry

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
            raise AssertionError(f"POST /api/v1/unmount({mount_id}) failed ({code}): {body}")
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
    """Manages an isolated `anymacfs-cli.exe web --no-open --no-auth` process."""

    def __init__(
        self,
        cli_path: Path,
        work_dir: Path,
        name: str,
        *,
        keep_logs: bool = False,
    ) -> None:
        self.cli_path = cli_path
        self.work_dir = work_dir
        self.name = name
        self.keep_logs = keep_logs
        self.port = find_free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.api = ApiClient(self.base_url)
        self.mount_base = work_dir / f"mounts-{name}"
        self.run_dir = work_dir / f"run-{name}"
        self.log_path = work_dir / f"backend-{name}.log"
        self.proc: subprocess.Popen[Any] | None = None
        self._log_file: Any = None

    def start(self, startup_timeout: float = 20.0) -> None:
        self.mount_base.mkdir(parents=True, exist_ok=True)
        self.run_dir.mkdir(parents=True, exist_ok=True)
        self._log_file = open(self.log_path, "w", encoding="utf-8", errors="replace")

        env = os.environ.copy()
        env["MOUNT_POINT"] = str(self.mount_base)
        env["RUN_DIR"] = str(self.run_dir)
        env["ANYMACFS_CONFIG_PATH"] = str(self.run_dir / "config.json")
        env["WEB_NO_OPEN"] = "true"
        env["WEB_NO_AUTH"] = "true"
        # Preserve host CACHE_DIR so cached Recovery DMG and FAST_BOOT snapshots are reused.

        cmd = [
            str(self.cli_path),
            "web",
            "--no-open",
            "--no-auth",
            "--bind",
            "127.0.0.1",
            "--port",
            str(self.port),
        ]
        creationflags = 0
        if is_windows():
            creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)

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
                    f"Web server '{self.name}' exited prematurely (rc={self.proc.returncode}).\n"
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
            f"Timed out waiting for web server '{self.name}' at {self.base_url}.\n"
            f"{self.read_log_tail(60)}"
        )

    def read_log_tail(self, max_lines: int = 80) -> str:
        try:
            if self._log_file is not None:
                self._log_file.flush()
        except Exception:
            pass
        if not self.log_path.is_file():
            return ""
        try:
            text = self.log_path.read_text(encoding="utf-8", errors="replace")
            lines = text.splitlines()
            return "\n".join(lines[-max_lines:])
        except Exception:
            return ""

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                self.api.unmount_all(stop_vm=True, force=True, timeout=45.0)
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
# Shared Test Context
# ============================================================================


@dataclass
class E2EConfig:
    cli_path: Path
    gui_path: Path
    images_dir: Path
    fv_passphrase: str
    physical_disk: str | None
    physical_conflict_drive: str | None
    work_dir: Path
    keep_vm_logs: bool


# ============================================================================
# Module 1: cargo
# ============================================================================


def run_module_cargo(cfg: E2EConfig, runner: TestRunner) -> None:
    print("\n=== Module: cargo ===", flush=True)
    # Disable full DWARF/PDB debuginfo generation during E2E test builds so linking large UI/workspace
    # test binaries on 16 GiB Windows hosts does not balloon linker RAM by multi-GB PDBs and trigger
    # heavy pagefile thrashing.
    no_debug_cfg = [
        "--config",
        "profile.test.debug=0",
        "--config",
        "profile.dev.debug=0",
    ]
    commands: list[tuple[str, list[str]]] = [
        (
            "workspace_lib_bins",
            [
                "cargo",
                "test",
                *no_debug_cfg,
                "--workspace",
                "--lib",
                "--bins",
                "--",
                "--test-threads=1",
            ],
        ),
        (
            "anymacfs_dmg_tests",
            [
                "cargo",
                "test",
                *no_debug_cfg,
                "-p",
                "anymacfs-dmg",
                "--test",
                "*",
                "--",
                "--test-threads=1",
            ],
        ),
        (
            "anymacfs_ro_tests",
            [
                "cargo",
                "test",
                *no_debug_cfg,
                "-p",
                "anymacfs-ro",
                "--test",
                "*",
                "--",
                "--test-threads=1",
            ],
        ),
        (
            "host_integration",
            [
                "cargo",
                "test",
                *no_debug_cfg,
                "-p",
                "anymacfs",
                "--test",
                "host_integration",
                "--",
                "--test-threads=1",
            ],
        ),
        (
            "ui_tests",
            [
                "cargo",
                "test",
                *no_debug_cfg,
                "--manifest-path",
                "ui/Cargo.toml",
                "--",
                "--test-threads=1",
            ],
        ),
    ]

    for case_name, cmd in commands:

        def _make_case(c: list[str]) -> Callable[[], str]:
            def _run() -> str:
                res = run_cmd(c, cwd=REPO_ROOT, timeout=1200.0)
                if res.returncode != 0:
                    tail_out = "\n".join((res.stdout + "\n" + res.stderr).splitlines()[-35:])
                    raise AssertionError(
                        f"Command failed (rc={res.returncode}): {' '.join(c)}\n{tail_out}"
                    )
                brief = [
                    tok
                    for i, tok in enumerate(c)
                    if tok != "--config" and (i == 0 or c[i - 1] != "--config")
                ]
                return f"rc=0 ({' '.join(brief[:4])}...)"

            return _run

        runner.run_case("cargo", case_name, _make_case(cmd))


# ============================================================================
# Module 2: cli
# ============================================================================


def run_module_cli(cfg: E2EConfig, runner: TestRunner) -> None:
    print("\n=== Module: cli ===", flush=True)

    def _check_cli_exists() -> None:
        if not cfg.cli_path.is_file():
            raise AssertionError(f"CLI binary not found: {cfg.cli_path}")

    def case_list_json() -> str:
        _check_cli_exists()
        res = run_cmd([str(cfg.cli_path), "list", "--json"], timeout=30.0)
        if res.returncode != 0:
            raise AssertionError(f"list --json failed (rc={res.returncode}): {res.stderr}")
        parsed = json.loads(res.stdout)
        if not isinstance(parsed, list):
            raise AssertionError(f"Expected JSON array from list --json, got {type(parsed)}")
        for disk in parsed:
            cmd_hint = str(disk.get("recommended_mount_cmd") or "")
            if "/mnt/apfs" in cmd_hint:
                raise AssertionError(
                    f"Windows recommended_mount_cmd leaked Linux /mnt/apfs: {cmd_hint}"
                )
        return f"found {len(parsed)} host disk(s)"

    def case_cache_status() -> str:
        _check_cli_exists()
        res = run_cmd([str(cfg.cli_path), "cache", "status"], timeout=30.0)
        if res.returncode != 0:
            raise AssertionError(f"cache status failed (rc={res.returncode}): {res.stderr}")
        return "cache status rc=0"

    def case_mount_status_unmount() -> str:
        _check_cli_exists()
        target: str | None = None
        plain = cfg.images_dir / "apfs_plain.img"
        target: str | None = str(plain) if plain.is_file() else None
        if not target:
            raise SkipTest(f"Missing unencrypted test image: {plain}")

        # If a physical disk is configured, also verify CLI recognizes raw \\.\PhysicalDriveN
        # (must NOT fail with "目标设备或镜像不存在").
        if cfg.physical_disk:
            probe_env = os.environ.copy()
            probe_env["RUN_DIR"] = str(cfg.work_dir / "cli-phys-probe")
            probe_env["WEB_ENABLE"] = "false"
            probe_res = run_cmd(
                [
                    str(cfg.cli_path),
                    "mount",
                    cfg.physical_disk,
                    "--engine",
                    "native",
                    "--read-only",
                ],
                env=probe_env,
                timeout=20.0,
            )
            combined_probe = (probe_res.stdout or "") + "\n" + (probe_res.stderr or "")
            assert "目标设备或镜像不存在" not in combined_probe, (
                f"CLI failed to recognize physical disk {cfg.physical_disk}: {combined_probe}"
            )

        cli_run_dir = cfg.work_dir / "cli-run"
        cli_mp = cfg.work_dir / "cli-mount-point"
        cli_run_dir.mkdir(parents=True, exist_ok=True)
        # Ensure mountpoint parent exists, mountpoint itself does not collide
        if cli_mp.exists():
            shutil.rmtree(cli_mp, ignore_errors=True)

        env = os.environ.copy()
        env["RUN_DIR"] = str(cli_run_dir)
        env["WEB_ENABLE"] = "false"

        log_path = cfg.work_dir / "cli-mount.log"
        log_fp = open(log_path, "w", encoding="utf-8", errors="replace")
        mount_proc: subprocess.Popen[Any] | None = None
        try:
            mount_cmd = [
                str(cfg.cli_path),
                "mount",
                target,
                str(cli_mp),
                "--engine",
                "native",
                "--read-only",
            ]
            mount_proc = subprocess.Popen(
                mount_cmd,
                stdout=log_fp,
                stderr=subprocess.STDOUT,
                env=env,
            )

            # Poll `anymacfs-cli status --json` until phase is mounted or locked
            deadline = time.monotonic() + NATIVE_MOUNT_TIMEOUT_SECS
            last_status: dict[str, Any] | None = None
            while time.monotonic() < deadline:
                if mount_proc.poll() is not None:
                    log_fp.flush()
                    tail = log_path.read_text(encoding="utf-8", errors="replace")[-1200:]
                    raise AssertionError(
                        f"CLI mount exited early (rc={mount_proc.returncode}):\n{tail}"
                    )
                st_res = run_cmd(
                    [str(cfg.cli_path), "status", "--json"],
                    env=env,
                    timeout=15.0,
                )
                if st_res.returncode == 0 and st_res.stdout.strip():
                    try:
                        st_obj = json.loads(st_res.stdout)
                        last_status = st_obj
                        phase = str(st_obj.get("phase") or "")
                        if phase in ("mounted", "locked"):
                            break
                        if phase == "error":
                            raise AssertionError(f"CLI mount entered error: {st_obj}")
                    except json.JSONDecodeError:
                        pass
                time.sleep(0.5)
            else:
                log_fp.flush()
                tail = log_path.read_text(encoding="utf-8", errors="replace")[-1200:]
                raise TimeoutError(
                    f"CLI mount did not reach mounted/locked within timeout; last={last_status}\n{tail}"
                )

            assert last_status is not None
            phase = str(last_status.get("phase"))
            if phase == "mounted":
                entries = os.listdir(cli_mp)
                assert isinstance(entries, list)

            um_res = run_cmd(
                [str(cfg.cli_path), "unmount", str(cli_mp)],
                env=env,
                timeout=30.0,
            )
            if um_res.returncode != 0:
                raise AssertionError(
                    f"CLI unmount failed (rc={um_res.returncode}): {um_res.stdout} {um_res.stderr}"
                )

            try:
                rc = mount_proc.wait(timeout=20.0)
            except subprocess.TimeoutExpired as exc:
                raise AssertionError("CLI mount process did not exit after unmount") from exc
            if rc != 0:
                log_fp.flush()
                tail = log_path.read_text(encoding="utf-8", errors="replace")[-1200:]
                raise AssertionError(f"CLI mount exited with non-zero rc={rc} after unmount:\n{tail}")

            return f"target={Path(target).name}, phase={phase}, unmounted cleanly"
        finally:
            if mount_proc is not None and mount_proc.poll() is None:
                run_cmd([str(cfg.cli_path), "unmount", str(cli_mp)], env=env, timeout=15.0)
                terminate_process_tree(mount_proc, timeout=8.0)
            log_fp.close()

    def case_health_physical_and_image() -> str:
        _check_cli_exists()
        valid_statuses = {
            "healthy",
            "warning",
            "critical",
            "standby",
            "unsupported",
            "permission_denied",
        }
        phys_dev = r"\\.\PhysicalDrive0"
        res_phys = run_cmd([str(cfg.cli_path), "health", phys_dev, "--json"], timeout=30.0)
        if res_phys.returncode != 0:
            raise AssertionError(
                f"health {phys_dev} --json failed (rc={res_phys.returncode}): {res_phys.stderr}"
            )
        phys_data = json.loads(res_phys.stdout)
        if not isinstance(phys_data, dict):
            raise AssertionError(f"Expected JSON object from health --json, got {type(phys_data)}")
        if phys_data.get("device") != phys_dev:
            raise AssertionError(f"health device mismatch: expected {phys_dev!r}, got {phys_data!r}")
        phys_status = str(phys_data.get("status") or "")
        if phys_status not in valid_statuses:
            raise AssertionError(f"Invalid health status {phys_status!r}: {phys_data}")

        plain_img = cfg.images_dir / "apfs_plain.img"
        img_target = plain_img if plain_img.is_file() else (cfg.work_dir / "apfs_plain.img")
        res_img = run_cmd([str(cfg.cli_path), "health", str(img_target), "--json"], timeout=30.0)
        if res_img.returncode != 0:
            raise AssertionError(
                f"health {img_target} --json failed (rc={res_img.returncode}): {res_img.stderr}"
            )
        img_data = json.loads(res_img.stdout)
        if img_data.get("status") != "unsupported" or img_data.get("interface_type") != "Image":
            raise AssertionError(
                f"Expected image graceful fallback (status=unsupported, interface_type=Image), "
                f"got {img_data}"
            )
        return (
            f"PhysicalDrive0(status={phys_status}, source={phys_data.get('source')}), "
            f"image(status=unsupported, interface_type=Image)"
        )

    def case_web_token_auth() -> str:
        _check_cli_exists()
        token = "e2e-win-secret"
        port = find_free_port()
        base_url = f"http://127.0.0.1:{port}"
        auth_dir = cfg.work_dir / "cli-web-auth"
        run_dir = auth_dir / "run"
        mount_dir = auth_dir / "mounts"
        run_dir.mkdir(parents=True, exist_ok=True)
        mount_dir.mkdir(parents=True, exist_ok=True)
        log_path = auth_dir / "web-auth.log"

        def _raw_http(
            path: str,
            *,
            headers: dict[str, str] | None = None,
            timeout: float = 10.0,
        ) -> tuple[int, dict[str, str], bytes]:
            req = urllib.request.Request(
                f"{base_url}{path}",
                headers=headers or {},
                method="GET",
            )
            try:
                with urllib.request.urlopen(req, timeout=timeout) as resp:
                    hdrs = {k.lower(): v for k, v in resp.headers.items()}
                    return int(resp.status), hdrs, resp.read()
            except urllib.error.HTTPError as exc:
                hdrs = {k.lower(): v for k, v in exc.headers.items()}
                return int(exc.code), hdrs, exc.read()

        env = os.environ.copy()
        env.pop("WEB_NO_AUTH", None)
        env["WEB_TOKEN"] = token
        env["WEB_NO_OPEN"] = "true"
        env["RUN_DIR"] = str(run_dir)
        env["MOUNT_POINT"] = str(mount_dir)
        env["ANYMACFS_CONFIG_PATH"] = str(auth_dir / "config.json")
        dist_web = REPO_ROOT / "ui" / "dist-web"
        if (dist_web / "index.html").is_file():
            env["ANYMACFS_WEB_DIR"] = str(dist_web)

        log_fp = open(log_path, "w", encoding="utf-8", errors="replace")
        proc: subprocess.Popen[Any] | None = None
        try:
            creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) if is_windows() else 0
            proc = subprocess.Popen(
                [
                    str(cfg.cli_path),
                    "web",
                    "--no-open",
                    "--bind",
                    "127.0.0.1",
                    "--port",
                    str(port),
                ],
                stdout=log_fp,
                stderr=subprocess.STDOUT,
                env=env,
                creationflags=creationflags,
            )

            deadline = time.monotonic() + 20.0
            ready = False
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    log_fp.flush()
                    tail = log_path.read_text(encoding="utf-8", errors="replace")[-1200:]
                    raise AssertionError(f"auth web server exited early (rc={proc.returncode}):\n{tail}")
                try:
                    hc, _, hb = _raw_http("/api/v1/health", timeout=1.5)
                    if hc == 200 and json.loads(hb.decode("utf-8")).get("ok") is True:
                        ready = True
                        break
                except Exception:
                    pass
                time.sleep(0.2)
            if not ready:
                raise TimeoutError(f"Timed out waiting for auth web server at {base_url}")

            # 1. /api/v1/status without token -> 401
            c_no, _, _ = _raw_http("/api/v1/status")
            if c_no != 401:
                raise AssertionError(f"Expected 401 without token, got {c_no}")

            # 2. /api/v1/status with wrong token -> 401
            c_bad, _, _ = _raw_http("/api/v1/status", headers={"Authorization": "Bearer wrong"})
            if c_bad != 401:
                raise AssertionError(f"Expected 401 with wrong token, got {c_bad}")

            # 3. /api/v1/status with valid Bearer token -> 200
            c_ok, _, b_ok = _raw_http("/api/v1/status", headers={"Authorization": f"Bearer {token}"})
            if c_ok != 200 or not isinstance(json.loads(b_ok.decode("utf-8")), dict):
                raise AssertionError(f"Expected 200 JSON with valid Bearer token, got {c_ok}")

            # 4. /api/v1/health public -> 200
            c_health, _, b_health = _raw_http("/api/v1/health")
            if c_health != 200 or json.loads(b_health.decode("utf-8")).get("ok") is not True:
                raise AssertionError(f"Expected public /api/v1/health 200, got {c_health}")

            # 5. Static / with Accept-Encoding: gzip -> ETag + If-None-Match -> 304
            c_root, h_root, b_root = _raw_http("/", headers={"Accept-Encoding": "gzip"})
            if c_root != 200:
                raise AssertionError(f"Expected public GET / 200, got {c_root}")
            etag = h_root.get("etag", "")
            if not etag:
                raise AssertionError(f"GET / missing ETag header: {h_root}")
            if h_root.get("content-encoding", "").lower() == "gzip":
                _ = gzip.decompress(b_root)

            c_304, _, b_304 = _raw_http(
                "/",
                headers={"Accept-Encoding": "gzip", "If-None-Match": etag},
            )
            if c_304 != 304 or b_304 != b"":
                raise AssertionError(
                    f"Expected 304 empty body for If-None-Match={etag}, got {c_304} ({len(b_304)}B)"
                )

            return f"auth(401/401/200), health=200, /(etag={etag}, 304=ok)"
        finally:
            if proc is not None and proc.poll() is None:
                terminate_process_tree(proc, timeout=8.0)
            log_fp.close()

    runner.run_case("cli", "list_json", case_list_json)
    runner.run_case("cli", "cache_status", case_cache_status)
    runner.run_case("cli", "health_physical_and_image", case_health_physical_and_image)
    runner.run_case("cli", "web_token_auth", case_web_token_auth)
    runner.run_case("cli", "mount_status_unmount", case_mount_status_unmount)


# ============================================================================
# Module 3: native_ro
# ============================================================================


def run_module_native_ro(cfg: E2EConfig, runner: TestRunner) -> None:
    print("\n=== Module: native_ro ===", flush=True)
    if not cfg.cli_path.is_file():
        runner.record("native_ro", "setup", "FAIL", 0.0, f"CLI not found: {cfg.cli_path}")
        return

    server = WebServerHandle(cfg.cli_path, cfg.work_dir, "native-ro", keep_logs=cfg.keep_vm_logs)
    try:
        server.start()
    except Exception as exc:
        runner.record("native_ro", "server_start", "FAIL", 0.0, str(exc))
        server.stop()
        return

    runner.set_log_provider(lambda: server.read_log_tail(60))
    api = server.api

    try:
        # 1. apfs_plain.img default dir mount + RO check + empty dir placeholder no "-2" regression
        def case_apfs_plain_and_placeholder() -> str:
            img = cfg.images_dir / "apfs_plain.img"
            if not img.is_file():
                raise SkipTest(f"Missing image: {img}")

            mid1: str | None = None
            mid2: str | None = None
            try:
                mid1, entry1 = api.mount_and_wait(
                    {"target": str(img), "engine": "native", "read_only": True},
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                assert entry1.get("read_only") is True, f"Expected read_only=True: {entry1}"
                mp1 = str(entry1["mount_point"])
                vol_dir1 = pick_primary_volume_dir(entry1)
                items = list(os.scandir(vol_dir1))
                assert_write_rejected(vol_dir1)

                api.unmount_one(mid1, stop_vm=False)
                mid1 = None

                # Regression: pre-create an empty normal directory with the exact same name
                # and remount; verify mount_point does NOT increment to "-2".
                os.makedirs(mp1, exist_ok=True)
                mid2, entry2 = api.mount_and_wait(
                    {"target": str(img), "engine": "native", "read_only": True},
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                mp2 = str(entry2["mount_point"])
                if mp2.endswith("-2") or os.path.normcase(mp2) != os.path.normcase(mp1):
                    raise AssertionError(
                        f"Empty placeholder dir triggered unexpected suffix/change: first={mp1}, second={mp2}"
                    )
                vol_dir2 = pick_primary_volume_dir(entry2)
                _ = os.listdir(vol_dir2)
                api.unmount_one(mid2, stop_vm=False)
                mid2 = None
                return f"mp={mp1}, entries={len(items)}, no -2 suffix on empty dir"
            finally:
                for mid in (mid1, mid2):
                    if mid:
                        try:
                            api.unmount_one(mid, stop_vm=False, force=True)
                        except Exception:
                            pass

        # 2. apfs_plain.img explicit drive letter mount + open-folder security/drive-root checks
        def case_explicit_drive_and_open_folder() -> str:
            img = cfg.images_dir / "apfs_plain.img"
            if not img.is_file():
                raise SkipTest(f"Missing image: {img}")

            drive = pick_free_drive_letter()
            mid: str | None = None
            try:
                mid, entry = api.mount_and_wait(
                    {
                        "target": str(img),
                        "mount_point": drive,
                        "engine": "native",
                        "read_only": True,
                    },
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                drive_root = Path(normalize_drive_root(drive))
                entries = os.listdir(drive_root)
                assert_write_rejected(drive_root)

                # Validate POST /api/v1/system/open-folder escape rejection without launching Explorer.
                # Even in Session 0 / headless SSH sessions, escape & existence checks MUST execute
                # before the final `no_desktop_gui` guard.
                open_notes: list[str] = []
                for bad_path in (r"..\secret", r"C:\Windows", r"\\server\share"):
                    code, body = api.post(
                        "/api/v1/system/open-folder",
                        {"mount_id": mid, "path": bad_path},
                    )
                    if body.get("error") == "no_desktop_gui":
                        raise AssertionError(
                            f"open-folder short-circuited '{bad_path}' with no_desktop_gui before path escape check: {body}"
                        )
                    if code not in (400, 403):
                        raise AssertionError(
                            f"open-folder should reject '{bad_path}' with 400/403, got {code}: {body}"
                        )

                # Probe a non-existent relative subpath under `W:` so backend executes
                # normalize_mount_root_path("W:") -> canonicalize("W:\\") without opening Explorer.
                # Must return 404 with error="not_found" (NOT "mount_missing" / "invalid_path" / "no_desktop_gui").
                code, body = api.post(
                    "/api/v1/system/open-folder",
                    {"mount_id": mid, "path": "/__e2e_nonexistent_probe_xyz__"},
                )
                if code != 404 or body.get("error") != "not_found":
                    raise AssertionError(
                        f"Expected 404/not_found proving '{drive}' canonicalized to '{drive}\\', "
                        f"got {code}: {body}"
                    )
                open_notes.append("escape=400/403,drive_root_canon=ok")

                # If the test runner (and thus the spawned WebServerHandle) is in Session 0,
                # also verify a valid existing path hits the final `400 no_desktop_gui` guard
                # without spawning any Session 0 explorer.exe.
                if is_windows():
                    cur_sid = wintypes.DWORD(999)
                    _k32.ProcessIdToSessionId(_k32.GetCurrentProcessId(), ctypes.byref(cur_sid))
                    if cur_sid.value == 0:
                        s0_code, s0_body = api.post(
                            "/api/v1/system/open-folder",
                            {"mount_id": mid, "path": ""},
                        )
                        if s0_code != 400 or s0_body.get("error") != "no_desktop_gui":
                            raise AssertionError(
                                f"Expected Session 0 open-folder on valid root to return 400/no_desktop_gui, "
                                f"got {s0_code}: {s0_body}"
                            )
                        open_notes.append("s0_valid_root=no_desktop_gui")

                api.unmount_one(mid, stop_vm=False)
                mid = None
                return f"drive={drive}, entries={len(entries)}, open_folder=({','.join(open_notes)})"
            finally:
                if mid:
                    try:
                        api.unmount_one(mid, stop_vm=False, force=True)
                    except Exception:
                        pass

        # 3. apfs_multivol.img multi-volume RO + locked access toggle check
        def case_apfs_multivol() -> str:
            img = cfg.images_dir / "apfs_multivol.img"
            if not img.is_file():
                raise SkipTest(f"Missing image: {img}")
            mid: str | None = None
            try:
                mid, entry = api.mount_and_wait(
                    {"target": str(img), "engine": "native", "read_only": True},
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                vols = entry.get("volumes") or []
                if len(vols) < 2:
                    raise AssertionError(f"Expected >=2 volumes in apfs_multivol.img, got {vols}")
                for v in vols:
                    if v.get("read_only") is not True:
                        raise AssertionError(f"Expected volume read_only=True in native_ro: {v}")
                    if v.get("can_toggle_read_only") is not False:
                        raise AssertionError(
                            f"Expected can_toggle_read_only=False in native_ro: {v}"
                        )
                    code, body = api.post(
                        "/api/v1/volumes/access",
                        {
                            "mount_id": mid,
                            "vol_id": v.get("vol_id"),
                            "device": v.get("dev"),
                            "read_only": False,
                        },
                    )
                    if code != 409 or body.get("error") != "read_only_locked":
                        raise AssertionError(
                            f"Expected 409/read_only_locked for native_ro volume {v.get('dev')}, "
                            f"got {code}: {body}"
                        )
                    d = resolve_single_volume_dir(entry, v)
                    _ = os.listdir(d)
                    assert_write_rejected(d)
                api.unmount_one(mid, stop_vm=False)
                mid = None
                return f"volumes={len(vols)} all readable, RO, can_toggle=False, unlock->409"
            finally:
                if mid:
                    try:
                        api.unmount_one(mid, stop_vm=False, force=True)
                    except Exception:
                        pass

        # 4. hfs_plain.img HFS+ RO
        def case_hfs_plain() -> str:
            img = cfg.images_dir / "hfs_plain.img"
            if not img.is_file():
                raise SkipTest(f"Missing image: {img}")
            mid: str | None = None
            try:
                mid, entry = api.mount_and_wait(
                    {"target": str(img), "engine": "native", "read_only": True},
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                vol_dir = pick_primary_volume_dir(entry)
                items = os.listdir(vol_dir)
                assert_write_rejected(vol_dir)
                api.unmount_one(mid, stop_vm=False)
                mid = None
                return f"HFS+ entries={len(items)}, RO verified"
            finally:
                if mid:
                    try:
                        api.unmount_one(mid, stop_vm=False, force=True)
                    except Exception:
                        pass

        # 5. apfs_fv.img FileVault native RO unlock
        def case_apfs_fv_ro() -> str:
            img = cfg.images_dir / "apfs_fv.img"
            if not img.is_file():
                raise SkipTest(f"Missing image: {img}")
            mid: str | None = None
            try:
                mid, locked_entry = api.mount_and_wait(
                    {"target": str(img), "engine": "native", "read_only": True},
                    expect_phases={"locked"},
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                locked_devs = locked_entry.get("locked_devices") or []
                if not locked_devs:
                    raise AssertionError(f"Expected locked_devices in locked state: {locked_entry}")
                dev = str(locked_devs[0])

                # Wrong passphrase must return 401
                bad_code, bad_body = api.post(
                    "/api/v1/unlock",
                    {"mount_id": mid, "device": dev, "passphrase": "wrong-password-e2e-000"},
                )
                if bad_code != 401:
                    raise AssertionError(f"Expected 401 on wrong passphrase, got {bad_code}: {bad_body}")

                # Correct passphrase unlocks to mounted
                ok_code, ok_body = api.post(
                    "/api/v1/unlock",
                    {"mount_id": mid, "device": dev, "passphrase": cfg.fv_passphrase},
                )
                if ok_code != 200 or not ok_body.get("unlocked"):
                    raise AssertionError(f"Expected 200 unlocked=true, got {ok_code}: {ok_body}")

                mounted_entry = api.wait_mount_phase(mid, {"mounted"}, timeout=NATIVE_MOUNT_TIMEOUT_SECS)
                vol_dir = pick_primary_volume_dir(mounted_entry)
                items = os.listdir(vol_dir)
                assert_write_rejected(vol_dir)
                api.unmount_one(mid, stop_vm=False)
                mid = None
                return f"locked->401->unlocked->mounted (entries={len(items)})"
            finally:
                if mid:
                    try:
                        api.unmount_one(mid, stop_vm=False, force=True)
                    except Exception:
                        pass

        # 6. Physical disk native RO
        def case_physical_disk_ro() -> str:
            if not cfg.physical_disk:
                raise SkipTest("--physical-disk not provided")
            mid: str | None = None
            try:
                mid, entry = api.mount_and_wait(
                    {"target": cfg.physical_disk, "engine": "native", "read_only": True},
                    expect_phases={"mounted", "locked"},
                    timeout=NATIVE_MOUNT_TIMEOUT_SECS,
                )
                display_name = str(entry.get("display_name") or "")
                if display_name.startswith("\\\\.\\") or "\\\\.\\" in display_name:
                    raise AssertionError(
                        f"Physical disk display_name should not contain '\\\\.\\' prefix: {display_name!r}"
                    )

                if cfg.physical_conflict_drive:
                    conflict_root = Path(normalize_drive_root(cfg.physical_conflict_drive))
                    _ = os.listdir(conflict_root)

                skipped_locked = False
                if entry.get("phase") == "locked":
                    code, body = api.post(
                        "/api/v1/unlock",
                        {"mount_id": mid, "skip_locked": True},
                    )
                    if code != 200 or not body.get("unlocked"):
                        raise AssertionError(f"unlock(skip_locked=true) failed ({code}): {body}")
                    skipped_locked = True
                    entry = api.wait_mount_phase(mid, {"mounted"}, timeout=NATIVE_MOUNT_TIMEOUT_SECS)

                vol_dir = pick_primary_volume_dir(entry)
                items = os.listdir(vol_dir)

                if cfg.physical_conflict_drive:
                    conflict_root = Path(normalize_drive_root(cfg.physical_conflict_drive))
                    _ = os.listdir(conflict_root)

                api.unmount_one(mid, stop_vm=False)
                mid = None
                return (
                    f"display_name={display_name!r}, skip_locked={skipped_locked}, "
                    f"entries={len(items)}, conflict_drive_online=ok"
                )
            finally:
                if mid:
                    try:
                        api.unmount_one(mid, stop_vm=False, force=True)
                    except Exception:
                        pass

        runner.run_case("native_ro", "apfs_plain_and_placeholder", case_apfs_plain_and_placeholder)
        runner.run_case(
            "native_ro", "explicit_drive_and_open_folder", case_explicit_drive_and_open_folder
        )
        runner.run_case("native_ro", "apfs_multivol", case_apfs_multivol)
        runner.run_case("native_ro", "hfs_plain", case_hfs_plain)
        runner.run_case("native_ro", "apfs_fv_unlock", case_apfs_fv_ro)
        runner.run_case("native_ro", "physical_disk_ro", case_physical_disk_ro)
    finally:
        runner.set_log_provider(None)
        server.stop()


# ============================================================================
# Shared VM Session Helper (used by vm_rw_fs, vm_snapshots, vm_advanced)
# ============================================================================


class SharedVmContext:
    """Holds a shared WebServerHandle + temporary writable APFS image across VM modules."""

    def __init__(self, cfg: E2EConfig) -> None:
        self.cfg = cfg
        self.server = WebServerHandle(cfg.cli_path, cfg.work_dir, "vm", keep_logs=cfg.keep_vm_logs)
        self.started = False
        self.rw_image: Path | None = None
        self.rw_mount_id: str | None = None
        self.rw_entry: dict[str, Any] | None = None

    def ensure_server(self) -> ApiClient:
        if not self.started:
            self.server.start()
            self.started = True
        return self.server.api

    def ensure_rw_image_copy(self) -> Path:
        if self.rw_image is None or not self.rw_image.is_file():
            src = self.cfg.images_dir / "apfs_plain.img"
            self.rw_image = copy_image_to_work(src, self.cfg.work_dir / "images", "apfs_plain_rw.img")
        return self.rw_image

    def ensure_rw_mounted(self) -> tuple[str, dict[str, Any], Path]:
        api = self.ensure_server()
        if self.rw_mount_id:
            entry = api.find_mount(self.rw_mount_id)
            if entry and entry.get("phase") == "mounted" and entry.get("read_only") is False:
                self.rw_entry = entry
                return self.rw_mount_id, entry, pick_primary_volume_dir(entry)
            self.rw_mount_id = None
            self.rw_entry = None

        img = self.ensure_rw_image_copy()
        mid, entry = api.mount_and_wait(
            {"target": str(img), "engine": "vm", "read_only": False},
            timeout=VM_MOUNT_TIMEOUT_SECS,
        )
        assert entry.get("read_only") is False, f"Expected RW mount, got {entry}"
        self.rw_mount_id = mid
        self.rw_entry = entry
        return mid, entry, pick_primary_volume_dir(entry)

    def close(self) -> None:
        if self.started:
            self.server.stop()
            self.started = False
        self.rw_mount_id = None
        self.rw_entry = None


# ============================================================================
# Module 4: vm_rw_fs
# ============================================================================


def run_module_vm_rw_fs(cfg: E2EConfig, runner: TestRunner, vm_ctx: SharedVmContext) -> None:
    print("\n=== Module: vm_rw_fs ===", flush=True)
    if not cfg.cli_path.is_file():
        runner.record("vm_rw_fs", "setup", "FAIL", 0.0, f"CLI not found: {cfg.cli_path}")
        return

    try:
        api = vm_ctx.ensure_server()
    except Exception as exc:
        runner.record("vm_rw_fs", "server_start", "FAIL", 0.0, str(exc))
        return

    runner.set_log_provider(lambda: vm_ctx.server.read_log_tail(80))
    test_root_name = "__win_e2e_fs__"

    def _get_test_dir() -> Path:
        _, _, vol_dir = vm_ctx.ensure_rw_mounted()
        d = vol_dir / test_root_name
        d.mkdir(parents=True, exist_ok=True)
        return d

    # 1. Mount RW copy (cold boot / fast boot)
    def case_mount_rw() -> str:
        mid, entry, vol_dir = vm_ctx.ensure_rw_mounted()
        _ = os.listdir(vol_dir)
        return f"mount_id={mid}, engine={entry.get('engine')}, mp={entry.get('mount_point')}"

    # 2. Basic RW: small file, Chinese path/name, special chars, 8MiB SHA-256, append/truncate size sync
    def case_basic_rw_and_8mib_sha256() -> str:
        base = _get_test_dir()

        # Small file
        small = base / "small.txt"
        small.write_text("hello anymacfs windows e2e\n", encoding="utf-8")
        assert small.read_text(encoding="utf-8") == "hello anymacfs windows e2e\n"

        # Chinese directory & filename
        zh_dir = base / "中文目录_测试"
        zh_dir.mkdir(exist_ok=True)
        zh_file = zh_dir / "你好世界_文档.txt"
        zh_payload = "中文内容往返校验 UTF-8 OK\n"
        zh_file.write_text(zh_payload, encoding="utf-8")
        assert zh_file.read_text(encoding="utf-8") == zh_payload

        # Special characters filename (valid on Windows & APFS)
        special = base / "sp_@#()[]!+-=.~,;_file.txt"
        special.write_bytes(b"special-chars-ok")
        assert special.read_bytes() == b"special-chars-ok"

        # 8 MiB random data SHA-256 round-trip
        big_size = 8 * 1024 * 1024
        big_data = os.urandom(big_size)
        expected_sha = hashlib.sha256(big_data).hexdigest()
        big_path = base / "random_8mib.bin"
        with open(big_path, "wb") as f:
            f.write(big_data)
            f.flush()
            os.fsync(f.fileno())
        read_back = big_path.read_bytes()
        assert len(read_back) == big_size, f"Size mismatch: {len(read_back)} != {big_size}"
        actual_sha = hashlib.sha256(read_back).hexdigest()
        assert actual_sha == expected_sha, f"SHA-256 mismatch: {actual_sha} != {expected_sha}"
        big_path.unlink()

        # Append & truncate size consistency between os.scandir and os.stat
        sz_file = base / "append_trunc.bin"
        sz_file.write_bytes(b"A" * 4096)
        with open(sz_file, "ab") as f:
            f.write(b"B" * 2048)
            f.flush()
        assert sz_file.stat().st_size == 6144
        scandir_size = next(e.stat().st_size for e in os.scandir(base) if e.name == sz_file.name)
        assert scandir_size == 6144, f"scandir size {scandir_size} != 6144 after append"

        with open(sz_file, "r+b") as f:
            f.truncate(1234)
            f.flush()
        assert sz_file.stat().st_size == 1234
        scandir_size2 = next(e.stat().st_size for e in os.scandir(base) if e.name == sz_file.name)
        assert scandir_size2 == 1234, f"scandir size {scandir_size2} != 1234 after truncate"
        sz_file.unlink()
        return f"small+zh+special+8MiB({expected_sha[:12]})+append/trunc ok"

    # 3. Deferred creation / external materialization before close regression (20 open files)
    def case_deferred_create_materialize_close() -> str:
        base = _get_test_dir() / "deferred_20"
        base.mkdir(exist_ok=True)
        handles: list[tuple[Path, Any, bytes]] = []
        stop_lister = threading.Event()
        lister_errors: list[BaseException] = []

        def _dir_lister() -> None:
            while not stop_lister.is_set():
                try:
                    _ = [e.stat().st_size for e in os.scandir(base)]
                except BaseException as exc:
                    lister_errors.append(exc)
                    return
                time.sleep(0.02)

        lister_thread = threading.Thread(target=_dir_lister, daemon=True)
        try:
            for i in range(20):
                p = base / f"defer_{i:02d}.dat"
                payload = f"deferred-payload-{i:02d}-".encode("utf-8") + os.urandom(512)
                f = open(p, "wb")
                f.write(payload)
                handles.append((p, f, payload))

            lister_thread.start()
            # Flush & fsync all open handles while concurrent dir listing runs
            for _, f, _ in handles:
                f.flush()
                os.fsync(f.fileno())
            _ = list(os.scandir(base))
            stop_lister.set()
            lister_thread.join(timeout=5.0)
            if lister_errors:
                raise AssertionError(f"Concurrent dir listing failed: {lister_errors[0]}")

            # Close all handles
            for _, f, _ in handles:
                f.close()
            handles_closed = True
        finally:
            stop_lister.set()
            if lister_thread.is_alive():
                lister_thread.join(timeout=5.0)
            for _, f, _ in handles:
                if not f.closed:
                    try:
                        f.close()
                    except Exception:
                        pass

        assert handles_closed
        # Re-read every single file and verify exact bytes
        for p, _, expected in handles:
            actual = p.read_bytes()
            if actual != expected:
                raise AssertionError(
                    f"Data mismatch in {p.name}: len {len(actual)} vs {len(expected)}"
                )
            p.unlink()
        return "20 open files materialized + concurrent scandir + verified"

    # 4. SetBasicInfo explicit mtime preservation regression (Win32 SetFileTime)
    def case_set_basic_info_mtime_preserved() -> str:
        base = _get_test_dir()
        target_dt = datetime(2021, 6, 15, 12, 0, 0, tzinfo=timezone.utc)
        target_ts = target_dt.timestamp()
        p = base / "mtime_probe_2021.txt"
        win32_write_and_set_mtime(p, b"explicit-mtime-2021-06-15", target_ts)

        st = os.stat(p)
        diff = abs(st.st_mtime - target_ts)
        got_dt = datetime.fromtimestamp(st.st_mtime, tz=timezone.utc)
        p.unlink(missing_ok=True)
        if diff > 60.0:
            raise AssertionError(
                f"mtime was NOT preserved after CloseHandle! expected={target_dt.isoformat()}, "
                f"got={got_dt.isoformat()} (diff={diff:.1f}s)"
            )
        return f"preserved mtime={got_dt.strftime('%Y-%m-%d %H:%M:%S UTC')} (diff={diff:.2f}s)"

    # 5. On-disk true case query (FindFirstFileW) + case-only rename + overwrite rename
    def case_true_case_and_rename() -> str:
        base = _get_test_dir() / "case_probe"
        base.mkdir(exist_ok=True)
        upper_p = base / "CaseProbeFile.txt"
        lower_p = base / "caseprobefile.txt"
        for p in (upper_p, lower_p):
            if p.exists():
                p.unlink()

        upper_p.write_text("case-preserve-body", encoding="utf-8")
        found_name = win32_find_first_filename(lower_p)
        if found_name != "CaseProbeFile.txt":
            raise AssertionError(
                f"FindFirstFileW(lowercase) returned {found_name!r}, expected 'CaseProbeFile.txt'"
            )

        # Case-only rename: CaseProbeFile.txt -> caseprobefile.txt
        os.replace(upper_p, lower_p)
        renamed_name = win32_find_first_filename(upper_p)
        if renamed_name != "caseprobefile.txt":
            raise AssertionError(
                f"After case-only rename, FindFirstFileW returned {renamed_name!r}, expected 'caseprobefile.txt'"
            )
        assert lower_p.read_text(encoding="utf-8") == "case-preserve-body"
        lower_p.unlink()

        # Overwrite rename
        src = base / "rename_src.txt"
        dst = base / "rename_dst.txt"
        src.write_text("new-content-overwrite", encoding="utf-8")
        dst.write_text("old-content-overwrite", encoding="utf-8")
        os.replace(src, dst)
        assert not src.exists(), "rename_src.txt still exists after overwrite rename"
        assert dst.read_text(encoding="utf-8") == "new-content-overwrite"
        dst.unlink()
        return "FindFirstFileW true-case + case-only rename + overwrite rename ok"

    # 6. Reserved device name boundaries (console.txt, COM10.txt)
    def case_reserved_name_boundaries() -> str:
        base = _get_test_dir() / "reserved_names"
        base.mkdir(exist_ok=True)
        names = ("console.txt", "COM10.txt")
        for name in names:
            p = base / name
            payload = f"boundary-{name}".encode("utf-8")
            p.write_bytes(payload)
            assert p.read_bytes() == payload
            p.unlink()
            assert not p.exists()
        return f"tested {', '.join(names)}"

    # 7. Concurrent 6-thread create/write/verify/delete
    def case_concurrent_6_threads() -> str:
        base = _get_test_dir() / "concurrent_6t"
        base.mkdir(exist_ok=True)
        files_per_thread = 12

        def _worker(tid: int) -> int:
            for i in range(files_per_thread):
                p = base / f"t{tid}_f{i:02d}.bin"
                data = f"worker={tid}:iter={i}:".encode("utf-8") + os.urandom(4096)
                p.write_bytes(data)
                got = p.read_bytes()
                if got != data:
                    raise AssertionError(f"Thread {tid} file {i} content mismatch")
                p.unlink()
            return files_per_thread

        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            futs = [pool.submit(_worker, tid) for tid in range(6)]
            total = sum(f.result() for f in futs)
        return f"6 threads x {files_per_thread} files ({total} ops), 0 errors"

    # 8. VM read-only protection
    def case_vm_ro_protection() -> str:
        ro_src = cfg.images_dir / "apfs_multivol.img"
        if not ro_src.is_file():
            ro_src = cfg.images_dir / "hfs_plain.img"
        if not ro_src.is_file():
            # Fall back to a separate copy of apfs_plain.img so target path is distinct from RW copy
            ro_src = copy_image_to_work(
                cfg.images_dir / "apfs_plain.img",
                cfg.work_dir / "images",
                "apfs_plain_vm_ro.img",
            )
        mid: str | None = None
        try:
            mid, entry = api.mount_and_wait(
                {"target": str(ro_src), "engine": "vm", "read_only": True},
                timeout=VM_MOUNT_TIMEOUT_SECS,
            )
            assert entry.get("read_only") is True, f"Expected read_only=True: {entry}"
            vol_dir = pick_primary_volume_dir(entry)
            _ = os.listdir(vol_dir)
            assert_write_rejected(vol_dir)
            api.unmount_one(mid, stop_vm=False)
            mid = None
            return f"image={ro_src.name}, VM RO write rejected"
        finally:
            if mid:
                try:
                    api.unmount_one(mid, stop_vm=False, force=True)
                except Exception:
                    pass

    runner.run_case("vm_rw_fs", "mount_rw_copy", case_mount_rw)
    runner.run_case("vm_rw_fs", "basic_rw_and_8mib_sha256", case_basic_rw_and_8mib_sha256)
    runner.run_case(
        "vm_rw_fs", "deferred_create_materialize_close", case_deferred_create_materialize_close
    )
    runner.run_case(
        "vm_rw_fs", "set_basic_info_mtime_preserved", case_set_basic_info_mtime_preserved
    )
    runner.run_case("vm_rw_fs", "true_case_and_rename", case_true_case_and_rename)
    runner.run_case("vm_rw_fs", "reserved_name_boundaries", case_reserved_name_boundaries)
    runner.run_case("vm_rw_fs", "concurrent_6_threads", case_concurrent_6_threads)
    runner.run_case("vm_rw_fs", "vm_ro_protection", case_vm_ro_protection)


# ============================================================================
# Module 5: vm_snapshots
# ============================================================================


def run_module_vm_snapshots(cfg: E2EConfig, runner: TestRunner, vm_ctx: SharedVmContext) -> None:
    print("\n=== Module: vm_snapshots ===", flush=True)
    if not cfg.cli_path.is_file():
        runner.record("vm_snapshots", "setup", "FAIL", 0.0, f"CLI not found: {cfg.cli_path}")
        return

    try:
        api = vm_ctx.ensure_server()
    except Exception as exc:
        runner.record("vm_snapshots", "server_start", "FAIL", 0.0, str(exc))
        return

    runner.set_log_provider(lambda: vm_ctx.server.read_log_tail(80))
    snap_name = f"e2e-snap-{int(time.time())}"

    # 1. Snapshot time-travel: v1 -> create snap -> v2 -> mount snap (RO, v1) -> back to live (RW, v2)
    def case_snapshot_time_travel() -> str:
        _, entry, vol_dir = vm_ctx.ensure_rw_mounted()
        dev = pick_apfs_device_from_entry(entry)

        snap_file = vol_dir / "snap_test.txt"
        snap_file.write_text("v1-in-snapshot", encoding="utf-8")
        # Flush to disk before taking snapshot
        with open(snap_file, "rb") as f:
            assert f.read() == b"v1-in-snapshot"

        c_code, c_body = api.post(
            "/api/v1/snapshots/create",
            {"device": dev, "snapshot_name": snap_name},
            timeout=60.0,
        )
        if c_code != 200 or not c_body.get("created"):
            raise AssertionError(f"POST /api/v1/snapshots/create failed ({c_code}): {c_body}")

        # Modify live volume to v2
        snap_file.write_text("v2-live-after-snap", encoding="utf-8")
        assert snap_file.read_text(encoding="utf-8") == "v2-live-after-snap"

        # List snapshots and verify snap_name exists
        q_dev = urllib.parse.quote(dev, safe="")
        l_code, l_body = api.get(f"/api/v1/snapshots?device={q_dev}", timeout=30.0)
        if l_code != 200:
            raise AssertionError(f"GET /api/v1/snapshots failed ({l_code}): {l_body}")
        names = [str(s.get("name", "")) for s in (l_body.get("snapshots") or [])]
        if snap_name not in names:
            raise AssertionError(f"Snapshot {snap_name!r} not found in list: {names}")

        # Mount snapshot read-only
        m_code, m_body = api.post(
            "/api/v1/snapshots/mount",
            {"device": dev, "snapshot_name": snap_name},
            timeout=60.0,
        )
        if m_code not in (200, 202):
            raise AssertionError(f"POST /api/v1/snapshots/mount failed ({m_code}): {m_body}")
        snap_mid = str(m_body.get("mount_id") or "")
        snap_entry = api.wait_mount_phase(snap_mid, {"mounted"}, timeout=SNAPSHOT_SWITCH_TIMEOUT_SECS)
        vm_ctx.rw_mount_id = snap_mid
        vm_ctx.rw_entry = snap_entry

        assert snap_entry.get("read_only") is True, f"Snapshot mount must be RO: {snap_entry}"
        assert snap_entry.get("active_snapshot") == snap_name
        snap_vol_dir = pick_primary_volume_dir(snap_entry)
        got_v1 = (snap_vol_dir / "snap_test.txt").read_text(encoding="utf-8")
        if got_v1 != "v1-in-snapshot":
            raise AssertionError(f"Expected 'v1-in-snapshot' in snapshot, got {got_v1!r}")
        assert_write_rejected(snap_vol_dir)

        # Switch back to live volume (snapshot_name: None)
        snap_dev = pick_apfs_device_from_entry(snap_entry)
        b_code, b_body = api.post(
            "/api/v1/snapshots/mount",
            {"device": snap_dev, "snapshot_name": None},
            timeout=60.0,
        )
        if b_code not in (200, 202):
            raise AssertionError(f"Switch back to live failed ({b_code}): {b_body}")
        live_mid = str(b_body.get("mount_id") or "")
        live_entry = api.wait_mount_phase(live_mid, {"mounted"}, timeout=SNAPSHOT_SWITCH_TIMEOUT_SECS)
        vm_ctx.rw_mount_id = live_mid
        vm_ctx.rw_entry = live_entry

        assert live_entry.get("read_only") is False, f"Live mount should be RW again: {live_entry}"
        assert live_entry.get("active_snapshot") is None
        live_vol_dir = pick_primary_volume_dir(live_entry)
        got_v2 = (live_vol_dir / "snap_test.txt").read_text(encoding="utf-8")
        if got_v2 != "v2-live-after-snap":
            raise AssertionError(f"Expected 'v2-live-after-snap' on live volume, got {got_v2!r}")
        # Verify writable again
        live_probe = live_vol_dir / "snap_live_rw_check.txt"
        live_probe.write_text("live-rw-ok", encoding="utf-8")
        assert live_probe.read_text(encoding="utf-8") == "live-rw-ok"
        live_probe.unlink()
        return f"snapshot={snap_name}: v1(RO) <-> v2(RW) verified"

    # 2. RO session -> switch to snapshot -> switch back to live MUST preserve read_only=True
    def case_ro_switch_back_preserves_ro() -> str:
        img = vm_ctx.ensure_rw_image_copy()
        if vm_ctx.rw_mount_id:
            api.unmount_one(vm_ctx.rw_mount_id, stop_vm=False)
            vm_ctx.rw_mount_id = None
            vm_ctx.rw_entry = None

        ro_mid: str | None = None
        try:
            ro_mid, ro_entry = api.mount_and_wait(
                {"target": str(img), "engine": "vm", "read_only": True},
                timeout=SNAPSHOT_SWITCH_TIMEOUT_SECS,
            )
            assert ro_entry.get("read_only") is True
            dev = pick_apfs_device_from_entry(ro_entry)

            # Confirm our snapshot exists on this copy (create if module ran standalone without case 1)
            q_dev = urllib.parse.quote(dev, safe="")
            l_code, l_body = api.get(f"/api/v1/snapshots?device={q_dev}", timeout=30.0)
            snaps = [str(s.get("name", "")) for s in (l_body.get("snapshots") or [])] if l_code == 200 else []
            chosen_snap = snap_name if snap_name in snaps else (snaps[0] if snaps else None)
            if not chosen_snap:
                raise AssertionError(f"No snapshot available for RO switch-back regression: {l_body}")

            # Switch RO session to snapshot
            s_code, s_body = api.post(
                "/api/v1/snapshots/mount",
                {"device": dev, "snapshot_name": chosen_snap},
                timeout=60.0,
            )
            if s_code not in (200, 202):
                raise AssertionError(f"RO -> snapshot mount failed ({s_code}): {s_body}")
            ro_mid = str(s_body.get("mount_id") or "")
            snap_entry = api.wait_mount_phase(ro_mid, {"mounted"}, timeout=SNAPSHOT_SWITCH_TIMEOUT_SECS)
            assert snap_entry.get("read_only") is True

            # Switch back to live (snapshot_name: None) -> MUST stay read_only=True!
            snap_dev = pick_apfs_device_from_entry(snap_entry)
            b_code, b_body = api.post(
                "/api/v1/snapshots/mount",
                {"device": snap_dev, "snapshot_name": None},
                timeout=60.0,
            )
            if b_code not in (200, 202):
                raise AssertionError(f"Snapshot -> RO live switch failed ({b_code}): {b_body}")
            ro_mid = str(b_body.get("mount_id") or "")
            back_entry = api.wait_mount_phase(ro_mid, {"mounted"}, timeout=SNAPSHOT_SWITCH_TIMEOUT_SECS)

            if back_entry.get("read_only") is not True:
                raise AssertionError(
                    f"REGRESSION: RO session silently became RW after snapshot switch-back! {back_entry}"
                )
            back_dir = pick_primary_volume_dir(back_entry)
            assert_write_rejected(back_dir)

            api.unmount_one(ro_mid, stop_vm=False)
            ro_mid = None
            return f"RO -> snapshot({chosen_snap}) -> live preserved read_only=True"
        finally:
            if ro_mid:
                try:
                    api.unmount_one(ro_mid, stop_vm=False, force=True)
                except Exception:
                    pass

    runner.run_case("vm_snapshots", "snapshot_time_travel", case_snapshot_time_travel)
    runner.run_case(
        "vm_snapshots", "ro_switch_back_preserves_ro", case_ro_switch_back_preserves_ro
    )


# ============================================================================
# Module 6: vm_advanced
# ============================================================================


def run_module_vm_advanced(cfg: E2EConfig, runner: TestRunner, vm_ctx: SharedVmContext) -> None:
    print("\n=== Module: vm_advanced ===", flush=True)
    if not cfg.cli_path.is_file():
        runner.record("vm_advanced", "setup", "FAIL", 0.0, f"CLI not found: {cfg.cli_path}")
        return

    try:
        api = vm_ctx.ensure_server()
    except Exception as exc:
        runner.record("vm_advanced", "server_start", "FAIL", 0.0, str(exc))
        return

    runner.set_log_provider(lambda: vm_ctx.server.read_log_tail(80))

    # 1. FileVault hot-mount inside shared VM
    def case_vm_filevault_hotplug() -> str:
        fv_src = cfg.images_dir / "apfs_fv.img"
        if not fv_src.is_file():
            raise SkipTest(f"Missing image: {fv_src}")
        # Ensure VM is up with primary RW disk first
        vm_ctx.ensure_rw_mounted()
        fv_copy = copy_image_to_work(fv_src, cfg.work_dir / "images", "apfs_fv_vm.img")

        mid: str | None = None
        try:
            mid, locked_entry = api.mount_and_wait(
                {"target": str(fv_copy), "engine": "vm", "read_only": False},
                expect_phases={"locked"},
                timeout=VM_MOUNT_TIMEOUT_SECS,
            )
            locked_devs = locked_entry.get("locked_devices") or []
            if not locked_devs:
                raise AssertionError(f"Expected locked_devices in VM FV mount: {locked_entry}")
            dev = str(locked_devs[0])

            bad_code, bad_body = api.post(
                "/api/v1/unlock",
                {"mount_id": mid, "device": dev, "passphrase": "wrong-vm-fv-pass-999"},
            )
            if bad_code != 401:
                raise AssertionError(f"Expected 401 on wrong FV passphrase, got {bad_code}: {bad_body}")

            ok_code, ok_body = api.post(
                "/api/v1/unlock",
                {"mount_id": mid, "device": dev, "passphrase": cfg.fv_passphrase},
            )
            if ok_code != 200 or not ok_body.get("unlocked"):
                raise AssertionError(f"Expected 200 unlocked=true, got {ok_code}: {ok_body}")

            mounted_entry = api.wait_mount_phase(mid, {"mounted"}, timeout=VM_MOUNT_TIMEOUT_SECS)
            vol_dir = pick_primary_volume_dir(mounted_entry)
            _ = os.listdir(vol_dir)
            if not mounted_entry.get("read_only"):
                probe = vol_dir / "fv_vm_rw_probe.txt"
                probe.write_text("fv-rw-ok", encoding="utf-8")
                assert probe.read_text(encoding="utf-8") == "fv-rw-ok"
                probe.unlink()
            api.unmount_one(mid, stop_vm=False)
            mid = None
            return "VM FV hot-mount: locked -> 401 -> unlocked -> RW verified"
        finally:
            if mid:
                try:
                    api.unmount_one(mid, stop_vm=False, force=True)
                except Exception:
                    pass

    # 2. Multi-disk parallel mount + resource sampling + usage + logs + idle settings
    def case_multidisk_and_observability() -> str:
        rw_mid, _, rw_dir = vm_ctx.ensure_rw_mounted()
        multi_src = cfg.images_dir / "apfs_multivol.img"
        ro_mid: str | None = None
        try:
            if multi_src.is_file():
                ro_mid, ro_entry = api.mount_and_wait(
                    {"target": str(multi_src), "engine": "vm", "read_only": True},
                    timeout=VM_MOUNT_TIMEOUT_SECS,
                )
                for d in resolve_volume_dirs(ro_entry):
                    _ = os.listdir(d)
                st_multi = api.status()
                mounted_ids = [m["mount_id"] for m in (st_multi.get("mounts") or []) if m.get("phase") == "mounted"]
                if rw_mid not in mounted_ids or ro_mid not in mounted_ids:
                    raise AssertionError(f"Expected both disks mounted concurrently, got {mounted_ids}")

            # Verify Windows QEMU child process resource sampling in /api/v1/status
            # Give sampler a moment to refresh (>400ms MIN_SAMPLE_INTERVAL)
            time.sleep(0.6)
            st = api.status()
            res = st.get("resources") or {}
            if res.get("vm_running") is not True:
                raise AssertionError(f"Expected resources.vm_running == True, got {res}")
            mem_total = int(res.get("memory_total_bytes") or 0)
            mem_rss = int(res.get("memory_rss_bytes") or 0)
            if mem_total <= 0:
                raise AssertionError(f"Expected resources.memory_total_bytes > 0, got {res}")
            if mem_rss <= 0:
                raise AssertionError(f"Expected resources.memory_rss_bytes > 0, got {res}")

            # Verify GET /api/v1/usage has Windows hints and no Linux-only strings
            u_code, usage = api.get("/api/v1/usage")
            if u_code != 200:
                raise AssertionError(f"GET /api/v1/usage failed ({u_code}): {usage}")
            usage_blob = json.dumps(usage, ensure_ascii=False)
            # summary_zh/summary_en and commands must not contain Linux ls -la or FUSE3
            # (note: notes_zh/en explicitly says "无需 Linux FUSE3" / "without Linux FUSE3", so check summary & commands)
            summary_and_cmds = (
                str(usage.get("summary_zh", ""))
                + " "
                + str(usage.get("summary_en", ""))
                + " "
                + json.dumps(usage.get("commands", []), ensure_ascii=False)
            )
            if "FUSE3" in summary_and_cmds or "ls -la" in usage_blob:
                raise AssertionError(f"GET /api/v1/usage leaked Linux instructions: {usage}")
            if "WinFsp" not in usage_blob or "dir " not in usage_blob:
                raise AssertionError(f"GET /api/v1/usage missing Windows hints: {usage}")

            # Verify GET /api/v1/logs?tail=50
            lg_code, logs = api.get("/api/v1/logs?tail=50")
            if lg_code != 200 or not isinstance(logs.get("lines"), list) or len(logs["lines"]) == 0:
                raise AssertionError(f"GET /api/v1/logs?tail=50 invalid: ({lg_code}) {logs}")

            # Verify GET/POST /api/v1/settings/idle
            s_code, idle_get = api.get("/api/v1/settings/idle")
            if s_code != 200 or not idle_get.get("ok"):
                raise AssertionError(f"GET /api/v1/settings/idle failed: ({s_code}) {idle_get}")
            orig_secs = int(idle_get.get("idle_timeout_secs", 300))
            new_secs = 600 if orig_secs != 600 else 450
            p_code, idle_post = api.post("/api/v1/settings/idle", {"idle_timeout_secs": new_secs})
            if p_code != 200 or int(idle_post.get("idle_timeout_secs", -1)) != new_secs:
                raise AssertionError(f"POST /api/v1/settings/idle failed: ({p_code}) {idle_post}")
            _, idle_verify = api.get("/api/v1/settings/idle")
            assert int(idle_verify.get("idle_timeout_secs", -1)) == new_secs
            api.post("/api/v1/settings/idle", {"idle_timeout_secs": orig_secs})

            # Write a persistence marker for the upcoming sleep/wake test
            (rw_dir / "wake_persist_marker.txt").write_text("persist-across-sleep-wake", encoding="utf-8")

            if ro_mid:
                api.unmount_one(ro_mid, stop_vm=False)
                ro_mid = None

            return (
                f"vm_running=True, rss={mem_rss // (1024 * 1024)}MiB, "
                f"total_mem={mem_total // (1024 * 1024)}MiB, logs={len(logs['lines'])}, usage=WinFsp"
            )
        finally:
            if ro_mid:
                try:
                    api.unmount_one(ro_mid, stop_vm=False, force=True)
                except Exception:
                    pass

    # 3. GET /api/v1/mount/busy detection
    def case_mount_busy_detection() -> str:
        rw_mid, _, rw_dir = vm_ctx.ensure_rw_mounted()
        sub_dir = rw_dir / "__busy_probe__"
        sub_dir.mkdir(exist_ok=True)
        busy_file = sub_dir / "held_open.dat"
        busy_file.write_bytes(b"busy-process-check")

        with open(busy_file, "r+b") as held_fp:
            held_fp.seek(0)
            _ = held_fp.read(4)
            q_mid = urllib.parse.quote(rw_mid, safe="")
            code, body = api.get(f"/api/v1/mount/busy?mount_id={q_mid}", timeout=30.0)
            if code != 200 or not body.get("ok"):
                raise AssertionError(f"GET /api/v1/mount/busy failed ({code}): {body}")
            procs = body.get("busy_processes") or []
            if not body.get("busy") or len(procs) == 0:
                raise AssertionError(
                    f"Expected /api/v1/mount/busy to detect held file handle, got {body}"
                )
            detected_count = len(procs)

        # After closing handle, busy list should clear
        deadline = time.monotonic() + 5.0
        cleared = False
        last_body: dict[str, Any] = {}
        while time.monotonic() < deadline:
            q_mid = urllib.parse.quote(rw_mid, safe="")
            code, last_body = api.get(f"/api/v1/mount/busy?mount_id={q_mid}", timeout=30.0)
            if code == 200 and not last_body.get("busy") and len(last_body.get("busy_processes") or []) == 0:
                cleared = True
                break
            time.sleep(0.3)

        busy_file.unlink(missing_ok=True)
        if not cleared:
            raise AssertionError(f"Busy process list did not clear after closing handle: {last_body}")
        return f"detected={detected_count} proc(s) while open, cleared after close"

    # 4. POST /api/v1/idle/sleep + concurrent POST /api/v1/wake anti-reentrancy + safe shutdown
    def case_idle_sleep_and_concurrent_wake() -> str:
        _, _, rw_dir = vm_ctx.ensure_rw_mounted()
        marker = rw_dir / "wake_persist_marker.txt"
        marker.write_text("persist-across-sleep-wake", encoding="utf-8")

        sl_code, sl_body = api.post("/api/v1/idle/sleep", {}, timeout=90.0)
        if sl_code != 200 or not sl_body.get("ok"):
            raise AssertionError(f"POST /api/v1/idle/sleep failed ({sl_code}): {sl_body}")

        st_slept = api.status()
        if st_slept.get("auto_slept") is not True:
            raise AssertionError(f"Expected auto_slept == True after sleep, got {st_slept}")

        # Fire two concurrent POST /api/v1/wake requests using a Barrier
        barrier = threading.Barrier(2)
        results: list[tuple[int, dict[str, Any]]] = []
        lock = threading.Lock()

        def _call_wake() -> None:
            barrier.wait(timeout=10.0)
            res = api.post("/api/v1/wake", {}, timeout=60.0)
            with lock:
                results.append(res)

        t1 = threading.Thread(target=_call_wake)
        t2 = threading.Thread(target=_call_wake)
        t1.start()
        t2.start()
        t1.join(timeout=65.0)
        t2.join(timeout=65.0)

        if len(results) != 2:
            raise AssertionError(f"Expected 2 wake responses, got {results}")

        codes = sorted(r[0] for r in results)
        accepted = [r for r in results if r[0] in (200, 202)]
        conflicts = [r for r in results if r[0] == 409]
        if len(accepted) != 1 or len(conflicts) != 1:
            raise AssertionError(
                f"Concurrent wake anti-reentrancy failed: expected one 200/202 and one 409, got {results}"
            )

        wake_mid = str(accepted[0][1].get("mount_id") or "")
        if not wake_mid:
            raise AssertionError(f"Wake response missing mount_id: {accepted[0][1]}")
        woke_entry = api.wait_mount_phase(wake_mid, {"mounted"}, timeout=VM_MOUNT_TIMEOUT_SECS)
        vm_ctx.rw_mount_id = wake_mid
        vm_ctx.rw_entry = woke_entry

        woke_dir = pick_primary_volume_dir(woke_entry)
        got_marker = (woke_dir / "wake_persist_marker.txt").read_text(encoding="utf-8")
        if got_marker != "persist-across-sleep-wake":
            raise AssertionError(f"Persistence marker mismatch after wake: {got_marker!r}")

        # Clean unmount all and stop VM
        um_code, um_body = api.unmount_all(stop_vm=True, force=False, timeout=90.0)
        if um_code != 200 or not um_body.get("ok"):
            raise AssertionError(f"Final unmount(stop_vm=True) failed ({um_code}): {um_body}")
        vm_ctx.rw_mount_id = None
        vm_ctx.rw_entry = None
        return f"sleep->concurrent wake({codes})->mounted->data intact->VM stopped"

    # 5. Per-volume dynamic RO <-> RW toggle isolation on apfs_multivol.img
    def case_per_volume_access_toggle() -> str:
        multi_src = cfg.images_dir / "apfs_multivol.img"
        if not multi_src.is_file():
            raise SkipTest(f"Missing image: {multi_src}")
        multi_copy = copy_image_to_work(
            multi_src, cfg.work_dir / "images", "apfs_multivol_rw_access.img"
        )
        mid: str | None = None
        try:
            mid, entry = api.mount_and_wait(
                {"target": str(multi_copy), "engine": "vm", "read_only": False},
                timeout=VM_MOUNT_TIMEOUT_SECS,
            )
            vols = entry.get("volumes") or []
            if len(vols) < 2:
                raise AssertionError(f"Expected >=2 volumes in apfs_multivol.img, got {vols}")
            vol_a, vol_b = vols[0], vols[1]
            for v in (vol_a, vol_b):
                if v.get("read_only") is not False:
                    raise AssertionError(f"Expected initial RW volume: {v}")
                if v.get("can_toggle_read_only") is not True:
                    raise AssertionError(f"Expected can_toggle_read_only=True in VM RW mode: {v}")

            # Toggle vol_a -> RO, confirm vol_a rejects writes while vol_b stays writable
            ro_code, ro_body = api.post(
                "/api/v1/volumes/access",
                {
                    "mount_id": mid,
                    "vol_id": vol_a.get("vol_id"),
                    "device": vol_a.get("dev"),
                    "read_only": True,
                },
            )
            if ro_code != 200 or not ro_body.get("ok") or ro_body.get("read_only") is not True:
                raise AssertionError(
                    f"Failed toggling vol_a to RO ({ro_code}): {ro_body}"
                )

            refreshed = api.find_mount(mid)
            assert refreshed is not None
            rvols = refreshed.get("volumes") or []
            ra = next(v for v in rvols if v.get("vol_id") == vol_a.get("vol_id"))
            rb = next(v for v in rvols if v.get("vol_id") == vol_b.get("vol_id"))
            if ra.get("read_only") is not True or rb.get("read_only") is not False:
                raise AssertionError(f"Expected vol_a=RO, vol_b=RW after toggle, got {rvols}")

            dir_a = resolve_single_volume_dir(refreshed, ra)
            dir_b = resolve_single_volume_dir(refreshed, rb)
            assert_write_rejected(dir_a)
            probe_b = dir_b / "__e2e_vol_b_rw_ok.tmp"
            probe_b.write_bytes(b"vol-b-still-rw")
            assert probe_b.read_bytes() == b"vol-b-still-rw"
            probe_b.unlink()

            # Toggle vol_a back -> RW, confirm writes succeed again
            rw_code, rw_body = api.post(
                "/api/v1/volumes/access",
                {
                    "mount_id": mid,
                    "vol_id": vol_a.get("vol_id"),
                    "device": vol_a.get("dev"),
                    "read_only": False,
                },
            )
            if rw_code != 200 or not rw_body.get("ok") or rw_body.get("read_only") is not False:
                raise AssertionError(
                    f"Failed toggling vol_a back to RW ({rw_code}): {rw_body}"
                )
            probe_a = dir_a / "__e2e_vol_a_rw_restored.tmp"
            probe_a.write_bytes(b"vol-a-rw-restored")
            assert probe_a.read_bytes() == b"vol-a-rw-restored"
            probe_a.unlink()

            api.unmount_one(mid, stop_vm=False)
            mid = None
            return f"vol_a({vol_a.get('dev')}) RW->RO(vol_b RW)->RW verified"
        finally:
            if mid:
                try:
                    api.unmount_one(mid, stop_vm=False, force=True)
                except Exception:
                    pass

    # 6. Online fsck verify + repair confirm guard + offline repair + remount data integrity
    def case_fsck_verify_and_repair() -> str:
        rw_mid, entry, vol_dir = vm_ctx.ensure_rw_mounted()
        dev = pick_apfs_device_from_entry(entry)

        sentinel_name = "__e2e_fsck_sentinel.bin"
        sentinel_data = b"anymacfs-fsck-sentinel-" + os.urandom(65536)
        sentinel_path = vol_dir / sentinel_name
        with open(sentinel_path, "wb") as f:
            f.write(sentinel_data)
            f.flush()
            os.fsync(f.fileno())

        # 1. Online read-only verify (repair=false)
        v_code, v_body = api.post(
            "/api/v1/fsck",
            {"mount_id": rw_mid, "device": dev, "repair": False},
            timeout=240.0,
        )
        if v_code != 200 or not v_body.get("ok"):
            raise AssertionError(f"POST /api/v1/fsck verify failed ({v_code}): {v_body}")
        if v_body.get("mode") != "verify" or v_body.get("clean") is not True:
            raise AssertionError(f"Expected mode=verify & clean=True, got {v_body}")

        # 2. Offline repair without confirm=true MUST be rejected with 400
        nc_code, nc_body = api.post(
            "/api/v1/fsck",
            {"mount_id": rw_mid, "device": dev, "repair": True, "confirm": False},
            timeout=60.0,
        )
        if nc_code != 400:
            raise AssertionError(
                f"Expected 400 when repair=true & confirm=false, got {nc_code}: {nc_body}"
            )

        # 3. Offline safe repair (repair=true, confirm=true): unmount -> repair -> auto-remount
        r_code, r_body = api.post(
            "/api/v1/fsck",
            {"mount_id": rw_mid, "device": dev, "repair": True, "confirm": True},
            timeout=360.0,
        )
        if r_code != 200 or not r_body.get("ok"):
            raise AssertionError(f"POST /api/v1/fsck repair failed ({r_code}): {r_body}")
        if r_body.get("mode") != "repair" or r_body.get("remounted") is not True:
            raise AssertionError(f"Expected mode=repair & remounted=True, got {r_body}")

        # Wait for remounted session to reach mounted phase and verify sentinel byte-for-byte
        remounted_entry = api.wait_mount_phase(rw_mid, {"mounted"}, timeout=VM_MOUNT_TIMEOUT_SECS)
        vm_ctx.rw_mount_id = rw_mid
        vm_ctx.rw_entry = remounted_entry
        new_vol_dir = pick_primary_volume_dir(remounted_entry)
        got_bytes = (new_vol_dir / sentinel_name).read_bytes()
        if got_bytes != sentinel_data:
            raise AssertionError(
                f"Sentinel bytes mismatch after fsck repair+remount: "
                f"len {len(got_bytes)} vs {len(sentinel_data)}"
            )
        (new_vol_dir / sentinel_name).unlink(missing_ok=True)
        return (
            f"verify(clean=True) -> confirm=false(400) -> "
            f"repair(remounted=True, sentinel={len(sentinel_data)}B intact)"
        )

    # 7. Time Machine APFS snapshot timeline parsing + read-only time-point mount
    def case_timemachine_timeline() -> str:
        rw_mid, entry, vol_dir = vm_ctx.ensure_rw_mounted()
        dev = pick_apfs_device_from_entry(entry)

        tm_sentinel_name = "__e2e_tm_sentinel.txt"
        tm_sentinel_text = "anymacfs-timemachine-timeline-sentinel-2026-12-28"
        tm_sentinel_path = vol_dir / tm_sentinel_name
        with open(tm_sentinel_path, "wb") as f:
            f.write(tm_sentinel_text.encode("utf-8"))
            f.flush()
            os.fsync(f.fileno())

        tm_snap = "com.apple.TimeMachine.2026-12-28-143015.backup"
        c_code, c_body = api.post(
            "/api/v1/snapshots/create",
            {"device": dev, "snapshot_name": tm_snap},
            timeout=60.0,
        )
        if c_code != 200 or not c_body.get("created"):
            raise AssertionError(f"POST /api/v1/snapshots/create({tm_snap}) failed ({c_code}): {c_body}")

        q_mid = urllib.parse.quote(rw_mid, safe="")
        q_dev = urllib.parse.quote(dev, safe="")
        t_code, t_body = api.get(
            f"/api/v1/timemachine/timeline?mount_id={q_mid}&device={q_dev}",
            timeout=30.0,
        )
        if t_code != 200 or not t_body.get("ok"):
            raise AssertionError(f"GET /api/v1/timemachine/timeline failed ({t_code}): {t_body}")
        if t_body.get("is_time_machine_volume") is not True:
            raise AssertionError(f"Expected is_time_machine_volume=True: {t_body}")
        if t_body.get("format") != "apfs_snapshots":
            raise AssertionError(f"Expected format='apfs_snapshots': {t_body}")

        entries = t_body.get("entries") or []
        matched = next((e for e in entries if e.get("snapshot_name") == tm_snap), None)
        if matched is None:
            raise AssertionError(f"Time Machine snapshot {tm_snap!r} missing from timeline: {entries}")
        if (
            matched.get("date_group") != "2026-12-28"
            or matched.get("time_label") != "14:30:15"
            or matched.get("kind") != "apfs_backup"
        ):
            raise AssertionError(f"Unexpected Time Machine entry metadata: {matched}")

        snap_mid: str | None = None
        try:
            m_code, m_body = api.post(
                "/api/v1/snapshots/mount",
                {"device": dev, "snapshot_name": tm_snap},
                timeout=60.0,
            )
            if m_code not in (200, 202):
                raise AssertionError(
                    f"POST /api/v1/snapshots/mount({tm_snap}) failed ({m_code}): {m_body}"
                )
            snap_mid = str(m_body.get("mount_id") or "")
            snap_entry = api.wait_mount_phase(
                snap_mid, {"mounted"}, timeout=SNAPSHOT_SWITCH_TIMEOUT_SECS
            )
            vm_ctx.rw_mount_id = snap_mid
            vm_ctx.rw_entry = snap_entry

            if snap_entry.get("read_only") is not True:
                raise AssertionError(f"Time Machine snapshot mount must be RO: {snap_entry}")
            snap_vol_dir = pick_primary_volume_dir(snap_entry)
            got_text = (snap_vol_dir / tm_sentinel_name).read_text(encoding="utf-8")
            if got_text != tm_sentinel_text:
                raise AssertionError(
                    f"Time Machine sentinel mismatch: expected {tm_sentinel_text!r}, got {got_text!r}"
                )
            assert_write_rejected(snap_vol_dir)

            api.unmount_one(snap_mid, stop_vm=False)
            snap_mid = None
            vm_ctx.rw_mount_id = None
            vm_ctx.rw_entry = None
            return f"format=apfs_snapshots, entry=2026-12-28 14:30:15(apfs_backup), RO sentinel ok"
        finally:
            if snap_mid:
                try:
                    api.unmount_one(snap_mid, stop_vm=False, force=True)
                except Exception:
                    pass
                vm_ctx.rw_mount_id = None
                vm_ctx.rw_entry = None

    runner.run_case("vm_advanced", "filevault_hotplug", case_vm_filevault_hotplug)
    runner.run_case("vm_advanced", "multidisk_and_observability", case_multidisk_and_observability)
    runner.run_case("vm_advanced", "per_volume_access_toggle", case_per_volume_access_toggle)
    runner.run_case("vm_advanced", "mount_busy_detection", case_mount_busy_detection)
    runner.run_case("vm_advanced", "fsck_verify_and_repair", case_fsck_verify_and_repair)
    runner.run_case("vm_advanced", "timemachine_timeline", case_timemachine_timeline)
    runner.run_case(
        "vm_advanced", "idle_sleep_and_concurrent_wake", case_idle_sleep_and_concurrent_wake
    )


# ============================================================================
# Module 7: physical_rw
# ============================================================================


def run_module_physical_rw(cfg: E2EConfig, runner: TestRunner) -> None:
    print("\n=== Module: physical_rw ===", flush=True)
    if not cfg.physical_disk:
        runner.record("physical_rw", "physical_vm_rw_and_lock", "SKIP", 0.0, "--physical-disk not provided")
        return
    if not cfg.cli_path.is_file():
        runner.record("physical_rw", "setup", "FAIL", 0.0, f"CLI not found: {cfg.cli_path}")
        return

    server = WebServerHandle(cfg.cli_path, cfg.work_dir, "physical-rw", keep_logs=cfg.keep_vm_logs)
    try:
        server.start()
    except Exception as exc:
        runner.record("physical_rw", "server_start", "FAIL", 0.0, str(exc))
        server.stop()
        return

    runner.set_log_provider(lambda: server.read_log_tail(80))
    api = server.api

    try:
        # 1. Host mount conflict guard when auto_unmount_host_conflicts is NOT set
        def case_host_conflict_intercept() -> str:
            conflict_online_before = False
            if cfg.physical_conflict_drive:
                try:
                    _ = os.listdir(Path(normalize_drive_root(cfg.physical_conflict_drive)))
                    conflict_online_before = True
                except OSError:
                    conflict_online_before = False

            code, body = api.post(
                "/api/v1/mount",
                {
                    "target": cfg.physical_disk,
                    "engine": "vm",
                    "read_only": False,
                    "auto_unmount_host_conflicts": False,
                },
                timeout=30.0,
            )
            if code == 409 and body.get("error") == "host_mount_conflict":
                conflicts = body.get("host_conflicts") or []
                return f"intercepted 409 host_mount_conflict ({len(conflicts)} conflict(s))"

            # Clean up if mount unexpectedly started
            if code in (200, 202) and body.get("mount_id"):
                api.unmount_all(stop_vm=True, force=True, timeout=90.0)
                if not conflict_online_before:
                    raise SkipTest(
                        "Physical disk had no host-mounted Windows conflict volume online before test"
                    )
            raise AssertionError(
                f"Expected 409/host_mount_conflict without auto_unmount_host_conflicts, got {code}: {body}"
            )

        # 2. RW mount with auto_unmount_host_conflicts=True + persistent volume lock + non-destructive read + eject recovery
        def case_physical_rw_persistent_lock_and_eject() -> str:
            mid: str | None = None
            try:
                mid, entry = api.mount_and_wait(
                    {
                        "target": cfg.physical_disk,
                        "engine": "vm",
                        "read_only": False,
                        "auto_unmount_host_conflicts": True,
                    },
                    expect_phases={"mounted", "locked"},
                    timeout=VM_MOUNT_TIMEOUT_SECS,
                )

                # Verify conflict drive (e.g. E:\) is offline/locked during VM RW mount
                if cfg.physical_conflict_drive:
                    conflict_root = Path(normalize_drive_root(cfg.physical_conflict_drive))
                    still_accessible = False
                    try:
                        _ = os.listdir(conflict_root)
                        still_accessible = True
                    except OSError:
                        still_accessible = False
                    if still_accessible:
                        raise AssertionError(
                            f"Conflict drive {conflict_root} remained accessible during VM RW mount "
                            f"(persistent volume lock may have been lost)"
                        )

                skipped_locked = False
                if entry.get("phase") == "locked":
                    u_code, u_body = api.post(
                        "/api/v1/unlock",
                        {"mount_id": mid, "skip_locked": True},
                    )
                    if u_code != 200 or not u_body.get("unlocked"):
                        raise AssertionError(f"unlock(skip_locked=true) failed ({u_code}): {u_body}")
                    skipped_locked = True
                    entry = api.wait_mount_phase(mid, {"mounted"}, timeout=VM_MOUNT_TIMEOUT_SECS)

                # Non-destructive verification ONLY (never modify/delete user data on physical disk!)
                vol_dir = pick_primary_volume_dir(entry)
                items = os.listdir(vol_dir)

                # Safe eject with stop_vm=True
                e_code, e_body = api.post(
                    "/api/v1/eject",
                    {"mount_id": mid, "stop_vm": True},
                    timeout=90.0,
                )
                if e_code != 200 or not e_body.get("ok"):
                    raise AssertionError(f"POST /api/v1/eject failed ({e_code}): {e_body}")
                mid = None

                # Wait 2-3s (poll up to 12s) for Windows conflict drive to come back online automatically
                recovered_entries = -1
                if cfg.physical_conflict_drive:
                    conflict_root = Path(normalize_drive_root(cfg.physical_conflict_drive))
                    time.sleep(2.0)
                    deadline = time.monotonic() + 10.0
                    last_err: Exception | None = None
                    while time.monotonic() < deadline:
                        try:
                            recovered_entries = len(os.listdir(conflict_root))
                            last_err = None
                            break
                        except OSError as exc:
                            last_err = exc
                            time.sleep(0.5)
                    if last_err is not None:
                        raise AssertionError(
                            f"Conflict drive {conflict_root} did not come back online after eject: {last_err}"
                        )

                return (
                    f"skip_locked={skipped_locked}, apfs_entries={len(items)}, "
                    f"conflict_drive_recovered_entries={recovered_entries}"
                )
            finally:
                if mid:
                    try:
                        api.post("/api/v1/eject", {"all": True, "stop_vm": True, "force": True}, timeout=60.0)
                    except Exception:
                        pass

        runner.run_case("physical_rw", "host_conflict_intercept", case_host_conflict_intercept)
        runner.run_case(
            "physical_rw",
            "persistent_lock_and_eject_recovery",
            case_physical_rw_persistent_lock_and_eject,
        )
    finally:
        runner.set_log_provider(None)
        server.stop()


# ============================================================================
# Module 8: gui_smoke
# ============================================================================


def run_module_gui_smoke(cfg: E2EConfig, runner: TestRunner) -> None:
    print("\n=== Module: gui_smoke ===", flush=True)

    def case_gui_single_instance_and_clean_exit() -> str:
        if not is_windows():
            raise SkipTest("GUI smoke test requires Windows")
        if not cfg.gui_path.is_file():
            raise SkipTest(f"GUI binary not found: {cfg.gui_path}")

        gui_exe_name = cfg.gui_path.name
        pre_gui_pids = set(list_windows_processes(gui_exe_name))
        pre_qemu_pids = set(list_windows_processes("qemu-system-x86_64.exe"))
        if pre_gui_pids:
            raise AssertionError(
                f"Existing {gui_exe_name} process(es) already running before gui_smoke: {sorted(pre_gui_pids)}"
            )

        proc1: subprocess.Popen[Any] | None = None
        proc2: subprocess.Popen[Any] | None = None
        try:
            proc1 = subprocess.Popen(
                [str(cfg.gui_path), "--minimized"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(3.0)
            if proc1.poll() is not None:
                raise AssertionError(
                    f"Primary {gui_exe_name} crashed within 3s (rc={proc1.returncode})"
                )

            # Launch second instance -> must exit on its own via single-instance guard
            proc2 = subprocess.Popen(
                [str(cfg.gui_path), "--minimized"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                rc2 = proc2.wait(timeout=10.0)
            except subprocess.TimeoutExpired as exc:
                raise AssertionError(
                    f"Second {gui_exe_name} instance did NOT exit within 10s (single-instance guard failed)"
                ) from exc

            # Verify primary instance is still alive and no duplicate resident process exists
            if proc1.poll() is not None:
                raise AssertionError(
                    f"Primary {gui_exe_name} unexpectedly exited after second instance check (rc={proc1.returncode})"
                )
            live_gui = set(list_windows_processes(gui_exe_name)) - pre_gui_pids
            if len(live_gui) != 1:
                raise AssertionError(
                    f"Expected exactly 1 resident {gui_exe_name}, found PIDs={sorted(live_gui)}"
                )

            # Gracefully stop primary GUI process
            subprocess.run(["taskkill", "/PID", str(proc1.pid)], capture_output=True, timeout=10)
            try:
                proc1.wait(timeout=6.0)
            except subprocess.TimeoutExpired:
                terminate_process_tree(proc1, timeout=6.0)
            proc1 = None

            # Wait briefly and verify zero residual anymacfs / qemu processes from this test
            deadline = time.monotonic() + 5.0
            leftover_gui: set[int] = set()
            leftover_qemu: set[int] = set()
            while time.monotonic() < deadline:
                leftover_gui = set(list_windows_processes(gui_exe_name)) - pre_gui_pids
                leftover_qemu = set(list_windows_processes("qemu-system-x86_64.exe")) - pre_qemu_pids
                if not leftover_gui and not leftover_qemu:
                    break
                time.sleep(0.5)

            if leftover_gui or leftover_qemu:
                raise AssertionError(
                    f"Residual processes after GUI exit: {gui_exe_name}={sorted(leftover_gui)}, "
                    f"qemu={sorted(leftover_qemu)}"
                )
            return f"primary alive>3s, 2nd exited(rc={rc2}), clean shutdown verified"
        finally:
            for p in (proc2, proc1):
                if p is not None and p.poll() is None:
                    terminate_process_tree(p, timeout=5.0)

    def case_session1_daemon_unprivileged_ui_and_no_white_screen() -> str:
        """
        Verifies Route 3 architecture on real interactive Windows desktop (Session 1):
        1. Starts privileged `anymacfs-cli.exe daemon --socket <test_pipe>` on an isolated
           test Named Pipe (`ANYMACFS_DAEMON_PIPE`) so it does not collide with any installed
           system service.
        2. Unprivileged `anymacfs-cli.exe list --json` (spawned under explorer.exe medium-integrity
           token with `ANYMACFS_DAEMON_PIPE`) connects to the privileged daemon and returns
           physical disks with `access_denied == False`.
        3. Unprivileged `anymacfs.exe` (under explorer.exe token with `ANYMACFS_DAEMON_PIPE`)
           exposes strictly 1 visible top-level window (>100x100, proving the hidden host window
           remains invisible) and renders a multi-color UI (`PrintWindow` distinct RGB >= 3,
           never solid white or solid black).
        4. After closing window to tray (WM_CLOSE), launching a second unprivileged `anymacfs.exe`
           exits cleanly via single-instance guard and wakes the primary instance's real UI window.
        5. Terminating the unprivileged GUI process leaves the privileged daemon STILL alive
           (UI disconnect never kills the daemon), then cleanly stops the daemon.
        """
        if not is_windows():
            raise SkipTest("Session 1 GUI test requires Windows")
        if not cfg.cli_path.is_file():
            raise SkipTest(f"CLI binary not found: {cfg.cli_path}")
        if not cfg.gui_path.is_file():
            raise SkipTest(f"GUI binary not found: {cfg.gui_path}")

        # Check if an interactive non-Session-0 explorer.exe exists (skip on headless CI without desktop)
        exp_check = run_cmd(
            [
                "powershell",
                "-NoProfile",
                "-Command",
                "(Get-Process explorer -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -ne 0 } | Select-Object -First 1).Id",
            ],
            timeout=10.0,
        )
        if not exp_check.stdout.strip().isdigit():
            raise SkipTest("No interactive desktop explorer.exe session available")

        helper_py = cfg.work_dir / "session1_gui_verify.py"
        result_json = cfg.work_dir / "session1_gui_result.json"
        list_out_json = cfg.work_dir / "session1_unpriv_list.json"
        list_err_txt = cfg.work_dir / "session1_unpriv_list.err"
        daemon_log_txt = cfg.work_dir / "session1_daemon.log"
        for p in (result_json, list_out_json, list_err_txt, daemon_log_txt):
            if p.exists():
                p.unlink()

        helper_code = rf'''
import ctypes, json, os, subprocess, sys, time
from ctypes import wintypes

CLI = {str(cfg.cli_path)!r}
GUI = {str(cfg.gui_path)!r}
OUT = {str(result_json)!r}
LIST_OUT = {str(list_out_json)!r}
LIST_ERR = {str(list_err_txt)!r}
DAEMON_LOG = {str(daemon_log_txt)!r}
TEST_PIPE = r"\\.\pipe\io.anymacfs.e2e." + str(os.getpid())

GWL_EXSTYLE = -20
PW_RENDERFULLCONTENT = 2
WM_CLOSE = 0x0010
CREATE_UNICODE_ENVIRONMENT = 0x00000400
CREATE_NO_WINDOW = 0x08000000
STILL_ACTIVE = 259

user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
EnumWindowsProc = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.OpenProcess.restype = wintypes.HANDLE
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL
kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
kernel32.GetExitCodeProcess.restype = wintypes.BOOL
kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
kernel32.WaitForSingleObject.restype = wintypes.DWORD
kernel32.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
kernel32.WaitNamedPipeW.restype = wintypes.BOOL

advapi32.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
advapi32.OpenProcessToken.restype = wintypes.BOOL
advapi32.DuplicateTokenEx.argtypes = [
    wintypes.HANDLE, wintypes.DWORD, wintypes.LPVOID,
    wintypes.DWORD, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE),
]
advapi32.DuplicateTokenEx.restype = wintypes.BOOL

def pid_alive(pid):
    h = kernel32.OpenProcess(0x1000, False, pid)
    if not h:
        return False
    code = wintypes.DWORD()
    ok = kernel32.GetExitCodeProcess(h, ctypes.byref(code))
    kernel32.CloseHandle(h)
    return bool(ok and code.value == STILL_ACTIVE)

def get_visible_windows(target_pid):
    wins = []
    def cb(hwnd, lp):
        pid = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        if pid.value == target_pid and user32.IsWindowVisible(hwnd):
            rect = wintypes.RECT()
            user32.GetWindowRect(hwnd, ctypes.byref(rect))
            w = rect.right - rect.left
            h = rect.bottom - rect.top
            if w > 100 and h > 100:
                exstyle = user32.GetWindowLongW(hwnd, GWL_EXSTYLE) & 0xffffffff
                title = ctypes.create_unicode_buffer(256)
                user32.GetWindowTextW(hwnd, title, 256)
                wins.append((hwnd, title.value, w, h, exstyle))
        return True
    user32.EnumWindows(EnumWindowsProc(cb), 0)
    return wins

def sample_colors(hwnd, w, h):
    hdc_win = user32.GetWindowDC(hwnd)
    hdc_mem = gdi32.CreateCompatibleDC(hdc_win)
    hbmp = gdi32.CreateCompatibleBitmap(hdc_win, w, h)
    old = gdi32.SelectObject(hdc_mem, hbmp)
    user32.PrintWindow(hwnd, hdc_mem, PW_RENDERFULLCONTENT)
    colors = {{}}
    for yy in range(40, max(41, h - 10), max(1, h // 10)):
        for xx in range(20, max(21, w - 20), max(1, w // 10)):
            c = gdi32.GetPixel(hdc_mem, xx, yy) & 0xffffff
            key = f"0x{{c:06x}}"
            colors[key] = colors.get(key, 0) + 1
    gdi32.SelectObject(hdc_mem, old)
    gdi32.DeleteObject(hbmp)
    gdi32.DeleteDC(hdc_mem)
    user32.ReleaseDC(hwnd, hdc_win)
    return colors

def assert_real_ui_window(target_pid, stage):
    deadline = time.monotonic() + 10.0
    last_wins = []
    last_colors = {{}}
    while time.monotonic() < deadline:
        wins = get_visible_windows(target_pid)
        last_wins = wins
        if len(wins) > 1:
            raise AssertionError(
                f"[{{stage}}] Expected strictly 1 visible top-level window (>100x100) for pid={{target_pid}}, "
                f"found {{len(wins)}} (hidden host window leaked?): {{wins}}"
            )
        if len(wins) == 1:
            hwnd, title, w, h, exstyle = wins[0]
            colors = sample_colors(hwnd, w, h)
            last_colors = colors
            ckeys = set(colors.keys())
            if len(ckeys) >= 3 and ckeys != {{"0xffffff"}} and ckeys != {{"0x000000"}}:
                recheck = get_visible_windows(target_pid)
                if len(recheck) > 1:
                    raise AssertionError(
                        f"[{{stage}}] Extra visible top-level window (>100x100) appeared: {{recheck}}"
                    )
                if len(recheck) == 1:
                    return hwnd, len(ckeys)
        time.sleep(0.3)
    raise AssertionError(
        f"[{{stage}}] Expected strictly 1 visible multi-color UI window (distinct RGB >= 3, non-white/non-black) "
        f"for pid={{target_pid}}: wins={{last_wins}} colors={{last_colors}}"
    )

class STARTUPINFO(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD), ("lpReserved", wintypes.LPWSTR), ("lpDesktop", wintypes.LPWSTR),
        ("lpTitle", wintypes.LPWSTR), ("dwX", wintypes.DWORD), ("dwY", wintypes.DWORD),
        ("dwXSize", wintypes.DWORD), ("dwYSize", wintypes.DWORD), ("dwXCountChars", wintypes.DWORD),
        ("dwYCountChars", wintypes.DWORD), ("dwFillAttribute", wintypes.DWORD), ("dwFlags", wintypes.DWORD),
        ("wShowWindow", wintypes.WORD), ("cbReserved2", wintypes.WORD), ("lpReserved2", ctypes.c_void_p),
        ("hStdInput", wintypes.HANDLE), ("hStdOutput", wintypes.HANDLE), ("hStdError", wintypes.HANDLE),
    ]

class PROCESS_INFORMATION(ctypes.Structure):
    _fields_ = [("hProcess", wintypes.HANDLE), ("hThread", wintypes.HANDLE), ("dwProcessId", wintypes.DWORD), ("dwThreadId", wintypes.DWORD)]

advapi32.CreateProcessWithTokenW.argtypes = [
    wintypes.HANDLE,
    wintypes.DWORD,
    wintypes.LPCWSTR,
    wintypes.LPWSTR,
    wintypes.DWORD,
    wintypes.LPVOID,
    wintypes.LPCWSTR,
    ctypes.POINTER(STARTUPINFO),
    ctypes.POINTER(PROCESS_INFORMATION),
]
advapi32.CreateProcessWithTokenW.restype = wintypes.BOOL

def spawn_as_explorer_cmd(cmd_line, extra_env=None, creation_flags=0):
    ps = subprocess.run(
        [
            "powershell",
            "-NoProfile",
            "-Command",
            "(Get-Process explorer -ErrorAction SilentlyContinue | Where-Object {{ $_.SessionId -ne 0 }} | Select-Object -First 1).Id",
        ],
        capture_output=True, text=True, check=True,
    )
    exp_pid = int(ps.stdout.strip())
    exp_sid = wintypes.DWORD(0)
    assert kernel32.ProcessIdToSessionId(exp_pid, ctypes.byref(exp_sid)) and exp_sid.value != 0, (
        f"Selected explorer.exe PID {{exp_pid}} is in invalid/Session 0 (sid={{exp_sid.value}})"
    )
    hp = kernel32.OpenProcess(0x0400, False, exp_pid)
    assert hp, f"OpenProcess(explorer={{exp_pid}}) failed"
    tok = wintypes.HANDLE()
    assert advapi32.OpenProcessToken(hp, 0x0002 | 0x0008 | 0x0001, ctypes.byref(tok))
    dup = wintypes.HANDLE()
    assert advapi32.DuplicateTokenEx(tok, 0x02000000, None, 2, 1, ctypes.byref(dup))
    elev = wintypes.DWORD(1)
    ret_len = wintypes.DWORD(0)
    assert advapi32.GetTokenInformation(
        dup, 20, ctypes.byref(elev), ctypes.sizeof(elev), ctypes.byref(ret_len)
    ), f"GetTokenInformation(TokenElevation) failed: err={{ctypes.get_last_error()}}"
    assert elev.value == 0, f"Expected unprivileged explorer.exe token (TokenIsElevated==0), got {{elev.value}}"
    si = STARTUPINFO()
    si.cb = ctypes.sizeof(STARTUPINFO)
    pi = PROCESS_INFORMATION()
    cmd = ctypes.create_unicode_buffer(cmd_line)

    env_map = os.environ.copy()
    if extra_env:
        env_map.update(extra_env)
    env_str = "\0".join(f"{{k}}={{v}}" for k, v in sorted(env_map.items(), key=lambda kv: kv[0].upper())) + "\0\0"
    env_buf = ctypes.create_unicode_buffer(env_str)

    flags = creation_flags | CREATE_UNICODE_ENVIRONMENT
    ok = advapi32.CreateProcessWithTokenW(
        dup,
        0,
        None,
        cmd,
        flags,
        ctypes.cast(env_buf, wintypes.LPVOID),
        None,
        ctypes.byref(si),
        ctypes.byref(pi),
    )
    err = ctypes.get_last_error()
    kernel32.CloseHandle(dup)
    kernel32.CloseHandle(tok)
    kernel32.CloseHandle(hp)
    assert ok, f"CreateProcessWithTokenW failed: err={{err}} cmd={{cmd_line}}"
    kernel32.CloseHandle(pi.hThread)
    return pi.dwProcessId, pi.hProcess

def read_daemon_log_tail():
    try:
        with open(DAEMON_LOG, "r", encoding="utf-8", errors="replace") as f:
            lines = f.read().splitlines()
            return "\n".join(lines[-25:])
    except Exception:
        return ""

report = {{"ok": False}}
daemon_proc = None
daemon_log_fp = None
ui_pid = None
ui_h = None
relaunch_pid = None
relaunch_h = None
list_pid = None
list_h = None
try:
    # 1. Start privileged daemon on dedicated test Named Pipe
    daemon_env = os.environ.copy()
    daemon_env["ANYMACFS_DAEMON_PIPE"] = TEST_PIPE
    daemon_log_fp = open(DAEMON_LOG, "w", encoding="utf-8", errors="replace")
    daemon_proc = subprocess.Popen(
        [CLI, "daemon", "--socket", TEST_PIPE],
        stdout=daemon_log_fp,
        stderr=subprocess.STDOUT,
        env=daemon_env,
        creationflags=CREATE_NO_WINDOW,
    )
    pipe_deadline = time.monotonic() + 12.0
    pipe_ready = False
    while time.monotonic() < pipe_deadline:
        if daemon_proc.poll() is not None:
            daemon_log_fp.flush()
            raise AssertionError(
                f"Privileged daemon exited prematurely (rc={{daemon_proc.returncode}}):\n{{read_daemon_log_tail()}}"
            )
        if kernel32.WaitNamedPipeW(TEST_PIPE, 200):
            pipe_ready = True
            break
        time.sleep(0.15)
    assert pipe_ready, f"Timed out waiting for daemon pipe {{TEST_PIPE}}:\n{{read_daemon_log_tail()}}"

    extra_env = {{"ANYMACFS_DAEMON_PIPE": TEST_PIPE}}

    # 2. Verify unprivileged `anymacfs-cli.exe list --json` via daemon returns physical disks with access_denied == False
    list_cmd = f'cmd.exe /d /c ""{{CLI}}" list --json > "{{LIST_OUT}}" 2> "{{LIST_ERR}}""'
    list_pid, list_h = spawn_as_explorer_cmd(list_cmd, extra_env=extra_env, creation_flags=CREATE_NO_WINDOW)
    wait_res = kernel32.WaitForSingleObject(list_h, 20000)
    assert wait_res == 0, f"Unprivileged `anymacfs-cli list --json` timed out (wait={{wait_res}})"
    list_rc = wintypes.DWORD()
    kernel32.GetExitCodeProcess(list_h, ctypes.byref(list_rc))
    err_txt = ""
    if os.path.isfile(LIST_ERR):
        with open(LIST_ERR, "r", encoding="utf-8", errors="replace") as f:
            err_txt = f.read().strip()
    assert list_rc.value == 0, f"Unprivileged `list --json` failed (rc={{list_rc.value}}): {{err_txt}}"
    assert os.path.isfile(LIST_OUT), f"Missing list --json output file {{LIST_OUT}}"
    with open(LIST_OUT, "r", encoding="utf-8", errors="replace") as f:
        disks = json.load(f)
    assert isinstance(disks, list) and len(disks) > 0, f"Expected non-empty physical disk list from daemon, got: {{disks}}"
    denied = [d.get("path") or d.get("name") for d in disks if d.get("access_denied") is not False]
    assert not denied, f"Unprivileged CLI via daemon still saw access_denied disks: {{denied}} (disks={{disks}})"

    # 3. Launch unprivileged desktop GUI under explorer.exe medium-integrity token
    ui_pid, ui_h = spawn_as_explorer_cmd(f'"{{GUI}}"', extra_env=extra_env)
    ui_hwnd, ui_colors = assert_real_ui_window(ui_pid, "unprivileged_initial")

    # 4. Close window to tray, spawn second unprivileged GUI -> single-instance guard exits & wakes primary
    user32.PostMessageW(ui_hwnd, WM_CLOSE, 0, 0)
    time.sleep(0.8)
    relaunch_pid, relaunch_h = spawn_as_explorer_cmd(f'"{{GUI}}"', extra_env=extra_env)
    deadline = time.monotonic() + 8.0
    while time.monotonic() < deadline and pid_alive(relaunch_pid):
        time.sleep(0.2)
    assert not pid_alive(relaunch_pid), f"Second unprivileged GUI PID {{relaunch_pid}} did not exit (single-instance guard failed)"
    woke_hwnd, woke_colors = assert_real_ui_window(ui_pid, "unprivileged_woken")

    # 5. Terminate unprivileged GUI and verify privileged daemon stays alive
    subprocess.run(["taskkill", "/F", "/PID", str(ui_pid)], capture_output=True)
    deadline = time.monotonic() + 6.0
    while time.monotonic() < deadline and pid_alive(ui_pid):
        time.sleep(0.2)
    assert not pid_alive(ui_pid), f"Failed to terminate unprivileged GUI PID {{ui_pid}}"
    time.sleep(0.8)
    assert daemon_proc.poll() is None and pid_alive(daemon_proc.pid), (
        f"Privileged daemon died after unprivileged GUI terminated (rc={{daemon_proc.poll()}}):\n{{read_daemon_log_tail()}}"
    )

    # 6. Cleanly terminate privileged daemon
    daemon_proc.terminate()
    try:
        daemon_proc.wait(timeout=5.0)
    except Exception:
        daemon_proc.kill()
        daemon_proc.wait(timeout=3.0)

    report = {{
        "ok": True,
        "disk_count": len(disks),
        "ui_colors": ui_colors,
        "woke_colors": woke_colors,
        "daemon_survived_ui_exit": True,
    }}
except Exception as e:
    report = {{"ok": False, "error": f"{{type(e).__name__}}: {{e}}"}}
finally:
    for pid, h in ((ui_pid, ui_h), (relaunch_pid, relaunch_h), (list_pid, list_h)):
        if pid and pid_alive(pid):
            subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True)
        if h:
            kernel32.CloseHandle(h)
    if daemon_proc is not None and daemon_proc.poll() is None:
        daemon_proc.terminate()
        try:
            daemon_proc.wait(timeout=4)
        except Exception:
            daemon_proc.kill()
    if daemon_log_fp is not None:
        try:
            daemon_log_fp.close()
        except Exception:
            pass
    with open(OUT, "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False)
'''
        helper_py.write_text(helper_code, encoding="utf-8")
        task_name = "AnyMacFS_E2E_Session1GUI"
        subprocess.run(["schtasks", "/End", "/TN", task_name], capture_output=True)
        subprocess.run(["schtasks", "/Delete", "/TN", task_name, "/F"], capture_output=True)
        try:
            cr = run_cmd(
                [
                    "schtasks", "/Create", "/TN", task_name,
                    "/TR", f'"{sys.executable}" "{helper_py}"',
                    "/SC", "ONCE", "/ST", "00:00",
                    "/RL", "HIGHEST", "/IT", "/F",
                ],
                timeout=15.0,
            )
            if cr.returncode != 0:
                raise SkipTest(f"Cannot register interactive scheduled task: {cr.stderr.strip()}")
            rr = run_cmd(["schtasks", "/Run", "/TN", task_name], timeout=15.0)
            if rr.returncode != 0:
                raise AssertionError(f"schtasks /Run failed: {rr.stderr.strip()}")

            deadline = time.monotonic() + 45.0
            while time.monotonic() < deadline and not result_json.is_file():
                time.sleep(0.5)
            if not result_json.is_file():
                raise AssertionError("Timed out waiting for Session 1 GUI verification report")
            data = json.loads(result_json.read_text(encoding="utf-8"))
            if not data.get("ok"):
                raise AssertionError(data.get("error") or f"Session 1 GUI verify failed: {data}")
            return (
                f"daemon_disks={data['disk_count']}(access_denied=False), "
                f"unpriv_ui(colors={data['ui_colors']}) -> wake(colors={data['woke_colors']}), "
                f"daemon_survived_ui_exit={data['daemon_survived_ui_exit']}, 0 white-screen"
            )
        finally:
            subprocess.run(["schtasks", "/End", "/TN", task_name], capture_output=True)
            subprocess.run(["schtasks", "/Delete", "/TN", task_name, "/F"], capture_output=True)

    def case_daemon_unprivileged_medium_token_ipc() -> str:
        """
        Verifies Route 3 privileged daemon <-> genuinely unprivileged Medium-Integrity client
        even on headless Windows sessions without explorer.exe:
        1. Launches privileged `anymacfs-cli.exe daemon --socket <test_pipe>`.
        2. Spawns a restricted Medium-Integrity non-admin child process (Administrators SIDs
           disabled) and confirms direct raw open of PhysicalDrive0 fails with ERROR_ACCESS_DENIED.
        3. Verifies unprivileged `anymacfs-cli.exe list --json` over `ANYMACFS_DAEMON_PIPE`
           returns physical disks with `access_denied == False`.
        4. Verifies unprivileged Named Pipe IPC mount with omitted `mount_point` resolves
           `<user_profile>\\MacDrives\\<slug>` via `ImpersonateNamedPipeClient`, lists files,
           unmounts cleanly, and leaves the daemon alive after client exit.
        """
        if not is_windows():
            raise SkipTest("Windows Named Pipe token test requires Windows")
        if not cfg.cli_path.is_file():
            raise SkipTest(f"CLI binary not found: {cfg.cli_path}")
        plain_img = cfg.images_dir / "apfs_plain.img"
        if not plain_img.is_file():
            raise SkipTest(f"Missing image: {plain_img}")

        test_pipe = rf"\\.\pipe\io.anymacfs.e2e.unpriv.{os.getpid()}"
        worker_py = cfg.work_dir / "unpriv_medium_worker.py"
        worker_out = cfg.work_dir / "unpriv_medium_worker.log"
        if worker_out.exists():
            worker_out.unlink()

        worker_code = rf'''
import ctypes, json, os, struct, subprocess, sys, time
from ctypes import wintypes

CLI = {str(cfg.cli_path)!r}
IMG = {str(plain_img)!r}
PIPE = {test_pipe!r}

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
kernel32.CreateFileW.argtypes = [
    wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
    ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
]
kernel32.CreateFileW.restype = wintypes.HANDLE
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]

# 1. Confirm direct raw disk open is denied under restricted Medium-Integrity token
h = kernel32.CreateFileW(r"\\.\PhysicalDrive0", 0x80000000, 3, None, 3, 0, None)
err = ctypes.get_last_error()
if h != ctypes.c_void_p(-1).value and h is not None:
    kernel32.CloseHandle(h)
    raise AssertionError("Restricted token unexpectedly opened PhysicalDrive0 directly")
assert err == 5, f"Expected ERROR_ACCESS_DENIED (5), got {{err}}"

# 2. Unprivileged CLI list via ANYMACFS_DAEMON_PIPE
env = os.environ.copy()
env["ANYMACFS_DAEMON_PIPE"] = PIPE
r = subprocess.run([CLI, "list", "--json"], capture_output=True, text=True, env=env, timeout=30)
assert r.returncode == 0, f"CLI list failed (rc={{r.returncode}}): {{r.stderr}}"
disks = json.loads(r.stdout)
phys = [d for d in disks if "PhysicalDrive" in d.get("path", "")]
assert len(phys) >= 1, f"Expected >=1 physical disk, got {{disks}}"
denied = [d["path"] for d in phys if d.get("access_denied")]
assert not denied, f"Physical disks reported access_denied via daemon: {{denied}}"

# 3. Unprivileged Named Pipe IPC mount without mount_point -> <user_profile>\MacDrives\<slug>
def ipc_call(req_id, method, path, body_obj=None):
    body_bytes = json.dumps(body_obj).encode("utf-8") if body_obj is not None else b""
    frame = json.dumps({{
        "req_id": req_id,
        "req": {{"method": method, "path_and_query": path, "body": list(body_bytes)}},
    }}).encode("utf-8")
    with open(PIPE, "r+b", buffering=0) as f:
        f.write(struct.pack(">I", len(frame)) + frame)
        hdr = f.read(4)
        assert len(hdr) == 4
        rlen = struct.unpack(">I", hdr)[0]
        payload = b""
        while len(payload) < rlen:
            chunk = f.read(rlen - len(payload))
            assert chunk
            payload += chunk
    rep = json.loads(payload.decode("utf-8"))["reply"]["Ok"]
    return rep["status"], json.loads(bytes(rep["body"]).decode("utf-8"))

st, mresp = ipc_call(1, "POST", "/api/v1/mount", {{"target": IMG, "engine": "native", "read_only": True}})
assert st in (200, 202), f"mount failed: {{st}} {{mresp}}"
mid = mresp["mount_id"]
mounted_mp = None
deadline = time.monotonic() + 30.0
while time.monotonic() < deadline:
    _, snap = ipc_call(2, "GET", "/api/v1/status")
    entries = [m for m in snap.get("mounts", []) if m.get("mount_id") == mid]
    if entries and entries[0].get("phase") == "mounted":
        mounted_mp = entries[0]["mount_point"]
        break
    if entries and entries[0].get("phase") == "error":
        raise AssertionError(f"daemon mount error: {{entries[0]}}")
    time.sleep(0.3)
assert mounted_mp and "macdrives" in mounted_mp.lower() and "systemprofile" not in mounted_mp.lower(), f"bad mount_point: {{mounted_mp}}"
entries = os.listdir(mounted_mp)
assert len(entries) > 0
ust, uresp = ipc_call(3, "POST", "/api/v1/unmount", {{"mount_id": mid, "force": False}})
assert ust == 200 and uresp.get("ok") is True, f"unmount failed: {{ust}} {{uresp}}"
print(json.dumps({{"phys_count": len(phys), "mount_point": mounted_mp, "entry_count": len(entries)}}))
'''
        worker_py.write_text(worker_code, encoding="utf-8")

        daemon_env = os.environ.copy()
        daemon_env["RUN_DIR"] = str(cfg.work_dir / "d-run")
        daemon_proc = subprocess.Popen(
            [
                str(cfg.cli_path),
                "daemon",
                "--socket",
                test_pipe,
                "--cache-dir",
                str(cfg.work_dir / "d-cache"),
            ],
            env=daemon_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
            wintypes = ctypes.wintypes

            kernel32.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
            kernel32.WaitNamedPipeW.restype = wintypes.BOOL
            ready = False
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                if daemon_proc.poll() is not None:
                    raise AssertionError(f"daemon exited early (rc={daemon_proc.returncode})")
                if os.path.exists(test_pipe) or kernel32.WaitNamedPipeW(test_pipe, 200):
                    ready = True
                    break
                time.sleep(0.2)
            if not ready:
                raise AssertionError(f"daemon pipe {test_pipe} not ready within 15s")

            class SID_AND_ATTRIBUTES(ctypes.Structure):
                _fields_ = [("Sid", ctypes.c_void_p), ("Attributes", wintypes.DWORD)]

            class TOKEN_MANDATORY_LABEL(ctypes.Structure):
                _fields_ = [("Label", SID_AND_ATTRIBUTES)]

            class TOKEN_DEFAULT_DACL(ctypes.Structure):
                _fields_ = [("DefaultDacl", ctypes.c_void_p)]

            class STARTUPINFOW(ctypes.Structure):
                _fields_ = [
                    ("cb", wintypes.DWORD), ("lpReserved", wintypes.LPWSTR),
                    ("lpDesktop", wintypes.LPWSTR), ("lpTitle", wintypes.LPWSTR),
                    ("dwX", wintypes.DWORD), ("dwY", wintypes.DWORD),
                    ("dwXSize", wintypes.DWORD), ("dwYSize", wintypes.DWORD),
                    ("dwXCountChars", wintypes.DWORD), ("dwYCountChars", wintypes.DWORD),
                    ("dwFillAttribute", wintypes.DWORD), ("dwFlags", wintypes.DWORD),
                    ("wShowWindow", wintypes.WORD), ("cbReserved2", wintypes.WORD),
                    ("lpReserved2", ctypes.c_void_p), ("hStdInput", wintypes.HANDLE),
                    ("hStdOutput", wintypes.HANDLE), ("hStdError", wintypes.HANDLE),
                ]

            class PROCESS_INFORMATION(ctypes.Structure):
                _fields_ = [
                    ("hProcess", wintypes.HANDLE), ("hThread", wintypes.HANDLE),
                    ("dwProcessId", wintypes.DWORD), ("dwThreadId", wintypes.DWORD),
                ]

            kernel32.GetCurrentProcess.restype = wintypes.HANDLE
            kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
            kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
            kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
            kernel32.LocalFree.argtypes = [ctypes.c_void_p]
            advapi32.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
            advapi32.ConvertStringSidToSidW.argtypes = [wintypes.LPCWSTR, ctypes.POINTER(ctypes.c_void_p)]
            advapi32.ConvertStringSecurityDescriptorToSecurityDescriptorW.argtypes = [
                wintypes.LPCWSTR, wintypes.DWORD, ctypes.POINTER(ctypes.c_void_p), ctypes.POINTER(wintypes.ULONG),
            ]
            advapi32.GetSecurityDescriptorDacl.argtypes = [
                ctypes.c_void_p, ctypes.POINTER(wintypes.BOOL), ctypes.POINTER(ctypes.c_void_p), ctypes.POINTER(wintypes.BOOL),
            ]
            advapi32.CreateRestrictedToken.argtypes = [
                wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD, ctypes.POINTER(SID_AND_ATTRIBUTES),
                wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p, ctypes.POINTER(wintypes.HANDLE),
            ]
            advapi32.SetTokenInformation.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
            advapi32.GetLengthSid.argtypes = [ctypes.c_void_p]
            advapi32.CreateProcessAsUserW.argtypes = [
                wintypes.HANDLE, wintypes.LPCWSTR, wintypes.LPWSTR, ctypes.c_void_p, ctypes.c_void_p,
                wintypes.BOOL, wintypes.DWORD, ctypes.c_void_p, wintypes.LPCWSTR,
                ctypes.POINTER(STARTUPINFOW), ctypes.POINTER(PROCESS_INFORMATION),
            ]

            h_tok = wintypes.HANDLE()
            assert advapi32.OpenProcessToken(kernel32.GetCurrentProcess(), 0x008B, ctypes.byref(h_tok))
            admin_sid = ctypes.c_void_p()
            ladmin_sid = ctypes.c_void_p()
            assert advapi32.ConvertStringSidToSidW("S-1-5-32-544", ctypes.byref(admin_sid))
            assert advapi32.ConvertStringSidToSidW("S-1-5-114", ctypes.byref(ladmin_sid))
            sids = (SID_AND_ATTRIBUTES * 2)()
            sids[0].Sid = admin_sid
            sids[1].Sid = ladmin_sid
            rtok = wintypes.HANDLE()
            assert advapi32.CreateRestrictedToken(h_tok, 1, 2, sids, 0, None, 0, None, ctypes.byref(rtok))

            sd = ctypes.c_void_p()
            assert advapi32.ConvertStringSecurityDescriptorToSecurityDescriptorW(
                "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;BU)", 1, ctypes.byref(sd), None
            )
            present = wintypes.BOOL()
            p_dacl = ctypes.c_void_p()
            defaulted = wintypes.BOOL()
            assert advapi32.GetSecurityDescriptorDacl(sd, ctypes.byref(present), ctypes.byref(p_dacl), ctypes.byref(defaulted))
            tdd = TOKEN_DEFAULT_DACL(p_dacl)
            assert advapi32.SetTokenInformation(rtok, 6, ctypes.byref(tdd), ctypes.sizeof(tdd))

            med_sid = ctypes.c_void_p()
            assert advapi32.ConvertStringSidToSidW("S-1-16-8192", ctypes.byref(med_sid))
            tml = TOKEN_MANDATORY_LABEL(SID_AND_ATTRIBUTES(med_sid, 0x20))
            assert advapi32.SetTokenInformation(
                rtok, 25, ctypes.byref(tml), ctypes.sizeof(TOKEN_MANDATORY_LABEL) + advapi32.GetLengthSid(med_sid)
            )

            cmd_str = f'cmd.exe /c ""{sys.executable}" "{worker_py}" > "{worker_out}" 2>&1"'
            cmd_buf = ctypes.create_unicode_buffer(cmd_str)
            si = STARTUPINFOW()
            si.cb = ctypes.sizeof(STARTUPINFOW)
            pi = PROCESS_INFORMATION()
            ok = advapi32.CreateProcessAsUserW(
                rtok, None, cmd_buf, None, None, False, 0, None, None, ctypes.byref(si), ctypes.byref(pi)
            )
            err = ctypes.get_last_error()
            kernel32.LocalFree(sd)
            kernel32.CloseHandle(rtok)
            kernel32.CloseHandle(h_tok)
            if not ok:
                raise AssertionError(f"CreateProcessAsUserW failed (err={err})")
            kernel32.CloseHandle(pi.hThread)
            kernel32.WaitForSingleObject(pi.hProcess, 60000)
            rc = wintypes.DWORD(999)
            kernel32.GetExitCodeProcess(pi.hProcess, ctypes.byref(rc))
            kernel32.CloseHandle(pi.hProcess)
            out_txt = worker_out.read_text(encoding="utf-8", errors="replace").strip() if worker_out.is_file() else ""
            if rc.value != 0:
                raise AssertionError(f"Restricted Medium-Integrity worker failed (rc={rc.value}): {out_txt}")
            if daemon_proc.poll() is not None:
                raise AssertionError("Daemon exited when unprivileged client disconnected")
            info = json.loads(out_txt.splitlines()[-1])
            return (
                f"phys_disks={info['phys_count']}(access_denied=False), "
                f"mount={info['mount_point']}({info['entry_count']} entries), daemon_alive=True"
            )
        finally:
            terminate_process_tree(daemon_proc, timeout=5.0)

    runner.run_case(
        "gui_smoke", "single_instance_and_clean_exit", case_gui_single_instance_and_clean_exit
    )
    runner.run_case(
        "gui_smoke",
        "daemon_unprivileged_medium_token_ipc",
        case_daemon_unprivileged_medium_token_ipc,
    )
    runner.run_case(
        "gui_smoke",
        "session1_daemon_unprivileged_ui_and_no_white_screen",
        case_session1_daemon_unprivileged_ui_and_no_white_screen,
    )


# ============================================================================
# CLI Entry Point
# ============================================================================


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="AnyMacFS Windows full-feature automated E2E test suite (pure Python stdlib)."
    )
    parser.add_argument(
        "--cli",
        default=str(REPO_ROOT / "dist" / "windows-x64" / "anymacfs-cli.exe"),
        help="Path to anymacfs-cli.exe (default: dist/windows-x64/anymacfs-cli.exe)",
    )
    parser.add_argument(
        "--gui",
        default=str(REPO_ROOT / "dist" / "windows-x64" / "anymacfs.exe"),
        help="Path to anymacfs.exe GUI binary (default: dist/windows-x64/anymacfs.exe)",
    )
    parser.add_argument(
        "--images-dir",
        default=r"C:\Users\xxnuo\anymacfs-poc",
        help=r"Directory containing test images (default: C:\Users\xxnuo\anymacfs-poc)",
    )
    parser.add_argument(
        "--fv-passphrase",
        default="test-fv-pass-12345",
        help="FileVault passphrase for apfs_fv.img (default: test-fv-pass-12345)",
    )
    parser.add_argument(
        "--physical-disk",
        default=None,
        help=r"Optional physical disk path, e.g. \\.\PhysicalDrive2 (skips physical disk tests if omitted)",
    )
    parser.add_argument(
        "--physical-conflict-drive",
        default=None,
        help="Optional Windows drive letter on the same physical disk, e.g. E:",
    )
    parser.add_argument(
        "--run-cargo-tests",
        action="store_true",
        help="Include native Windows `cargo test` suite before runtime tests",
    )
    parser.add_argument(
        "--only",
        default=None,
        help=f"Comma-separated subset of modules to run: {','.join(ALL_MODULES)}",
    )
    parser.add_argument(
        "--work-dir",
        default=str(REPO_ROOT / ".tmp" / "win-e2e-run"),
        help="Temporary working directory (default: .tmp/win-e2e-run; cleaned up automatically)",
    )
    parser.add_argument(
        "--keep-vm-logs",
        action="store_true",
        help="Keep backend/VM log files and print tail logs on failure",
    )
    return parser.parse_args(argv)


def resolve_selected_modules(args: argparse.Namespace) -> list[str]:
    if args.only:
        raw = [m.strip() for m in str(args.only).split(",") if m.strip()]
        invalid = [m for m in raw if m not in ALL_MODULES]
        if invalid:
            raise SystemExit(
                f"Unknown module(s) in --only: {', '.join(invalid)}. "
                f"Valid modules: {', '.join(ALL_MODULES)}"
            )
        # Preserve canonical execution order
        return [m for m in ALL_MODULES if m in raw]

    selected = list(DEFAULT_RUNTIME_MODULES)
    if args.run_cargo_tests:
        selected.insert(0, "cargo")
    return selected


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
    selected = resolve_selected_modules(args)

    cfg = E2EConfig(
        cli_path=Path(args.cli).resolve(),
        gui_path=Path(args.gui).resolve(),
        images_dir=Path(args.images_dir),
        fv_passphrase=str(args.fv_passphrase),
        physical_disk=str(args.physical_disk).strip() if args.physical_disk else None,
        physical_conflict_drive=(
            str(args.physical_conflict_drive).strip() if args.physical_conflict_drive else None
        ),
        work_dir=Path(args.work_dir).resolve(),
        keep_vm_logs=bool(args.keep_vm_logs),
    )

    cfg.work_dir.mkdir(parents=True, exist_ok=True)
    print(f"AnyMacFS Windows E2E | Modules: {', '.join(selected)}", flush=True)
    print(f"  CLI        : {cfg.cli_path}", flush=True)
    print(f"  GUI        : {cfg.gui_path}", flush=True)
    print(f"  Images Dir : {cfg.images_dir}", flush=True)
    print(f"  Physical   : {cfg.physical_disk or '(skipped)'}", flush=True)
    print(f"  Work Dir   : {cfg.work_dir}", flush=True)

    runner = TestRunner(keep_vm_logs=cfg.keep_vm_logs)
    vm_ctx = SharedVmContext(cfg)

    try:
        if "cargo" in selected:
            run_module_cargo(cfg, runner)
        if "cli" in selected:
            run_module_cli(cfg, runner)
        if "native_ro" in selected:
            run_module_native_ro(cfg, runner)
        if "vm_rw_fs" in selected:
            run_module_vm_rw_fs(cfg, runner, vm_ctx)
        if "vm_snapshots" in selected:
            run_module_vm_snapshots(cfg, runner, vm_ctx)
        if "vm_advanced" in selected:
            run_module_vm_advanced(cfg, runner, vm_ctx)
        # Ensure shared VM is stopped before physical_rw or gui_smoke
        vm_ctx.close()
        runner.set_log_provider(None)

        if "physical_rw" in selected:
            run_module_physical_rw(cfg, runner)
        if "gui_smoke" in selected:
            run_module_gui_smoke(cfg, runner)
    finally:
        runner.set_log_provider(None)
        vm_ctx.close()
        cleanup_work_dir(cfg.work_dir, keep_logs=cfg.keep_vm_logs)

    return runner.print_summary()


if __name__ == "__main__":
    raise SystemExit(main())
