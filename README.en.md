# anymacfs

[简体中文](README.md) | English

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

Plug and play Mac drives (both standard and encrypted) on Linux with full read/write support, just like an ordinary USB drive. It silently uses Apple's genuine built-in drivers in the background so your data stays safe. The standalone app is only ~18 MB and ships no copyrighted Apple files (the official recovery image is fetched from Apple on first run and cached locally).

## Why anymacfs vs. Alternatives

| Solution | Formats | Read / Write | FileVault Encryption | Write Safety | License & Cost | Setup & Maintenance |
|---|---|---|---|---|---|---|
| **anymacfs (This Project)** | APFS / HFS+ and all macOS formats | Full R/W | Native support | Official Apple drivers, safe for data | Free & Open Source | Single binary / Docker, built-in Web UI, kernel-independent |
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
- **Unlimited Multi-Disk on One Shared VM & Cross-Disk Finder**: A single shared VM pre-allocates 16 multi-queue `virtio-blk-pci` fast-swap slots (12x512B + 4x4Kn sharing one unified snapshot) and overflows seamlessly onto cascaded `XHCI / USB Hub` (`usb-storage`) ports. Every disk gets its own isolated host FUSE3 mount point, async FileVault unlock, busy guard, safe eject, and multi-root Finder with cross-disk RO-to-RW copy (verified: 4 disks `1167.7 MiB` `RssAnon`, 17-disk overflow `1309.7 MiB`, warm restart `2.1 s`, 2 MiB cross-disk copy `4 ms`, single-disk eject `736 ms`).

## Quick Start

```bash
# Option 1: Zero-arg Linux Desktop (X11 / Wayland) launch — auto-opens the Web Console & built-in Finder
# (FAST_BOOT 1-2s restore & ~/MacDrives enabled by default; prepend sudo for raw /dev/sdX access if needed)
./dist/anymacfs          # launches native dist/anymacfs-desktop on a desktop session; add --browser to force the browser Web Console

# Option 2: Zero-config Docker launch — open http://127.0.0.1:8080 to mount and manage files in Finder
docker compose -f docker/docker-compose.yml up
```

**Unified Rust frontend**: the Web console and the Linux desktop app share one pure-Rust `NSH + nsh-wpui` Metro UI in `ui/` (replacing the old React/pnpm `webui/`). `./scripts/build-ui.sh` produces `ui/dist-web/` (`nsh package --target web`, embedded into `dist/anymacfs`) and `dist/anymacfs-desktop`. The recovery terminal uses the REST PTY API: `/api/v1/terminal/{open,input,poll,resize,close}`.

## Performance Benchmarks

Measured with identical parameters (`256 MiB` sequential, `64 MiB / 8s` 4K random, `5,000` small files, full unmount plus `POSIX_FADV_DONTNEED` page-cache eviction between phases for 100% physical cold reads) against native Linux filesystems (`100%` baseline) on the exact same drives:

### 1. External USB4 NVMe Drive (Everyday Plug-and-Play)

| Benchmark | Native Linux ext4 / LUKS2 | anymacfs Plain APFS (Native / Docker) | anymacfs FileVault Encrypted | vs. Native |
|---|---|---|---|---|
| Warm Mount Time | 0.13 s / 0.56 s | **1.26 - 2.04 s** *(native 4Kn: 1.26 s)* | **1.97 - 2.30 s** | 1-2s plug-and-play |
| Large File Read (Seq, cold) | 442 / 441 MiB/s | **430 - 435 MiB/s** | **427 - 432 MiB/s** | **97% - 98.5%** (near drive limit) |
| Large File Write (Seq) | 391 / 406 MiB/s | **224 - 262 MiB/s** | **248 - 265 MiB/s** | **57% - 67%** (zero encryption penalty) |
| 4K Random Write | 109.5k IOPS (ext4) | **74.6k - 80.9k IOPS** | **78.1k - 80.8k IOPS** | **68% - 74%** (zero encryption drop) |
| 4K Random Read (cold) | 7.5k / 6.9k IOPS | **20.9k - 21.5k IOPS** | **20.7k - 21.7k IOPS** | **278% - 317%** *(adaptive BDI avoids read-ahead bloat)* |
| 5k Small Files (Create / Cold / Hot / Unlink) | ext4: 113k / 187k / 694k / - /s | **13.6k-14.2k / 77.3k-85.2k / 520k-601k / 7.9k-8.8k /s** | **13.6k-14.5k / 73.8k-84.8k / 533k-641k / 8.3k-9.0k /s** | Hot walk **75% - 92%** of ext4; `stat` **850k-886k /s** |

### 2. Internal PCIe NVMe Image (Dynamic BDI Ceiling & APFS Cloning)

| Benchmark | Native Linux btrfs (100%) | anymacfs (Native / Docker) | vs. Native |
|---|---|---|---|
| Large File Read (Seq) | 1,610 MiB/s | **853 - 931 MiB/s** *(cold)* / **1,662 MiB/s** *(warm BDI)* | **53% - 58%** *(cold)* / **103%** *(warm)* |
| 4K Random Read (cold) | 3.3k IOPS | **13.9k - 20.3k IOPS** *(auto-demotes after Seq Read)* | **428% - 625%** |
| 4K Random Write | 73.5k IOPS | **73.0k - 78.8k IOPS** | **99% - 107%** |
| 256 MiB In-Volume Clone (`cp --reflink`) | 2.01 ms | **1.93 ms** | **104%** (native APFS CoW) |

