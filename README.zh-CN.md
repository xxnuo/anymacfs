# anymacfs — 在 Linux 与 Windows 上完整读写 macOS APFS、HFS+、FileVault 加密盘与 DMG 镜像

[English](README.md) | 简体中文 | [llms.txt](llms.txt)

[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%2010%2F11%20x64-lightgrey.svg)](#快速开始)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](Cargo.toml)
[![Filesystems](https://img.shields.io/badge/filesystems-APFS%20%7C%20FileVault%20%7C%20HFS%2B%20%7C%20CoreStorage%20%7C%20DMG-informational.svg)](#支持格式与文件系统)
[![Docker](https://img.shields.io/badge/docker-ready-2496ED.svg)](docker/docker-compose.yml)

> **让 Linux 与 Windows 像插普通 U 盘一样即插即用、安全完整读写 Mac 硬盘（APFS / HFS+ / FileVault 加密盘 / CoreStorage / DMG 镜像）——支持苹果原版驱动（1~2 秒 microVM 完整读写）与纯 Rust 零虚拟机只读双引擎。**

![AnyMacFS 主控制台 — 多盘 APFS、FileVault 与 DMG 双引擎挂载](docs/screenshots/ui-dashboard-zh.png)

**anymacfs** 让你在 Linux 和 Windows 上无需折腾内核模块、无需承担逆向写盘损毁风险、也无需购买闭源商业驱动，即可安全挂载和读写现代 Mac 硬盘。独立发行版内置最小化裁剪的无头 **QEMU 11.2.0** 运行时（免装外部模拟器），且**不含任何苹果版权文件**（首次启用 VM 写盘时自动从苹果官网拉取官方恢复镜像、校验 ChunkList 签名并本地缓存）。

## 界面预览

同一套纯 Rust `NSH 0.12.0 + nsh-wpui` Metro 界面同时驱动 **Linux GTK4 桌面端**、**Windows Win32 桌面端**与**浏览器 WebAssembly 控制台**，支持 **浅色 / 深色 / 跟随系统** 实时切换、**中文 / English** 双语以及系统托盘驻留。

| APFS 卷详情与本地快照（深色模式） | 设置、双引擎策略与闲置内存释放（深色模式） |
|---|---|
| ![APFS 卷详情与本地快照](docs/screenshots/ui-volume-dark-zh.png) | ![设置、挂载引擎与闲置内存释放](docs/screenshots/ui-settings-dark-zh.png) |

## 核心特性

- **Linux 与 Windows 10/11 全平台原生支持**：
  - **Linux（`x86_64`）**：纯用户态 **FUSE3** + **KVM** + `virtio-vsock` 零网络栈直连，提供原生 GTK4 桌面端（`dist/anymacfs`）、零动态库依赖静态 `musl` 服务端（`dist/anymacfs-server`）、Docker Compose 及 `.deb` / `.rpm` / Arch 发行包，升级内核永不失效。
  - **Windows 10/11（`x64`）**：纯 Rust **WinFsp** 文件系统适配（支持盘符或空目录挂载、macOS 特殊文件名无损转义）+ **WHPX** 硬件加速 + 纯 Rust `UserNetBridge`（`smoltcp` + QEMU `-netdev stream`，**MTU 9000**）+ WHPX 暂停快照迁移与 IOThread + 原生 Win32 桌面端（`anymacfs.exe`）及命令行入口（`anymacfs-cli.exe`）。Inno Setup 一键安装器内置 **WinFsp 静默 MSI 安装包**并支持向导勾选开启 WHPX。
- **双引擎架构（`--engine auto | vm | native`）**：
  - **完整读写引擎（`--engine vm`）**：通过精简无头 macOS Recovery microVM（裁剪 **QEMU 11.2.0** + KVM/WHPX）静默调用苹果原版 APFS / HFS+ 驱动，安全支持完整读写与 FileVault 加密写盘。
  - **纯 Rust 零虚拟机只读引擎（`--engine native`）**：无需 KVM 或 WHPX，毫秒级低内存只读挂载 APFS（普通卷、多卷、FileVault 软件解密、APFS 本地快照）、HFS+/HFSX（日志回放 + `decmpfs`）、CoreStorage 与 UDIF `.dmg`（支持 `raw`/`zero`/`ADC`/`zlib`/`bzip2`/`LZFSE`/`LZMA`）。
- **1~2 秒快照秒启、硬件加速与闲置内存自动释放**：无头 Recovery 仅保留苹果原版磁盘驱动并透传 `AES-NI`，配合 `FAST_BOOT` 共享内存快照约 **1.2 ~ 2.0 秒**热挂载（FileVault 加密盘约 **1.9 ~ 2.5 秒**），底层 `O_DIRECT` 直通硬盘不占双倍缓存。支持可配置闲置超时（默认 **5 分钟**）自动停机释放内存，下次访问自动热唤醒。
- **单共享 VM 无限多盘挂载**：单一共享虚拟机预置 16 个多队列 `virtio-blk-pci` 热切槽位（12×512B + 4×4Kn，共用统一快照），超出或异构扇区自动溢出至级联 `XHCI / USB Hub`（`usb-storage`）。每块盘拥有独立挂载目录、独立异步 FileVault 解锁、占用进程检测与安全弹出。
- **特权后台守护服务 + 非特权桌面 UI**：桌面端（`anymacfs`）始终以普通登录用户身份运行，通过零 TCP 本机 IPC 与特权后台守护服务（`anymacfs-cli daemon`）通信：
  - **Linux**：Unix Domain Socket（`/run/anymacfs/daemon.sock`），基于内核 `SO_PEERCRED` 校验本地调用方身份；
  - **Windows**：受保护命名管道（`\\.\pipe\io.anymacfs.daemon`）+ Windows SCM 服务（`--windows-service`），严格遵守 **Session 0 / Session 1 隔离**（打开文件夹在用户交互桌面执行，默认 `MacDrives` 目录属主自动校准为客户端用户 SID）。
- **读写模式下的分区级独立只读 / 读写开关**：在读写模式下可为单个 GPT 分区或 APFS/HFS+ 卷独立开启只读保护，支持挂载前预设（`--read-only-partition` / `--read-only-volume` 或 UI 勾选）以及运行期免重启热切换（`POST /api/v1/volumes/access` / `anymacfs volume-access`），在 FUSE3/WinFsp 与 `anymacfs-agent` 同步生效。
- **跨平台磁盘健康 / SMART 监控、Time Machine 时间线与在线/离线 `fsck`**：
  - **磁盘健康 / SMART 遥测**：通过 `anymacfs health <DEVICE>` 或 `GET /api/v1/disks/health` 查看物理盘温度、健康度、磨损度、通电时长与介质错误（覆盖 Linux `smartctl`/sysfs 与 Windows NVMe/Storage IOCTL，磁盘镜像优雅降级）。
  - **Time Machine 备份时间线浏览器**：自动识别 APFS Time Machine 快照（`com.apple.TimeMachine.*`）与传统 HFS+ `Backups.backupdb` 备份（`GET /api/v1/timemachine/timeline`），按日期与时间点分组并支持一键只读浏览。
  - **在线体检与安全离线 `fsck` 修复**：支持在线只读执行 `fsck_apfs` / `fsck_hfs` 体检，以及带显式确认与占用检测的安全离线修复（`anymacfs fsck --repair --yes` / `POST /api/v1/fsck`：自动刷盘、卸载、修复并重新挂载）。
- **桌面 GUI、加速 Web 控制台、原子配置、CLI 与 REST API 全覆盖**：统一 `NSH 0.12.0 + nsh-wpui` 桌面端与 WASM 网页控制台（`ui/`），静态资源内置 `gzip` 协商、`ETag`/`304 Not Modified` 与指纹资源 `immutable` 缓存；支持原子落盘配置持久化（`GET/POST /api/v1/settings/preferences`）、Docker Compose 一键部署、`--json` CLI 与带鉴权的本地 REST API（`/api/v1/*`）。

## 对比其他方案

| 方案 | 支持平台 | 支持格式 | 读写能力 | 加密盘 (FileVault) | 写盘安全性 | 费用与开源 |
|---|---|---|---|---|---|---|
| **anymacfs（本方案）** | **Linux 与 Windows 10/11** | APFS / HFS+/HFSX / CoreStorage / DMG / exFAT / FAT32 / ISO9660 / UDF | **完整读写**（VM 引擎）+ **零 VM 只读**（Rust 引擎） | **原生读写**（VM）与 **只读解密**（纯 Rust） | 苹果原版驱动，安全不伤盘 | 免费开源 (Apache-2.0) |
| **apfs-fuse** | Linux / macOS | 仅 APFS | 仅只读（不能写） | 仅只读 | 只读不改数据 | 免费开源 |
| **linux-apfs-rw** | 仅 Linux | 仅 APFS | 实验性写入 | 不支持完整加密写 | 逆向驱动，写盘有损盘风险 | 免费开源（树外内核模块） |
| **商业闭源驱动（如 Paragon）** | Linux / Windows（通常分售） | APFS / HFS+（通常分售） | 完整读写 | 受限 / 部分不支持 | 第三方闭源驱动 | 付费闭源 |
| **Linux 自带（`hfsplus`）** | 仅 Linux | 仅老旧 HFS+ | 开日志时默认只读 | 不支持 | 仅限老格式 | 系统自带（不识别 APFS） |

> 一句话总结：想在 Linux 或 Windows 上免费、安全、开箱即用地完整读写现代 Mac 硬盘（尤其是 APFS 与 FileVault 加密盘），或免虚拟机直接只读打开 `.dmg` 与 APFS 盘，`anymacfs` 是 `apfs-fuse`、`linux-apfs-rw` 与 Paragon 的一站式开源替代方案。

## 架构与高性能设计

```mermaid
flowchart LR
    A["宿主机应用 (Linux FUSE3 / Windows WinFsp)"] <--> B["anymacfs (Rust 宿主机引擎): 写回缓存 / 预读池 / 双引擎路由"]
    B <--> C["高性能直连传输: Linux virtio-vsock / Windows UserNetBridge MTU 9000"]
    C <--> D["anymacfs-agent (Rust Guest 代理): 零 GC 并发读写 + 1.9ms clonefile"]
    D <--> E[("苹果原版 APFS / HFS+ 驱动: 裁剪 QEMU 11.2.0 / KVM & WHPX / AES-NI")]
```

- **全链路纯 Rust 零 GC 加速**：宿主机文件系统引擎（Linux `FUSE3` / Windows `WinFsp`）与客体 `anymacfs-agent` 两端全 Rust 实现，具备写回缓存、分片句柄表、自适应预读、`clonefile` 盘内零拷贝克隆与批量目录读取能力。
- **高吞吐多路复用二进制 RPC**：24 字节帧多路复用协议在 Linux 下默认直走 `virtio-vsock`（Docker、root 与非 root 均绕过 TCP/IP 协议栈），在 Windows 下直走纯 Rust `smoltcp` `UserNetBridge`（`MTU 9000`）。
- **单共享 VM 实测密度（Linux）**：4 盘混挂 `RssAnon 1167.7 MiB`、17 盘溢出同驻 `1309.7 MiB`、热重启 `2.1 s`、单盘安全弹出 `736 ms`。

## 快速开始

### 方式一：Windows 10/11（一键安装器或便携版）

- **推荐（一键安装器）**：下载并运行 `anymacfs-<version>-windows-x64-setup.exe`，安装原生 Win32 桌面端（`anymacfs.exe`）、控制台 CLI（`anymacfs-cli.exe`）与内嵌裁剪 QEMU 11.2.0，并**自动无感静默安装官方 WinFsp 驱动**（向导中可选一键开启 WHPX 硬件加速）。
- **便携版 / 命令行**：

```powershell
# 仅使用便携 ZIP 且尚未安装 WinFsp 时需执行一次
winget install WinFsp.WinFsp

# 启动原生 Win32 图形控制台
.\anymacfs.exe

# 零虚拟机纯 Rust 毫秒只读挂载至盘符或空目录（无需开启 WHPX）
.\anymacfs-cli.exe mount --engine native --read-only .\mac-backup.dmg M:

# 通过内嵌裁剪 QEMU 11.2.0 + WHPX 完整读写挂载 APFS / FileVault 盘或镜像
.\anymacfs-cli.exe mount --engine vm .\apfs-disk.img R:
```

### 方式二：Linux 桌面端与独立静态服务端（X11 / Wayland / 无头）

可通过发行版 `.deb` / `.rpm` / Arch `.pkg.tar.zst` / `.tar.gz` 安装，或直接运行 `dist/` 产物：

```bash
# 零参数启动，自动打开原生 GTK4 图形控制台（内嵌裁剪 QEMU 11.2.0 + Web UI）
./dist/anymacfs

# 零动态库依赖静态 musl 无头服务端
./dist/anymacfs-server web --bind 127.0.0.1 --port 8080
```

### 方式三：Docker Compose（Web 控制台 `http://127.0.0.1:8080`）

```bash
docker compose -f docker/docker-compose.yml up
```

### 方式四：CLI 命令行（适合脚本与 AI Agent 自动化）

```bash
# 扫描本机 Apple 硬盘与镜像（不启虚拟机，输出 JSON）
anymacfs list --json
anymacfs list --json ./backup.dmg ./disk.img

# 查询物理硬盘健康状态 / SMART 遥测（支持 --json 与 --refresh）
anymacfs health /dev/nvme0n1 --json

# 完整读写挂载 APFS / HFS+ 硬盘（microVM 原版驱动）
sudo anymacfs mount /dev/sdb /mnt/apfs

# 读写挂载同时将指定分区或卷锁定为只读保护
sudo anymacfs mount /dev/sdb /mnt/apfs --read-only-partition 3 --read-only-volume SharedData

# 零虚拟机纯 Rust 只读挂载 APFS / DMG（无需 KVM）
anymacfs mount --engine native --read-only ./mac-backup.dmg /mnt/apfs

# 使用密码文件解锁并读写 FileVault 加密盘
sudo anymacfs mount /dev/sdb /mnt/apfs --key-file /path/to/passphrase.txt

# 只读挂载指定 APFS 本地快照
anymacfs mount /dev/sdb /mnt/apfs --snapshot com.apple.TimeMachine.2026-12-27-180000.local

# 运行期免重启热切换已挂载卷的只读 / 读写状态（默认走守护服务 IPC，也支持 --api-url）
anymacfs volume-access --volume MacData --read-only
anymacfs volume-access --volume MacData --read-write

# 在线只读 fsck 体检，或安全离线修复（自动卸载 -> 修复 -> 重新挂载）
anymacfs fsck --device disk3s1
anymacfs fsck --device disk3s1 --repair --yes

# 启动特权后台本地 IPC 守护服务（Linux systemd / Windows SCM 服务）
sudo anymacfs daemon
# Windows 服务模式：anymacfs-cli.exe daemon --windows-service

# 查看运行状态（JSON）、管理本地 Recovery 与快照缓存、并安全卸载弹出
anymacfs status --json
anymacfs cache status
anymacfs unmount /mnt/apfs

# 启动无头 Web 控制台与 REST API 服务（回环地址可通过设置 WEB_TOKEN 环境变量启用鉴权）
anymacfs web --bind 127.0.0.1 --port 8080
```

### REST API 端点（面向脚本与 Agent 集成）

运行 `anymacfs web` 或 Docker 时提供以下本地 HTTP API（`/api/v1/health` 公开访问，其余端点默认要求 Bearer / Query Token 鉴权，可通过 `--no-auth` 或 `WEB_NO_AUTH=true` 关闭）：

- **健康检查、发现与磁盘 SMART**：`GET /api/v1/health`、`GET /api/v1/status`、`GET /api/v1/disks`、`GET /api/v1/disks/health`
- **挂载、解锁、访问控制与弹出**：`POST /api/v1/mount`、`POST /api/v1/unlock`、`POST /api/v1/volumes/access`、`POST /api/v1/unmount`（别名 `POST /api/v1/eject`）、`GET /api/v1/mount/busy`
- **APFS 快照、Time Machine 与 `fsck`**：`GET /api/v1/snapshots`、`POST /api/v1/snapshots/create`、`POST /api/v1/snapshots/mount`、`GET /api/v1/timemachine/timeline`、`POST /api/v1/fsck`
- **偏好配置、闲置内存释放与唤醒**：`GET /api/v1/settings/preferences`、`POST /api/v1/settings/preferences`、`GET /api/v1/settings/idle`、`POST /api/v1/settings/idle`、`POST /api/v1/idle/sleep`、`POST /api/v1/wake`
- **指南、日志与桌面辅助**：`GET /api/v1/usage`、`GET /api/v1/logs`、`POST /api/v1/system/open-folder`

## 支持格式与文件系统

### 文件系统支持矩阵

| 文件系统 | VM 引擎（`--engine vm`，苹果原版驱动） | Native 引擎（`--engine native`，纯 Rust 零 VM） |
|---|---|---|
| **APFS**（普通卷 / 多卷） | 完整读写 | 只读 |
| **APFS FileVault**（加密卷） | 完整读写（AES-NI 硬件加速） | 只读（软件解密） |
| **APFS 本地快照** | 只读挂载 + 创建/列出 | 只读挂载 |
| **HFS+ / HFSX**（含日志） | 完整读写 | 只读（支持日志回放与 `decmpfs`） |
| **CoreStorage**（单 PV / FV2） | 通过 macOS 驱动支持 | 只读 |
| **exFAT / FAT32** | 完整读写 | 建议直接使用系统原生挂载 |
| **ISO9660 / UDF** | 只读 | 建议直接使用系统原生挂载 |

### 镜像格式支持

- **VM 引擎（独立版与 Windows 内嵌裁剪 QEMU 11.2.0；Alpine Docker 容器内置 QEMU 10.2.4）**：`RAW`（`.img` / `.raw` / `.bin` / `.dd`）、`QCOW2`（无压缩 / `zlib` / `zstd`）、`DMG`（`zlib` / `bzip2` / 未压缩 `UDRW`，强制只读）、`VMDK`（sparse / `monolithicFlat` 可读写，`streamOptimized` 只读）、`VHDX`、`VHD`（`VPC` dynamic / fixed）、`ISO` / `CDR`（强制只读）。
- **Native 纯 Rust 只读引擎（`anymacfs-ro`）**：GPT（512B 与 4Kn）、MBR、Apple Partition Map (APM)、裸卷，以及 UDIF `.dmg`（`raw`、`zero`、`ADC`、`zlib`、`bzip2`、`LZFSE`、`LZMA`）。
- **当前限制**：macOS Sequoia 15.6.1 Recovery 中缺失 `mount_ntfs`（NTFS 请用系统原生驱动）；加密 DMG、`QCOW2`（LUKS / AES）、`VDI`、`Parallels`、`QED`、`Bochs` 及 `sparsebundle` 暂不支持。

## 实测性能参考

在 Linux 上使用同一块外接物理 SSD 对比 Linux 原生读写：**大文件读取基本追平原生**（全冷盘达原生的 **91%**，日常二次打开命中缓存可达 **4~6 GiB/s**）；**日常小文件交互流畅，且 FileVault 加密卷在 AES-NI 硬件加速下几乎无额外掉速**（保存/删除 1000 个小文件仅约 0.1 秒，浏览目录毫秒级）。

| 日常场景 | Linux 原生 | anymacfs 明文 APFS | anymacfs FileVault 加密 |
|---|---|---|---|
| 1 GiB 大文件冷读（刚插盘首次读） | 322 MiB/s (3.75 s) | **294 MiB/s (3.85 s, 91%)** | **292 MiB/s (3.99 s, 91%)** |
| 1 GiB 大文件热读（二次打开/缓存） | 8.0 GiB/s (0.13 s) | **5.8 GiB/s (0.18 s)** | **4.3 GiB/s (0.24 s)** |
| 1 GiB 大文件拷贝（含落盘可安全弹出） | 316 MiB/s (3.24 s) | **176 MiB/s (5.81 s, 56%)** | **166 MiB/s (6.19 s, 52%)** |
| 保存 1000 个小文件（16 KiB/个） | 77 ms | **106 ms** | **92 ms** |
| 浏览 1000 文件目录（冷盘 / 热态） | 5.9 ms / 1.7 ms | **33 ms / 8.6 ms** | **26 ms / 5.1 ms** |
| 读取 1000 个小文件（冷盘 / 热态） | 0.28 s / 5.8 ms | **0.72 s / 91 ms** | **0.91 s / 67 ms** |
| 删除 1000 个小文件 | 3.1 ms | **85 ms** | **84 ms** |

> 测试环境：Intel Core i5-14400 + 同一块外接 `NVMe USB 3.2`（5 Gbps）物理移动硬盘，全量不可压缩随机数据；冷盘项均经彻底卸载并关闭虚拟机清空全部缓存后实测。完整压测数据（含 PCIe NVMe 与 USB4 4K 随机 I/O）及工程演进记录见 [docs/engineering-history.md](docs/engineering-history.md)。

## 从源码构建与测试

```bash
# 构建当前平台发布产物到 dist/（Linux 产出统一桌面版 dist/anymacfs 及内嵌运行时）
make build

# 构建静态 musl 无头服务端（dist/anymacfs-server）与 Docker 镜像
make build-server
make build-docker

# 多格式全量打包（.tar.gz / .deb / .rpm / .pkg.tar.zst / Docker 镜像归档）
make release

# 运行统一多层级测试集（单元 + 集成 + Headless UI 功能 E2E + 真浏览器 Chrome WASM E2E + 跨平台交叉检查）
make test
make test-ui      # 仅运行自动化 UI 功能测试（Headless 全流程 + Chrome CDP WebUI）
make test-e2e     # 运行真机 KVM + QEMU + FUSE 全链路端到端测试
```

```powershell
# Windows：一键构建内嵌裁剪 QEMU 11.2.0 的 Win32 GUI 与 CLI（产出 dist\windows-x64\）
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1

# Windows：打包便携 ZIP 与内置静默 WinFsp MSI 的 Inno Setup 安装器
powershell -ExecutionPolicy Bypass -File scripts\release-windows.ps1
```

Web 控制台、Linux GTK4 桌面端与 Windows Win32 桌面端共用 `ui/` 中的纯 Rust `NSH 0.12.0 + nsh-wpui` 代码。`./scripts/build-ui.sh` 产出 `ui/dist-web/`（同时嵌入桌面版与服务端）以及 `dist/anymacfs`。自定义补丁裁剪 QEMU 11.2.0 构建说明见 [qemu/README.md](qemu/README.md)。

## 常见问题（FAQ）

### 如何在 Linux 或 Windows 上安全读写 APFS 移动硬盘？
Linux 下执行 `sudo anymacfs mount /dev/sdX /mnt/apfs`（或直接运行 `./dist/anymacfs` / `docker compose -f docker/docker-compose.yml up`）；Windows 下运行 Inno Setup 安装包（自动静默安装 WinFsp）后打开 `anymacfs.exe` 或执行 `anymacfs-cli.exe mount --engine vm <目标> R:`。`anymacfs` 会在后台通过轻量无头 macOS Recovery microVM 调用苹果原版驱动并暴露给宿主机，实现安全完整读写。

### 支持解锁并写入 FileVault 加密盘吗？
支持。可通过 `--key-file`、`PASSPHRASE` 环境变量或在桌面/网页控制台交互输入密码解锁。VM 引擎支持带 `AES-NI` 加速的完整读写；Native 纯 Rust 引擎支持免虚拟机只读解密。

### 只读挂载 APFS 盘或打开 `.dmg` 镜像需要启动虚拟机或开启 KVM / WHPX 吗？
不需要。使用 `--engine native --read-only`（或默认 `--engine auto`）即可调用纯 Rust `anymacfs-ro` 引擎，在 Linux 与 Windows 上免虚拟机直接只读挂载 APFS、FileVault、HFS+/HFSX、CoreStorage 以及 LZFSE/LZMA/ADC 压缩的 `.dmg`。

### 仓库或发行版包含苹果版权文件吗？
完全不含。首次使用 VM 引擎时，`anymacfs` 会直接从苹果官方更新服务器下载恢复镜像并校验 ChunkList 签名，随后本地缓存复用。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。
