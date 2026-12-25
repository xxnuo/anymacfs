#!/usr/bin/env python3
"""Pack a Windows QEMU + firmware + OpenCore + guest runtime into an AMFSBNDL v1 .amfs.zst archive.

Format compatibility:
  100% byte-for-byte compatible with scripts/pack-runtime-bundle.py and
  crates/anymacfs/src/embedded.rs::unpack_amfsbndl_zst.

Highlights:
  - Pure Python PE32+ (and PE32) Import & Delay-Import Directory parser.
  - Recursively resolves DLL dependencies of qemu-system-x86_64.exe inside --qemu-dir,
    skipping Windows system DLLs and copying only bundled MinGW/MSYS2 runtime DLLs.
  - Supports both zstd CLI and Python zstandard (plus Python 3.14 compression.zstd
    and automatic `uv run --with zstandard` fallback).
"""

from __future__ import annotations

import argparse
from collections import deque
import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
from typing import BinaryIO, Iterable, Sequence

MAGIC = b"AMFSBNDL"
VERSION = 1

# Minimum headless x86_64 PC-BIOS blobs required by QEMU on Windows.
# vgabios-stdvga.bin is retained as a safe fallback alongside the headless set.
PC_BIOS_FILES: tuple[str, ...] = (
    "bios-256k.bin",
    "efi-virtio.rom",
    "kvmvapic.bin",
    "linuxboot_dma.bin",
    "qboot.rom",
    "vgabios-stdvga.bin",
)

# Must match REQUIRED_RUNTIME_FILES (cfg(target_os = "windows")) in embedded.rs.
REQUIRED_RUNTIME_FILES: tuple[str, ...] = (
    "bin/qemu-system-x86_64.exe",
    "ovmf/OVMF_CODE.fd",
    "ovmf/OVMF_VARS.fd",
    "opencore/EFI/OC/OpenCore.efi",
    "guest/anymacfs-agent",
)

# Standard Windows system DLLs that are always provided by the OS and must never
# be bundled even if present in search paths.
WINDOWS_SYSTEM_DLLS: frozenset[str] = frozenset(
    {
        "advapi32.dll",
        "avrt.dll",
        "bcrypt.dll",
        "bcryptprimitives.dll",
        "cabinet.dll",
        "cfgmgr32.dll",
        "combase.dll",
        "comctl32.dll",
        "comdlg32.dll",
        "crypt32.dll",
        "cryptbase.dll",
        "d3d11.dll",
        "d3d9.dll",
        "dbghelp.dll",
        "dnsapi.dll",
        "dsound.dll",
        "dwmapi.dll",
        "dxgi.dll",
        "gdi32.dll",
        "gdiplus.dll",
        "hid.dll",
        "imm32.dll",
        "iphlpapi.dll",
        "kernel32.dll",
        "kernelbase.dll",
        "ksuser.dll",
        "mfplat.dll",
        "mpr.dll",
        "msimg32.dll",
        "msvcrt.dll",
        "mswsock.dll",
        "ncrypt.dll",
        "netapi32.dll",
        "normaliz.dll",
        "ntdll.dll",
        "ntdsapi.dll",
        "ole32.dll",
        "oleaut32.dll",
        "opengl32.dll",
        "powrprof.dll",
        "propsys.dll",
        "psapi.dll",
        "rpcrt4.dll",
        "sechost.dll",
        "secur32.dll",
        "setupapi.dll",
        "shcore.dll",
        "shell32.dll",
        "shlwapi.dll",
        "ucrtbase.dll",
        "user32.dll",
        "userenv.dll",
        "usp10.dll",
        "uxtheme.dll",
        "version.dll",
        "winhttp.dll",
        "wininet.dll",
        "winmm.dll",
        "winspool.drv",
        "wintrust.dll",
        "wldap32.dll",
        "ws2_32.dll",
        "wsock32.dll",
        "wtsapi32.dll",
    }
)

WINDOWS_APISET_PREFIXES: tuple[str, ...] = (
    "api-ms-win-",
    "ext-ms-win-",
)

PE_DOS_MAGIC = b"MZ"
PE_NT_SIGNATURE = b"PE\x00\x00"
PE32_MAGIC = 0x010B
PE32PLUS_MAGIC = 0x020B
IMAGE_DIRECTORY_ENTRY_IMPORT = 1
IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT = 13
MAX_IMPORT_DESCRIPTORS = 4096
MAX_DLL_NAME_LEN = 260


