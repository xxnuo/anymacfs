#!/usr/bin/env python3
"""
AnyMacFS Windows Installer + Session 0 System Service + Session 1 Unprivileged Desktop E2E Suite.

Pure Python 3.10+ standard library implementation (zero third-party dependencies).
Validates the full production Route 3 desktop workflow end-to-end on a real Windows host:
  1. Silent Inno Setup installation (`setup.exe /VERYSILENT ... /TASKS="desktopicon,addtopath,autostart"`),
     verifying installed binaries, system PATH, `HKCU\\...\\Run` `--minimized` autostart, and the
     Session 0 `LocalSystem` `AnyMacFS` SCM service (`\\\\.\\pipe\\io.anymacfs.daemon` + failure recovery).
  2. Real Session 1 interactive desktop verification under the unprivileged `explorer.exe` user token
     (`SessionId != 0`, `TokenIsElevated == 0`, direct `PhysicalDrive0` open denied with WinError 5,
     zero test environment overrides, live registry `PATH`):
       - Unprivileged `anymacfs-cli.exe list --json` via default service pipe (`access_denied == False`)
         and foreground `anymacfs-cli.exe mount \\\\.\\PhysicalDrive0` direct-open permission hint check.
       - Autostart `"anymacfs.exe" --minimized` stays hidden in tray (>= 2.8s with zero visible/white window),
         and launching a second `"anymacfs.exe"` exits cleanly via single-instance guard while waking the
         primary instance's real multi-color UI window (`PrintWindow` color count >= 3).
       - Unprivileged VM RW default mount (`<user_profile>\\MacDrives\\<slug>`): verifies `<profile>\\MacDrives`
         owner SID equals the desktop user SID (not `SYSTEM`/`Administrators`), performs real directory
         creation, file write + `fsync` + SHA-256 verification, rename, delete, and live per-volume RO/RW
         toggling (`POST /api/v1/volumes/access`).
       - Unprivileged VM RW explicit drive-letter mount (e.g. `W:`): performs real directory creation,
         file write + `fsync` + SHA-256 verification, rename, and delete under Session 1 unprivileged token.
       - Session 0 `POST /api/v1/system/open-folder` isolation (path escape -> 400/403, missing subpath -> 404,
         valid root -> 400 `no_desktop_gui`, zero Session 0 `explorer.exe` processes) + Session 1 real
         `ShellExecuteExW("open", "W:\\")` launching a new `CabinetWClass` Explorer window, closing ONLY that
         newly opened `CabinetWClass` window via `WM_CLOSE` (NEVER killing the user's desktop `explorer.exe`!),
         verifying unprivileged `anymacfs-cli.exe status --json`, non-matching `unmount` safety rejection, and
         non-forced busy-free `anymacfs-cli.exe unmount W:` / `unmount <MacDrives\\slug>`.
       - Cross-engine persistence verification: re-mounts both VM-written images with pure-Rust `native` RO
         engine and verifies byte-for-byte SHA-256, rename, and deletion persistence on disk.
       - External physical disk (`--physical-disk`, e.g. `\\\\.\\PhysicalDrive2`) mount via service + CLI
         `status`/`unmount` while keeping conflict partition (`--physical-conflict-drive`, e.g. `E:`) online.
       - Closing/terminating Session 1 `anymacfs.exe` leaves Session 0 `AnyMacFS` service running unbroken.
  3. Silent `unins000.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART` clean uninstallation and zero-residue
     host audit (service removed 1060, install dir removed, `HKCU\\...\\Run` & system `PATH` cleaned, zero
     leftover processes/tasks/mounts, Session 1 `explorer.exe` intact, user Recovery cache preserved).
"""

from __future__ import annotations

import argparse
import csv
import ctypes
from dataclasses import dataclass
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import time
import traceback
from typing import Any, Callable

for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_PIPE = r"\\.\pipe\io.anymacfs.daemon"
SERVICE_NAME = "AnyMacFS"
S1_TASK_NAME = "AnyMacFS_E2E_Installer_S1"
VM_MOUNT_TIMEOUT_SECS = 540.0
NATIVE_MOUNT_TIMEOUT_SECS = 60.0
UNMOUNT_TIMEOUT_SECS = 90.0
S1_TOTAL_TIMEOUT_SECS = 1500.0

OVERRIDDEN_ENV_KEYS = (
    "ANYMACFS_DAEMON_PIPE",
    "ANYMACFS_DAEMON_SOCK",
    "RUN_DIR",
    "CACHE_DIR",
    "MOUNT_POINT",
    "ASSETS_DIR",
    "ANYMACFS_API_URL",
    "ANYMACFS_API_TOKEN",
    "ANYMACFS_ALLOW_MULTI_INSTANCE",
    "ANYMACFS_DESKTOP_EXIT_AFTER_MS",
)


def is_windows() -> bool:
    return os.name == "nt"


# ============================================================================
# Test Runner Infrastructure
# ============================================================================


class SkipTest(Exception):
    """Raised when an optional case is skipped."""


@dataclass
class CaseResult:
    stage: str
    name: str
    status: str  # "PASS" | "FAIL" | "SKIP"
    duration_s: float
    note: str = ""


class InstallerTestRunner:
    def __init__(self) -> None:
        self.results: list[CaseResult] = []

    def record(self, stage: str, name: str, status: str, duration_s: float, note: str = "") -> None:
        self.results.append(CaseResult(stage, name, status, duration_s, note))
        tag = f"[{status}]"
        suffix = f" - {note}" if note else ""
        print(f"  {tag:6s} {stage}::{name} ({duration_s:.2f}s){suffix}", flush=True)

    def run_case(self, stage: str, name: str, fn: Callable[[], str | None]) -> bool:
        t0 = time.monotonic()
        try:
            note = fn() or ""
            self.record(stage, name, "PASS", time.monotonic() - t0, note)
            return True
        except SkipTest as exc:
            self.record(stage, name, "SKIP", time.monotonic() - t0, str(exc))
            return True
        except BaseException as exc:
            if isinstance(exc, KeyboardInterrupt):
                raise
            dur = time.monotonic() - t0
            self.record(stage, name, "FAIL", dur, f"{type(exc).__name__}: {exc}")
            for line in traceback.format_exc().strip().splitlines()[-14:]:
                print(f"      | {line}", flush=True)
            return False

    def print_summary(self) -> int:
        print("\n" + "=" * 100, flush=True)
        print("Windows Installer + Service + Session 1 Desktop E2E Summary", flush=True)
        print("=" * 100, flush=True)
        print(f"{'Case':<54} {'Status':<8} {'Time':>8}  {'Note'}", flush=True)
        print("-" * 100, flush=True)
        passed = failed = skipped = 0
        total_s = 0.0
        for r in self.results:
            full = f"{r.stage}::{r.name}"
            if len(full) > 53:
                full = full[:50] + "..."
            note = r.note.replace("\r", " ").replace("\n", " ")
            if len(note) > 64:
                note = note[:61] + "..."
            print(f"{full:<54} {r.status:<8} {r.duration_s:>7.2f}s  {note}", flush=True)
            total_s += r.duration_s
            if r.status == "PASS":
                passed += 1
            elif r.status == "FAIL":
                failed += 1
            else:
                skipped += 1
        print("-" * 100, flush=True)
        print(
            f"Total: {len(self.results)} | PASS: {passed} | FAIL: {failed} | SKIP: {skipped} | "
            f"Elapsed: {total_s:.2f}s",
            flush=True,
        )
        print("=" * 100, flush=True)
        return 1 if failed > 0 else 0


# ============================================================================
# Shared Helpers & Named Pipe IPC Client
# ============================================================================


def run_cmd(
    args: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: float = 300.0,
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


def normalize_path_segment(seg: str) -> str:
    s = seg.strip().strip('"')
    while len(s) > 3 and s.endswith(("\\", "/")):
        s = s[:-1]
    return s.replace("/", "\\").upper()


def path_contains_dir(path_val: str, target_dir: str) -> bool:
    target_norm = normalize_path_segment(target_dir)
    if not target_norm:
        return False
    for item in path_val.split(";"):
        if normalize_path_segment(item) == target_norm:
            return True
    return False


def pick_free_drive_letter(preferred_first: str = "W") -> str:
    base_order = [preferred_first.upper().rstrip(":\\")] + [
        "W",
        "M",
        "V",
        "U",
        "T",
        "S",
        "R",
        "Q",
        "P",
        "N",
        "K",
        "J",
        "Y",
        "Z",
    ]
    seen: set[str] = set()
    used_mask = 0
    if is_windows():
        k32 = ctypes.windll.kernel32
        k32.GetLogicalDrives.restype = ctypes.c_uint32
        used_mask = int(k32.GetLogicalDrives())
    for letter in base_order:
        if not letter or len(letter) != 1 or not letter.isalpha() or letter in seen:
            continue
        seen.add(letter)
        bit = 1 << (ord(letter) - ord("A"))
        if used_mask and (used_mask & bit):
            continue
        if not os.path.exists(f"{letter}:\\"):
            return f"{letter}:"
    raise RuntimeError("No free Windows drive letter available")


def resolve_single_volume_dir(mount_entry: dict[str, Any], vol: dict[str, Any]) -> Path:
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


def pick_primary_volume_and_dir(mount_entry: dict[str, Any]) -> tuple[dict[str, Any] | None, Path]:
    mp_raw = str(mount_entry.get("mount_point") or "")
    if not mp_raw:
        raise AssertionError(f"Mount entry missing mount_point: {mount_entry}")
    root = Path(normalize_mount_path(mp_raw))
    vols = mount_entry.get("volumes") or []
    for v in vols:
        p = resolve_single_volume_dir(mount_entry, v)
        if p.exists():
            return v, p
    if vols:
        return vols[0], resolve_single_volume_dir(mount_entry, vols[0])
    return None, root


def assert_write_rejected(directory: Path, probe_name: str = ".e2e_ro_probe.tmp") -> None:
    probe = directory / probe_name
    try:
        with open(probe, "wb") as f:
            f.write(b"must-be-rejected")
            f.flush()
    except (PermissionError, OSError):
        return
    try:
        probe.unlink(missing_ok=True)
    except OSError:
        pass
    raise AssertionError(f"Expected write rejection on read-only volume, but creating {probe} succeeded")


class PipeDaemonClient:
    """Pure-stdlib Windows Named Pipe client speaking AnyMacFS length-prefixed JSON IPC frames."""

    def __init__(self, pipe_path: str = DEFAULT_PIPE) -> None:
        self.pipe_path = pipe_path
        self._req_id = 0

    def request(
        self,
        method: str,
        path_and_query: str,
        payload: dict[str, Any] | None = None,
        *,
        open_timeout: float = 10.0,
    ) -> tuple[int, dict[str, Any]]:
        if not is_windows():
            raise RuntimeError("Named Pipe IPC client requires Windows")
        self._req_id += 1
        req_id = self._req_id
        body_bytes = json.dumps(payload).encode("utf-8") if payload is not None else b""
        frame = json.dumps(
            {
                "req_id": req_id,
                "req": {
                    "method": method.upper(),
                    "path_and_query": path_and_query,
                    "body": list(body_bytes),
                },
            }
        ).encode("utf-8")

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.WaitNamedPipeW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32]
        k32.WaitNamedPipeW.restype = ctypes.c_int

        deadline = time.monotonic() + open_timeout
        fh = None
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            try:
                fh = open(self.pipe_path, "r+b", buffering=0)
                break
            except OSError as exc:
                last_err = exc
                k32.WaitNamedPipeW(self.pipe_path, 200)
                time.sleep(0.05)
        if fh is None:
            raise RuntimeError(f"Failed opening Named Pipe {self.pipe_path}: {last_err}")

        with fh:
            fh.write(struct.pack(">I", len(frame)) + frame)
            hdr = b""
            while len(hdr) < 4:
                chunk = fh.read(4 - len(hdr))
                if not chunk:
                    raise RuntimeError("Named Pipe closed before response length header")
                hdr += chunk
            resp_len = struct.unpack(">I", hdr)[0]
            raw_resp = b""
            while len(raw_resp) < resp_len:
                chunk = fh.read(resp_len - len(raw_resp))
                if not chunk:
                    raise RuntimeError("Named Pipe closed mid-frame")
                raw_resp += chunk

        outer = json.loads(raw_resp.decode("utf-8", errors="replace"))
        if outer.get("req_id") != req_id:
            raise AssertionError(f"IPC req_id mismatch: expected {req_id}, got {outer.get('req_id')}")
        reply_Field = outer.get("reply") or {}
        if "Err" in reply_Field:
            raise RuntimeError(f"Daemon IPC error: {reply_Field['Err']}")
        rep = reply_Field["Ok"]
        status = int(rep["status"])
        rep_bytes = bytes(rep.get("body") or [])
        if not rep_bytes:
            return status, {}
        text = rep_bytes.decode("utf-8", errors="replace")
        try:
            return status, json.loads(text)
        except json.JSONDecodeError:
            return status, {"raw": text}

    def status(self) -> dict[str, Any]:
        code, body = self.request("GET", "/api/v1/status")
        if code != 200:
            raise AssertionError(f"GET /api/v1/status failed ({code}): {body}")
        return body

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
            for m in st.get("mounts") or []:
                if m.get("mount_id") == mount_id:
                    last_entry = m
                    phase = str(m.get("phase") or "")
                    if phase in target_phases:
                        return m
                    if phase == "error" and "error" not in target_phases:
                        raise AssertionError(
                            f"Mount {mount_id} entered error phase: {m.get('error')} (entry={m})"
                        )
                    break
            time.sleep(0.5)
        raise TimeoutError(
            f"Timed out after {timeout:.0f}s waiting for mount {mount_id} -> {sorted(target_phases)}; "
            f"last={last_entry}"
        )

    def mount_and_wait(
        self,
        params: dict[str, Any],
        *,
        expect_phases: set[str] | None = None,
        timeout: float,
    ) -> tuple[str, dict[str, Any]]:
        code, body = self.request("POST", "/api/v1/mount", params)
        if code not in (200, 202):
            raise AssertionError(f"POST /api/v1/mount expected 200/202, got {code}: {body}")
        mount_id = str(body.get("mount_id") or "")
        if not mount_id:
            raise AssertionError(f"POST /api/v1/mount missing mount_id: {body}")
        entry = self.wait_mount_phase(mount_id, expect_phases or {"mounted"}, timeout=timeout)
        return mount_id, entry


