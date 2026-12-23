# anymacfs

[简体中文](README.md) | English

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

Plug and play Mac drives (both standard and encrypted) on Linux with full read/write support, just like an ordinary USB drive. It silently uses Apple's genuine built-in drivers in the background so your data stays safe. The standalone app is only ~18 MB and ships no copyrighted Apple files (the official recovery image is fetched from Apple on first run and cached locally).

## Why anymacfs vs. Alternatives

| Solution | Formats | Read / Write | FileVault Encryption | Write Safety | License & Cost | Setup & Maintenance |
|---|---|---|---|---|---|---|
| **anymacfs (This Project)** | APFS / HFS+ / exFAT / FAT32 / ISO9660 / UDF | Full R/W (optical & DMG read-only) | Native support | Official Apple drivers, safe for data | Free & Open Source | Single binary / Docker, built-in Web UI, kernel-independent |
| **apfs-fuse** | APFS only | Read-only (no write) | Read-only | Read-only, does not modify disk | Free & Open Source | Needs install/build, cannot write |
| **linux-apfs-rw** | APFS only | Experimental write | No full encrypted write | Reverse-engineered, risky for writing | Free & Open Source | Out-of-tree kernel module, breaks on kernel upgrades |
| **Commercial drivers (e.g. Paragon)** | APFS / HFS+ (often sold separately) | Full R/W | Limited / partial support | Closed-source third-party driver | Paid & Closed Source | Kernel module dependency, slow support for new kernels |
| **Built-in Linux (`hfsplus`)** | Legacy HFS+ only | Read-only when journaled | Unsupported | Legacy format only | Built into Linux | No install needed, does not recognize modern APFS |

> Bottom line: If you want free, safe, plug-and-play full R/W access to modern Mac drives (especially APFS and FileVault) on Linux, anymacfs uses Apple's genuine built-in drivers directly—no reverse-engineering risk and no kernel module headaches.

## Architecture & Performance Design

```mermaid
flowchart LR
    A["Linux Apps (/mnt/apfs)"] <--> B["anymacfs (Rust Host Engine): Pure-Rust FUSE3 + Cache / Prefetch"]
    B <--> C["virtio-vsock Zero-TCP Link: Multiplexed Binary RPC"]
    C <--> D["anymacfs-agent (Rust Guest Agent): Zero-GC Concurrent I/O + 1.9ms Clone"]
    D <--> E[("Official Apple APFS + Drive: 1-2s Snapshot / AES-NI / O_DIRECT")]
```

- **End-to-End Pure-Rust Zero-GC Acceleration**: Both the host `anymacfs` engine (pure-Rust FUSE3 writeback cache and prefetch pool) and guest `anymacfs-agent` (zero-GC concurrent proxy, `clonefile` CoW cloning, and bulk directory reads) are written in Rust, eliminating runtime pauses and extra copies.
- **Zero-TCP Multiplexed Transport**: Docker, root, and rootless modes all default to `virtio-vsock` with multiplexed binary RPC, bypassing the TCP/IP stack so non-root runs at full speed.
- **1-2s Snapshot + Native Hardware Acceleration**: Stripped headless Recovery keeps only official Apple disk drivers with `AES-NI` passthrough, warm-mounting `FAST_BOOT` shared-memory snapshots in **~1.2 - 2 s** (**~1.9 - 2.5 s** for FileVault) with `O_DIRECT` zero double-caching.
- **Unlimited Multi-Disk on One Shared VM**: A single shared VM pre-allocates 16 multi-queue `virtio-blk-pci` fast-swap slots (12x512B + 4x4Kn sharing one unified snapshot) and overflows seamlessly onto cascaded `XHCI / USB Hub` (`usb-storage`) ports. Every disk gets its own isolated host FUSE3 mount point, async FileVault unlock, busy guard, and safe eject (verified: 4 disks `1167.7 MiB` `RssAnon`, 17-disk overflow `1309.7 MiB`, warm restart `2.1 s`, single-disk eject `736 ms`).

## Quick Start

