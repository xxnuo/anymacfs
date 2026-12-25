# anymacfs — 在 Linux 与 Windows 上完整读写 macOS APFS、HFS+、FileVault 加密盘与 DMG 镜像

[English](README.md) | 简体中文 | [llms.txt](llms.txt)

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20x86__64-lightgrey.svg)](#快速开始)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](Cargo.toml)
[![Filesystems](https://img.shields.io/badge/filesystems-APFS%20%7C%20FileVault%20%7C%20HFS%2B%20%7C%20CoreStorage%20%7C%20DMG-informational.svg)](#支持格式与文件系统)
[![Docker](https://img.shields.io/badge/docker-ready-2496ED.svg)](docker/docker-compose.yml)

> **让 Linux 像插普通 U 盘一样即插即用、安全完整读写 Mac 硬盘（APFS / HFS+ / FileVault 加密盘 / CoreStorage / DMG 镜像）——支持苹果原版驱动（1~2 秒 microVM 完整读写）与纯 Rust 零虚拟机只读双引擎。**

**anymacfs** 让你在 Linux 上无需折腾内核模块、无需承担逆向写盘损毁风险、也无需购买闭源商业驱动，即可安全挂载和读写现代 Mac 硬盘。单文件仅约 18 MB，**不含任何苹果版权文件**（首次启用 VM 写盘时自动从苹果官网拉取官方恢复镜像、校验签名并本地缓存）。

## 核心特性

- **双引擎架构（`--engine auto | vm | native`）**：
  - **完整读写引擎（`--engine vm`）**：通过精简无头 macOS Recovery microVM（QEMU/KVM + `virtio-vsock` + 纯 Rust FUSE3）静默调用苹果原版 APFS / HFS+ 驱动，安全支持完整读写与 FileVault 加密写盘。
  - **纯 Rust 零虚拟机只读引擎（`--engine native`）**：无需 KVM 或启动虚拟机，毫秒级低内存只读挂载 APFS（普通卷、多卷、FileVault 软件解密、APFS 本地快照）、HFS+/HFSX（日志回放 + `decmpfs`）、CoreStorage 与 UDIF `.dmg`（支持 raw/zero/ADC/zlib/bzip2/LZFSE/LZMA）。
- **1~2 秒快照秒启 + 硬件加速**：无头 Recovery 仅保留苹果原版磁盘驱动并透传 `AES-NI`，配合 `FAST_BOOT` 共享内存快照约 **1.2 ~ 2.0 秒**热挂载（FileVault 加密盘约 **1.9 ~ 2.5 秒**），底层 `O_DIRECT` 直通硬盘不占双倍缓存。
- **单共享 VM 无限多盘挂载**：单一共享虚拟机预置 16 个多队列 `virtio-blk-pci` 热切槽位（12x512B + 4x4Kn，共用统一快照），超出或异构扇区自动溢出至级联 `XHCI / USB Hub`（`usb-storage`）。每块盘拥有独立 FUSE3 挂载目录、独立异步 FileVault 解锁、繁忙检测与安全弹出。
- **桌面 GUI、Web 控制台、CLI 与 REST API 全覆盖**：内置纯 Rust GTK4 桌面端与 WebAssembly 网页控制台（`ui/`）、Docker Compose 一键部署、支持 `--json` 机器可读输出的 CLI，以及本地 REST API（`/api/v1/*`）。
- **纯用户态、不挑内核**：基于 FUSE3 + KVM，Linux 升级内核永不失效。

## 对比其他方案

| 方案 | 支持格式 | 读写能力 | 加密盘 (FileVault) | 写盘安全性 | 费用与开源 | 上手与维护 |
|---|---|---|---|---|---|---|
| **anymacfs（本方案）** | APFS / HFS+/HFSX / CoreStorage / DMG / exFAT / FAT32 / ISO9660 / UDF | **完整读写**（VM 引擎）+ **零 VM 只读**（Rust 引擎） | **原生读写**（VM）与 **只读解密**（纯 Rust） | 苹果原版驱动，安全不伤盘 | 免费开源 (Apache-2.0) | 单文件 / Docker 开箱即用，自带桌面与网页控制台，不挑内核 |
| **apfs-fuse** | 仅 APFS | 仅只读（不能写） | 仅只读 | 只读不改数据 | 免费开源 | 需自行安装或编译，无法写入 |
| **linux-apfs-rw** | 仅 APFS | 实验性写入 | 不支持完整加密写 | 逆向驱动，写盘有损盘风险 | 免费开源 | 需编译树外内核模块，升级内核易失效 |
| **商业闭源驱动（如 Paragon）** | APFS / HFS+（通常分售） | 完整读写 | 受限 / 部分不支持 | 第三方闭源驱动 | 付费闭源 | 依赖内核模块，新 Linux 内核适配滞后 |
| **Linux 自带（`hfsplus`）** | 仅老旧 HFS+ | 开日志时默认只读 | 不支持 | 仅限老格式 | 系统自带 | 免安装，完全不识别现代 APFS 硬盘 |

> 一句话总结：想在 Linux 上免费、安全、开箱即用地完整读写现代 Mac 硬盘（尤其是 APFS 与 FileVault 加密盘），或免虚拟机直接只读打开 `.dmg` 与 APFS 盘，`anymacfs` 是 `apfs-fuse`、`linux-apfs-rw` 与 Paragon 的一站式开源替代方案。

## 架构与高性能设计

```mermaid
flowchart LR
    A["Linux 应用 (/mnt/apfs 或 ~/MacDrives)"] <--> B["anymacfs (Rust 宿主机引擎): 纯 Rust FUSE3 + 写回缓存 / 预读池"]
    B <--> C["virtio-vsock 零网络栈: 多路复用二进制 RPC"]
    C <--> D["anymacfs-agent (Rust Guest 代理): 零 GC 并发读写 + 1.9ms clonefile"]
    D <--> E[("苹果原版 APFS / HFS+ 驱动: 1-2s 快照秒启 / AES-NI / O_DIRECT")]
```

- **全链路纯 Rust 零 GC 加速**：宿主机 `anymacfs`（纯 Rust FUSE3 写回缓存与预读池）与客体 `anymacfs-agent`（零 GC 并发代理、`clonefile` 盘内克隆与批量目录读取）两端全 Rust 实现，消除运行时停顿与多余拷贝。
- **零网络栈直连 + 多路复用**：Docker、本地 root 与非 root 默认直走 `virtio-vsock` 配合 24 字节帧多路复用二进制 RPC，绕过 TCP/IP 协议栈。
- **单共享 VM 实测密度**：4 盘 `RssAnon 1167.7 MiB`、17 盘溢出同驻 `1309.7 MiB`、热重启 `2.1 s`、单盘安全弹出 `736 ms`。

## 快速开始

### 方式一：桌面端（Linux X11 / Wayland 与 Windows 10/11）

```bash
# Linux：零参数启动，自动打开原生 GTK4 图形控制台
./dist/anymacfs
```

```powershell
# Windows：首次安装 WinFsp 驱动即可；提供原生 Win32 桌面端 anymacfs.exe 与控制台入口 anymacfs-cli.exe
# （纯 Rust 只读无需开启虚拟化；完整读写需启用“Windows 虚拟机监控程序平台 / WHPX”）
winget install WinFsp.WinFsp

# 零虚拟机纯 Rust 毫秒只读挂载至盘符或目录
anymacfs-cli.exe mount --engine native --read-only .\mac-backup.dmg M:

# 通过内嵌 QEMU + WHPX 完整读写挂载 APFS / FileVault 盘或镜像
anymacfs-cli.exe mount --engine vm .\apfs-disk.img R:

# 一键构建内嵌 QEMU 的 Windows 发行版（产出 dist\windows-x64\anymacfs.exe + anymacfs-cli.exe）
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1
```

### 方式二：Docker Compose（Web 控制台 `http://127.0.0.1:8080`）

```bash
docker compose -f docker/docker-compose.yml up
```

### 方式三：CLI 命令行（适合脚本与 AI Agent 自动化）

```bash
# 扫描本机 Apple 硬盘与镜像（不启虚拟机，输出 JSON）
anymacfs list --json
anymacfs list --json ./backup.dmg ./disk.img

# 完整读写挂载 APFS / HFS+ 硬盘（microVM 原版驱动）
sudo anymacfs mount /dev/sdb /mnt/apfs

# 零虚拟机纯 Rust 只读挂载 APFS / DMG（无需 KVM）
anymacfs mount --engine native --read-only ./mac-backup.dmg /mnt/apfs

# 使用密码文件解锁并读写 FileVault 加密盘
sudo anymacfs mount /dev/sdb /mnt/apfs --key-file /path/to/passphrase.txt

# 只读挂载指定 APFS 本地快照
anymacfs mount /dev/sdb /mnt/apfs --snapshot com.apple.TimeMachine.2026-01-01-000000

# 查看运行状态（JSON）并安全卸载弹出
anymacfs status --json
anymacfs unmount /mnt/apfs

# 启动无头 Web 控制台与 REST API 服务
anymacfs web --bind 127.0.0.1 --port 8080
```

### REST API 端点（面向脚本与 Agent 集成）

运行 `anymacfs web` 或 Docker 时提供以下本地 HTTP API：

- `GET /api/v1/health` — 健康检查
- `GET /api/v1/status` — 引擎、虚拟机与当前挂载状态
- `GET /api/v1/disks` — 扫描宿主机块设备与 Apple 分区
- `POST /api/v1/mount` — 挂载块设备或磁盘镜像
- `POST /api/v1/unlock` — 解锁 FileVault 加密卷
- `POST /api/v1/unmount`（别名 `POST /api/v1/eject`）— 刷盘并安全弹出
- `GET /api/v1/snapshots`、`POST /api/v1/snapshots/create`、`POST /api/v1/snapshots/mount` — APFS 快照管理
- `GET /api/v1/usage`、`GET /api/v1/logs` — 资源占用与运行日志

## 支持格式与文件系统

### 文件系统支持矩阵

| 文件系统 | VM 引擎（`--engine vm`，苹果原版驱动） | Native 引擎（`--engine native`，纯 Rust 零 VM） |
|---|---|---|
| **APFS**（普通卷 / 多卷） | 完整读写 | 只读 |
| **APFS FileVault**（加密卷） | 完整读写（AES-NI 硬件加速） | 只读（软件解密） |
| **APFS 本地快照** | 只读挂载 + 创建/列出 | 只读挂载 |
| **HFS+ / HFSX**（含日志） | 完整读写 | 只读（支持日志回放与 `decmpfs`） |
| **CoreStorage**（单 PV / FV2） | 通过 macOS 驱动支持 | 只读 |
| **exFAT / FAT32** | 完整读写 | 建议直接使用 Linux 内核原生挂载 |
| **ISO9660 / UDF** | 只读 | 建议直接使用 Linux 内核原生挂载 |

### 镜像格式支持

- **VM 引擎（QEMU 10.2.4 实测）**：`RAW`（`.img` / `.raw` / `.bin` / `.dd`）、`QCOW2`（无压缩 / `zlib` / `zstd`）、`DMG`（`zlib` / `bzip2` / 未压缩 `UDRW`，强制只读）、`VMDK`（sparse / `monolithicFlat` 可读写，`streamOptimized` 只读）、`VHDX`、`VHD`（`VPC` dynamic / fixed）、`ISO` / `CDR`（强制只读）。
- **Native 纯 Rust 只读引擎（`anymacfs-ro`）**：GPT（512B 与 4Kn）、MBR、Apple Partition Map (APM)、裸卷，以及 UDIF `.dmg`（`raw`、`zero`、`ADC`、`zlib`、`bzip2`、`LZFSE`、`LZMA`）。
- **当前限制**：macOS Sequoia 15.6.1 Recovery 中缺失 `mount_ntfs`（NTFS 请用 Linux 原生 `ntfs3`）；加密 DMG、`QCOW2`（LUKS / AES）、`VDI`、`Parallels`、`QED`、`Bochs` 及 `sparsebundle` 暂不支持。

## 实测性能参考

在同一块外接物理 SSD 上对比 Linux 原生读写：**大文件读取基本追平原生**（全冷盘达原生的 **91%**，日常二次打开命中缓存可达 **4~6 GiB/s**）；**日常小文件交互流畅，且 FileVault 加密卷在 AES-NI 硬件加速下几乎无额外掉速**（保存/删除 1000 个小文件仅约 0.1 秒，浏览目录毫秒级）。

| 日常场景 | Linux 原生 | anymacfs 明文 APFS | anymacfs FileVault 加密 |
|---|---|---|---|
| 1 GiB 大文件冷读（刚插盘首次读） | 322 MiB/s (3.75 s) | **294 MiB/s (3.85 s, 91%)** | **292 MiB/s (3.99 s, 91%)** |
| 1 GiB 大文件热读（二次打开/缓存） | 8.0 GiB/s (0.13 s) | **5.8 GiB/s (0.18 s)** | **4.3 GiB/s (0.24 s)** |
| 1 GiB 大文件拷贝（含落盘可安全弹出） | 316 MiB/s (3.24 s) | **176 MiB/s (5.81 s, 56%)** | **166 MiB/s (6.19 s, 52%)** |
| 保存 1000 个小文件（16 KiB/个） | 77 ms | **106 ms** | **92 ms** |
| 浏览 1000 文件目录（冷盘 / 热态） | 5.9 ms / 1.7 ms | **33 ms / 8.6 ms** | **26 ms / 5.1 ms** |
| 读取 1000 个小文件（冷盘 / 热态） | 0.28 s / 5.8 ms | **0.72 s / 91 ms** | **0.91 s / 67 ms** |
| 删除 1000 个小文件 | 3.1 ms | **85 ms** | **84 ms** |

> 测试环境：Intel Core i5-14400 + 同一块外接 `NVMe USB 3.2`（5 Gbps）物理移动硬盘，全量不可压缩随机数据；冷盘项均经彻底卸载并关闭虚拟机清空全部缓存后实测。完整压测数据与工程演进记录见 [docs/engineering-history.md](docs/engineering-history.md)。

## 从源码构建

```bash
# 构建当前平台发布产物到 dist/
make build

# 运行 Rust workspace 与 UI 全部测试
make test
```

Web 控制台与 Linux 桌面端共用 `ui/` 中的纯 Rust `NSH + nsh-wpui` 界面。`./scripts/build-ui.sh` 产出 `ui/dist-web/`（嵌入 `dist/anymacfs`）与 `dist/anymacfs-desktop`。

## 常见问题（FAQ）

### 如何在 Linux 上安全读写 APFS 移动硬盘？
执行 `sudo anymacfs mount /dev/sdX /mnt/apfs`（或直接运行 `./dist/anymacfs` / `docker compose -f docker/docker-compose.yml up`）。`anymacfs` 会在后台通过轻量无头 macOS Recovery microVM 调用苹果原版驱动并通过 FUSE3 暴露到 Linux，实现安全完整读写。

### 支持在 Linux 上解锁并写入 FileVault 加密盘吗？
支持。可通过 `--key-file`、`PASSPHRASE` 环境变量或在桌面/网页控制台交互输入密码解锁。VM 引擎支持带 `AES-NI` 加速的完整读写；Native 纯 Rust 引擎支持免虚拟机只读解密。

### 只读挂载 APFS 盘或打开 `.dmg` 镜像需要启动虚拟机吗？
不需要。使用 `--engine native --read-only`（或默认 `--engine auto`）即可调用纯 Rust `anymacfs-ro` 引擎，免虚拟机直接只读挂载 APFS、FileVault、HFS+/HFSX、CoreStorage 以及 LZFSE/LZMA/ADC 压缩的 `.dmg`。

### 仓库或发行版包含苹果版权文件吗？
完全不含。首次使用 VM 引擎时，`anymacfs` 会直接从苹果官方更新服务器下载恢复镜像并校验 ChunkList 签名，随后本地缓存复用。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。
