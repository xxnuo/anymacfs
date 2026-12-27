# AnyMacFS Custom QEMU Build & Patch Maintenance

AnyMacFS builds trimmed, headless `qemu-system-x86_64` binaries for both Linux and Windows directly from official upstream QEMU source tarballs, applying a minimal, ordered patch series and minimal Q35 Kconfig device profiles.

## Directory Layout

- `VERSION`: Pinned upstream `QEMU_VERSION`, `QEMU_SHA256`, and `LIBSLIRP_VERSION`.
- `configs/linux-x86_64.mak`: Minimal x86_64 device Kconfig for Linux (Q35 + AppleSMC + VirtIO-blk/net/9p/vsock + NVMe + XHCI/USB + PCIe root port).
- `configs/windows-x86_64.mak`: Minimal x86_64 device Kconfig for Windows (Q35 + AppleSMC + VirtIO-blk/net + NVMe + XHCI/USB + PCIe root port).
- `patches/common/*.patch`: Patches applied to both Linux and Windows builds.
- `patches/linux/*.patch`: Linux-specific patches.
- `patches/windows/*.patch`: Windows WHPX-specific patches:
  - `0001-whpx-allow-paused-snapshot-migration.patch`: Expose opt-in `-accel whpx,migration=on` for paused FAST_BOOT snapshots, force `WHPX_LEVEL_FULL_STATE` restore after `loadvm`, and intercept CPUID `0x1F` alongside `0x0B`.
  - `0002-io-win32-file-channel-migration-support.patch`: Fix `QIOChannelFile` on Windows (`O_BINARY`, no-op `set_blocking`, always-ready `create_watch` matching POSIX regular file semantics) so `file:` snapshot save/restore works natively.
- `scripts/apply-patches.py`: Deterministic patch applier (`--check` for dry-run upstream rebase verification).
- `Dockerfile.windows`: Fedora MinGW64 cross-builder for Windows `qemu-system-x86_64.exe` + minimal MinGW runtime DLLs.

## Upgrading to a Newer Upstream QEMU Release

1. Update `QEMU_VERSION` and `QEMU_SHA256` in `qemu/VERSION` (and `docker/Dockerfile.standalone` ARG defaults).
2. Download and unpack the new upstream tarball into `.tmp/qemu-work/qemu-<ver>`.
3. Verify patch compatibility for both targets:
   ```bash
   uv run python qemu/scripts/apply-patches.py --source .tmp/qemu-work/qemu-<ver> --target linux --check
   uv run python qemu/scripts/apply-patches.py --source .tmp/qemu-work/qemu-<ver> --target windows --check
   ```
4. Drop any patch merged upstream or refresh hunks cleanly, then rebuild:
   - Windows: `./scripts/build-qemu-windows.sh`
   - Linux: `./scripts/build-standalone.sh`