### 3. Multi-Partition Physical SSD Everyday UX (Warm Cached vs. Full Cold Disk)

Test setup: Intel Core i5-14400 + external `NVME USB 3.2` SSD (`uas 5000M`, single drive partitioned with `exFAT`, plain `APFS`, and `FileVault`-encrypted `APFS`), incompressible random payloads. Between write and cold-read phases, the drive was unmounted and QEMU was shut down to completely wipe the 4 GiB macOS guest UBC along with host `drop_caches=3`; `/sys/block/sdb/stat` verified `1024-1049 MiB` of physical reads during `1 GiB` cold sequential reads.

**Everyday Warm / Accelerated Experience:**

| Scenario | Native Linux exFAT | anymacfs Plain APFS | anymacfs FileVault Encrypted | anymacfs exFAT |
|---|---|---|---|---|
| Copy 1 GiB File (`fsync+sync`, safe to eject) | 3.24 s (316.4 MiB/s) | **5.81 s (176.3 MiB/s, 56%)** | **6.19 s (165.5 MiB/s, 52%)** | 9.72 s (105.3 MiB/s, 33%) |
| Warm Re-read 1 GiB (L1 Host Page Cache) | 8,028 MiB/s (0.13 s) | **5,831 MiB/s (0.18 s, 73%)** | **4,259 MiB/s (0.24 s, 53%)** | **7,143 MiB/s (0.14 s, 89%)** |
| L2 Re-read 1 GiB (Host Cache Dropped, macOS UBC) | — | **372.2 MiB/s (2.75 s)** | **419.1 MiB/s (2.44 s)** | **342.3 MiB/s (2.99 s)** |
| Save 1000×16KiB Small Files (no global `sync`) | 77.2 ms (12.9k/s) | **105.6 ms (9.5k/s, 73%)** | **91.5 ms (10.9k/s, 84%)** | 110.5 ms (9.1k/s, 70%) |
| Warm `stat` 1000 Files (L1 / L2, 0 disk reads) | 1.73 ms | **8.64 ms (L2, 116k/s)** | **8.15 ms (L1) / 5.12 ms (L2, 195k/s)** | 9.10 ms (L2, 110k/s) |
| Warm Read 1000×16KiB (L1 / L2, 0 disk reads) | 5.76 ms | **91.3 ms (L1) / 191.2 ms (L2)** | **67.3 ms (L1) / 169.9 ms (L2)** | 90.9 ms (L1) / 206.9 ms (L2) |
| Delete 1000 Small Files (no global `sync`) | 3.10 ms | **85.4 ms** | **84.3 ms** | 92.3 ms |

**Full Cold Disk / Committed Flush Experience:**

| Scenario | Native Linux exFAT | anymacfs Plain APFS | anymacfs FileVault Encrypted | anymacfs exFAT |
|---|---|---|---|---|
| 1 GiB Cold Seq Read (`1024-1049 MiB` physical) | 321.8 MiB/s (3.75 s) | **294.3 MiB/s (3.85 s, 91%)** | **292.2 MiB/s (3.99 s, 91%)** | 276.1 MiB/s (4.23 s, 86%) |
| 1 GiB Committed Seq Write (`end_fsync=1`) | 322.7 MiB/s (3.75 s) | **113.9 MiB/s (9.49 s, 35%)** | **116.5 MiB/s (9.24 s, 36%)** | 89.2 MiB/s (11.99 s, 28%) |
| Create 1000×16KiB Small Files (`+fsync+sync`) | 0.291 s (3.4k/s) | **0.435 s (2.3k/s, 67%)** | **0.467 s (2.1k/s, 62%)** | 1.370 s (0.7k/s, 21%) |
| Cold 1000 Files `stat` / Read / Flushed Delete | 5.9 ms / 0.282 s / 123 ms | **33.0 ms / 0.719 s / 355 ms** | **25.8 ms / 0.910 s / 282 ms** | 50.0 ms / 0.555 s / 235 ms |
| Cold Random 4K Read (QD1 / QD32, disjoint) | 5.3k / 33.1k IOPS | **2.5k / 14.5k IOPS** | **2.9k / 22.4k IOPS** | 2.4k / 3.6k IOPS |

> Note: With AES-NI hardware acceleration, FileVault volumes show virtually no penalty vs. plain APFS in cold reads or everyday use; committed APFS large-file writes exhibit 2× write amplification (`2048 MiB` physical writes); for non-Apple `exFAT` partitions on the same disk, mount directly via the native Linux kernel driver when maximum concurrency is needed.

- **Near-Native External Drive Reads**: Physical cold sequential reads reach **97% - 98.5%** (`427-435 MiB/s`) on USB4 external NVMe for both plain and FileVault volumes, with **20.7k - 21.7k IOPS** 4K random reads and **1.93 ms** 256 MiB copy-on-write clones.
- **Rootless Matches Root & Docker**: All three modes share an 8-lane `virtio-vsock` data plane, native `4Kn` drives warm-mount in **1.26 s**, and QEMU private anonymous RAM stays around **~0.9 - 1.1 GiB** under streaming I/O.
- **Full Engineering History**: See [docs/engineering-history.md](docs/engineering-history.md) for the complete Rounds 1-6 optimization log, empirically rejected dead-ends, and 5-run **2.56M-op** 16-thread chaos stress verification.

## License

Apache License 2.0. See [LICENSE](LICENSE).