# ============================================================================
# Windows Process, Security SID, Registry & Window Inspection Helpers
# ============================================================================


def list_processes_with_session(image_name: str) -> list[tuple[int, int]]:
    """Returns list of (pid, session_id) for processes matching image_name."""
    if not is_windows():
        return []
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.ProcessIdToSessionId.argtypes = [ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32)]
    k32.ProcessIdToSessionId.restype = ctypes.c_int

    proc = run_cmd(
        ["tasklist", "/FI", f"IMAGENAME eq {image_name}", "/FO", "CSV", "/NH"],
        timeout=15.0,
    )
    out: list[tuple[int, int]] = []
    if proc.returncode != 0:
        return out
    for row in csv.reader(io.StringIO(proc.stdout)):
        if len(row) >= 2 and row[0].strip().lower() == image_name.lower():
            try:
                pid = int(row[1].strip())
            except ValueError:
                continue
            sid = ctypes.c_uint32(0)
            if k32.ProcessIdToSessionId(pid, ctypes.byref(sid)):
                out.append((pid, int(sid.value)))
            else:
                out.append((pid, -1))
    return out


def query_process_session_id(pid: int) -> int:
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.ProcessIdToSessionId.argtypes = [ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32)]
    k32.ProcessIdToSessionId.restype = ctypes.c_int
    sid = ctypes.c_uint32(0)
    if not k32.ProcessIdToSessionId(pid, ctypes.byref(sid)):
        raise OSError(ctypes.get_last_error(), f"ProcessIdToSessionId({pid}) failed")
    return int(sid.value)


def is_current_token_elevated() -> bool:
    if not is_windows():
        return False
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    adv = ctypes.WinDLL("advapi32", use_last_error=True)
    k32.GetCurrentProcess.restype = wintypes.HANDLE
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    adv.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
    adv.OpenProcessToken.restype = wintypes.BOOL
    adv.GetTokenInformation.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
    ]
    adv.GetTokenInformation.restype = wintypes.BOOL

    tok = wintypes.HANDLE()
    if not adv.OpenProcessToken(k32.GetCurrentProcess(), 0x0008, ctypes.byref(tok)):
        return False
    try:
        elev = wintypes.DWORD(0)
        rlen = wintypes.DWORD(0)
        if not adv.GetTokenInformation(
            tok, 20, ctypes.byref(elev), ctypes.sizeof(elev), ctypes.byref(rlen)
        ):
            return False
        return bool(elev.value != 0)
    finally:
        k32.CloseHandle(tok)


def get_token_user_sid_and_name(token_handle: Any | None = None) -> tuple[str, str]:
    """Returns (sid_string, 'DOMAIN\\User') for `token_handle` or the current process token."""
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    adv = ctypes.WinDLL("advapi32", use_last_error=True)
    k32.GetCurrentProcess.restype = wintypes.HANDLE
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.LocalFree.argtypes = [ctypes.c_void_p]
    adv.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
    adv.OpenProcessToken.restype = wintypes.BOOL
    adv.GetTokenInformation.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
    ]
    adv.GetTokenInformation.restype = wintypes.BOOL
    adv.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.LPWSTR)]
    adv.ConvertSidToStringSidW.restype = wintypes.BOOL
    adv.LookupAccountSidW.argtypes = [
        wintypes.LPCWSTR,
        ctypes.c_void_p,
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.POINTER(ctypes.c_int),
    ]
    adv.LookupAccountSidW.restype = wintypes.BOOL

    class SID_AND_ATTRIBUTES(ctypes.Structure):
        _fields_ = [("Sid", ctypes.c_void_p), ("Attributes", wintypes.DWORD)]

    close_tok = False
    tok = token_handle
    if tok is None:
        tok = wintypes.HANDLE()
        if not adv.OpenProcessToken(k32.GetCurrentProcess(), 0x0008, ctypes.byref(tok)):
            raise OSError(ctypes.get_last_error(), "OpenProcessToken(TOKEN_QUERY) failed")
        close_tok = True

    try:
        needed = wintypes.DWORD(0)
        adv.GetTokenInformation(tok, 1, None, 0, ctypes.byref(needed))
        buf = ctypes.create_string_buffer(needed.value)
        if not adv.GetTokenInformation(tok, 1, buf, needed.value, ctypes.byref(needed)):
            raise OSError(ctypes.get_last_error(), "GetTokenInformation(TokenUser) failed")
        saa = SID_AND_ATTRIBUTES.from_buffer(buf)
        str_ptr = wintypes.LPWSTR()
        if not adv.ConvertSidToStringSidW(saa.Sid, ctypes.byref(str_ptr)):
            raise OSError(ctypes.get_last_error(), "ConvertSidToStringSidW failed")
        try:
            sid_str = str(str_ptr.value)
        finally:
            k32.LocalFree(ctypes.cast(str_ptr, ctypes.c_void_p))

        name_len = wintypes.DWORD(256)
        dom_len = wintypes.DWORD(256)
        name_buf = ctypes.create_unicode_buffer(256)
        dom_buf = ctypes.create_unicode_buffer(256)
        use = ctypes.c_int(0)
        acct = sid_str
        if adv.LookupAccountSidW(
            None,
            saa.Sid,
            name_buf,
            ctypes.byref(name_len),
            dom_buf,
            ctypes.byref(dom_len),
            ctypes.byref(use),
        ):
            acct = f"{dom_buf.value}\\{name_buf.value}" if dom_buf.value else name_buf.value
        return sid_str, acct
    finally:
        if close_tok:
            k32.CloseHandle(tok)


def get_path_owner_sid_and_name(target: Path) -> tuple[str, str]:
    """Queries the file/directory Security Descriptor Owner SID and account name."""
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    adv = ctypes.WinDLL("advapi32", use_last_error=True)
    k32.LocalFree.argtypes = [ctypes.c_void_p]
    adv.GetNamedSecurityInfoW.argtypes = [
        wintypes.LPCWSTR,
        ctypes.c_int,
        wintypes.DWORD,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    adv.GetNamedSecurityInfoW.restype = wintypes.DWORD
    adv.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.LPWSTR)]
    adv.ConvertSidToStringSidW.restype = wintypes.BOOL
    adv.LookupAccountSidW.argtypes = [
        wintypes.LPCWSTR,
        ctypes.c_void_p,
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
        ctypes.POINTER(ctypes.c_int),
    ]
    adv.LookupAccountSidW.restype = wintypes.BOOL

    psid = ctypes.c_void_p()
    psd = ctypes.c_void_p()
    # SE_FILE_OBJECT = 1, OWNER_SECURITY_INFORMATION = 1
    rc = adv.GetNamedSecurityInfoW(
        str(target), 1, 1, ctypes.byref(psid), None, None, None, ctypes.byref(psd)
    )
    if rc != 0:
        raise OSError(rc, f"GetNamedSecurityInfoW({target}) failed with error {rc}")
    try:
        str_ptr = wintypes.LPWSTR()
        if not adv.ConvertSidToStringSidW(psid, ctypes.byref(str_ptr)):
            raise OSError(ctypes.get_last_error(), "ConvertSidToStringSidW failed")
        try:
            sid_str = str(str_ptr.value)
        finally:
            k32.LocalFree(ctypes.cast(str_ptr, ctypes.c_void_p))

        name_len = wintypes.DWORD(256)
        dom_len = wintypes.DWORD(256)
        name_buf = ctypes.create_unicode_buffer(256)
        dom_buf = ctypes.create_unicode_buffer(256)
        use = ctypes.c_int(0)
        acct = sid_str
        if adv.LookupAccountSidW(
            None,
            psid,
            name_buf,
            ctypes.byref(name_len),
            dom_buf,
            ctypes.byref(dom_len),
            ctypes.byref(use),
        ):
            acct = f"{dom_buf.value}\\{name_buf.value}" if dom_buf.value else name_buf.value
        return sid_str, acct
    finally:
        if psd:
            k32.LocalFree(psd)


def expand_win_env_strings(raw: str) -> str:
    if not is_windows() or "%" not in raw:
        return raw
    from ctypes import wintypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.ExpandEnvironmentStringsW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
    k32.ExpandEnvironmentStringsW.restype = wintypes.DWORD
    needed = k32.ExpandEnvironmentStringsW(raw, None, 0)
    if needed == 0:
        return raw
    buf = ctypes.create_unicode_buffer(needed + 2)
    if k32.ExpandEnvironmentStringsW(raw, buf, needed + 2) == 0:
        return raw
    return buf.value


def read_system_path_registry() -> str:
    import winreg

    with winreg.OpenKey(
        winreg.HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        0,
        winreg.KEY_READ,
    ) as key:
        val, _ = winreg.QueryValueEx(key, "Path")
        return str(val)


def read_user_path_registry() -> str:
    import winreg

    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Environment", 0, winreg.KEY_READ) as key:
            val, _ = winreg.QueryValueEx(key, "Path")
            return str(val)
    except FileNotFoundError:
        return ""


def read_hkcu_autostart_value(value_name: str = "AnyMacFS", user_sid: str | None = None) -> str | None:
    import winreg

    subkey = r"Software\Microsoft\Windows\CurrentVersion\Run"
    roots: list[tuple[Any, str]] = [(winreg.HKEY_CURRENT_USER, subkey)]
    if user_sid:
        roots.append((winreg.HKEY_USERS, rf"{user_sid}\{subkey}"))
    for root, sk in roots:
        try:
            with winreg.OpenKey(root, sk, 0, winreg.KEY_READ) as key:
                val, _ = winreg.QueryValueEx(key, value_name)
                return str(val)
        except FileNotFoundError:
            continue
    return None


