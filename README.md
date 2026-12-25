# anymacfs — Mount macOS APFS, HFS+, FileVault & DMG on Linux & Windows (Full Read/Write)

English | [简体中文](README.zh-CN.md) | [llms.txt](llms.txt)

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20x86__64-lightgrey.svg)](#quick-start)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](Cargo.toml)
[![Filesystems](https://img.shields.io/badge/filesystems-APFS%20%7C%20FileVault%20%7C%20HFS%2B%20%7C%20CoreStorage%20%7C%20DMG-informational.svg)](#supported-formats--filesystems)
[![Docker](https://img.shields.io/badge/docker-ready-2496ED.svg)](docker/docker-compose.yml)

> **Plug-and-play, full read/write mounting of Apple APFS, FileVault encrypted drives, HFS+/HFSX, CoreStorage, and DMG images on Linux — powered by Apple's genuine drivers (via a 1–2s microVM) or a VM-less pure-Rust read-only engine.**

**anymacfs** lets Linux users, sysadmins, and automation agents mount Mac external drives and disk images just like native USB storage — without reverse-engineered APFS write risks, out-of-tree Linux kernel modules, or paid proprietary drivers. The standalone app is only ~18 MB and ships **zero copyrighted Apple files** (official macOS Recovery images are downloaded directly from Apple on first VM boot and cached locally).

## Key Features

- **Dual-Engine Architecture (`--engine auto | vm | native`)**:
  - **Full Read/Write Engine (`--engine vm`)**: Runs a stripped headless macOS Recovery microVM (QEMU/KVM + `virtio-vsock` + pure-Rust FUSE3) using Apple's genuine built-in APFS and HFS+ drivers for safe full R/W access and FileVault encrypted writes.
  - **VM-less Pure-Rust Read-Only Engine (`--engine native`)**: Zero-VM, instant, low-memory read-only mounting for APFS (plain, multi-volume, FileVault software decryption, local snapshots), HFS+/HFSX (journal replay + `decmpfs`), CoreStorage, and UDIF `.dmg` (raw/zero/ADC/zlib/bzip2/LZFSE/LZMA).
- **1–2s Snapshot Boot & Hardware Acceleration**: `FAST_BOOT` shared-memory snapshots warm-mount in **~1.2–2.0 s** (**~1.9–2.5 s** for FileVault) with `AES-NI` passthrough and `O_DIRECT` I/O (zero double-caching).
- **Unlimited Multi-Disk on One Shared VM**: 16 pre-allocated multi-queue `virtio-blk-pci` hot-swap slots (12x512B + 4x4Kn) with seamless overflow onto cascaded `XHCI / USB Hub` (`usb-storage`). Each drive has an isolated FUSE3 mount point, async FileVault unlock, busy guard, and safe eject.
- **Desktop GUI, Web UI, CLI & REST API**: Ships a unified pure-Rust GTK4 desktop app and WebAssembly console (`ui/`), Docker Compose deployment, scriptable CLI with `--json` output, and a local HTTP REST API (`/api/v1/*`).
- **Kernel-Independent & No Out-of-Tree Modules**: Pure userspace FUSE3 + KVM — never breaks after Linux kernel upgrades.

## Comparison: anymacfs vs. Alternatives

| Solution | Filesystems & Images | Read / Write | FileVault Encryption | Write Safety | License & Cost | Setup & Maintenance |
|---|---|---|---|---|---|---|
| **anymacfs (This Project)** | APFS, HFS+/HFSX, CoreStorage, DMG, exFAT, FAT32, ISO9660, UDF | **Full R/W** (VM engine) + **VM-less RO** (Rust engine) | **Native R/W** (VM) & **RO** (Native Rust) | Official Apple drivers, safe for data | Free & Open Source (Apache-2.0) | Single binary / Docker, Desktop & Web UI, kernel-independent |
| **apfs-fuse** | APFS only | Read-only (no write) | Read-only | Read-only, never modifies disk | Free & Open Source | Build/install manually; cannot write to APFS |
| **linux-apfs-rw** | APFS only | Experimental write | No full encrypted write | Reverse-engineered; write corruption risk | Free & Open Source | Out-of-tree kernel module; breaks on kernel updates |
| **Paragon APFS / HFS+ for Linux** | APFS / HFS+ (sold separately) | Full R/W | Limited / partial | Closed-source third-party driver | Paid & Closed Source | Kernel module dependency; lags behind new kernels |
| **Linux built-in `hfsplus`** | Legacy HFS+ only | Read-only when journaled | Unsupported | Legacy format only | Built into Linux | No install, cannot recognize APFS drives |

> **Summary**: If you are looking for a free, safe, open-source alternative to `apfs-fuse`, `linux-apfs-rw`, or Paragon APFS for full read/write access to APFS and FileVault drives on Linux, `anymacfs` combines Apple's genuine drivers (for safe R/W) with a VM-less pure-Rust engine (for instant RO).

## Architecture

```mermaid
flowchart LR
    A["Linux Apps (/mnt/apfs or ~/MacDrives)"] <--> B["anymacfs (Rust Host Engine): FUSE3 + Writeback Cache / Prefetch"]
    B <--> C["virtio-vsock Zero-TCP Link: Multiplexed Binary RPC"]
    C <--> D["anymacfs-agent (Rust Guest Agent): Zero-GC Concurrent I/O + 1.9ms clonefile"]
    D <--> E[("Official Apple APFS / HFS+ Drivers: 1-2s Snapshot / AES-NI / O_DIRECT")]
```

- **End-to-End Pure-Rust Zero-GC Data Plane**: Both the Linux host FUSE3 engine (`anymacfs`) and the macOS guest proxy (`anymacfs-agent`) are written in Rust, with writeback caching, prefetch pools, `clonefile` CoW cloning, and bulk directory reads.
- **Zero-TCP Multiplexed Transport**: Defaults to `virtio-vsock` with 24-byte framed multiplexed binary RPC in Docker, root, and rootless setups — bypassing TCP/IP overhead.
- **Shared VM Density**: Verified at 4 disks (`1167.7 MiB` `RssAnon`), 17-disk overflow (`1309.7 MiB`), warm restart (`2.1 s`), and single-disk safe eject (`736 ms`).

## Quick Start

### Option 1: Desktop App (Linux X11 / Wayland & Windows 10/11)

```bash
# Linux: zero-arg launch opens the native GTK4 desktop console
./dist/anymacfs
```

```powershell
# Windows: install WinFsp once, then launch the native Win32 GUI (`anymacfs.exe`)
# or use the CLI console entry (`anymacfs-cli.exe`). Full R/W requires Windows Hypervisor Platform (WHPX).
winget install WinFsp.WinFsp

# Instant VM-less read-only mount to a drive letter or directory
anymacfs-cli.exe mount --engine native --read-only .\mac-backup.dmg M:

# Full read/write mount via embedded WHPX macOS microVM
anymacfs-cli.exe mount --engine vm .\apfs-disk.img R:

# Build self-contained Windows release binaries (embedded QEMU + GUI + CLI)
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1
```

### Option 2: Docker Compose (Web UI at `http://127.0.0.1:8080`)

```bash
docker compose -f docker/docker-compose.yml up
```

### Option 3: CLI Usage (Scripts & AI Agents)

```bash
# Scan connected Apple disks and disk images (no VM boot, machine-readable JSON)
anymacfs list --json
anymacfs list --json ./backup.dmg ./disk.img

# Mount an APFS / HFS+ drive with full read/write via microVM
sudo anymacfs mount /dev/sdb /mnt/apfs

# Mount strictly read-only without booting a VM (pure-Rust native engine)
anymacfs mount --engine native --read-only ./mac-backup.dmg /mnt/apfs

# Unlock a FileVault encrypted volume using a passphrase file
sudo anymacfs mount /dev/sdb /mnt/apfs --key-file /path/to/passphrase.txt

# Mount a specific APFS local snapshot (read-only)
anymacfs mount /dev/sdb /mnt/apfs --snapshot com.apple.TimeMachine.2026-01-01-000000

# Check status (JSON) and cleanly unmount / eject
anymacfs status --json
anymacfs unmount /mnt/apfs

# Start headless Web UI and REST API server
anymacfs web --bind 127.0.0.1 --port 8080
```

### REST API Endpoints (for Automation & Agent Integration)

When running `anymacfs web` (or Docker), the local HTTP API exposes:

- `GET /api/v1/health` — liveness check
- `GET /api/v1/status` — engine, VM, and active mount status
- `GET /api/v1/disks` — discovered host block devices and Apple partitions
- `POST /api/v1/mount` — mount a block device or disk image
- `POST /api/v1/unlock` — unlock a FileVault encrypted volume
- `POST /api/v1/unmount` (alias `POST /api/v1/eject`) — flush and safely eject
- `GET /api/v1/snapshots`, `POST /api/v1/snapshots/create`, `POST /api/v1/snapshots/mount` — APFS snapshot management
- `GET /api/v1/usage`, `GET /api/v1/logs` — resource telemetry and runtime logs

## Supported Formats & Filesystems

### Filesystems

| Filesystem | VM Engine (`--engine vm`, Apple Drivers) | Native Engine (`--engine native`, Pure Rust, No VM) |
|---|---|---|
| **APFS** (plain & multi-volume) | Full R/W | Read-only |
| **APFS FileVault** (encrypted) | Full R/W (AES-NI accelerated) | Read-only (software decryption) |
| **APFS Local Snapshots** | Read-only mount + create/list | Read-only mount |
| **HFS+ / HFSX** (journaled) | Full R/W | Read-only (journal replay + `decmpfs`) |
| **CoreStorage** (single-PV / FV2) | Supported via macOS stack | Read-only |
| **exFAT / FAT32** | Full R/W | N/A (use Linux kernel mount) |
| **ISO9660 / UDF** | Read-only | N/A (use Linux kernel mount) |

### Disk Image Formats

- **VM Engine (verified on QEMU 10.2.4)**: `RAW` (`.img` / `.raw` / `.bin` / `.dd`), `QCOW2` (uncompressed / `zlib` / `zstd`), `DMG` (`zlib` / `bzip2` / uncompressed `UDRW`, read-only), `VMDK` (sparse / `monolithicFlat` R/W, `streamOptimized` RO), `VHDX`, `VHD` (`VPC` dynamic / fixed), `ISO` / `CDR` (read-only).
- **Native Rust RO Engine (`anymacfs-ro`)**: GPT (512B & 4Kn), MBR, Apple Partition Map (APM), bare volumes, and UDIF `.dmg` (`raw`, `zero`, `ADC`, `zlib`, `bzip2`, `LZFSE`, `LZMA`).
- **Current Limitations**: macOS Sequoia 15.6.1 Recovery does not ship `mount_ntfs` (use Linux's native `ntfs3` for NTFS); encrypted DMG, `QCOW2` (LUKS / AES), `VDI`, `Parallels`, `QED`, `Bochs`, and `sparsebundle` are not supported yet.

## Performance Benchmarks

Measured on the same external physical NVMe USB 3.2 SSD against native Linux: **large-file reads reach 91% of native speed on cold disk** (**4–6 GiB/s** warm), and **FileVault encryption adds virtually zero overhead** under AES-NI.

| Everyday Scenario | Native Linux | anymacfs Plain APFS | anymacfs FileVault Encrypted |
|---|---|---|---|
| 1 GiB Cold Read (freshly plugged in) | 322 MiB/s (3.75 s) | **294 MiB/s (3.85 s, 91%)** | **292 MiB/s (3.99 s, 91%)** |
| 1 GiB Warm Re-read (cached) | 8.0 GiB/s (0.13 s) | **5.8 GiB/s (0.18 s)** | **4.3 GiB/s (0.24 s)** |
| 1 GiB Copy (flushed, safe to eject) | 316 MiB/s (3.24 s) | **176 MiB/s (5.81 s, 56%)** | **166 MiB/s (6.19 s, 52%)** |
| Save 1,000 Small Files (16 KiB each) | 77 ms | **106 ms** | **92 ms** |
| Browse 1,000-File Folder (Cold / Warm) | 5.9 ms / 1.7 ms | **33 ms / 8.6 ms** | **26 ms / 5.1 ms** |
| Read 1,000 Small Files (Cold / Warm) | 0.28 s / 5.8 ms | **0.72 s / 91 ms** | **0.91 s / 67 ms** |
| Delete 1,000 Small Files | 3.1 ms | **85 ms** | **84 ms** |

> Test environment: Intel Core i5-14400 + external `NVMe USB 3.2` (5 Gbps) SSD with incompressible random payloads; cold-read rows were measured after full unmount and VM shutdown. Full benchmark logs and engineering notes are in [docs/engineering-history.md](docs/engineering-history.md).

## Building from Source

```bash
# Build for the current platform into dist/
make build

# Run the unified Rust workspace and UI test suites
make test
```

The Web console and Linux desktop app share one pure-Rust `NSH + nsh-wpui` Metro UI in `ui/`. `./scripts/build-ui.sh` outputs `ui/dist-web/` (embedded into `dist/anymacfs`) and `dist/anymacfs-desktop`.

## Frequently Asked Questions (FAQ)

### How do I mount an APFS drive read-write on Linux?
Run `sudo anymacfs mount /dev/sdX /mnt/apfs` (or launch `./dist/anymacfs` / `docker compose -f docker/docker-compose.yml up`). `anymacfs` attaches the drive to a lightweight headless macOS Recovery microVM and exposes the Apple-mounted volume on Linux via FUSE3, giving full read/write access without risky reverse-engineered APFS write drivers.

### Can I unlock and write to a FileVault encrypted Mac drive on Linux?
Yes. Pass `--key-file /path/to/passphrase.txt` (or set `KEY_FILE` / `PASSPHRASE` env vars, or unlock interactively in the Desktop/Web UI). Under `--engine vm`, FileVault volumes support full read/write with `AES-NI` acceleration; under `--engine native`, FileVault volumes can be decrypted read-only without booting a VM.

### Do I need KVM or a VM just to read an APFS drive or open a `.dmg` file?
No. Pass `--engine native --read-only` (or let `--engine auto` pick it for read-only targets) to use the pure-Rust `anymacfs-ro` engine. It reads APFS, FileVault, HFS+/HFSX, CoreStorage, and `.dmg` (including LZFSE, LZMA, and ADC compression) directly on Linux with zero VM overhead.

### Does anymacfs include any copyrighted Apple binaries or macOS images?
No. The repository and release binaries contain zero Apple copyrighted files. When using the VM engine for the first time, `anymacfs` downloads the official macOS Recovery `BaseSystem.dmg` directly from Apple's software update servers (`anymacfs-dmg`), verifies its ChunkList signature, and caches it locally in `CACHE_DIR`.

### Can AI agents or CI scripts automate disk mounting with anymacfs?
Yes. Both `anymacfs list --json` and `anymacfs status --json` provide deterministic machine-readable output, and `anymacfs web` exposes a structured REST API under `/api/v1/*`. See [llms.txt](llms.txt) for a concise machine-readable specification.

## License

Apache License 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