```bash
# Option 1: Zero-arg Linux Desktop (X11 / Wayland) launch — auto-opens the desktop console
# (FAST_BOOT 1-2s restore & ~/MacDrives enabled by default; prepend sudo for raw /dev/sdX access if needed)
./dist/anymacfs

# Option 2: Zero-config Docker launch — open http://127.0.0.1:8080 to mount and manage drives
docker compose -f docker/docker-compose.yml up
```

**Unified Rust frontend**: the Web console and the Linux desktop app share one pure-Rust `NSH + nsh-wpui` Metro UI in `ui/` (replacing the old React/pnpm `webui/`). `./scripts/build-ui.sh` produces `ui/dist-web/` (`nsh package --target web`, embedded into `dist/anymacfs`) and `dist/anymacfs-desktop`.

## Supported Formats

- **Disk Image Formats (verified on QEMU 10.2.4)**: `RAW` (`.img` / `.raw` / `.bin` / `.dd`), `QCOW2` (uncompressed / `zlib` / `zstd`), `DMG` (`zlib` / `bzip2` / uncompressed `UDRW`, forced read-only), `VMDK` (sparse / `monolithicFlat` read-write, `streamOptimized` read-only), `VHDX`, `VHD` (`VPC` dynamic / fixed), `ISO` / `CDR` (forced read-only).
- **Filesystems (verified on macOS Sequoia 15.6.1 Recovery)**: `APFS` (including FileVault encrypted volumes), `HFS+`, `exFAT`, `FAT32`, `ISO9660` (`cd9660`, read-only), `UDF` (read-only).
- **Current Limitations**: Sequoia 15.6.1 Recovery does not ship `mount_ntfs`, so NTFS mounting is currently unsupported; encrypted / `LZFSE` / `LZMA` / `ADC` DMG, `QCOW2` (LUKS / AES), `VDI`, `Parallels`, `QED`, `Bochs`, and `sparsebundle` are not supported yet.

## Performance Benchmarks

Measured on the same external physical SSD against native Linux: **large-file reads nearly match native speed** (**91%** on cold disk, **4-6 GiB/s** on warm re-reads), and **everyday small-file workflows feel snappy with virtually no FileVault encryption penalty** under AES-NI (saving or deleting 1,000 small files takes ~0.1 s, directory browsing takes milliseconds). The main gaps are **sustained large-file writes** (**52%-56%** of native including flush for safe eject) and **first-time cold reads of many small files** (sub-second, dropping to milliseconds on repeat access).

| Everyday Scenario | Native Linux | anymacfs Plain APFS | anymacfs FileVault Encrypted |
|---|---|---|---|
| 1 GiB Cold Read (freshly plugged in) | 322 MiB/s (3.75 s) | **294 MiB/s (3.85 s, 91%)** | **292 MiB/s (3.99 s, 91%)** |
| 1 GiB Warm Re-read (cached) | 8.0 GiB/s (0.13 s) | **5.8 GiB/s (0.18 s)** | **4.3 GiB/s (0.24 s)** |
| 1 GiB Copy (flushed, safe to eject) | 316 MiB/s (3.24 s) | **176 MiB/s (5.81 s, 56%)** | **166 MiB/s (6.19 s, 52%)** |
| Save 1,000 Small Files (16 KiB each) | 77 ms | **106 ms** | **92 ms** |
| Browse 1,000-File Folder (Cold / Warm) | 5.9 ms / 1.7 ms | **33 ms / 8.6 ms** | **26 ms / 5.1 ms** |
| Read 1,000 Small Files (Cold / Warm) | 0.28 s / 5.8 ms | **0.72 s / 91 ms** | **0.91 s / 67 ms** |
| Delete 1,000 Small Files | 3.1 ms | **85 ms** | **84 ms** |

> Test setup: Intel Core i5-14400 + single external `NVME USB 3.2` (5 Gbps) physical SSD using incompressible random payloads; cold-read rows were measured after full unmount and VM shutdown to wipe all caches. For non-Apple `exFAT` partitions on the same drive, use Linux's native kernel mount for maximum throughput. Full benchmark logs and engineering history are in [docs/engineering-history.md](docs/engineering-history.md).

## License

Apache License 2.0. See [LICENSE](LICENSE).
