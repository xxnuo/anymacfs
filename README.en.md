# anymacfs

[简体中文](README.md) | English

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

Plug and play Mac drives (both standard and encrypted) on Linux with full read/write support, just like an ordinary USB drive. It silently uses Apple's genuine built-in drivers in the background so your data stays safe. The standalone app is only ~16 MB and ships no copyrighted Apple files (the official recovery image is fetched from Apple on first run and cached locally).

## Why anymacfs vs. Alternatives

| Approach | Full R/W & Encryption | Data Safety | Footprint & Setup | Ease of Use |
|---|---|---|---|---|
| **anymacfs (This Project)** | Full R/W + native FileVault support | Official Apple drivers, safe and reliable | ~16 MB single binary (caches official recovery) | Plug-and-play, built-in Web UI, normal local folder |
| Open-source reverse-engineered (`apfs-fuse` / `linux-apfs-rw`) | Read-only or limited write / encryption | Reverse-engineered, risky for writing | Lightweight, needs kernel build | Breaks easily on new kernels |
| Commercial closed-source (e.g. Paragon) | Good support, paid & closed-source | Closed-source third-party driver | Depends on kernel modules | Paid license, slow kernel updates |
| Full macOS VM (e.g. Docker-OSX) | Full support | Official Apple drivers | Needs 30-60 GB full desktop OS | Heavy setup, not a native local folder |

## How It Works

```mermaid
flowchart TB
    User["Your Linux Computer (File Manager / Web Console)"]
    Folder["Normal Local Folder (/mnt/apfs)"]
    App["anymacfs (Scan / Web UI / Forward R/W)"]
    VM["Headless Apple Official System (Official Disk Drivers)"]
    Disk[("Mac External Drive or Disk Image")]

    User <--> Folder
    User -.-> App
    Folder <--> App
    App <--> VM
    VM <--> Disk
```

All reads and writes go straight through Apple's official driver to your target drive—no double storage usage, and safe sync before eject on exit.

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
