# anymacfs

[简体中文](README.md) | English

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

Linux cannot natively write to external Mac drives (APFS / HFS+, including FileVault-encrypted disks). `anymacfs` silently runs a minimal Apple macOS Recovery environment in the background, uses **Apple's own official filesystem drivers** to read and write your drive safely, and exposes it as an ordinary local folder on Linux—just plug and play.

---

## Why anymacfs

- **Official Apple Drivers, Safe for Your Data**: Uses Apple's real macOS drivers instead of reverse-engineered guesses, with full support for APFS / HFS+, FileVault password or keyfile unlocking, multi-volume containers, permissions, and file attributes.
- **Two Ready-to-Use Editions**: Available as a **~16 MB single-file native app** (great for desktops, with a built-in web console) and a **~90 MB Docker image** (great for servers and NAS).
- **Instant Disk Detection, Fast Resume, Safe Eject**: Finds Mac partitions in milliseconds without booting a VM, mounts in ~15 seconds with snapshot resume, and flushes/ejects cleanly on exit so unplugging never corrupts data.
- **Clean & EULA-Friendly**: Neither the repository nor the Docker image ships any proprietary Apple files. On first run, `anymacfs` downloads the official Recovery image directly from Apple servers into your local cache and reuses it from then on.

---

## How It Works

```mermaid
flowchart TB
    subgraph Host["Your Linux Computer"]
        User["File Manager / Terminal / Web Console"]
        Folder["Normal Local Folder (/mnt/apfs)"]
        App["anymacfs Manager (Scan / Web UI / Forward R/W / Fast Resume)"]
        User <--> Folder
        User -.-> App
        Folder <--> App
    end

    Channel["High-Speed Local Channel (Zero Manual Setup)"]

    subgraph VM["Background Mini macOS Recovery (Headless / Auto Start-Stop)"]
        Helper["Built-in Helper (Unlock Volume / Run File Ops)"]
        AppleFS["Apple XNU & Official APFS / HFS+ Drivers"]
        Helper <--> AppleFS
    end

    Disk[("Mac External Drive (/dev/sdX) or Disk Image")]

    App <--> Channel
    Channel <--> Helper
    AppleFS <--> Disk
```

Every copy, edit, or save you make in the Linux folder is forwarded by `anymacfs` through the fast local channel to Apple's official driver inside the background microVM and written directly to the drive—no double storage usage, and safe sync before eject.

---

## Quick Start in 3 Steps

### Requirements

- A Linux (`x86_64`) machine with hardware virtualization enabled (`/dev/kvm`).
- `sudo` (or basic container capabilities in Docker) is needed to access raw physical drives or enable full-speed networking.

### Option 1: Single-File Native App (Recommended for Personal Use)

> Tip: Options such as `--cache-dir` must be placed after the subcommand (`list`, `mount`, `web`).

```bash
# Step 1: Scan connected Mac drives and disk images
./dist/anymacfs list

# Step 2: Start the Web Console (open http://127.0.0.1:8080 to mount, unlock, and eject via browser)
sudo FAST_BOOT=true ./dist/anymacfs web --bind 127.0.0.1 --port 8080
```

Or mount and eject directly from the terminal:

```bash
# Mount an unencrypted Mac drive (with fast snapshot resume)
sudo ./dist/anymacfs mount --fast-boot /dev/sdX /mnt/apfs

# Mount a FileVault-encrypted drive using a keyfile
sudo ./dist/anymacfs mount --fast-boot --key-file ./fv.keyfile /dev/sdX /mnt/apfs

# Safely flush and eject when done
sudo ./dist/anymacfs unmount /mnt/apfs
```

### Option 2: Docker Compose (Recommended for Servers / NAS)

Launch using the included [docker/docker-compose.yml](docker/docker-compose.yml):

