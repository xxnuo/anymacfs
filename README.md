# anymacfs — Mount macOS APFS, HFS+, FileVault & DMG on Linux & Windows (Full Read/Write)

English | [简体中文](README.zh-CN.md) | [llms.txt](llms.txt)

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%2010%2F11%20x64-lightgrey.svg)](#quick-start)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](Cargo.toml)
[![Filesystems](https://img.shields.io/badge/filesystems-APFS%20%7C%20FileVault%20%7C%20HFS%2B%20%7C%20CoreStorage%20%7C%20DMG-informational.svg)](#supported-formats--filesystems)
[![Docker](https://img.shields.io/badge/docker-ready-2496ED.svg)](docker/docker-compose.yml)

> **Plug-and-play, full read/write mounting of Apple APFS, FileVault encrypted drives, HFS+/HFSX, CoreStorage, and DMG images on Linux & Windows — powered by Apple's genuine drivers (via a 1–2s microVM) or a VM-less pure-Rust read-only engine.**

![AnyMacFS Dashboard — Multi-disk APFS, FileVault & DMG Mounting](docs/screenshots/ui-dashboard-en.png)

**anymacfs** lets Linux and Windows users, sysadmins, and automation agents mount Mac external drives and disk images just like native USB storage — without reverse-engineered APFS write risks, out-of-tree Linux kernel modules, or paid proprietary drivers. Standalone distributions bundle a trimmed headless **QEMU 11.2.0** runtime with zero external emulator dependencies and ship **zero copyrighted Apple files** (official macOS Recovery images are downloaded directly from Apple on first VM boot, verified via ChunkList signatures, and cached locally).

## Screenshots

A single pure-Rust `NSH 0.12.0 + nsh-wpui` Metro interface powers the **Linux GTK4 desktop app**, **Windows Win32 desktop app**, and **browser WebAssembly console**, with live **Light / Dark / System** themes, **English / Chinese** switching, and system tray integration.

| APFS Volume & Local Snapshots (Dark) | Settings, Dual-Engine Policy & Idle RAM Release (Dark) |
|---|---|
| ![APFS Volume Detail and Snapshots](docs/screenshots/ui-volume-dark-en.png) | ![Settings, Engine Mode and Idle Memory Release](docs/screenshots/ui-settings-dark-en.png) |

## Key Features

- **Cross-Platform Native Linux & Windows 10/11 Support**:
  - **Linux (`x86_64`)**: Pure userspace **FUSE3** + **KVM** + `virtio-vsock` zero-TCP transport, GTK4 desktop app (`dist/anymacfs`), static `musl` headless server (`dist/anymacfs-server`), Docker Compose, and `.deb` / `.rpm` / Arch packages. Never breaks after Linux kernel upgrades.
  - **Windows 10/11 (`x64`)**: Pure-Rust **WinFsp** filesystem adapter (drive letter or empty directory mounts with lossless macOS filename escaping) + **WHPX** hardware acceleration + pure-Rust `UserNetBridge` (`smoltcp` over QEMU `-netdev stream`, **MTU 9000**) + WHPX paused-snapshot migration & IOThread + native Win32 GUI (`anymacfs.exe`) and CLI (`anymacfs-cli.exe`). The Inno Setup installer bundles a **silent WinFsp MSI** and optional one-click WHPX enablement.
- **Dual-Engine Architecture (`--engine auto | vm | native`)**:
  - **Full Read/Write Engine (`--engine vm`)**: Runs a stripped headless macOS Recovery microVM (trimmed **QEMU 11.2.0** + KVM/WHPX) using Apple's genuine built-in APFS and HFS+ drivers for safe full R/W access and FileVault encrypted writes.
  - **VM-less Pure-Rust Read-Only Engine (`--engine native`)**: Zero-VM, instant, low-memory read-only mounting (requires no KVM/WHPX) for APFS (plain, multi-volume, FileVault software decryption, local snapshots), HFS+/HFSX (journal replay + `decmpfs`), CoreStorage, and UDIF `.dmg` (`raw`/`zero`/`ADC`/`zlib`/`bzip2`/`LZFSE`/`LZMA`).
- **1–2s Snapshot Boot, Hardware Acceleration & Idle RAM Release**: `FAST_BOOT` shared-memory snapshots warm-mount in **~1.2–2.0 s** (**~1.9–2.5 s** for FileVault) with `AES-NI` passthrough and `O_DIRECT` I/O. Configurable idle timeout (default **5 min**) automatically stops the VM to free RAM and wakes on demand.
- **Unlimited Multi-Disk on One Shared VM**: 16 pre-allocated multi-queue `virtio-blk-pci` hot-swap slots (12×512B + 4×4Kn) with seamless overflow onto cascaded `XHCI / USB Hub` (`usb-storage`). Each drive has an isolated mount point, async FileVault unlock, busy-process guard, and safe eject.
- **Privileged Background Daemon + Unprivileged Desktop UI**: The desktop GUI (`anymacfs`) always runs as a normal unprivileged user and communicates over zero-TCP local IPC with the privileged background daemon (`anymacfs-cli daemon`):
  - **Linux**: Unix Domain Socket (`/run/anymacfs/daemon.sock`) authenticated via kernel `SO_PEERCRED` peer credentials.
  - **Windows**: Protected Named Pipe (`\\.\pipe\io.anymacfs.daemon`) + Windows SCM Service (`--windows-service`) with strict **Session 0 / Session 1 isolation** (desktop folder opening runs in the user's interactive session, and default `MacDrives` directories inherit the client user's SID).
- **Per-Partition / Per-Volume Independent RO/RW Controls**: Even when mounting a drive in full read-write mode, individual GPT partitions or APFS/HFS+ volumes can be protected read-only before mount (`--read-only-partition`, `--read-only-volume`, or UI checkboxes) and live-toggled between RO and RW at runtime (`POST /api/v1/volumes/access` / `anymacfs volume-access`) with multi-layer flush + write protection across FUSE3/WinFsp and `anymacfs-agent`.
- **Disk Health / SMART Monitoring, Time Machine Timeline & Online/Offline `fsck`**:
  - **Cross-Platform Disk Health / SMART**: Inspect drive temperature, wear percentage, spare capacity, power-on hours, and media errors via `anymacfs health <DEVICE>` or `GET /api/v1/disks/health` (NVMe/SATA/USB via `smartctl`, sysfs, and Windows NVMe/Storage IOCTLs, with graceful degradation for disk images).
  - **Time Machine Backup Timeline**: Automatically detects APFS Time Machine snapshots (`com.apple.TimeMachine.*`) and legacy HFS+ `Backups.backupdb` backups (`GET /api/v1/timemachine/timeline`), grouped by date and time for one-click read-only browsing.
  - **Online Verify & Safe Offline `fsck` Repair**: Run non-disruptive online `fsck_apfs` / `fsck_hfs` verification or guarded offline repair (`anymacfs fsck --repair --yes` / `POST /api/v1/fsck`) that checks busy handles, flushes buffers, unmounts, repairs, and automatically remounts the volume.
- **Desktop GUI, Fast Web UI, Atomic Config, CLI & REST API**: Unified `NSH 0.12.0 + nsh-wpui` desktop and WASM Web UI (`ui/`) served with `gzip` content negotiation, `ETag`/`304 Not Modified`, and immutable fingerprinted asset caching; atomic `config.json` persistence (`GET/POST /api/v1/settings/preferences`); Docker Compose deployment; scriptable CLI with `--json` output; and an authenticated local HTTP REST API (`/api/v1/*`).

## Comparison: anymacfs vs. Alternatives

| Solution | Platforms | Filesystems & Images | Read / Write | FileVault Encryption | Write Safety | License & Cost |
|---|---|---|---|---|---|---|
| **anymacfs (This Project)** | **Linux & Windows 10/11** | APFS, HFS+/HFSX, CoreStorage, DMG, exFAT, FAT32, ISO9660, UDF | **Full R/W** (VM engine) + **VM-less RO** (Rust engine) | **Native R/W** (VM) & **RO** (Native Rust) | Official Apple drivers, safe for data | Free & Open Source (Apache-2.0) |
| **apfs-fuse** | Linux / macOS | APFS only | Read-only (no write) | Read-only | Read-only, never modifies disk | Free & Open Source |
| **linux-apfs-rw** | Linux only | APFS only | Experimental write | No full encrypted write | Reverse-engineered; write corruption risk | Free & Open Source (out-of-tree kmod) |
| **Paragon APFS / HFS+** | Linux / Windows (sold separately) | APFS / HFS+ (sold separately) | Full R/W | Limited / partial | Closed-source third-party driver | Paid & Closed Source |
| **Linux built-in `hfsplus`** | Linux only | Legacy HFS+ only | Read-only when journaled | Unsupported | Legacy format only | Built into Linux (no APFS) |

> **Summary**: If you need a free, safe, open-source alternative to `apfs-fuse`, `linux-apfs-rw`, or Paragon APFS for full read/write access to APFS and FileVault drives on Linux or Windows — or instant VM-less `.dmg`/APFS reading — `anymacfs` combines Apple's genuine drivers with a pure-Rust native read-only engine.

## Architecture

```mermaid
flowchart LR
    A["Host Apps (Linux FUSE3 / Windows WinFsp)"] <--> B["anymacfs (Rust Host Engine): Writeback Cache, Prefetch & Dual-Engine Router"]
    B <--> C["Zero-Overhead Transport: Linux virtio-vsock / Windows UserNetBridge MTU 9000"]
    C <--> D["anymacfs-agent (Rust Guest Agent): Zero-GC Concurrent I/O + 1.9ms clonefile"]
    D <--> E[("Official Apple APFS / HFS+ Drivers: Trimmed QEMU 11.2.0 / KVM & WHPX / AES-NI")]
```

- **End-to-End Pure-Rust Zero-GC Data Plane**: Both the host filesystem engine (`FUSE3` on Linux, `WinFsp` on Windows) and the macOS guest proxy (`anymacfs-agent`) are written in Rust, with writeback caching, sharded file handle tables, adaptive prefetch, `clonefile` CoW cloning, and bulk directory reads.
- **High-Throughput Multiplexed RPC**: 24-byte framed binary RPC runs over `virtio-vsock` on Linux (bypassing TCP/IP in Docker, root, and rootless setups) and over a pure-Rust `smoltcp` `UserNetBridge` (`MTU 9000`) on Windows.
- **Shared VM Density (Linux Verified)**: 4 mixed disks at `1167.7 MiB` `RssAnon`, 17-disk overflow at `1309.7 MiB`, warm restart in `2.1 s`, and single-disk safe eject in `736 ms`.

## Quick Start

### Option 1: Windows 10/11 (Installer or Portable)

- **Recommended (One-Click Installer)**: Download and run `anymacfs-<version>-windows-x64-setup.exe`. It installs the native Win32 GUI (`anymacfs.exe`), console CLI (`anymacfs-cli.exe`), embedded trimmed QEMU 11.2.0 runtime, and **silently installs the official WinFsp driver** (plus an optional checkbox to enable WHPX for hardware-accelerated R/W VMs).
- **Portable ZIP / CLI**:

```powershell
# Only needed for portable builds if WinFsp is not already installed
winget install WinFsp.WinFsp

# Launch the native Win32 desktop console
.\anymacfs.exe

# Instant VM-less read-only mount to a drive letter or empty folder (no WHPX needed)
.\anymacfs-cli.exe mount --engine native --read-only .\mac-backup.dmg M:

# Full read/write mount via embedded trimmed QEMU 11.2.0 + WHPX
.\anymacfs-cli.exe mount --engine vm .\apfs-disk.img R:
```

### Option 2: Linux Desktop & Standalone Binaries (X11 / Wayland / Headless)

Install via `.deb` / `.rpm` / Arch `.pkg.tar.zst` / `.tar.gz`, or run the self-contained binaries from `dist/`:

```bash
# Zero-arg launch opens the native GTK4 desktop console (bundles trimmed QEMU 11.2.0 + Web UI)
./dist/anymacfs

# Headless static musl server (0 external shared-lib dependencies)
./dist/anymacfs-server web --bind 127.0.0.1 --port 8080
```

### Option 3: Docker Compose (Web UI at `http://127.0.0.1:8080`)

```bash
docker compose -f docker/docker-compose.yml up
```

### Option 4: CLI Usage (Scripts & AI Agents)

```bash
# Scan connected Apple disks and disk images (no VM boot, machine-readable JSON)
anymacfs list --json
anymacfs list --json ./backup.dmg ./disk.img

# Query physical drive SMART / health telemetry (JSON or human-readable)
anymacfs health /dev/nvme0n1 --json

# Mount an APFS / HFS+ drive with full read/write via microVM
sudo anymacfs mount /dev/sdb /mnt/apfs

# Mount read-write while keeping specific partitions or volumes read-only
sudo anymacfs mount /dev/sdb /mnt/apfs --read-only-partition 3 --read-only-volume SharedData

# Mount strictly read-only without booting a VM (pure-Rust native engine)
anymacfs mount --engine native --read-only ./mac-backup.dmg /mnt/apfs

# Unlock a FileVault encrypted volume using a passphrase file
sudo anymacfs mount /dev/sdb /mnt/apfs --key-file /path/to/passphrase.txt

# Mount a specific APFS local snapshot (read-only)
anymacfs mount /dev/sdb /mnt/apfs --snapshot com.apple.TimeMachine.2026-12-27-180000.local

# Live-toggle a mounted volume between read-only and read-write (via daemon IPC or --api-url)
anymacfs volume-access --volume MacData --read-only
anymacfs volume-access --volume MacData --read-write

# Online fsck verify or guarded offline repair (unmount -> repair -> auto-remount)
anymacfs fsck --device disk3s1
anymacfs fsck --device disk3s1 --repair --yes

# Run the privileged local IPC background daemon (systemd / Windows SCM Service)
sudo anymacfs daemon
# Windows Service mode: anymacfs-cli.exe daemon --windows-service

# Check status (JSON), inspect/clear cached Recovery & snapshots, and safely eject
anymacfs status --json
anymacfs cache status
anymacfs unmount /mnt/apfs

# Start headless Web UI and REST API server (set WEB_TOKEN env var to require auth on loopback)
anymacfs web --bind 127.0.0.1 --port 8080
```

### REST API Endpoints (for Automation & Agent Integration)

When running `anymacfs web` (or Docker), the local HTTP API exposes (`/api/v1/health` is public; all other endpoints enforce Bearer/query token auth unless `--no-auth` / `WEB_NO_AUTH=true`):

- **Health, Discovery & Disk SMART**: `GET /api/v1/health`, `GET /api/v1/status`, `GET /api/v1/disks`, `GET /api/v1/disks/health`
- **Mount, Unlock, Access Control & Eject**: `POST /api/v1/mount`, `POST /api/v1/unlock`, `POST /api/v1/volumes/access`, `POST /api/v1/unmount` (alias `POST /api/v1/eject`), `GET /api/v1/mount/busy`
- **APFS Snapshots, Time Machine & `fsck`**: `GET /api/v1/snapshots`, `POST /api/v1/snapshots/create`, `POST /api/v1/snapshots/mount`, `GET /api/v1/timemachine/timeline`, `POST /api/v1/fsck`
- **Preferences, Idle Memory & Power**: `GET /api/v1/settings/preferences`, `POST /api/v1/settings/preferences`, `GET /api/v1/settings/idle`, `POST /api/v1/settings/idle`, `POST /api/v1/idle/sleep`, `POST /api/v1/wake`
- **Telemetry, Logs & Desktop Helpers**: `GET /api/v1/usage`, `GET /api/v1/logs`, `POST /api/v1/system/open-folder`

## Supported Formats & Filesystems

### Filesystems

| Filesystem | VM Engine (`--engine vm`, Apple Drivers) | Native Engine (`--engine native`, Pure Rust, No VM) |
|---|---|---|
| **APFS** (plain & multi-volume) | Full R/W | Read-only |
| **APFS FileVault** (encrypted) | Full R/W (AES-NI accelerated) | Read-only (software decryption) |
| **APFS Local Snapshots** | Read-only mount + create/list | Read-only mount |
| **HFS+ / HFSX** (journaled) | Full R/W | Read-only (journal replay + `decmpfs`) |
| **CoreStorage** (single-PV / FV2) | Supported via macOS stack | Read-only |
| **exFAT / FAT32** | Full R/W | N/A (use OS native mount) |
| **ISO9660 / UDF** | Read-only | N/A (use OS native mount) |

### Disk Image Formats

- **VM Engine (Trimmed QEMU 11.2.0 standalone/Windows; QEMU 10.2.4 in Alpine Docker)**: `RAW` (`.img` / `.raw` / `.bin` / `.dd`), `QCOW2` (uncompressed / `zlib` / `zstd`), `DMG` (`zlib` / `bzip2` / uncompressed `UDRW`, read-only), `VMDK` (sparse / `monolithicFlat` R/W, `streamOptimized` RO), `VHDX`, `VHD` (`VPC` dynamic / fixed), `ISO` / `CDR` (read-only).
- **Native Rust RO Engine (`anymacfs-ro`)**: GPT (512B & 4Kn), MBR, Apple Partition Map (APM), bare volumes, and UDIF `.dmg` (`raw`, `zero`, `ADC`, `zlib`, `bzip2`, `LZFSE`, `LZMA`).
- **Current Limitations**: macOS Sequoia 15.6.1 Recovery does not ship `mount_ntfs` (use your OS native NTFS driver); encrypted DMG, `QCOW2` (LUKS / AES), `VDI`, `Parallels`, `QED`, `Bochs`, and `sparsebundle` are not supported yet.

## Performance Benchmarks

Measured on Linux with the same external physical NVMe USB 3.2 SSD against native Linux: **large-file reads reach 91% of native speed on cold disk** (**4–6 GiB/s** warm), and **FileVault encryption adds virtually zero overhead** under AES-NI.

| Everyday Scenario | Native Linux | anymacfs Plain APFS | anymacfs FileVault Encrypted |
|---|---|---|---|
| 1 GiB Cold Read (freshly plugged in) | 322 MiB/s (3.75 s) | **294 MiB/s (3.85 s, 91%)** | **292 MiB/s (3.99 s, 91%)** |
| 1 GiB Warm Re-read (cached) | 8.0 GiB/s (0.13 s) | **5.8 GiB/s (0.18 s)** | **4.3 GiB/s (0.24 s)** |
| 1 GiB Copy (flushed, safe to eject) | 316 MiB/s (3.24 s) | **176 MiB/s (5.81 s, 56%)** | **166 MiB/s (6.19 s, 52%)** |
| Save 1,000 Small Files (16 KiB each) | 77 ms | **106 ms** | **92 ms** |
| Browse 1,000-File Folder (Cold / Warm) | 5.9 ms / 1.7 ms | **33 ms / 8.6 ms** | **26 ms / 5.1 ms** |
| Read 1,000 Small Files (Cold / Warm) | 0.28 s / 5.8 ms | **0.72 s / 91 ms** | **0.91 s / 67 ms** |
| Delete 1,000 Small Files | 3.1 ms | **85 ms** | **84 ms** |

> Test environment: Intel Core i5-14400 + external `NVMe USB 3.2` (5 Gbps) SSD with incompressible random payloads; cold-read rows were measured after full unmount and VM shutdown. Full benchmark logs (including PCIe NVMe and USB4 4K random I/O) and engineering notes are in [docs/engineering-history.md](docs/engineering-history.md).

## Building & Testing from Source

```bash
# Build current platform artifacts into dist/ (Linux: dist/anymacfs + embedded runtime)
make build

# Build static musl headless server (dist/anymacfs-server) & Docker image
make build-server
make build-docker

# Build multi-format release packages (.tar.gz, .deb, .rpm, .pkg.tar.zst, Docker archive)
make release

# Run the unified multi-tier test suite (unit, integration, Headless UI E2E,
# real-browser Chrome WASM WebUI E2E, and musl/Windows/WASM cross-checks)
make test
make test-ui      # Headless UI functional E2E + Chrome CDP WASM WebUI E2E
make test-e2e     # Real-machine KVM + QEMU + FUSE full end-to-end tests
```

```powershell
# Windows: build self-contained GUI + CLI with embedded trimmed QEMU 11.2.0
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1

# Windows: package portable ZIP + Inno Setup installer (with bundled WinFsp MSI)
powershell -ExecutionPolicy Bypass -File scripts\release-windows.ps1
```

The Web console, Linux GTK4 app, and Windows Win32 app share one pure-Rust `NSH 0.12.0 + nsh-wpui` codebase in `ui/`. `./scripts/build-ui.sh` outputs `ui/dist-web/` (embedded into both desktop and server binaries) and `dist/anymacfs`. Patch-based custom QEMU 11.2.0 build scripts live in [qemu/README.md](qemu/README.md).

## Frequently Asked Questions (FAQ)

### How do I mount an APFS drive read-write on Linux or Windows?
On Linux, run `sudo anymacfs mount /dev/sdX /mnt/apfs` (or launch `./dist/anymacfs` / `docker compose -f docker/docker-compose.yml up`). On Windows, run the Inno Setup installer (which installs WinFsp silently) and open `anymacfs.exe` or run `anymacfs-cli.exe mount --engine vm <target> R:`. `anymacfs` attaches the drive to a lightweight headless macOS Recovery microVM and exposes Apple's genuine drivers directly to your host OS.

### Can I unlock and write to a FileVault encrypted Mac drive?
Yes. Pass `--key-file /path/to/passphrase.txt` (or set `KEY_FILE` / `PASSPHRASE` env vars, or unlock interactively in the Desktop/Web UI). Under `--engine vm`, FileVault volumes support full read/write with `AES-NI` acceleration; under `--engine native`, FileVault volumes can be decrypted read-only without booting a VM.

### Do I need KVM / WHPX or a VM just to read an APFS drive or open a `.dmg` file?
No. Pass `--engine native --read-only` (or let `--engine auto` pick it for read-only targets) to use the pure-Rust `anymacfs-ro` engine. It reads APFS, FileVault, HFS+/HFSX, CoreStorage, and `.dmg` (including LZFSE, LZMA, and ADC compression) directly on Linux and Windows with zero VM overhead.

### Does anymacfs include any copyrighted Apple binaries or macOS images?
No. The repository and release binaries contain zero Apple copyrighted files. When using the VM engine for the first time, `anymacfs` downloads the official macOS Recovery `BaseSystem.dmg` directly from Apple's software update servers (`anymacfs-dmg`), verifies its ChunkList signature, and caches it locally in `CACHE_DIR`.

### Can AI agents or CI scripts automate disk mounting with anymacfs?
Yes. Both `anymacfs list --json` and `anymacfs status --json` provide deterministic machine-readable output, and `anymacfs web` exposes a structured REST API under `/api/v1/*`. See [llms.txt](llms.txt) for a concise machine-readable specification.

## License

Apache License 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
