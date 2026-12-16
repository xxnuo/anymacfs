#!/usr/bin/env python3
"""Pack a staged runtime directory into a zstd-compressed AMFSBNDL v1 archive."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys

MAGIC = b"AMFSBNDL"
VERSION = 1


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
            st_mode = full_path.stat().st_mode
            mode = 0o755 if (st_mode & 0o111) != 0 else 0o644
            entries.append((rel_path, mode, full_path))
    entries.sort(key=lambda item: item[0])
    return entries


def pack_bundle(staging_dir: Path, output_path: Path, level: int = 19) -> None:
    if not staging_dir.is_dir():
        raise FileNotFoundError(f"Staging directory does not exist: {staging_dir}")

    zstd_bin = shutil.which("zstd")
    if not zstd_bin:
        raise RuntimeError("zstd CLI executable not found in PATH")

    entries = collect_entries(staging_dir)
    if not entries:
        raise ValueError(f"No files found in staging directory: {staging_dir}")

    output_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_output = output_path.with_name(f".{output_path.name}.tmp.{os.getpid()}")

    uncompressed_bytes = 0
    cmd = [zstd_bin, f"-{level}", "-T0", "-q", "-f", "-o", str(tmp_output), "-"]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    assert proc.stdin is not None

    try:
        header = MAGIC + struct.pack("<II", VERSION, len(entries))
        proc.stdin.write(header)
        uncompressed_bytes += len(header)

        for rel_path, mode, full_path in entries:
            path_bytes = rel_path.encode("utf-8")
            if len(path_bytes) > 0xFFFF:
                raise ValueError(f"Relative path too long ({len(path_bytes)} bytes): {rel_path}")
            data_size = full_path.stat().st_size
            entry_hdr = (
                struct.pack("<H", len(path_bytes))
                + path_bytes
                + struct.pack("<IQ", mode, data_size)
            )
            proc.stdin.write(entry_hdr)
            uncompressed_bytes += len(entry_hdr)

            written = 0
            with full_path.open("rb") as f:
                while True:
                    chunk = f.read(1024 * 1024)
                    if not chunk:
                        break
                    proc.stdin.write(chunk)
                    written += len(chunk)
            if written != data_size:
                raise IOError(
                    f"File size changed while reading {full_path}: expected {data_size}, read {written}"
                )
            uncompressed_bytes += written

        proc.stdin.close()
        ret = proc.wait()
        if ret != 0:
            raise RuntimeError(f"zstd exited with status {ret}")

        os.replace(tmp_output, output_path)
    except BaseException:
        try:
            if proc.stdin and not proc.stdin.closed:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            proc.kill()
            proc.wait()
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
    digest = sha256.hexdigest()
    print(
        f"Packed {output_path}: entries={len(entries)}, "
        f"raw_bytes={uncompressed_bytes}, zstd_bytes={compressed_bytes}, "
        f"sha256={digest}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Pack a staging directory into an AMFSBNDL v1 zstd archive."
    )
    parser.add_argument("staging_dir", type=Path, help="Input staging directory")
    parser.add_argument("output_path", type=Path, help="Output .amfs.zst file path")
    parser.add_argument(
        "--level",
        type=int,
        default=19,
        help="zstd compression level (default: 19)",
    )
    args = parser.parse_args()
    pack_bundle(args.staging_dir, args.output_path, level=args.level)
    return 0


if __name__ == "__main__":
    sys.exit(main())