```bash
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

---

## Early Release (v0.1) Performance Reference

To show realistic speed and overhead, we compared **using the Linux host NVMe SSD directly (100% baseline)** against `anymacfs` mounting 4 GB unencrypted and FileVault-encrypted APFS images on the exact same drive (`Lexar SSD THOR PRO 2TB`).

> Note: These numbers are the **v0.1 initial release baseline** (newer versions are actively improving throughput with direct VM channels and pipelined transfers).

### Table 1: Size & Wait Times

| Metric | Docker (Full-Speed Channel) | Native Non-Root (Passwordless) | Native Root (Full-Speed Channel) |
|---|---|---|---|
| Package Size | 89.6 MB image | 16.1 MB single binary | 16.1 MB single binary |
| Disk Scan (`list`, cold / warm) | 2772 / 565 ms | 37 / 2.3 ms | 5.2 / 3.0 ms |
| First Cold Mount | 85.0 s | 234.4 s | 82.8 s |
| Snapshot Warm Mount | 18.8 s | 15.4 s | 15.8 s |
| Safe Eject | 6.1 s | 1.9 s | 2.0 s |

### Table 2: Speed & Retention vs. Native Linux Disk (100%)

| Everyday Scenario | Native Linux Disk (100%) | Native Root | Docker | Native Non-Root |
|---|---|---|---|---|
| Large File Write (1M Seq) | 236 MB/s * | 223 MB/s (95%) / FV 155 (66%) | 226 MB/s (96%) / FV 235 (100%) | 129 MB/s (55%) / FV 73 (31%) |
| Large File Read (1M Cold Seq) | 1267 MB/s | 485 MB/s (38%) / FV 250 (20%) | 298 MB/s (24%) / FV 273 (22%) | 98 MB/s (8%) / FV 129 (10%) |
| Small Random Write (4K) | 26,065 ops/s | 6,832 (26%) / FV 7,607 (29%) | 8,823 (34%) / FV 8,377 (32%) | 6,566 (25%) / FV 6,291 (24%) |
| Small Random Read (4K Cold) | 18,700 ops/s | 5,008 (27%) / FV 4,326 (23%) | 4,533 (24%) / FV 3,753 (20%) | 3,805 (20%) / FV 4,214 (23%) |
| Create 5,000 Small Files | 3,444 files/s | 1,096 files/s (32%) | 1,120 files/s (33%) | 353 files/s (10%) |
| Re-browse 5,000 Files | 19 ms | 57 ms | 41 ms | 54 ms |

> \* The host NVMe baseline was measured while background VMs were active, making the host write figure (`236 MB/s`) conservative. FileVault encryption adds almost no extra slowdown to random I/O or creating small files, and reduces large-file sequential reads by roughly 10% ~ 48%.

### Which Mode Should I Choose?

- **Transferring large videos or full backups**: Use **Native Root** or **Docker**—delivers roughly **25% ~ 38%** of bare-metal NVMe performance overall, with large-file reads up to ~`485 MB/s`.
- **Quickly copying photos/documents without `sudo`**: Use **Native Non-Root**—around `100 MB/s`, zero network setup, and ~2-second safe eject.

---

## FAQ

1. **Is it safe for my Mac drive?**
   Yes. Actual disk operations are handled by Apple's genuine macOS system and APFS/HFS+ drivers, and exiting or pressing `Ctrl+C` flushes pending writes and ejects the volume cleanly.
2. **Does this ship Apple system files?**
   No. On first launch, the tool downloads the official Recovery image directly from Apple servers into your local cache.
3. **Does it double disk usage or store everything in RAM?**
   No. The mounted Linux folder is a pass-through view; files are written once to your target Mac drive or disk image.

---

<details>
<summary>Developer Workspace Layout (click to expand)</summary>

| Crate Path | Role |
|---|---|
| `crates/anymacfs` | Linux orchestrator CLI, disk discovery & locking, VM lifecycle, FUSE3 client, and built-in WebUI |
| `crates/anymacfs-agent` | macOS Recovery guest agent handling volume unlock, mount/eject, and fast file operations |
| `crates/anymacfs-proto` | Shared binary protocol definitions between host and guest |
| `crates/anymacfs-dmg` | Official Apple Recovery downloader, verifier, in-place patcher, and boot image builder |

</details>

## License

Licensed under the Apache License 2.0. See [LICENSE](LICENSE).