def build_clean_desktop_user_env(user_profile: str) -> dict[str, str]:
    """Builds a clean user environment stripped of test overrides and refreshed from registry PATH."""
    env: dict[str, str] = {}
    strip_upper = {k.upper() for k in OVERRIDDEN_ENV_KEYS}
    for k, v in os.environ.items():
        if k.upper() in strip_upper:
            continue
        env[k] = v
    env["USERPROFILE"] = user_profile
    env["LOCALAPPDATA"] = str(Path(user_profile) / "AppData" / "Local")
    env["APPDATA"] = str(Path(user_profile) / "AppData" / "Roaming")
    sys_path = expand_win_env_strings(read_system_path_registry())
    usr_path = expand_win_env_strings(read_user_path_registry())
    merged_parts = [p for p in (sys_path, usr_path) if p.strip()]
    env["PATH"] = ";".join(merged_parts)
    return env


def list_explorer_folder_windows() -> set[int]:
    """Enumerates visible Explorer folder windows (`CabinetWClass` / `ExploreWClass`) in current session."""
    if not is_windows():
        return set()
    from ctypes import wintypes

    user32 = ctypes.WinDLL("user32", use_last_error=True)
    EnumWindowsProc = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    hwnds: set[int] = set()

    def _cb(hwnd: int, _lp: int) -> bool:
        if user32.IsWindowVisible(hwnd):
            cls_buf = ctypes.create_unicode_buffer(64)
            n = user32.GetClassNameW(hwnd, cls_buf, 64)
            if n > 0 and cls_buf.value in ("CabinetWClass", "ExploreWClass"):
                hwnds.add(int(hwnd))
        return True

    user32.EnumWindows(EnumWindowsProc(_cb), 0)
    return hwnds


def close_specific_windows_gracefully(hwnds: set[int], timeout: float = 8.0) -> None:
    """Posts WM_CLOSE ONLY to the specified window handles (NEVER kills explorer.exe)."""
    if not is_windows() or not hwnds:
        return
    WM_CLOSE = 0x0010
    user32 = ctypes.WinDLL("user32", use_last_error=True)
    for h in hwnds:
        if user32.IsWindow(h):
            user32.PostMessageW(h, WM_CLOSE, 0, 0)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        remaining = [h for h in hwnds if user32.IsWindow(h) and user32.IsWindowVisible(h)]
        if not remaining:
            return
        time.sleep(0.2)
        for h in remaining:
            user32.PostMessageW(h, WM_CLOSE, 0, 0)


# ============================================================================
# Mode B: Session 1 Unprivileged Worker (runs directly under explorer.exe token!)
# ============================================================================


