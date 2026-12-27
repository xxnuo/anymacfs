#!/usr/bin/env python3
"""Apply AnyMacFS QEMU patch series cleanly on top of an upstream QEMU source tree.

Patches are applied in deterministic lexicographical order:
  1. qemu/patches/common/*.patch
  2. qemu/patches/<target>/*.patch   (target in: linux, windows)

Usage:
  python3 qemu/scripts/apply-patches.py --source /build/src --target windows
  python3 qemu/scripts/apply-patches.py --source /build/src --target linux --check
"""

from __future__ import annotations

import argparse
from pathlib import Path
import shutil
import subprocess
import sys


def collect_patches(patches_root: Path, target: str) -> list[Path]:
    patches: list[Path] = []
    for subdir in ("common", target):
        d = patches_root / subdir
        if not d.is_dir():
            continue
        patches.extend(sorted(p for p in d.iterdir() if p.is_file() and p.suffix == ".patch"))
    return patches


def apply_patch(source_dir: Path, patch_file: Path, check_only: bool) -> None:
    patch_bin = shutil.which("patch")
    git_bin = shutil.which("git")

    if git_bin:
        cmd = [git_bin, "apply", "--verbose"]
        if check_only:
            cmd.append("--check")
        cmd.append(str(patch_file))
        res = subprocess.run(cmd, cwd=source_dir, capture_output=True, text=True)
        if res.returncode != 0:
            raise RuntimeError(
                f"git apply failed for {patch_file.name}:\n{res.stdout}\n{res.stderr}"
            )
        return

    if patch_bin:
        cmd = [patch_bin, "-p1", "--batch", "--forward"]
        if check_only:
            cmd.append("--dry-run")
        with patch_file.open("rb") as f:
            res = subprocess.run(cmd, cwd=source_dir, stdin=f, capture_output=True)
        if res.returncode != 0:
            raise RuntimeError(
                f"patch -p1 failed for {patch_file.name}:\n"
                f"{res.stdout.decode(errors='replace')}\n"
                f"{res.stderr.decode(errors='replace')}"
            )
        return

    raise RuntimeError("Neither 'git' nor 'patch' is available in PATH")


def main() -> int:
    parser = argparse.ArgumentParser(description="Apply AnyMacFS QEMU patches.")
    parser.add_argument("--source", type=Path, required=True, help="Upstream QEMU source directory")
    parser.add_argument(
        "--target",
        choices=("linux", "windows"),
        required=True,
        help="Target platform patch set to apply",
    )
    parser.add_argument(
        "--patches-dir",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "patches",
        help="Root patches directory (default: qemu/patches)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Dry-run check only; do not modify the source tree",
    )
    args = parser.parse_args()

    source_dir = args.source.resolve()
    patches_dir = args.patches_dir.resolve()
    if not source_dir.is_dir():
        print(f"[apply-patches] ERROR: source dir not found: {source_dir}", file=sys.stderr)
        return 1

    patches = collect_patches(patches_dir, args.target)
    mode = "Checking" if args.check else "Applying"
    print(f"[apply-patches] {mode} {len(patches)} patch(es) for target={args.target} in {source_dir}")

    for patch_file in patches:
        rel = patch_file.relative_to(patches_dir)
        print(f"  -> {rel}")
        apply_patch(source_dir, patch_file, check_only=args.check)

    print("[apply-patches] OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