class PEFormatError(ValueError):
    """Raised when a file cannot be parsed as a valid PE32/PE32+ image."""


def is_windows_system_dll(name: str) -> bool:
    lower = name.strip().lower()
    if lower in WINDOWS_SYSTEM_DLLS:
        return True
    return any(lower.startswith(prefix) for prefix in WINDOWS_APISET_PREFIXES)


def _rva_to_offset(
    rva: int,
    sections: Sequence[tuple[int, int, int, int]],
    size_of_headers: int,
    file_size: int,
) -> int | None:
    """Convert a PE Relative Virtual Address (RVA) to a raw file offset."""
    if rva == 0:
        return None
    for virtual_address, virtual_size, raw_size, raw_ptr in sections:
        span = max(virtual_size, raw_size)
        if span == 0:
            continue
        if virtual_address <= rva < virtual_address + span:
            delta = rva - virtual_address
            if raw_ptr == 0 or delta >= raw_size:
                return None
            offset = raw_ptr + delta
            return offset if offset < file_size else None
    if rva < size_of_headers and rva < file_size:
        return rva
    return None


def _read_c_string(data: bytes, offset: int, max_len: int = MAX_DLL_NAME_LEN) -> str | None:
    if offset < 0 or offset >= len(data):
        return None
    end = data.find(b"\x00", offset, min(len(data), offset + max_len))
    if end == -1 or end == offset:
        return None
    raw = data[offset:end]
    try:
        return raw.decode("ascii")
    except UnicodeDecodeError:
        return raw.decode("utf-8", errors="replace")