def run_internal_s1_unpriv_worker(cfg_path: Path) -> int:
    from ctypes import wintypes

    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
    install_dir = Path(cfg["install_dir"])
    images_dir = Path(cfg["images_dir"])
    work_dir = Path(cfg["work_dir"])
    physical_disk: str | None = cfg.get("physical_disk")
    conflict_drive: str | None = cfg.get("physical_conflict_drive")
    fv_passphrase: str | None = cfg.get("fv_passphrase")
    user_profile = Path(cfg["user_profile"])
    macdrives_existed_before = bool(cfg.get("macdrives_existed_before", False))
    worker_report_path = Path(cfg["worker_report_path"])

    cases: list[dict[str, Any]] = []
    pipe = PipeDaemonClient(DEFAULT_PIPE)
    new_explorer_hwnds: set[int] = set()
    active_mount_ids: list[str] = []

    def _run_subcase(name: str, fn: Callable[[], str]) -> bool:
        t0 = time.monotonic()
        try:
            note = fn()
            cases.append(
                {"name": name, "status": "PASS", "duration_s": time.monotonic() - t0, "note": note}
            )
            return True
        except SkipTest as exc:
            cases.append(
                {"name": name, "status": "SKIP", "duration_s": time.monotonic() - t0, "note": str(exc)}
            )
            return True
        except BaseException as exc:
            cases.append(
                {
                    "name": name,
                    "status": "FAIL",
                    "duration_s": time.monotonic() - t0,
                    "note": f"{type(exc).__name__}: {exc}",
                    "traceback": traceback.format_exc(),
                }
            )
            return False

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    k32.CreateFileW.restype = wintypes.HANDLE
    k32.CloseHandle.argtypes = [wintypes.HANDLE]

    rw_macdrives_img = work_dir / "s1_rw_macdrives.img"
    rw_drive_img = work_dir / "s1_rw_drive.img"
    state_bag: dict[str, Any] = {}

    try:
        # 1. Verify genuine unprivileged Session 1 context, PATH resolution, list --json & direct mount guard
        def _case_unpriv_context_cli_list_and_mount_guard() -> str:
            my_sid_num = query_process_session_id(os.getpid())
            assert my_sid_num != 0, f"Worker must run in interactive Session != 0, got {my_sid_num}"
            assert not is_current_token_elevated(), "Worker token is unexpectedly elevated (TokenIsElevated != 0)!"
            for env_key in OVERRIDDEN_ENV_KEYS:
                assert env_key not in os.environ, f"Override env var {env_key} leaked into worker"

            # Direct open of PhysicalDrive0 MUST fail with ERROR_ACCESS_DENIED (5)
            h_raw = k32.CreateFileW(r"\\.\PhysicalDrive0", 0x80000000, 3, None, 3, 0, None)
            raw_err = ctypes.get_last_error()
            if h_raw != ctypes.c_void_p(-1).value and h_raw is not None:
                k32.CloseHandle(h_raw)
                raise AssertionError("Unprivileged worker unexpectedly opened \\\\.\\PhysicalDrive0 directly!")
            assert raw_err == 5, f"Expected ERROR_ACCESS_DENIED (5) on PhysicalDrive0, got {raw_err}"

            # Resolve anymacfs-cli via system PATH added by Inno Setup
            which_cli = shutil.which("anymacfs-cli")
            assert which_cli is not None, f"anymacfs-cli not found in PATH={os.environ.get('PATH')}"
            expected_cli = install_dir / "anymacfs-cli.exe"
            assert os.path.normcase(str(Path(which_cli).resolve())) == os.path.normcase(
                str(expected_cli.resolve())
            ), f"PATH resolved {which_cli}, expected {expected_cli}"

            # Unprivileged `anymacfs-cli list --json` via default system service pipe
            res = run_cmd(["anymacfs-cli.exe", "list", "--json"], timeout=30.0)
            assert res.returncode == 0, f"anymacfs-cli list --json failed (rc={res.returncode}): {res.stderr}"
            disks = json.loads(res.stdout)
            phys = [d for d in disks if "PhysicalDrive" in str(d.get("path") or "")]
            assert len(phys) >= 1, f"Expected >=1 PhysicalDrive from service, got {disks}"
            denied = [d.get("path") for d in phys if d.get("access_denied") is not False]
            assert not denied, f"Physical disks reported access_denied=True via service: {denied}"
            if physical_disk:
                matched_pd = [
                    d
                    for d in phys
                    if str(d.get("path") or "").lower() == physical_disk.lower()
                ]
                assert matched_pd, f"Configured physical disk {physical_disk} not in list: {phys}"

            # Direct foreground `anymacfs-cli mount \\.\PhysicalDrive0` must stay local (not silently
            # background-forwarded) and emit the helpful desktop/admin guidance message.
            m_res = run_cmd(
                ["anymacfs-cli.exe", "mount", r"\\.\PhysicalDrive0", "--read-only"],
                timeout=15.0,
            )
            assert m_res.returncode != 0, "Unprivileged direct CLI mount of PhysicalDrive0 unexpectedly succeeded"
            combined = f"{m_res.stdout}\n{m_res.stderr}"
            assert "AnyMacFS 桌面客户端" in combined or "管理员" in combined, (
                f"Expected friendly permission guidance, got: {combined}"
            )

            user_sid, user_acct = get_token_user_sid_and_name()
            state_bag["user_sid"] = user_sid
            state_bag["user_acct"] = user_acct
            return (
                f"session={my_sid_num}, TokenIsElevated=0, user={user_acct}, "
                f"PATH=ok, phys_disks={len(phys)}(access_denied=False)"
            )

        # 2. Unprivileged VM RW default mount (<profile>\MacDrives\<slug>) + owner check + live RO/RW toggle
        def _case_vm_rw_default_macdrives_and_live_toggle() -> str:
            src_img = images_dir / "apfs_plain.img"
            if not src_img.is_file():
                raise AssertionError(f"Missing source image: {src_img}")
            shutil.copy2(src_img, rw_macdrives_img)

            # Omit mount_point so Session 0 LocalSystem service resolves <profile>\MacDrives\<slug>
            # via ImpersonateNamedPipeClient!
            mid, entry = pipe.mount_and_wait(
                {"target": str(rw_macdrives_img), "engine": "vm", "read_only": False},
                timeout=VM_MOUNT_TIMEOUT_SECS,
            )
            active_mount_ids.append(mid)
            state_bag["macdrives_mid"] = mid

            mp_str = str(entry.get("mount_point") or "")
            state_bag["macdrives_mp"] = mp_str
            expected_parent = user_profile / "MacDrives"
            mp_path = Path(normalize_mount_path(mp_str))
            assert "systemprofile" not in mp_str.lower(), (
                f"Default mount leaked into systemprofile instead of desktop user profile: {mp_str}"
            )
            assert os.path.normcase(str(mp_path.parent)) == os.path.normcase(str(expected_parent)), (
                f"Expected mount parent {expected_parent}, got {mp_path}"
            )
            assert entry.get("read_only") is False, f"Expected read_only=False: {entry}"

            # Verify <profile>\MacDrives owner SID belongs to the unprivileged desktop user
            owner_sid, owner_acct = get_path_owner_sid_and_name(expected_parent)
            user_sid = state_bag["user_sid"]
            if not macdrives_existed_before:
                assert owner_sid == user_sid, (
                    f"Newly created {expected_parent} owner SID is {owner_sid} ({owner_acct}), "
                    f"expected unprivileged user {user_sid} ({state_bag['user_acct']})"
                )

            vol, vol_dir = pick_primary_volume_and_dir(entry)
            assert vol is not None, f"Expected mounted volume metadata in {entry}"

            # Perform real unprivileged create dir, 1 MiB write + fsync + SHA-256, rename, delete
            rw_sub = vol_dir / "__s1_installer_macdrives_rw__"
            rw_sub.mkdir(parents=True, exist_ok=True)

            payload_a = b"macdrives-vm-rw-header\n" + os.urandom(1024 * 1024 + 37)
            sha_a = hashlib.sha256(payload_a).hexdigest()
            file_a = rw_sub / "payload_a.bin"
            with open(file_a, "wb") as f:
                f.write(payload_a)
                f.flush()
                os.fsync(f.fileno())
            assert hashlib.sha256(file_a.read_bytes()).hexdigest() == sha_a

            before_ren = rw_sub / "before_rename.txt"
            after_ren = rw_sub / "after_rename.txt"
            before_ren.write_text("renamed-under-session1-unpriv-token\n", encoding="utf-8")
            os.replace(before_ren, after_ren)
            assert not before_ren.exists()
            assert after_ren.read_text(encoding="utf-8") == "renamed-under-session1-unpriv-token\n"

            del_file = rw_sub / "to_be_deleted.txt"
            del_file.write_text("ephemeral-delete-me\n", encoding="utf-8")
            assert del_file.is_file()
            del_file.unlink()
            assert not del_file.exists()

            # Live per-volume RO -> RW dynamic toggle under unprivileged client
            assert vol.get("can_toggle_read_only") is True, f"Expected toggleable volume: {vol}"
            t_code1, t_body1 = pipe.request(
                "POST",
                "/api/v1/volumes/access",
                {
                    "mount_id": mid,
                    "vol_id": vol["vol_id"],
                    "device": vol["dev"],
                    "read_only": True,
                },
            )
            assert t_code1 == 200 and t_body1.get("ok") and t_body1.get("read_only") is True, (
                f"Live toggle -> RO failed ({t_code1}): {t_body1}"
            )
            assert_write_rejected(rw_sub, ".ro_toggle_blocked.tmp")
            # Existing file remains readable while volume is toggled RO
            assert hashlib.sha256(file_a.read_bytes()).hexdigest() == sha_a

            t_code2, t_body2 = pipe.request(
                "POST",
                "/api/v1/volumes/access",
                {
                    "mount_id": mid,
                    "vol_id": vol["vol_id"],
                    "device": vol["dev"],
                    "read_only": False,
                },
            )
            assert t_code2 == 200 and t_body2.get("ok") and t_body2.get("read_only") is False, (
                f"Live toggle -> RW failed ({t_code2}): {t_body2}"
            )
            after_toggle = rw_sub / "after_toggle_rw.txt"
            after_toggle.write_text("writable-again-after-live-toggle\n", encoding="utf-8")
            assert after_toggle.read_text(encoding="utf-8") == "writable-again-after-live-toggle\n"

            state_bag["macdrives_sha_a"] = sha_a
            state_bag["macdrives_sub_rel"] = "__s1_installer_macdrives_rw__"
            return (
                f"mp={mp_str}, MacDrives_owner={owner_acct}, "
                f"1MiB_sha={sha_a[:12]}, rename+del+live_RO_RW_toggle=ok"
            )

        # 3. Unprivileged VM RW explicit drive-letter mount (e.g. W:) full I/O
        def _case_vm_rw_drive_letter_full_io() -> str:
            src_img = images_dir / "apfs_plain.img"
            shutil.copy2(src_img, rw_drive_img)
            drive = pick_free_drive_letter("W")

            mid, entry = pipe.mount_and_wait(
                {
                    "target": str(rw_drive_img),
                    "mount_point": drive,
                    "engine": "vm",
                    "read_only": False,
                },
                timeout=VM_MOUNT_TIMEOUT_SECS,
            )
            active_mount_ids.append(mid)
            state_bag["drive_mid"] = mid
            state_bag["drive_letter"] = drive

            _, vol_dir = pick_primary_volume_and_dir(entry)
            drv_sub = vol_dir / "__s1_installer_drive_rw__"
            drv_sub.mkdir(parents=True, exist_ok=True)

            payload_d = b"drive-letter-vm-rw\n" + os.urandom(1024 * 1024 + 73)
            sha_d = hashlib.sha256(payload_d).hexdigest()
            file_d = drv_sub / "drive_payload.bin"
            with open(file_d, "wb") as f:
                f.write(payload_d)
                f.flush()
                os.fsync(f.fileno())
            assert hashlib.sha256(file_d.read_bytes()).hexdigest() == sha_d

            orig = drv_sub / "orig_name.txt"
            final = drv_sub / "final_name.txt"
            orig.write_text("drive-letter-rename-ok\n", encoding="utf-8")
            os.replace(orig, final)
            assert not orig.exists()
            assert final.read_text(encoding="utf-8") == "drive-letter-rename-ok\n"

            tmp_del = drv_sub / "temp_del.txt"
            tmp_del.write_text("delete-on-drive-letter\n", encoding="utf-8")
            tmp_del.unlink()
            assert not tmp_del.exists()

            state_bag["drive_sha_d"] = sha_d
            state_bag["drive_sub_rel"] = "__s1_installer_drive_rw__"
            return f"drive={drive}, 1MiB_sha={sha_d[:12]}, create+write+rename+delete=ok"

        # 4. Session 0 open-folder isolation + Session 1 Explorer open/WM_CLOSE + CLI status/unmount
        def _case_open_folder_isolation_explorer_window_and_cli_unmount() -> str:
            drive = state_bag["drive_letter"]
            drive_mid = state_bag["drive_mid"]
            macdrives_mid = state_bag["macdrives_mid"]
            macdrives_mp = state_bag["macdrives_mp"]

            # Part A: Direct POST /api/v1/system/open-folder to Session 0 service
            s0_explorers_before = [p for p, sid in list_processes_with_session("explorer.exe") if sid == 0]
            assert not s0_explorers_before, f"Unexpected pre-existing Session 0 explorer.exe: {s0_explorers_before}"

            esc_code, esc_body = pipe.request(
                "POST", "/api/v1/system/open-folder", {"mount_id": drive_mid, "path": r"..\secret"}
            )
            assert esc_code in (400, 403) and esc_body.get("error") != "no_desktop_gui", (
                f"Expected path escape rejection 400/403 before GUI check, got {esc_code}: {esc_body}"
            )

            miss_code, miss_body = pipe.request(
                "POST",
                "/api/v1/system/open-folder",
                {"mount_id": drive_mid, "path": "/__s0_nonexistent_probe__"},
            )
            assert miss_code == 404 and miss_body.get("error") == "not_found", (
                f"Expected 404/not_found on drive-root canonicalization check, got {miss_code}: {miss_body}"
            )

            for check_mid in (drive_mid, macdrives_mid):
                ok_guard_code, ok_guard_body = pipe.request(
                    "POST", "/api/v1/system/open-folder", {"mount_id": check_mid, "path": ""}
                )
                assert ok_guard_code == 400 and ok_guard_body.get("error") == "no_desktop_gui", (
                    f"Session 0 service MUST reject valid open-folder with 400/no_desktop_gui, "
                    f"got {ok_guard_code}: {ok_guard_body}"
                )

            time.sleep(0.5)
            s0_explorers_after = [p for p, sid in list_processes_with_session("explorer.exe") if sid == 0]
            assert not s0_explorers_after, (
                f"Session 0 service spawned ghost SYSTEM explorer.exe process(es): {s0_explorers_after}!"
            )

            # Part B: Open mounted drive root in real Session 1 Explorer via ShellExecuteExW("open", "W:\\")
            s1_explorers_before = {p for p, sid in list_processes_with_session("explorer.exe") if sid != 0}
            assert s1_explorers_before, "No active Session 1 explorer.exe shell found"

            before_hwnds = list_explorer_folder_windows()
            drive_root_str = normalize_drive_root(drive)

            shell32 = ctypes.WinDLL("shell32", use_last_error=True)

            class SHELLEXECUTEINFOW(ctypes.Structure):
                _fields_ = [
                    ("cbSize", wintypes.DWORD),
                    ("fMask", wintypes.ULONG),
                    ("hwnd", wintypes.HWND),
                    ("lpVerb", wintypes.LPCWSTR),
                    ("lpFile", wintypes.LPCWSTR),
                    ("lpParameters", wintypes.LPCWSTR),
                    ("lpDirectory", wintypes.LPCWSTR),
                    ("nShow", ctypes.c_int),
                    ("hInstApp", wintypes.HINSTANCE),
                    ("lpIDList", ctypes.c_void_p),
                    ("lpClass", wintypes.LPCWSTR),
                    ("hkeyClass", wintypes.HANDLE),
                    ("dwHotKey", wintypes.DWORD),
                    ("hIconOrMonitor", wintypes.HANDLE),
                    ("hProcess", wintypes.HANDLE),
                ]

            shell32.ShellExecuteExW.argtypes = [ctypes.POINTER(SHELLEXECUTEINFOW)]
            shell32.ShellExecuteExW.restype = wintypes.BOOL

            sei = SHELLEXECUTEINFOW()
            sei.cbSize = ctypes.sizeof(SHELLEXECUTEINFOW)
            sei.lpVerb = "open"
            sei.lpFile = drive_root_str
            sei.nShow = 1  # SW_SHOWNORMAL
            if not shell32.ShellExecuteExW(ctypes.byref(sei)):
                raise OSError(ctypes.get_last_error(), f"ShellExecuteExW(open, {drive_root_str}) failed")

            win_deadline = time.monotonic() + 12.0
            opened_hwnds: set[int] = set()
            while time.monotonic() < win_deadline:
                cur_hwnds = list_explorer_folder_windows()
                diff = cur_hwnds - before_hwnds
                if diff:
                    opened_hwnds = diff
                    new_explorer_hwnds.update(diff)
                    break
                time.sleep(0.25)
            assert opened_hwnds, f"Timed out waiting for Session 1 Explorer CabinetWClass window for {drive_root_str}"

            # Give Explorer a brief moment to enumerate the directory, then close ONLY the new window(s)
            time.sleep(0.8)
            close_specific_windows_gracefully(opened_hwnds, timeout=8.0)
            new_explorer_hwnds.difference_update(opened_hwnds)

            # Confirm user's Session 1 desktop shell explorer.exe was NOT killed
            s1_explorers_after = {p for p, sid in list_processes_with_session("explorer.exe") if sid != 0}
            assert s1_explorers_before.issubset(s1_explorers_after), (
                f"Session 1 desktop explorer.exe PIDs {s1_explorers_before} disappeared: {s1_explorers_after}!"
            )

            # Wait up to 6s for Windows Shell to release its directory handle on W:\
            busy_deadline = time.monotonic() + 6.0
            while time.monotonic() < busy_deadline:
                b_code, b_body = pipe.request("GET", f"/api/v1/mount/busy?mount_id={drive_mid}")
                if b_code == 200 and not b_body.get("busy"):
                    break
                time.sleep(0.25)

            # Part C: Unprivileged CLI `status --json` & `unmount` collaboration with Session 0 service
            st_res = run_cmd(["anymacfs-cli.exe", "status", "--json"], timeout=20.0)
            assert st_res.returncode == 0, f"CLI status --json failed: {st_res.stderr}"
            st_json = json.loads(st_res.stdout)
            assert st_json.get("phase") == "mounted", f"Expected phase=mounted in CLI status: {st_json}"
            cli_mount_ids = {m.get("mount_id") for m in st_json.get("mounts") or []}
            assert drive_mid in cli_mount_ids and macdrives_mid in cli_mount_ids, (
                f"CLI status --json missing active service mounts: {st_json}"
            )

            # Safety guard: non-matching unmount target MUST fail and MUST NOT eject active mounts!
            bad_um = run_cmd(
                ["anymacfs-cli.exe", "unmount", r"C:\__anymacfs_definitely_unmounted_e2e_probe__"],
                timeout=20.0,
            )
            assert bad_um.returncode != 0, "Expected non-matching CLI unmount to exit non-zero"
            st_after_bad = json.loads(run_cmd(["anymacfs-cli.exe", "status", "--json"], timeout=20.0).stdout)
            assert len(st_after_bad.get("mounts") or []) == 2, (
                f"Non-matching CLI unmount accidentally ejected active mounts: {st_after_bad}"
            )

            # Non-forced safe unmount of `W:` via unprivileged CLI (proves closed Explorer left 0 busy locks)
            um_drive = run_cmd(["anymacfs-cli.exe", "unmount", drive], timeout=UNMOUNT_TIMEOUT_SECS)
            assert um_drive.returncode == 0, (
                f"CLI unmount {drive} failed (rc={um_drive.returncode}): {um_drive.stdout} {um_drive.stderr}"
            )
            if drive_mid in active_mount_ids:
                active_mount_ids.remove(drive_mid)
            assert not os.path.exists(drive_root_str), f"Drive {drive_root_str} still exists after unmount"

            # Confirm the other mount (`MacDrives\<slug>`) is STILL mounted (exact match only)
            st_mid = json.loads(run_cmd(["anymacfs-cli.exe", "status", "--json"], timeout=20.0).stdout)
            rem_ids = [m.get("mount_id") for m in st_mid.get("mounts") or []]
            assert rem_ids == [macdrives_mid], f"Expected only {macdrives_mid} remaining, got {rem_ids}"

            # Non-forced safe unmount of `<profile>\MacDrives\<slug>` via unprivileged CLI
            um_dir = run_cmd(["anymacfs-cli.exe", "unmount", macdrives_mp], timeout=UNMOUNT_TIMEOUT_SECS)
            assert um_dir.returncode == 0, (
                f"CLI unmount {macdrives_mp} failed (rc={um_dir.returncode}): {um_dir.stdout} {um_dir.stderr}"
            )
            if macdrives_mid in active_mount_ids:
                active_mount_ids.remove(macdrives_mid)

            # Verify unprivileged user can freely create & remove directories inside `<profile>\MacDrives`
            acl_probe_dir = user_profile / "MacDrives" / "_e2e_user_manage_probe"
            acl_probe_dir.mkdir(parents=False, exist_ok=True)
            acl_probe_dir.rmdir()

            return (
                f"s0_open_folder=400(0 ghost explorer), s1_CabinetWClass=opened+WM_CLOSE, "
                f"cli_status+unmount({drive} & MacDrives)=ok"
            )

        # 5. Cross-engine persistence verification via pure-Rust Native RO engine
        def _case_cross_engine_native_ro_persistence() -> str:
            # Verify rw_macdrives_img
            mid1, entry1 = pipe.mount_and_wait(
                {"target": str(rw_macdrives_img), "engine": "native", "read_only": True},
                timeout=NATIVE_MOUNT_TIMEOUT_SECS,
            )
            active_mount_ids.append(mid1)
            assert entry1.get("engine") == "native" and entry1.get("read_only") is True
            _, vdir1 = pick_primary_volume_and_dir(entry1)
            sub1 = vdir1 / state_bag["macdrives_sub_rel"]
            assert hashlib.sha256((sub1 / "payload_a.bin").read_bytes()).hexdigest() == state_bag["macdrives_sha_a"]
            assert (sub1 / "after_rename.txt").read_text(encoding="utf-8") == "renamed-under-session1-unpriv-token\n"
            assert not (sub1 / "before_rename.txt").exists()
            assert not (sub1 / "to_be_deleted.txt").exists()
            assert (sub1 / "after_toggle_rw.txt").read_text(encoding="utf-8") == "writable-again-after-live-toggle\n"

            # Verify rw_drive_img
            mid2, entry2 = pipe.mount_and_wait(
                {"target": str(rw_drive_img), "engine": "native", "read_only": True},
                timeout=NATIVE_MOUNT_TIMEOUT_SECS,
            )
            active_mount_ids.append(mid2)
            assert entry2.get("engine") == "native" and entry2.get("read_only") is True
            _, vdir2 = pick_primary_volume_and_dir(entry2)
            sub2 = vdir2 / state_bag["drive_sub_rel"]
            assert hashlib.sha256((sub2 / "drive_payload.bin").read_bytes()).hexdigest() == state_bag["drive_sha_d"]
            assert (sub2 / "final_name.txt").read_text(encoding="utf-8") == "drive-letter-rename-ok\n"
            assert not (sub2 / "orig_name.txt").exists()
            assert not (sub2 / "temp_del.txt").exists()

            # Unmount both via unprivileged CLI `anymacfs-cli unmount` (no args -> eject all)
            um_all = run_cmd(["anymacfs-cli.exe", "unmount"], timeout=UNMOUNT_TIMEOUT_SECS)
            assert um_all.returncode == 0, f"CLI unmount all failed: {um_all.stdout} {um_all.stderr}"
            active_mount_ids.clear()
            return "both VM-RW images verified byte-for-byte via pure-Rust Native RO engine"

        # 6. External physical disk mount via service + CLI status/unmount under unprivileged user
        def _case_physical_disk_via_service_and_cli() -> str:
            if not physical_disk:
                raise SkipTest("--physical-disk not provided")
            if conflict_drive:
                c_root = Path(normalize_drive_root(conflict_drive))
                _ = os.listdir(c_root)

            mid, entry = pipe.mount_and_wait(
                {"target": physical_disk, "engine": "native", "read_only": True},
                expect_phases={"mounted", "locked"},
                timeout=NATIVE_MOUNT_TIMEOUT_SECS,
            )
            active_mount_ids.append(mid)
            skipped_locked = False
            if entry.get("phase") == "locked":
                u_code, u_body = pipe.request(
                    "POST", "/api/v1/unlock", {"mount_id": mid, "skip_locked": True}
                )
                assert u_code == 200 and u_body.get("unlocked"), f"skip_locked failed ({u_code}): {u_body}"
                skipped_locked = True
                entry = pipe.wait_mount_phase(mid, {"mounted"}, timeout=NATIVE_MOUNT_TIMEOUT_SECS)

            _, vdir = pick_primary_volume_and_dir(entry)
            entries = os.listdir(vdir)
            if conflict_drive:
                _ = os.listdir(Path(normalize_drive_root(conflict_drive)))

            st_res = run_cmd(["anymacfs-cli.exe", "status", "--json"], timeout=20.0)
            assert st_res.returncode == 0
            st_obj = json.loads(st_res.stdout)
            assert any(m.get("mount_id") == mid for m in st_obj.get("mounts") or [])

            um_res = run_cmd(["anymacfs-cli.exe", "unmount", physical_disk], timeout=UNMOUNT_TIMEOUT_SECS)
            assert um_res.returncode == 0, f"CLI unmount {physical_disk} failed: {um_res.stdout} {um_res.stderr}"
            active_mount_ids.remove(mid)

            if conflict_drive:
                _ = os.listdir(Path(normalize_drive_root(conflict_drive)))
            return (
                f"target={physical_disk}, skip_locked={skipped_locked}, "
                f"entries={len(entries)}, conflict_drive_online=ok"
            )

        # 7. Unprivileged FileVault unlock via Session 0 service pipe
        def _case_filevault_unlock_via_service() -> str:
            fv_img = images_dir / "apfs_fv.img"
            if not fv_img.is_file():
                raise SkipTest(f"Missing FileVault image: {fv_img}")
            if not fv_passphrase:
                raise SkipTest("--fv-passphrase not provided")

            mid, locked_entry = pipe.mount_and_wait(
                {"target": str(fv_img), "engine": "native", "read_only": True},
                expect_phases={"locked"},
                timeout=NATIVE_MOUNT_TIMEOUT_SECS,
            )
            active_mount_ids.append(mid)
            locked_devs = locked_entry.get("locked_devices") or []
            assert locked_devs, f"Expected locked_devices in locked phase: {locked_entry}"
            dev = str(locked_devs[0])

            bad_code, bad_body = pipe.request(
                "POST",
                "/api/v1/unlock",
                {"mount_id": mid, "device": dev, "passphrase": "wrong-passphrase-installer-e2e"},
            )
            assert bad_code == 401, f"Expected 401 on wrong passphrase, got {bad_code}: {bad_body}"

            ok_code, ok_body = pipe.request(
                "POST",
                "/api/v1/unlock",
                {"mount_id": mid, "device": dev, "passphrase": fv_passphrase},
            )
            assert ok_code == 200 and ok_body.get("unlocked") is True, (
                f"Expected 200/unlocked=True on correct passphrase, got {ok_code}: {ok_body}"
            )

            mounted_entry = pipe.wait_mount_phase(mid, {"mounted"}, timeout=NATIVE_MOUNT_TIMEOUT_SECS)
            _, vdir = pick_primary_volume_and_dir(mounted_entry)
            entries = os.listdir(vdir)

            um_res = run_cmd(["anymacfs-cli.exe", "unmount"], timeout=UNMOUNT_TIMEOUT_SECS)
            assert um_res.returncode == 0, f"CLI unmount FileVault failed: {um_res.stdout} {um_res.stderr}"
            active_mount_ids.remove(mid)
            return f"dev={dev}, wrong_pass->401, unlock->200, entries={len(entries)}"

        ok = _run_subcase("unpriv_cli_list_path_and_mount_guard", _case_unpriv_context_cli_list_and_mount_guard)
        if ok:
            ok = _run_subcase("vm_rw_default_macdrives_and_live_toggle", _case_vm_rw_default_macdrives_and_live_toggle)
        if ok:
            ok = _run_subcase("vm_rw_drive_letter_full_io", _case_vm_rw_drive_letter_full_io)
        if ok:
            ok = _run_subcase(
                "open_folder_isolation_explorer_and_cli_unmount",
                _case_open_folder_isolation_explorer_window_and_cli_unmount,
            )
        if ok:
            _run_subcase("cross_engine_native_ro_persistence", _case_cross_engine_native_ro_persistence)
        if (images_dir / "apfs_fv.img").is_file() and fv_passphrase:
            _run_subcase("filevault_unlock_via_service", _case_filevault_unlock_via_service)
        if physical_disk:
            _run_subcase("physical_disk_via_service_and_cli", _case_physical_disk_via_service_and_cli)

    finally:
        close_specific_windows_gracefully(new_explorer_hwnds, timeout=5.0)
        if active_mount_ids:
            try:
                pipe.request(
                    "POST", "/api/v1/unmount", {"all": True, "force": True, "stop_vm": True}
                )
            except Exception:
                pass
        for tmp_img in (rw_macdrives_img, rw_drive_img):
            try:
                if tmp_img.exists():
                    tmp_img.unlink()
            except Exception:
                pass
        worker_report_path.write_text(
            json.dumps({"cases": cases}, ensure_ascii=False, indent=2),
            encoding="utf-8",
        )

    return 0 if all(c["status"] != "FAIL" for c in cases) else 1


