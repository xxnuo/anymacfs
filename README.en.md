# anymacfs

[简体中文](README.md) | English

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

Plug and play Mac drives (both standard and encrypted) on Linux with full read/write support, just like an ordinary USB drive. It silently uses Apple's genuine built-in drivers in the background so your data stays safe. The standalone app is only ~16 MB and ships no copyrighted Apple files (the official recovery image is fetched from Apple on first run and cached locally).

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
flowchart TB
    subgraph Host["Linux Host (anymacfs, Rust)"]
        App["Apps / File Manager (/mnt/apfs)"]
        Fuse["FUSE3 Client (Writeback Cache / Prefetch Pool / CoW Clone)"]
        App <--> Fuse
    end

    Link["High-Speed Cross-VM Channel (Default virtio-vsock + Multiplexed Binary RPC)"]

    subgraph Guest["Headless macOS Recovery (QEMU/KVM + Shared-Memory 1-2s Snapshot + AES-NI)"]
        Agent["anymacfs-agent (Concurrent Proxy / Unlock / APFS Snapshots & Clone)"]
        Apfs["Apple Official APFS / HFS+ Drivers (No Desktop Overhead)"]
        Agent <--> Apfs
    end

    Disk[("Mac External Drive or Disk Image (O_DIRECT Passthrough)")]

    Fuse <--> Link
    Link <--> Agent
    Apfs <--> Disk
```

- **Fast Transport & Caching**: Docker, root, and rootless modes all default to `virtio-vsock`, paired with multiplexed binary RPC and FUSE3 local caching to cut cross-VM round-trips, plus APFS copy-on-write cloning (`cp --reflink`).
- **Native Drivers + Hardware Acceleration**: Runs stripped headless Recovery with genuine Apple drivers and `AES-NI` encryption passthrough, warm-mounting `FAST_BOOT` snapshots in **~1.2 - 2 s** (**~1.9 - 2.5 s** for FileVault).
- **Zero Double-Caching**: Accesses the target drive directly via `O_DIRECT` with no double disk usage, and safely flushes and ejects on exit.

## Quick Start

```bash
# Option 1: Start the Web Console with the single binary and open http://127.0.0.1:8080
sudo FAST_BOOT=true ./dist/anymacfs web --port 8080

# Option 2: One-command Docker mount
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

## Performance Benchmarks

Measured with identical parameters (`256 MiB` sequential, `64 MiB / 8s` 4K random, `5,000` small files, full unmount & cache drop between phases) against native Linux filesystems (`100%` baseline) on the exact same drives:

### 1. External USB4 NVMe Drive (Everyday Plug-and-Play)

| Benchmark | Native Linux ext4 / exFAT | anymacfs Plain APFS (Native / Docker) | anymacfs FileVault Encrypted | vs. Native |
|---|---|---|---|---|
| Warm Mount Time | 0.13 s (LUKS2 0.56 s) | **1.16 - 1.82 s** | **1.87 - 2.50 s** | 1-2s plug-and-play |
| Large File Read (Seq) | 442 / 435 MB/s | **404 - 427 MB/s** | **399 - 402 MB/s** | **91% - 98%** (near drive limit) |
| Large File Write (Seq) | 391 / 371 MB/s | **243 MB/s** | **239 - 242 MB/s** | **59% - 66%** (no encryption drop) |
| 4K Random Write | 109.5k / 97.7k IOPS | **81.6k - 84.4k IOPS** | **81.3k - 85.0k IOPS** | **75% - 86%** (no encryption drop) |
| 4K Random Read | 7.5k / 6.4k IOPS | **12.0k - 13.0k IOPS** | **12.4k - 12.9k IOPS** | **160% - 202%** *(avoids read-ahead bloat)* |
| 5k Small Files (Create / Cold / Hot) | exFAT: 22.5k / 79.0k / 290.5k /s | 3.9k-4.3k / 38.2k-39.5k / 183k-201k /s | 4.1k-4.2k / 36.1k-39.4k / 171k-205k /s | **~18% / 49% / 66%** of exFAT |

### 2. Internal PCIe NVMe Image (Peak Bandwidth & APFS Cloning)

| Benchmark | Native Linux btrfs (100%) | anymacfs (Native / Docker) | vs. Native |
|---|---|---|---|
| Large File Write (Seq) | 397 MB/s | 237 - 383 MB/s | **60% - 97%** (Docker near native) |
| Large File Read (Seq) | 1,610 MB/s | 629 - 662 MB/s | **39% - 41%** |
| 4K Random Write | 73.5k IOPS | 73.7k - 78.7k IOPS | **100% - 107%** |
| 256 MB In-Volume Clone (`cp --reflink`) | 2.01 ms | **1.93 ms** | **104%** (native APFS CoW) |

- **Near-Native External Drive Reads**: Reaches **91% - 98%** (`400-427 MB/s`) on USB4 external NVMe for both plain and FileVault volumes, with **1.93 ms** 256 MB copy-on-write clones.
- **Rootless Matches Root & Docker**: All three modes run over `virtio-vsock`, delivering essentially identical throughput (rootless warm mount takes only **1.16 s**).
- **Remaining Cross-VM Gaps**: High-frequency synchronous small-file creation (~18% of exFAT / ~4% of ext4) and single-stream sequential reads on 1.6 GB/s internal NVMe (~650 MB/s ceiling).

## License

Apache License 2.0. See [LICENSE](LICENSE).