def parse_pe_imports(data: bytes) -> list[str]:
    """Parse standard and delay-load imported DLL names from raw PE32/PE32+ bytes."""
    file_size = len(data)
    if file_size < 0x40:
        raise PEFormatError(f"file too small for DOS header ({file_size} bytes)")
    if data[:2] != PE_DOS_MAGIC:
        raise PEFormatError("missing MZ DOS signature")

    (e_lfanew,) = struct.unpack_from("<I", data, 0x3C)
    if e_lfanew + 24 > file_size:
        raise PEFormatError(f"e_lfanew (0x{e_lfanew:x}) out of bounds")
    if data[e_lfanew : e_lfanew + 4] != PE_NT_SIGNATURE:
        raise PEFormatError("missing PE\\0\\0 signature")

    coff_off = e_lfanew + 4
    (
        _machine,
        num_sections,
        _timestamp,
        _sym_ptr,
        _num_syms,
        opt_hdr_size,
        _characteristics,
    ) = struct.unpack_from("<HHIIIHH", data, coff_off)

    opt_off = coff_off + 20
    if opt_hdr_size < 2 or opt_off + opt_hdr_size > file_size:
        raise PEFormatError("optional header out of bounds")

    (opt_magic,) = struct.unpack_from("<H", data, opt_off)
    if opt_magic == PE32PLUS_MAGIC:
        if opt_hdr_size < 112:
            raise PEFormatError(f"PE32+ optional header too small ({opt_hdr_size} bytes)")
        (image_base,) = struct.unpack_from("<Q", data, opt_off + 24)
        (size_of_headers,) = struct.unpack_from("<I", data, opt_off + 60)
        (num_rva_and_sizes,) = struct.unpack_from("<I", data, opt_off + 108)
        data_dir_off = opt_off + 112
    elif opt_magic == PE32_MAGIC:
        if opt_hdr_size < 96:
            raise PEFormatError(f"PE32 optional header too small ({opt_hdr_size} bytes)")
        (image_base,) = struct.unpack_from("<I", data, opt_off + 28)
        (size_of_headers,) = struct.unpack_from("<I", data, opt_off + 60)
        (num_rva_and_sizes,) = struct.unpack_from("<I", data, opt_off + 92)
        data_dir_off = opt_off + 96
    else:
        raise PEFormatError(f"unsupported PE optional header magic 0x{opt_magic:04x}")

    max_dirs_in_opt = max(0, (opt_off + opt_hdr_size - data_dir_off) // 8)
    dir_count = min(num_rva_and_sizes, max_dirs_in_opt, 16)

    sec_table_off = opt_off + opt_hdr_size
    if sec_table_off + num_sections * 40 > file_size:
        raise PEFormatError("section header table out of bounds")

    sections: list[tuple[int, int, int, int]] = []
    for idx in range(num_sections):
        entry_off = sec_table_off + idx * 40
        virtual_size, virtual_address, raw_size, raw_ptr = struct.unpack_from(
            "<IIII", data, entry_off + 8
        )
        sections.append((virtual_address, virtual_size, raw_size, raw_ptr))

    imports: list[str] = []
    seen_lower: set[str] = set()

    def record_dll(name: str | None) -> None:
        if not name:
            return
        cleaned = name.strip()
        if not cleaned:
            return
        key = cleaned.lower()
        if key not in seen_lower:
            seen_lower.add(key)
            imports.append(cleaned)

    # 1. Standard Import Directory (index 1)
    if dir_count > IMAGE_DIRECTORY_ENTRY_IMPORT:
        imp_rva, _imp_size = struct.unpack_from(
            "<II", data, data_dir_off + IMAGE_DIRECTORY_ENTRY_IMPORT * 8
        )
        imp_off = _rva_to_offset(imp_rva, sections, size_of_headers, file_size)
        if imp_off is not None:
            for idx in range(MAX_IMPORT_DESCRIPTORS):
                desc_off = imp_off + idx * 20
                if desc_off + 20 > file_size:
                    break
                orig_first_thunk, timestamp, forwarder, name_rva, first_thunk = (
                    struct.unpack_from("<IIIII", data, desc_off)
                )
                if (
                    orig_first_thunk == 0
                    and timestamp == 0
                    and forwarder == 0
                    and name_rva == 0
                    and first_thunk == 0
                ):
                    break
                if name_rva == 0:
                    continue
                name_off = _rva_to_offset(name_rva, sections, size_of_headers, file_size)
                if name_off is not None:
                    record_dll(_read_c_string(data, name_off))

    # 2. Delay-Load Import Directory (index 13)
    if dir_count > IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT:
        delay_rva, _delay_size = struct.unpack_from(
            "<II", data, data_dir_off + IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT * 8
        )
        delay_off = _rva_to_offset(delay_rva, sections, size_of_headers, file_size)
        if delay_off is not None:
            for idx in range(MAX_IMPORT_DESCRIPTORS):
                desc_off = delay_off + idx * 32
                if desc_off + 32 > file_size:
                    break
                fields = struct.unpack_from("<IIIIIIII", data, desc_off)
                if all(v == 0 for v in fields):
                    break
                attrs, dll_name_val = fields[0], fields[1]
                if dll_name_val == 0:
                    continue
                if (attrs & 1) != 0:
                    name_rva = dll_name_val
                elif dll_name_val >= image_base:
                    name_rva = dll_name_val - image_base
                else:
                    name_rva = dll_name_val
                name_off = _rva_to_offset(name_rva, sections, size_of_headers, file_size)
                if name_off is not None:
                    record_dll(_read_c_string(data, name_off))

    return imports


def parse_pe_file_imports(path: Path) -> list[str]:
    return parse_pe_imports(path.read_bytes())


def index_dlls_in_dirs(search_dirs: Iterable[Path]) -> dict[str, Path]:
    """Build a case-insensitive map of lowercase DLL filename -> full path."""
    dll_map: dict[str, Path] = {}
    for directory in search_dirs:
        if not directory.is_dir():
            continue
        for entry in sorted(directory.iterdir(), key=lambda p: p.name.lower()):
            if entry.is_file() and entry.suffix.lower() == ".dll":
                dll_map.setdefault(entry.name.lower(), entry)
    return dll_map


def resolve_qemu_dlls(
    qemu_exe: Path,
    search_dirs: Sequence[Path],
    include_all_dlls: bool = False,
) -> tuple[list[Path], list[str], list[str]]:
    """Return (bundled_dll_paths, skipped_system_dlls, external_unresolved_dlls)."""
    available_dlls = index_dlls_in_dirs(search_dirs)

    if include_all_dlls:
        bundled = [
            path
            for lower, path in sorted(available_dlls.items())
            if not is_windows_system_dll(lower)
        ]
        return bundled, [], []

    queue: deque[Path] = deque([qemu_exe])
    visited_files: set[Path] = {qemu_exe.resolve()}
    bundled_map: dict[str, Path] = {}
    skipped_system: set[str] = set()
    external_unresolved: set[str] = set()

    while queue:
        current = queue.popleft()
        imports = parse_pe_file_imports(current)
        for dll_name in imports:
            lower = dll_name.lower()
            if is_windows_system_dll(lower):
                skipped_system.add(dll_name)
                continue
            candidate = available_dlls.get(lower)
            if candidate is None:
                external_unresolved.add(dll_name)
                continue
            bundled_map[lower] = candidate
            resolved = candidate.resolve()
            if resolved not in visited_files:
                visited_files.add(resolved)
                queue.append(candidate)

    bundled = [bundled_map[k] for k in sorted(bundled_map)]
    return bundled, sorted(skipped_system, key=str.lower), sorted(external_unresolved, key=str.lower)


def find_qemu_exe(qemu_dir: Path) -> Path:
    candidates = [
        qemu_dir / "qemu-system-x86_64.exe",
        qemu_dir / "bin" / "qemu-system-x86_64.exe",
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        f"qemu-system-x86_64.exe not found in {qemu_dir} (checked root and bin/)"
    )


def find_qemu_share_dir(qemu_dir: Path) -> Path | None:
    candidates = [
        qemu_dir / "share" / "qemu",
        qemu_dir / "share",
        qemu_dir,
    ]
    for candidate in candidates:
        if candidate.is_dir() and any((candidate / name).is_file() for name in PC_BIOS_FILES):
            return candidate
    return None


def resolve_ovmf_pair(
    ovmf_dir: Path | None,
    qemu_dir: Path,
) -> tuple[Path, Path, str]:
    """Locate OVMF_CODE.fd and OVMF_VARS.fd, falling back to QEMU's bundled edk2 firmware."""
    if ovmf_dir is not None:
        code = ovmf_dir / "OVMF_CODE.fd"
        vars_fd = ovmf_dir / "OVMF_VARS.fd"
        if code.is_file() and vars_fd.is_file():
            return code, vars_fd, f"ovmf-dir ({ovmf_dir})"

    share_candidates = [
        qemu_dir / "share",
        qemu_dir / "share" / "qemu",
        qemu_dir / "share" / "edk2",
    ]
    for share in share_candidates:
        code = share / "edk2-x86_64-code.fd"
        vars_fd = share / "edk2-i386-vars.fd"
        if code.is_file() and vars_fd.is_file():
            return code, vars_fd, f"qemu edk2 fallback ({share})"
        # Also allow OVMF_CODE.fd / OVMF_VARS.fd directly under share
        code_alt = share / "OVMF_CODE.fd"
        vars_alt = share / "OVMF_VARS.fd"
        if code_alt.is_file() and vars_alt.is_file():
            return code_alt, vars_alt, f"qemu share fallback ({share})"

    raise FileNotFoundError(
        "OVMF firmware not found. Provide --ovmf-dir containing OVMF_CODE.fd and OVMF_VARS.fd, "
        f"or ensure edk2-x86_64-code.fd + edk2-i386-vars.fd exist under {qemu_dir / 'share'}."
    )


def _copy_file(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)


def _copy_tree_regular_files(src_dir: Path, dst_dir: Path) -> int:
    count = 0
    for root, dirs, files in os.walk(src_dir):
        dirs.sort()
        files.sort()
        root_path = Path(root)
        for name in files:
            src_file = root_path / name
            if src_file.is_symlink():
                raise ValueError(f"Refusing to pack symlink in asset directory: {src_file}")
            if not src_file.is_file():
                continue
            rel = src_file.relative_to(src_dir)
            _copy_file(src_file, dst_dir / rel)
            count += 1
    return count


def stage_windows_runtime(
    staging_dir: Path,
    qemu_dir: Path,
    ovmf_dir: Path | None,
    opencore_dir: Path,
    agent_bin: Path,
    launch_sh: Path,
    repo_root: Path,
    include_all_dlls: bool = False,
) -> dict[str, object]:
    """Populate staging_dir with the Windows runtime bundle tree and return manifest metadata."""
    if staging_dir.exists():
        shutil.rmtree(staging_dir)
    staging_dir.mkdir(parents=True, exist_ok=True)

    # 1. QEMU executable + resolved MinGW/MSYS DLLs -> staging/bin/
    qemu_exe = find_qemu_exe(qemu_dir)
    search_dirs: list[Path] = [qemu_exe.parent]
    if qemu_dir.resolve() != qemu_exe.parent.resolve():
        search_dirs.append(qemu_dir)

    bundled_dlls, skipped_system, external_unresolved = resolve_qemu_dlls(
        qemu_exe,
        search_dirs=search_dirs,
        include_all_dlls=include_all_dlls,
    )

    bin_dir = staging_dir / "bin"
    _copy_file(qemu_exe, bin_dir / "qemu-system-x86_64.exe")
    for dll_path in bundled_dlls:
        _copy_file(dll_path, bin_dir / dll_path.name)

    # 2. PC-BIOS blobs -> staging/share/qemu/
    share_src = find_qemu_share_dir(qemu_dir)
    pc_bios_included: list[str] = []
    if share_src is not None:
        share_dst = staging_dir / "share" / "qemu"
        for bios_name in PC_BIOS_FILES:
            src_bios = share_src / bios_name
            if src_bios.is_file():
                _copy_file(src_bios, share_dst / bios_name)
                pc_bios_included.append(bios_name)

    # 3. OVMF firmware -> staging/ovmf/OVMF_CODE.fd & OVMF_VARS.fd
    ovmf_code, ovmf_vars, ovmf_source = resolve_ovmf_pair(ovmf_dir, qemu_dir)
    _copy_file(ovmf_code, staging_dir / "ovmf" / "OVMF_CODE.fd")
    _copy_file(ovmf_vars, staging_dir / "ovmf" / "OVMF_VARS.fd")

    # 4. OpenCore EFI/ + config.plist.tmpl -> staging/opencore/
    efi_src = opencore_dir / "EFI"
    if not efi_src.is_dir():
        raise FileNotFoundError(f"OpenCore EFI directory not found: {efi_src}")
    oc_file_count = _copy_tree_regular_files(efi_src, staging_dir / "opencore" / "EFI")

    cfg_tmpl_candidates = [
        opencore_dir / "config.plist.tmpl",
        repo_root / "assets" / "opencore" / "config.plist.tmpl",
    ]
    cfg_tmpl = next((p for p in cfg_tmpl_candidates if p.is_file()), None)
    if cfg_tmpl is None:
        raise FileNotFoundError(
            f"config.plist.tmpl not found in {opencore_dir} or {repo_root / 'assets' / 'opencore'}"
        )
    _copy_file(cfg_tmpl, staging_dir / "opencore" / "config.plist.tmpl")
    oc_file_count += 1

    # 5. Guest agent + launch.sh -> staging/guest/
    if not agent_bin.is_file():
        raise FileNotFoundError(f"anymacfs-agent binary not found: {agent_bin}")
    if not launch_sh.is_file():
        raise FileNotFoundError(f"guest launch.sh not found: {launch_sh}")
    _copy_file(agent_bin, staging_dir / "guest" / "anymacfs-agent")
    _copy_file(launch_sh, staging_dir / "guest" / "launch.sh")

    # Verify required files before archiving
    missing = [rel for rel in REQUIRED_RUNTIME_FILES if not (staging_dir / rel).is_file()]
    if missing:
        raise FileNotFoundError(
            "Staged Windows runtime bundle is missing required files: " + ", ".join(missing)
        )

    return {
        "qemu_exe": str(qemu_exe),
        "dll_count": len(bundled_dlls),
        "dll_names": [p.name for p in bundled_dlls],
        "skipped_system_dlls": skipped_system,
        "external_unresolved_dlls": external_unresolved,
        "pc_bios_files": pc_bios_included,
        "ovmf_source": ovmf_source,
        "opencore_files": oc_file_count,
    }


def _effective_archive_mode(rel_path: str, full_path: Path) -> int:
    """Compute canonical POSIX mode for AMFSBNDL entry (safe on both Windows and Linux)."""
    lower = rel_path.lower()
    if (
        lower.startswith("bin/")
        or lower == "guest/anymacfs-agent"
        or lower == "guest/launch.sh"
        or lower.endswith((".exe", ".dll", ".sh"))
    ):
        return 0o755
    if os.name != "nt":
        st_mode = full_path.stat().st_mode
        if (st_mode & 0o111) != 0:
            return 0o755
    return 0o644


def collect_entries(staging_dir: Path) -> list[tuple[str, int, Path]]:
    entries: list[tuple[str, int, Path]] = []
    for root, dirs, files in os.walk(staging_dir):
        dirs.sort()
        files.sort()
        root_path = Path(root)
        for name in files:
            full_path = root_path / name
            if full_path.is_symlink():
                raise ValueError(f"Refusing to pack symlink in staging dir: {full_path}")
            if not full_path.is_file():
                continue
            rel_path = full_path.relative_to(staging_dir).as_posix()
            mode = _effective_archive_mode(rel_path, full_path)
            entries.append((rel_path, mode, full_path))
    entries.sort(key=lambda item: item[0])
    return entries


def write_amfsbndl_stream(entries: Sequence[tuple[str, int, Path]], writer: BinaryIO) -> int:
    """Write an uncompressed AMFSBNDL v1 byte stream to writer; return total bytes written."""
    total_bytes = 0
    header = MAGIC + struct.pack("<II", VERSION, len(entries))
    writer.write(header)
    total_bytes += len(header)

    for rel_path, mode, full_path in entries:
        path_bytes = rel_path.encode("utf-8")
        if not path_bytes or len(path_bytes) > 0xFFFF:
            raise ValueError(f"Invalid relative path length ({len(path_bytes)} bytes): {rel_path}")
        if "\\" in rel_path or rel_path.startswith("/") or "\x00" in rel_path:
            raise ValueError(f"Unsafe relative path for AMFSBNDL: {rel_path}")

        data_size = full_path.stat().st_size
        entry_hdr = (
            struct.pack("<H", len(path_bytes))
            + path_bytes
            + struct.pack("<IQ", mode, data_size)
        )
        writer.write(entry_hdr)
        total_bytes += len(entry_hdr)

        written = 0
        with full_path.open("rb") as f:
            while True:
                chunk = f.read(1024 * 1024)
                if not chunk:
                    break
                writer.write(chunk)
                written += len(chunk)
        if written != data_size:
            raise IOError(
                f"File size changed while reading {full_path}: expected {data_size}, read {written}"
            )
        total_bytes += written

    return total_bytes


def _pack_with_zstd_cli(
    zstd_bin: str,
    entries: Sequence[tuple[str, int, Path]],
    tmp_output: Path,
    level: int,
) -> int:
    cmd = [zstd_bin, f"-{level}", "-T0", "-q", "-f", "-o", str(tmp_output), "-"]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    assert proc.stdin is not None
    try:
        uncompressed = write_amfsbndl_stream(entries, proc.stdin)
        proc.stdin.close()
        ret = proc.wait()
        if ret != 0:
            raise RuntimeError(f"zstd CLI exited with status {ret}")
        return uncompressed
    except BaseException:
        try:
            if proc.stdin and not proc.stdin.closed:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        raise


def _pack_with_py_zstandard(
    entries: Sequence[tuple[str, int, Path]],
    tmp_output: Path,
    level: int,
) -> int:
    import zstandard  # type: ignore[import-not-found]

    cctx = zstandard.ZstdCompressor(level=level, threads=-1)
    with tmp_output.open("wb") as raw_out:
        with cctx.stream_writer(raw_out, closefd=False) as zout:
            return write_amfsbndl_stream(entries, zout)


def _pack_with_stdlib_zstd(
    entries: Sequence[tuple[str, int, Path]],
    tmp_output: Path,
    level: int,
) -> int:
    from compression import zstd as std_zstd  # type: ignore[import-not-found]

    with std_zstd.open(tmp_output, mode="wb", level=level) as zout:
        return write_amfsbndl_stream(entries, zout)


def _pack_with_uv_zstandard(
    uv_bin: str,
    entries: Sequence[tuple[str, int, Path]],
    tmp_output: Path,
    level: int,
) -> int:
    helper = (
        "import sys, zstandard; "
        "lvl = int(sys.argv[1]); out = sys.argv[2]; "
        "cctx = zstandard.ZstdCompressor(level=lvl, threads=-1); "
        "with open(out, 'wb') as f, cctx.stream_writer(f, closefd=False) as w: "
        "  buf = sys.stdin.buffer; "
        "  while True: "
        "    chunk = buf.read(1024 * 1024); "
        "    if not chunk: break; "
        "    w.write(chunk)"
    )
    cmd = [uv_bin, "run", "--no-project", "--with", "zstandard", "python", "-c", helper, str(level), str(tmp_output)]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    assert proc.stdin is not None
    try:
        uncompressed = write_amfsbndl_stream(entries, proc.stdin)
        proc.stdin.close()
        ret = proc.wait()
        if ret != 0:
            raise RuntimeError(f"uv zstandard helper exited with status {ret}")
        return uncompressed
    except BaseException:
        try:
            if proc.stdin and not proc.stdin.closed:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        raise


def pack_amfsbndl_zst(
    staging_dir: Path,
    output_path: Path,
    level: int = 19,
    compressor: str = "auto",
) -> dict[str, object]:
    """Pack staging_dir into output_path (.amfs.zst) and return archive metrics."""
    if not staging_dir.is_dir():
        raise FileNotFoundError(f"Staging directory does not exist: {staging_dir}")

    entries = collect_entries(staging_dir)
    if not entries:
        raise ValueError(f"No files found in staging directory: {staging_dir}")

    output_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_output = output_path.with_name(f".{output_path.name}.tmp.{os.getpid()}")

    backend_used = ""
    try:
        if compressor == "zstd-cli":
            zstd_bin = shutil.which("zstd")
            if not zstd_bin:
                raise RuntimeError("zstd CLI executable not found in PATH")
            backend_used = f"zstd-cli ({zstd_bin})"
            uncompressed_bytes = _pack_with_zstd_cli(zstd_bin, entries, tmp_output, level)
        elif compressor == "zstandard":
            backend_used = f"python-zstandard ({sys.executable})"
            uncompressed_bytes = _pack_with_py_zstandard(entries, tmp_output, level)
        elif compressor == "auto":
            zstd_bin = shutil.which("zstd")
            if zstd_bin:
                backend_used = f"zstd-cli ({zstd_bin})"
                uncompressed_bytes = _pack_with_zstd_cli(zstd_bin, entries, tmp_output, level)
            else:
                try:
                    backend_used = f"python-zstandard ({sys.executable})"
                    uncompressed_bytes = _pack_with_py_zstandard(entries, tmp_output, level)
                except ImportError:
                    try:
                        backend_used = f"python-stdlib-zstd ({sys.executable})"
                        uncompressed_bytes = _pack_with_stdlib_zstd(entries, tmp_output, level)
                    except ImportError:
                        uv_bin = shutil.which("uv")
                        if not uv_bin:
                            raise RuntimeError(
                                "No zstd compressor found. Install `zstd` CLI, `pip install zstandard`, "
                                "or install `uv`."
                            )
                        backend_used = f"uv-zstandard ({uv_bin})"
                        uncompressed_bytes = _pack_with_uv_zstandard(uv_bin, entries, tmp_output, level)
        else:
            raise ValueError(f"Unsupported compressor backend: {compressor}")

        os.replace(tmp_output, output_path)
    except BaseException:
        if tmp_output.exists():
            tmp_output.unlink()
        raise

    sha256 = hashlib.sha256()
    with output_path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            sha256.update(chunk)

    compressed_bytes = output_path.stat().st_size
    return {
        "entries": len(entries),
        "raw_bytes": uncompressed_bytes,
        "zstd_bytes": compressed_bytes,
        "sha256": sha256.hexdigest(),
        "backend": backend_used,
    }


def _fmt_bytes(num: int) -> str:
    value = float(num)
    for unit in ("B", "KiB", "MiB", "GiB"):
        if value < 1024.0 or unit == "GiB":
            return f"{value:.2f} {unit}" if unit != "B" else f"{int(value)} B"
        value /= 1024.0
    return f"{num} B"


def _default_repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def build_arg_parser() -> argparse.ArgumentParser:
    repo_root = _default_repo_root()
    parser = argparse.ArgumentParser(
        description="Stage and pack a Windows QEMU runtime into an AMFSBNDL v1 .amfs.zst bundle."
    )
    parser.add_argument(
        "--qemu-dir",
        type=Path,
        default=Path(r"C:\Program Files\qemu"),
        help=r"Windows QEMU installation directory (default: C:\Program Files\qemu)",
    )
    parser.add_argument(
        "--ovmf-dir",
        type=Path,
        default=None,
        help="Directory containing OVMF_CODE.fd and OVMF_VARS.fd (falls back to QEMU share/edk2-*)",
    )
    parser.add_argument(
        "--opencore-dir",
        type=Path,
        required=True,
        help="Directory containing OpenCore EFI/ tree (and optional config.plist.tmpl)",
    )
    parser.add_argument(
        "--agent-bin",
        type=Path,
        required=True,
        help="Path to macOS Mach-O anymacfs-agent binary",
    )
    parser.add_argument(
        "--launch-sh",
        type=Path,
        default=repo_root / "assets" / "guest" / "launch.sh",
        help="Path to guest launch.sh (default: assets/guest/launch.sh)",
    )
    parser.add_argument(
        "-o",
        "--output",
        type=Path,
        default=repo_root / ".tmp" / "runtime-bundle-windows.amfs.zst",
        help="Output .amfs.zst file path (default: .tmp/runtime-bundle-windows.amfs.zst)",
    )
    parser.add_argument(
        "--staging-dir",
        type=Path,
        default=None,
        help="Optional persistent staging directory (if omitted, uses a temporary directory)",
    )
    parser.add_argument(
        "--include-all-dlls",
        action="store_true",
        help="Fallback: bundle all non-system *.dll files from --qemu-dir instead of PE import closure",
    )
    parser.add_argument(
        "--level",
        type=int,
        default=19,
        help="zstd compression level (default: 19)",
    )
    parser.add_argument(
        "--compressor",
        choices=("auto", "zstd-cli", "zstandard"),
        default="auto",
        help="Compression backend selection (default: auto)",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    repo_root = _default_repo_root()

    if args.staging_dir is not None:
        stage_meta = stage_windows_runtime(
            staging_dir=args.staging_dir,
            qemu_dir=args.qemu_dir,
            ovmf_dir=args.ovmf_dir,
            opencore_dir=args.opencore_dir,
            agent_bin=args.agent_bin,
            launch_sh=args.launch_sh,
            repo_root=repo_root,
            include_all_dlls=args.include_all_dlls,
        )
        pack_meta = pack_amfsbndl_zst(
            staging_dir=args.staging_dir,
            output_path=args.output,
            level=args.level,
            compressor=args.compressor,
        )
    else:
        tmp_parent = repo_root / ".tmp"
        tmp_parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="win-bundle-stage-", dir=tmp_parent) as tmp_dir:
            stage_dir = Path(tmp_dir)
            stage_meta = stage_windows_runtime(
                staging_dir=stage_dir,
                qemu_dir=args.qemu_dir,
                ovmf_dir=args.ovmf_dir,
                opencore_dir=args.opencore_dir,
                agent_bin=args.agent_bin,
                launch_sh=args.launch_sh,
                repo_root=repo_root,
                include_all_dlls=args.include_all_dlls,
            )
            pack_meta = pack_amfsbndl_zst(
                staging_dir=stage_dir,
                output_path=args.output,
                level=args.level,
                compressor=args.compressor,
            )

    raw_bytes = int(pack_meta["raw_bytes"])
    zstd_bytes = int(pack_meta["zstd_bytes"])
    ratio = (zstd_bytes / raw_bytes * 100.0) if raw_bytes > 0 else 0.0
    dll_names = stage_meta["dll_names"]
    assert isinstance(dll_names, list)
    pc_bios = stage_meta["pc_bios_files"]
    assert isinstance(pc_bios, list)
    unresolved = stage_meta["external_unresolved_dlls"]
    assert isinstance(unresolved, list)

    print("=== AnyMacFS Windows Runtime Bundle Manifest ===")
    print(f"Output:         {args.output}")
    print(f"Compressor:     {pack_meta['backend']} (level={args.level})")
    print(f"QEMU binary:    {stage_meta['qemu_exe']}")
    print(
        f"Bundled DLLs:   {stage_meta['dll_count']}"
        + (" (--include-all-dlls)" if args.include_all_dlls else " (PE import closure)")
    )
    if dll_names:
        print(f"  DLL list:     {', '.join(dll_names)}")
    if unresolved:
        print(f"  External/OS:  {', '.join(unresolved)}")
    print(f"PC-BIOS blobs:  {len(pc_bios)} ({', '.join(pc_bios) if pc_bios else 'none'})")
    print(f"OVMF source:    {stage_meta['ovmf_source']}")
    print(f"OpenCore files: {stage_meta['opencore_files']}")
    print(f"Total entries:  {pack_meta['entries']}")
    print(f"Raw size:       {_fmt_bytes(raw_bytes)} ({raw_bytes} bytes)")
    print(f"Zstd size:      {_fmt_bytes(zstd_bytes)} ({zstd_bytes} bytes, {ratio:.1f}%)")
    print(f"SHA-256:        {pack_meta['sha256']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
