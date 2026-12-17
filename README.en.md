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
        Fuse["FUSE3 Client (Writeback Cache / Direct dcache Hit)"]
        App <--> Fuse
    end

    Link["High-Speed Cross-VM Channel (virtio-vsock / vhost-net + Multiplexed Binary RPC)"]

    subgraph Guest["Headless macOS Recovery (QEMU/KVM + AES-NI Acceleration)"]
        Agent["anymacfs-agent (Concurrent File Proxy / Volume Unlock)"]
        Apfs["Apple Official APFS / HFS+ Drivers (No Desktop Overhead)"]
        Agent <--> Apfs
    end

    Disk[("Mac External Drive or Disk Image (O_DIRECT Passthrough)")]

    Fuse <--> Link
    Link <--> Agent
    Apfs <--> Disk
```

- **Fast Transport & Caching**: Auto-selects `virtio-vsock`, `vhost-net`, or a rootless fallback, paired with multiplexed binary RPC and FUSE3 local caching to cut cross-VM round-trips.
- **Native Drivers + Hardware Acceleration**: Runs stripped headless Recovery with genuine Apple drivers and `AES-NI` encryption passthrough, resuming `FAST_BOOT` snapshots in ~15 seconds.
- **Zero Double-Caching**: Accesses the target drive directly via `O_DIRECT` with no double disk usage, and safely flushes and ejects on exit.

## Quick Start

```bash
# Option 1: Start the Web Console with the single binary and open http://127.0.0.1:8080
sudo FAST_BOOT=true ./dist/anymacfs web --port 8080

# Option 2: One-command Docker mount
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

## Early Release (v0.1) Speed Snapshot

Tested on the same NVMe SSD, comparing direct Linux host disk access against `anymacfs` v0.1:

| Everyday Task | Native Linux Disk | Full-Speed (Root / Docker) | Passwordless (Non-Root) |
|---|---|---|---|
| Large File Write | 236 MB/s * | ~223-226 MB/s | 129 MB/s |
| Large File Read | 1267 MB/s | ~298-485 MB/s | 98 MB/s |
| Create Small Files | 3,444 files/s | ~1,100 files/s | 353 files/s |
| Mount / Safe Eject | - | ~16-19 s / 2-6 s | ~15 s / 2 s |

> \* The native write baseline was measured under concurrent load and is higher when idle. Overall, v0.1 full-speed mode retains roughly ~30% of bare-metal NVMe speed (with virtually no extra random I/O penalty for encryption), and newer releases are actively improving throughput.

## License

Apache License 2.0. See [LICENSE](LICENSE).