# ============================================================================
# Mode A: Session 1 Interactive Coordinator (launched via schtasks /IT)
# ============================================================================


def run_internal_s1_coordinator(cfg_path: Path) -> int:
    from ctypes import wintypes

    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
    install_dir = Path(cfg["install_dir"])
    s1_report_path = Path(cfg["s1_report_path"])
    worker_report_path = Path(cfg["worker_report_path"])
    gui_exe = install_dir / "anymacfs.exe"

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

    class STARTUPINFOW(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("lpReserved", wintypes.LPWSTR),
            ("lpDesktop", wintypes.LPWSTR),
            ("lpTitle", wintypes.LPWSTR),
            ("dwX", wintypes.DWORD),
            ("dwY", wintypes.DWORD),
            ("dwXSize", wintypes.DWORD),
            ("dwYSize", wintypes.DWORD),
            ("dwXCountChars", wintypes.DWORD),
            ("dwYCountChars", wintypes.DWORD),
            ("dwFillAttribute", wintypes.DWORD),
            ("dwFlags", wintypes.DWORD),
            ("wShowWindow", wintypes.WORD),
            ("cbReserved2", wintypes.WORD),
            ("lpReserved2", ctypes.c_void_p),
            ("hStdInput", wintypes.HANDLE),
            ("hStdOutput", wintypes.HANDLE),
            ("hStdError", wintypes.HANDLE),
        ]

    class PROCESS_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("hProcess", wintypes.HANDLE),
            ("hThread", wintypes.HANDLE),
            ("dwProcessId", wintypes.DWORD),
            ("dwThreadId", wintypes.DWORD),
        ]

    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    kernel32.GetExitCodeProcess.restype = wintypes.BOOL
    kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    kernel32.WaitForSingleObject.restype = wintypes.DWORD

    advapi32.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
    advapi32.OpenProcessToken.restype = wintypes.BOOL
    advapi32.DuplicateTokenEx.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        ctypes.c_void_p,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.POINTER(wintypes.HANDLE),
    ]
    advapi32.DuplicateTokenEx.restype = wintypes.BOOL
    advapi32.GetTokenInformation.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
    ]
    advapi32.GetTokenInformation.restype = wintypes.BOOL
    advapi32.CreateProcessWithTokenW.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.LPCWSTR,
        wintypes.LPWSTR,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.LPCWSTR,
        ctypes.POINTER(STARTUPINFOW),
        ctypes.POINTER(PROCESS_INFORMATION),
    ]
    advapi32.CreateProcessWithTokenW.restype = wintypes.BOOL

    userenv = ctypes.WinDLL("userenv", use_last_error=True)
    userenv.GetUserProfileDirectoryW.argtypes = [
        wintypes.HANDLE,
        wintypes.LPWSTR,
        ctypes.POINTER(wintypes.DWORD),
    ]
    userenv.GetUserProfileDirectoryW.restype = wintypes.BOOL

    def _pid_alive(pid: int) -> bool:
        h = kernel32.OpenProcess(0x1000, False, pid)
        if not h:
            return False
        code = wintypes.DWORD()
        ok = kernel32.GetExitCodeProcess(h, ctypes.byref(code))
        kernel32.CloseHandle(h)
        return bool(ok and code.value == STILL_ACTIVE)

    def _get_visible_large_windows(target_pid: int) -> list[tuple[int, str, int, int, int]]:
        wins: list[tuple[int, str, int, int, int]] = []

        def _cb(hwnd: int, _lp: int) -> bool:
            pid = wintypes.DWORD()
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            if pid.value == target_pid and user32.IsWindowVisible(hwnd):
                rect = wintypes.RECT()
                user32.GetWindowRect(hwnd, ctypes.byref(rect))
                w = rect.right - rect.left
                h = rect.bottom - rect.top
                if w > 100 and h > 100:
                    exstyle = user32.GetWindowLongW(hwnd, GWL_EXSTYLE) & 0xFFFFFFFF
                    title = ctypes.create_unicode_buffer(256)
                    user32.GetWindowTextW(hwnd, title, 256)
                    wins.append((int(hwnd), title.value, w, h, exstyle))
            return True

        user32.EnumWindows(EnumWindowsProc(_cb), 0)
        return wins

    def _sample_window_colors(hwnd: int, w: int, h: int) -> dict[str, int]:
        hdc_win = user32.GetWindowDC(hwnd)
        hdc_mem = gdi32.CreateCompatibleDC(hdc_win)
        hbmp = gdi32.CreateCompatibleBitmap(hdc_win, w, h)
        old = gdi32.SelectObject(hdc_mem, hbmp)
        user32.PrintWindow(hwnd, hdc_mem, PW_RENDERFULLCONTENT)
        colors: dict[str, int] = {}
        for yy in range(40, max(41, h - 10), max(1, h // 10)):
            for xx in range(20, max(21, w - 20), max(1, w // 10)):
                c = gdi32.GetPixel(hdc_mem, xx, yy) & 0xFFFFFF
                key = f"0x{c:06x}"
                colors[key] = colors.get(key, 0) + 1
        gdi32.SelectObject(hdc_mem, old)
        gdi32.DeleteObject(hbmp)
        gdi32.DeleteDC(hdc_mem)
        user32.ReleaseDC(hwnd, hdc_win)
        return colors

    def _open_unpriv_explorer_token() -> tuple[Any, int, int, str]:
        explorers = [(p, sid) for p, sid in list_processes_with_session("explorer.exe") if sid != 0]
        if not explorers:
            raise AssertionError("No non-Session-0 desktop explorer.exe found")
        my_sid = query_process_session_id(os.getpid())
        same_sess = [(p, sid) for p, sid in explorers if sid == my_sid]
        exp_pid, exp_sid = same_sess[0] if same_sess else explorers[0]

        hp = kernel32.OpenProcess(0x0400, False, exp_pid)
        if not hp:
            raise OSError(ctypes.get_last_error(), f"OpenProcess(explorer={exp_pid}) failed")
        tok = wintypes.HANDLE()
        if not advapi32.OpenProcessToken(hp, 0x0002 | 0x0008 | 0x0001, ctypes.byref(tok)):
            err = ctypes.get_last_error()
            kernel32.CloseHandle(hp)
            raise OSError(err, "OpenProcessToken(explorer) failed")
        dup = wintypes.HANDLE()
        ok = advapi32.DuplicateTokenEx(tok, 0x02000000, None, 2, 1, ctypes.byref(dup))
        err = ctypes.get_last_error()
        kernel32.CloseHandle(tok)
        kernel32.CloseHandle(hp)
        if not ok:
            raise OSError(err, "DuplicateTokenEx(explorer) failed")

        elev = wintypes.DWORD(1)
        rlen = wintypes.DWORD(0)
        if not advapi32.GetTokenInformation(
            dup, 20, ctypes.byref(elev), ctypes.sizeof(elev), ctypes.byref(rlen)
        ):
            err = ctypes.get_last_error()
            kernel32.CloseHandle(dup)
            raise OSError(err, "GetTokenInformation(TokenElevation) failed")
        if elev.value != 0:
            kernel32.CloseHandle(dup)
            raise AssertionError(
                f"Desktop explorer.exe PID {exp_pid} token is elevated (TokenIsElevated={elev.value}); "
                "cannot run unprivileged user verification!"
            )

        prof_buf = ctypes.create_unicode_buffer(520)
        prof_len = wintypes.DWORD(520)
        if userenv.GetUserProfileDirectoryW(dup, prof_buf, ctypes.byref(prof_len)) and prof_buf.value:
            profile_dir = prof_buf.value
        else:
            profile_dir = cfg["user_profile"]
        return dup, exp_pid, exp_sid, profile_dir

    def _spawn_with_token(
        dup_tok: Any,
        cmd_line: str,
        env_map: dict[str, str],
        *,
        creation_flags: int = 0,
    ) -> tuple[int, Any]:
        si = STARTUPINFOW()
        si.cb = ctypes.sizeof(STARTUPINFOW)
        pi = PROCESS_INFORMATION()
        cmd_buf = ctypes.create_unicode_buffer(cmd_line)
        env_str = (
            "\0".join(f"{k}={v}" for k, v in sorted(env_map.items(), key=lambda kv: kv[0].upper()))
            + "\0\0"
        )
        env_buf = ctypes.create_unicode_buffer(env_str)
        ok = advapi32.CreateProcessWithTokenW(
            dup_tok,
            0,
            None,
            cmd_buf,
            creation_flags | CREATE_UNICODE_ENVIRONMENT,
            ctypes.cast(env_buf, ctypes.c_void_p),
            None,
            ctypes.byref(si),
            ctypes.byref(pi),
        )
        if not ok:
            raise OSError(ctypes.get_last_error(), f"CreateProcessWithTokenW failed for: {cmd_line}")
        kernel32.CloseHandle(pi.hThread)
        return int(pi.dwProcessId), pi.hProcess

    cases: list[dict[str, Any]] = []
    dup_tok = None
    ui_pid: int | None = None
    ui_h: Any = None
    wake_pid: int | None = None
    wake_h: Any = None
    worker_pid: int | None = None
    worker_h: Any = None

    try:
        dup_tok, exp_pid, exp_sid, profile_dir = _open_unpriv_explorer_token()
        exp_user_sid, _ = get_token_user_sid_and_name(dup_tok)
        cfg["user_profile"] = profile_dir
        cfg_path.write_text(json.dumps(cfg, ensure_ascii=False, indent=2), encoding="utf-8")
        clean_env = build_clean_desktop_user_env(profile_dir)

        # Subcase A: Autostart `--minimized` silent tray startup + single-instance wake non-white UI
        t0 = time.monotonic()
        try:
            autostart_cmd = (
                read_hkcu_autostart_value("AnyMacFS", exp_user_sid) or f'"{gui_exe}" --minimized'
            )
            assert "--minimized" in autostart_cmd, (
                f"Expected --minimized in HKCU Run autostart command, got: {autostart_cmd!r}"
            )
            ui_pid, ui_h = _spawn_with_token(dup_tok, autostart_cmd, clean_env)

            # Observe continuously for 2.8s: process must stay alive with ZERO visible large windows
            obs_deadline = time.monotonic() + 2.8
            while time.monotonic() < obs_deadline:
                assert _pid_alive(ui_pid), f"`anymacfs.exe --minimized` exited early (pid={ui_pid})"
                vis = _get_visible_large_windows(ui_pid)
                assert not vis, (
                    f"`anymacfs.exe --minimized` unexpectedly popped a visible window on startup: {vis}"
                )
                time.sleep(0.25)

            # Launch second instance without `--minimized` -> must exit & wake primary UI window
            wake_pid, wake_h = _spawn_with_token(dup_tok, f'"{gui_exe}"', clean_env)
            wait_rc = kernel32.WaitForSingleObject(wake_h, 12000)
            assert wait_rc == 0, f"Second `anymacfs.exe` instance (pid={wake_pid}) did not exit within 12s"
            wake_exit = wintypes.DWORD(99)
            kernel32.GetExitCodeProcess(wake_h, ctypes.byref(wake_exit))
            assert wake_exit.value == 0, f"Second `anymacfs.exe` exited with non-zero code {wake_exit.value}"

            # Assert woken window on primary `ui_pid` exposes strictly 1 visible top-level window (>100x100)
            # and renders a multi-color UI (distinct RGB >= 3, non-white 0xffffff, non-black 0x000000).
            woke_deadline = time.monotonic() + 12.0
            woke_hwnd = 0
            woke_colors = 0
            last_wins: list[Any] = []
            last_cmap: dict[str, int] = {}
            while time.monotonic() < woke_deadline:
                wins = _get_visible_large_windows(ui_pid)
                last_wins = wins
                if len(wins) > 1:
                    raise AssertionError(
                        f"Expected strictly 1 visible top-level window (>100x100) for pid={ui_pid}, "
                        f"found {len(wins)} (hidden host window leaked?): {wins}"
                    )
                if len(wins) == 1:
                    hwnd, _title, w, h, _exstyle = wins[0]
                    cmap = _sample_window_colors(hwnd, w, h)
                    last_cmap = cmap
                    ckeys = set(cmap.keys())
                    if len(ckeys) >= 3 and ckeys != {"0xffffff"} and ckeys != {"0x000000"}:
                        recheck = _get_visible_large_windows(ui_pid)
                        if len(recheck) > 1:
                            raise AssertionError(
                                f"Extra visible top-level window (>100x100) appeared for pid={ui_pid}: {recheck}"
                            )
                        if len(recheck) == 1:
                            woke_hwnd = hwnd
                            woke_colors = len(ckeys)
                            break
                time.sleep(0.3)
            assert woke_hwnd, (
                f"Primary `anymacfs.exe` (pid={ui_pid}) did not wake strictly 1 valid multi-color main window "
                f"(distinct RGB >= 3, non-white/non-black): wins={last_wins}, colors={last_cmap}"
            )

            # Close window back to tray while keeping `ui_pid` resident during mount tests
            user32.PostMessageW(woke_hwnd, WM_CLOSE, 0, 0)
            time.sleep(0.6)
            assert _pid_alive(ui_pid), "Primary `anymacfs.exe` exited when closing main window to tray"

            cases.append(
                {
                    "name": "autostart_minimized_and_single_instance_wake",
                    "status": "PASS",
                    "duration_s": time.monotonic() - t0,
                    "note": (
                        f"explorer={exp_pid}(s{exp_sid}), minimized_hidden=2.8s(0 win), "
                        f"2nd_exit=0, woke_colors={woke_colors}"
                    ),
                }
            )
        except BaseException as exc:
            cases.append(
                {
                    "name": "autostart_minimized_and_single_instance_wake",
                    "status": "FAIL",
                    "duration_s": time.monotonic() - t0,
                    "note": f"{type(exc).__name__}: {exc}",
                    "traceback": traceback.format_exc(),
                }
            )

        # Subcase B..F: Spawn unprivileged Python worker for full VM RW / Explorer / CLI / Physical tests
        worker_out_log = Path(cfg["work_dir"]) / "s1_unpriv_worker.log"
        worker_cmd = (
            f'cmd.exe /d /c ""{sys.executable}" "{Path(__file__).resolve()}" '
            f'--internal-s1-unpriv-worker "{cfg_path}" > "{worker_out_log}" 2>&1"'
        )
        worker_pid, worker_h = _spawn_with_token(
            dup_tok, worker_cmd, clean_env, creation_flags=CREATE_NO_WINDOW
        )
        wait_worker = kernel32.WaitForSingleObject(worker_h, int(S1_TOTAL_TIMEOUT_SECS * 1000))
        if wait_worker != 0:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(worker_pid)], capture_output=True)
            raise TimeoutError(f"Unprivileged Session 1 worker timed out after {S1_TOTAL_TIMEOUT_SECS}s")

        if worker_report_path.is_file():
            w_data = json.loads(worker_report_path.read_text(encoding="utf-8"))
            cases.extend(w_data.get("cases") or [])
        else:
            log_tail = (
                worker_out_log.read_text(encoding="utf-8", errors="replace")[-1500:]
                if worker_out_log.is_file()
                else "<no log>"
            )
            cases.append(
                {
                    "name": "s1_unpriv_worker_execution",
                    "status": "FAIL",
                    "duration_s": 0.0,
                    "note": f"Worker exited without report: {log_tail}",
                }
            )

        # Subcase G: Terminate Session 1 resident `anymacfs.exe` so main driver can verify Session 0 service survives
        t_ui = time.monotonic()
        if ui_pid and _pid_alive(ui_pid):
            subprocess.run(["taskkill", "/F", "/PID", str(ui_pid)], capture_output=True)
            end_dl = time.monotonic() + 8.0
            while time.monotonic() < end_dl and _pid_alive(ui_pid):
                time.sleep(0.2)
        assert not (ui_pid and _pid_alive(ui_pid)), f"Failed to stop Session 1 anymacfs.exe PID {ui_pid}"
        assert _pid_alive(exp_pid), f"Session 1 desktop explorer.exe PID {exp_pid} was harmed!"
        cases.append(
            {
                "name": "s1_ui_terminated_cleanly_desktop_intact",
                "status": "PASS",
                "duration_s": time.monotonic() - t_ui,
                "note": f"ui_pid={ui_pid} terminated, explorer_pid={exp_pid} intact",
            }
        )

        s1_report_path.write_text(
            json.dumps({"ok": True, "cases": cases}, ensure_ascii=False, indent=2),
            encoding="utf-8",
        )
        return 0
    except BaseException as exc:
        s1_report_path.write_text(
            json.dumps(
                {
                    "ok": False,
                    "error": f"{type(exc).__name__}: {exc}",
                    "traceback": traceback.format_exc(),
                    "cases": cases,
                },
                ensure_ascii=False,
                indent=2,
            ),
            encoding="utf-8",
        )
        return 1
    finally:
        for pid, h in ((ui_pid, ui_h), (wake_pid, wake_h), (worker_pid, worker_h)):
            if pid and _pid_alive(pid):
                subprocess.run(["taskkill", "/F", "/T", "/PID", str(pid)], capture_output=True)
            if h:
                kernel32.CloseHandle(h)
        if dup_tok:
            kernel32.CloseHandle(dup_tok)


# ============================================================================
# Main Orchestrator (Admin Driver: Install -> Service -> S1 Desktop -> Uninstall)
# ============================================================================


def find_default_setup_exe() -> Path:
    dist_dir = REPO_ROOT / "dist"
    candidates = sorted(dist_dir.glob("anymacfs-*-windows-x64-setup.exe"))
    if candidates:
        return candidates[-1]
    return dist_dir / "anymacfs-0.1.0-windows-x64-setup.exe"


def query_service_state_and_pid(service_name: str = SERVICE_NAME) -> tuple[str, int]:
    """Returns ('NOT_INSTALLED' | 'RUNNING' | 'STOPPED' | ..., pid)."""
    res = run_cmd(["sc.exe", "queryex", service_name], timeout=15.0)
    if res.returncode == 1060 or "1060" in (res.stdout + res.stderr):
        return "NOT_INSTALLED", 0
    state = "UNKNOWN"
    pid = 0
    for line in res.stdout.splitlines():
        s = line.strip()
        if s.startswith("STATE"):
            parts = s.split()
            if parts:
                state = parts[-1].upper()
        elif s.startswith("PID"):
            parts = s.split(":")
            if len(parts) >= 2 and parts[1].strip().isdigit():
                pid = int(parts[1].strip())
    return state, pid


def prewarm_programdata_recovery_cache(user_profile: Path) -> str:
    """Hardlinks or copies existing user Recovery cache into ProgramData so VM tests avoid a 3.22GB download."""
    user_cache = user_profile / "AppData" / "Local" / "AnyMacFS" / "cache"
    prog_data = Path(os.environ.get("ProgramData") or r"C:\ProgramData")
    svc_cache = prog_data / "AnyMacFS" / "cache"
    if not user_cache.is_dir():
        return "no_user_cache"

    synced: list[str] = []
    # Sync sequoia Recovery image & OpenCore boot.img
    for rel in (
        Path("sequoia") / "BaseSystem.raw",
        Path("sequoia") / "BaseSystem.dmg",
        Path("sequoia") / ".patch-meta.json",
        Path("boot.img"),
        Path("boot.sig"),
    ):
        src = user_cache / rel
        dst = svc_cache / rel
        if src.is_file() and not dst.is_file():
            dst.parent.mkdir(parents=True, exist_ok=True)
            try:
                os.link(src, dst)
                synced.append(f"{rel}(link)")
            except OSError:
                shutil.copy2(src, dst)
                synced.append(f"{rel}(copy)")
    return ",".join(synced) if synced else "already_warm"


def is_empty_plain_directory(p: Path) -> bool:
    if not p.exists() or not p.is_dir() or p.is_symlink():
        return False
    if is_windows():
        FILE_ATTRIBUTE_REPARSE_POINT = 0x0400
        attrs = ctypes.windll.kernel32.GetFileAttributesW(str(p))
        if attrs != 0xFFFFFFFF and (attrs & FILE_ATTRIBUTE_REPARSE_POINT):
            return False
    try:
        return next(os.scandir(p), None) is None
    except OSError:
        return False


def run_silent_uninstall_and_wait(install_dir: Path, timeout: float = 60.0) -> None:
    unins = install_dir / "unins000.exe"
    if unins.is_file():
        res = run_cmd(
            [str(unins), "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"],
            timeout=120.0,
        )
        if res.returncode != 0:
            raise AssertionError(
                f"unins000.exe exited with code {res.returncode}: {res.stdout} {res.stderr}"
            )

    # Inno Setup uninstaller spawns a self-copy in %TEMP% (`_iu*.tmp`) to delete {app} & service.
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        st, _ = query_service_state_and_pid(SERVICE_NAME)
        exe_gone = not (install_dir / "anymacfs.exe").exists()
        cli_gone = not (install_dir / "anymacfs-cli.exe").exists()
        dir_gone = not install_dir.exists()
        if st == "NOT_INSTALLED" and exe_gone and cli_gone and dir_gone:
            return
        time.sleep(0.5)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="AnyMacFS Windows setup.exe + Session 0 Service + Session 1 Desktop E2E Suite."
    )
    p.add_argument(
        "--setup-exe",
        "--setup",
        dest="setup_exe",
        default=str(find_default_setup_exe()),
        help="Path to Inno Setup installer (default: dist/anymacfs-*-windows-x64-setup.exe)",
    )
    p.add_argument(
        "--install-dir",
        default=r"C:\Program Files\AnyMacFS",
        help=r"Target installation directory (default: C:\Program Files\AnyMacFS)",
    )
    default_profile = Path(os.environ.get("USERPROFILE") or str(Path.home()))
    p.add_argument(
        "--images-dir",
        default=str(default_profile / "anymacfs-poc"),
        help=r"Directory containing test images (default: %USERPROFILE%\anymacfs-poc)",
    )
    p.add_argument(
        "--fv-passphrase",
        default="test-fv-pass-12345",
        help="FileVault passphrase for apfs_fv.img (default: test-fv-pass-12345)",
    )
    p.add_argument(
        "--physical-disk",
        default=None,
        help=r"Optional external physical disk path, e.g. \\.\PhysicalDrive2",
    )
    p.add_argument(
        "--physical-conflict-drive",
        default=None,
        help="Optional mounted Windows conflict partition on the physical disk, e.g. E:",
    )
    p.add_argument(
        "--work-dir",
        default=str(REPO_ROOT / ".tmp" / "scratch" / "win-installer-run"),
        help="Temporary working directory (default: .tmp/scratch/win-installer-run)",
    )
    p.add_argument(
        "--keep-work-dir",
        action="store_true",
        help="Preserve temporary work directory after successful completion",
    )
    p.add_argument("--internal-s1-coordinator", default=None, help=argparse.SUPPRESS)
    p.add_argument("--internal-s1-unpriv-worker", default=None, help=argparse.SUPPRESS)
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.internal_s1_coordinator:
        return run_internal_s1_coordinator(Path(args.internal_s1_coordinator))
    if args.internal_s1_unpriv_worker:
        return run_internal_s1_unpriv_worker(Path(args.internal_s1_unpriv_worker))

    if not is_windows():
        print("ERROR: windows_installer_e2e.py must be executed on a Windows host.", file=sys.stderr)
        return 2

    setup_exe = Path(args.setup_exe).resolve()
    install_dir = Path(args.install_dir)
    images_dir = Path(args.images_dir)
    work_dir = Path(args.work_dir).resolve()

    runner = InstallerTestRunner()
    pipe = PipeDaemonClient(DEFAULT_PIPE)
    user_profile = Path(os.environ.get("USERPROFILE") or str(Path.home()))
    user_cache_dir = user_profile / "AppData" / "Local" / "AnyMacFS" / "cache"
    user_cache_existed_before = user_cache_dir.is_dir()
    macdrives_dir = user_profile / "MacDrives"
    macdrives_existed_before = False
    recorded_service_pid = 0
    uninstalled_cleanly = False

    work_dir.mkdir(parents=True, exist_ok=True)
    # Ensure BUILTIN\Users (S-1-5-32-545) can read/write work_dir regardless of parent ACLs
    run_cmd(["icacls", str(work_dir), "/grant", "*S-1-5-32-545:(OI)(CI)M", "/Q"], timeout=15.0)

    try:
        # --------------------------------------------------------------------
        # Stage 0: Pre-flight baseline & cache prewarm
        # --------------------------------------------------------------------
        def _case_preflight_baseline() -> str:
            nonlocal macdrives_existed_before
            if not is_current_token_elevated():
                raise AssertionError(
                    "Main driver must run as Administrator to execute setup.exe /VERYSILENT and sc.exe"
                )
            if not setup_exe.is_file():
                raise AssertionError(f"Installer executable not found: {setup_exe}")
            if not (images_dir / "apfs_plain.img").is_file():
                raise AssertionError(f"Required test image missing: {images_dir / 'apfs_plain.img'}")

            s1_exp = [(p, sid) for p, sid in list_processes_with_session("explorer.exe") if sid != 0]
            if not s1_exp:
                raise AssertionError(
                    "No interactive Session 1 explorer.exe found (unlock desktop before running)"
                )

            # Ensure clean starting state if a previous run left an installation behind
            st, _ = query_service_state_and_pid(SERVICE_NAME)
            if st != "NOT_INSTALLED" or install_dir.exists():
                run_silent_uninstall_and_wait(install_dir, timeout=45.0)

            for img_name in ("anymacfs.exe", "anymacfs-cli.exe", "qemu-system-x86_64.exe"):
                live = list_processes_with_session(img_name)
                if live:
                    raise AssertionError(f"Pre-existing {img_name} process(es) running before test: {live}")

            # If <profile>\MacDrives is a stale empty directory (e.g. previously owned by Administrators),
            # remove it so the test exercises fresh impersonated directory creation & owner SID verification.
            if is_empty_plain_directory(macdrives_dir):
                macdrives_dir.rmdir()
            macdrives_existed_before = macdrives_dir.exists()

            warm_note = prewarm_programdata_recovery_cache(user_profile)
            return f"s1_explorer={s1_exp[0]}, cache_prewarm={warm_note}, fresh_macdrives={not macdrives_existed_before}"

        if not runner.run_case("preflight", "baseline_and_cache_prewarm", _case_preflight_baseline):
            return runner.print_summary()

        # --------------------------------------------------------------------
        # Stage 1: Silent setup.exe install + Session 0 Service / Registry / PATH audit
        # --------------------------------------------------------------------
        def _case_silent_install_and_service_audit() -> str:
            nonlocal recorded_service_pid
            cmd = [
                str(setup_exe),
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                '/TASKS=desktopicon,addtopath,autostart',
            ]
            res = run_cmd(cmd, timeout=300.0)
            assert res.returncode == 0, (
                f"setup.exe silent install failed (rc={res.returncode}): {res.stdout} {res.stderr}"
            )

            for fname in ("anymacfs.exe", "anymacfs-cli.exe", "unins000.exe"):
                fpath = install_dir / fname
                assert fpath.is_file(), f"Installed file missing: {fpath}"

            # Check system PATH
            sys_path = read_system_path_registry()
            assert path_contains_dir(sys_path, str(install_dir)), (
                f"System PATH missing '{install_dir}': {sys_path}"
            )

            # Check HKCU\...\Run autostart includes `--minimized`
            autostart = read_hkcu_autostart_value("AnyMacFS")
            assert autostart is not None, "HKCU\\...\\Run AnyMacFS value was not created"
            assert "anymacfs.exe" in autostart.lower() and "--minimized" in autostart, (
                f"Expected '--minimized' in HKCU Run value, got: {autostart!r}"
            )

            # Check AnyMacFS Windows Service state, Session 0 isolation, LocalSystem account & failure recovery
            svc_deadline = time.monotonic() + 20.0
            state = "UNKNOWN"
            svc_pid = 0
            while time.monotonic() < svc_deadline:
                state, svc_pid = query_service_state_and_pid(SERVICE_NAME)
                if state == "RUNNING" and svc_pid > 0:
                    break
                time.sleep(0.4)
            assert state == "RUNNING" and svc_pid > 0, (
                f"Expected AnyMacFS service RUNNING with valid PID, got state={state}, pid={svc_pid}"
            )
            recorded_service_pid = svc_pid
            svc_session = query_process_session_id(svc_pid)
            assert svc_session == 0, f"Expected AnyMacFS service in Session 0, got Session {svc_session}"

            qc = run_cmd(["sc.exe", "qc", SERVICE_NAME], timeout=15.0)
            assert qc.returncode == 0, f"sc.exe qc failed: {qc.stderr}"
            assert "AUTO_START" in qc.stdout and "LocalSystem" in qc.stdout, (
                f"Unexpected service configuration:\n{qc.stdout}"
            )
            assert "--windows-service" in qc.stdout, f"Missing --windows-service in binPath:\n{qc.stdout}"

            qfail = run_cmd(["sc.exe", "qfailure", SERVICE_NAME], timeout=15.0)
            assert qfail.returncode == 0 and "RESTART" in qfail.stdout.upper(), (
                f"Expected crash auto-restart failure actions on AnyMacFS service:\n{qfail.stdout}"
            )

            # Verify default Named Pipe health handshake
            h_code, h_body = pipe.request("GET", "/api/v1/health", open_timeout=15.0)
            assert h_code == 200 and h_body.get("ok") is True, (
                f"Service Named Pipe health check failed ({h_code}): {h_body}"
            )
            return (
                f"service=RUNNING(pid={svc_pid},session=0,LocalSystem), "
                f"PATH=ok, Run={autostart!r}, pipe=healthy"
            )

        if not runner.run_case("install", "silent_setup_and_service_audit", _case_silent_install_and_service_audit):
            return runner.print_summary()

        # --------------------------------------------------------------------
        # Stage 2: Session 1 Interactive Desktop Unprivileged Full Verification
        # --------------------------------------------------------------------
        s1_cfg_path = work_dir / "s1_config.json"
        s1_report_path = work_dir / "s1_report.json"
        worker_report_path = work_dir / "s1_worker_report.json"
        for p in (s1_report_path, worker_report_path):
            if p.exists():
                p.unlink()

        s1_cfg = {
            "install_dir": str(install_dir),
            "images_dir": str(images_dir),
            "work_dir": str(work_dir),
            "fv_passphrase": args.fv_passphrase,
            "physical_disk": args.physical_disk,
            "physical_conflict_drive": args.physical_conflict_drive,
            "user_profile": str(user_profile),
            "macdrives_existed_before": macdrives_existed_before,
            "s1_report_path": str(s1_report_path),
            "worker_report_path": str(worker_report_path),
        }
        s1_cfg_path.write_text(json.dumps(s1_cfg, ensure_ascii=False, indent=2), encoding="utf-8")

        s1_launcher_cmd = work_dir / "s1.cmd"
        if len(str(s1_launcher_cmd)) > 220:
            s1_launcher_cmd = Path(os.environ.get("TEMP") or r"C:\Windows\Temp") / f"amfs_s1_{os.getpid()}.cmd"
        s1_launcher_body = (
            "@echo off\r\n"
            f'"{sys.executable}" "{Path(__file__).resolve()}" --internal-s1-coordinator "{s1_cfg_path}"\r\n'
        )
        s1_launcher_cmd.write_text(s1_launcher_body, encoding="utf-8")

        run_cmd(["schtasks", "/End", "/TN", S1_TASK_NAME], timeout=10.0)
        run_cmd(["schtasks", "/Delete", "/TN", S1_TASK_NAME, "/F"], timeout=10.0)
        try:
            # Windows `schtasks /Create /TR` enforces a strict 261-character limit; invoke short `.cmd` wrapper.
            task_cmd = f'"{s1_launcher_cmd}"'
            cr = run_cmd(
                [
                    "schtasks",
                    "/Create",
                    "/TN",
                    S1_TASK_NAME,
                    "/TR",
                    task_cmd,
                    "/SC",
                    "ONCE",
                    "/ST",
                    "00:00",
                    "/RL",
                    "HIGHEST",
                    "/IT",
                    "/F",
                ],
                timeout=20.0,
            )
            if cr.returncode != 0:
                runner.record(
                    "session1",
                    "schedule_interactive_coordinator",
                    "FAIL",
                    0.0,
                    f"schtasks /Create failed: {cr.stderr.strip()}",
                )
                return runner.print_summary()

            rr = run_cmd(["schtasks", "/Run", "/TN", S1_TASK_NAME], timeout=20.0)
            if rr.returncode != 0:
                runner.record(
                    "session1",
                    "schedule_interactive_coordinator",
                    "FAIL",
                    0.0,
                    f"schtasks /Run failed: {rr.stderr.strip()}",
                )
                return runner.print_summary()

            s1_deadline = time.monotonic() + S1_TOTAL_TIMEOUT_SECS + 30.0
            while time.monotonic() < s1_deadline and not s1_report_path.is_file():
                time.sleep(1.0)

            if not s1_report_path.is_file():
                runner.record(
                    "session1",
                    "coordinator_timeout",
                    "FAIL",
                    S1_TOTAL_TIMEOUT_SECS,
                    "Timed out waiting for Session 1 coordinator report",
                )
                return runner.print_summary()

            s1_data = json.loads(s1_report_path.read_text(encoding="utf-8"))
            for c in s1_data.get("cases") or []:
                runner.record(
                    "session1",
                    str(c["name"]),
                    str(c["status"]),
                    float(c.get("duration_s") or 0.0),
                    str(c.get("note") or ""),
                )
                if c.get("status") == "FAIL" and c.get("traceback"):
                    for line in str(c["traceback"]).strip().splitlines()[-14:]:
                        print(f"      | {line}", flush=True)
            if not s1_data.get("ok") and not s1_data.get("cases"):
                runner.record(
                    "session1",
                    "coordinator_error",
                    "FAIL",
                    0.0,
                    str(s1_data.get("error") or "Unknown coordinator failure"),
                )
        finally:
            run_cmd(["schtasks", "/End", "/TN", S1_TASK_NAME], timeout=10.0)
            run_cmd(["schtasks", "/Delete", "/TN", S1_TASK_NAME, "/F"], timeout=10.0)
            try:
                if s1_launcher_cmd.exists():
                    s1_launcher_cmd.unlink()
            except Exception:
                pass

        # Verify Session 0 AnyMacFS service survived Session 1 UI exit without restarting
        def _case_service_survived_s1_ui_exit() -> str:
            state, pid_after = query_service_state_and_pid(SERVICE_NAME)
            assert state == "RUNNING", f"AnyMacFS service stopped after UI exit (state={state})"
            assert pid_after == recorded_service_pid, (
                f"AnyMacFS service restarted unexpectedly (pid {recorded_service_pid} -> {pid_after})"
            )
            h_code, h_body = pipe.request("GET", "/api/v1/health", open_timeout=10.0)
            assert h_code == 200 and h_body.get("ok") is True
            return f"service still RUNNING (same pid={pid_after}), pipe healthy"

        runner.run_case("service", "survived_session1_ui_exit", _case_service_survived_s1_ui_exit)

        # --------------------------------------------------------------------
        # Stage 3: Silent unins000.exe Uninstall & Zero-Residue Host Audit
        # --------------------------------------------------------------------
        def _case_silent_uninstall_and_zero_residue() -> str:
            nonlocal uninstalled_cleanly
            run_silent_uninstall_and_wait(install_dir, timeout=60.0)

            st, _ = query_service_state_and_pid(SERVICE_NAME)
            assert st == "NOT_INSTALLED", f"Expected AnyMacFS service removed (1060), got {st}"
            assert not install_dir.exists(), f"Install directory still exists after uninstall: {install_dir}"

            autostart_after = read_hkcu_autostart_value("AnyMacFS")
            assert autostart_after is None, f"HKCU Run autostart value remained after uninstall: {autostart_after}"

            sys_path_after = read_system_path_registry()
            assert not path_contains_dir(sys_path_after, str(install_dir)), (
                f"System PATH still contains '{install_dir}' after uninstall: {sys_path_after}"
            )

            # Wait briefly for any child QEMU teardown and verify zero leftover processes
            proc_deadline = time.monotonic() + 10.0
            leftovers: dict[str, list[tuple[int, int]]] = {}
            while time.monotonic() < proc_deadline:
                leftovers = {}
                for img_name in ("anymacfs.exe", "anymacfs-cli.exe", "qemu-system-x86_64.exe"):
                    found = list_processes_with_session(img_name)
                    if found:
                        leftovers[img_name] = found
                if not leftovers:
                    break
                time.sleep(0.5)
            assert not leftovers, f"Residual processes after uninstall: {leftovers}"

            # Confirm zero Session 0 ghost explorer.exe and Session 1 desktop explorer.exe intact
            explorers = list_processes_with_session("explorer.exe")
            s0_exp = [p for p, sid in explorers if sid == 0]
            s1_exp = [p for p, sid in explorers if sid != 0]
            assert not s0_exp, f"Ghost Session 0 explorer.exe detected: {s0_exp}"
            assert s1_exp, "Session 1 desktop explorer.exe missing after test!"

            if args.physical_conflict_drive:
                c_root = Path(normalize_drive_root(args.physical_conflict_drive))
                _ = os.listdir(c_root)

            if user_cache_existed_before:
                assert user_cache_dir.is_dir(), (
                    f"Silent uninstall unexpectedly deleted user Recovery cache: {user_cache_dir}"
                )

            if not macdrives_existed_before and is_empty_plain_directory(macdrives_dir):
                macdrives_dir.rmdir()

            uninstalled_cleanly = True
            return (
                "service=1060(removed), install_dir=gone, Run+PATH=cleaned, "
                "0 residual procs, s1_explorer=intact, cache=preserved"
            )

        runner.run_case("uninstall", "silent_uninstall_and_zero_residue", _case_silent_uninstall_and_zero_residue)

    finally:
        run_cmd(["schtasks", "/End", "/TN", S1_TASK_NAME], timeout=10.0)
        run_cmd(["schtasks", "/Delete", "/TN", S1_TASK_NAME, "/F"], timeout=10.0)
        if not uninstalled_cleanly:
            try:
                pipe.request(
                    "POST",
                    "/api/v1/unmount",
                    {"all": True, "force": True, "stop_vm": True},
                    open_timeout=3.0,
                )
            except Exception:
                pass
            try:
                run_silent_uninstall_and_wait(install_dir, timeout=45.0)
            except Exception:
                run_cmd(["sc.exe", "stop", SERVICE_NAME], timeout=15.0)
                run_cmd(["sc.exe", "delete", SERVICE_NAME], timeout=15.0)
            for img_name in ("anymacfs.exe", "anymacfs-cli.exe"):
                run_cmd(["taskkill", "/F", "/IM", img_name, "/T"], timeout=10.0)
            if not macdrives_existed_before and is_empty_plain_directory(macdrives_dir):
                try:
                    macdrives_dir.rmdir()
                except Exception:
                    pass

    exit_code = runner.print_summary()
    if exit_code == 0 and not args.keep_work_dir:
        shutil.rmtree(work_dir, ignore_errors=True)
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
