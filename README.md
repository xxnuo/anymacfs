# anymacfs

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

`anymacfs` 是面向 Linux x86_64 的 APFS / HFS+ 读写挂载工具：通过无头 QEMU/KVM 运行极简 Apple macOS Recovery（原版 XNU + `APFS.kext` + `diskutil`），经纯 Rust FUSE3 驱动暴露给宿主机，提供**单文件本地应用（约 16 MiB）**与**Docker 容器（约 90 MiB）**两种交付形态，并内置 WebUI、REST API 与网页终端。

仓库与镜像不包含任何 Apple 专有系统文件，遵循 Apple EULA：首次运行时程序自动从 Apple 官方服务器拉取 `BaseSystem.dmg` 到本地缓存目录并原地补丁复用。

## 核心特性

- **原版驱动读写与完整特性**：支持未加密及 FileVault 加密 APFS（透传 AES-NI / AVX2 硬件指令加速）、多卷 Container、POSIX 权限、符号/硬链接与 `xattr`。
- **免 VM 快速扫盘与安全锁**：`anymacfs list` 毫秒级识别 APFS / HFS+ 分区，配合 `flock` 独占锁与多级只读保护防止误写。
- **快照热恢复与安全弹出**：支持 `FAST_BOOT` 内存快照热恢复，收到 `SIGTERM` / `Ctrl+C` 时按序刷写缓存、卸载 FUSE 并弹出物理盘。
- **高性能传输与缓存链路**：支持 `virtio-vsock`、`TAP + vhost-net`（`MTU 9000`）与免特权 `SLIRP` 自动降级，结合 24B 定长二进制多路复用 RPC 与 Linux FUSE3 `WritebackCache` / `ReaddirPlus`。
- **双形态与内置管理界面**：支持零依赖单文件本地运行（`web` / `mount`）及 Docker Compose 部署，内置 WebUI 与网页终端。

## 系统架构图

```mermaid
flowchart TB
    subgraph Host["Linux 宿主机"]
        App["用户 / 宿主机应用 (/mnt/apfs)"]
        Fuse["Linux FUSE3 驱动 (WritebackCache / ReaddirPlus / dcache)"]
        Orch["anymacfs 主控 (Rust: 磁盘扫描与加锁 / Recovery 缓存 / QMP 快照 / WebUI)"]
        App <--> Fuse
        Fuse <--> Orch
    end

    subgraph Transport["跨 VM 高速通信层"]
        Rpc["24B 二进制多路复用 RPC (virtio-vsock / TAP+vhost-net / SLIRP)"]
        P9["virtio-9p 只读注入 (launch.sh + anymacfs-agent)"]
    end

    Orch <--> Rpc
    Orch -.-> P9

    subgraph Guest["QEMU/KVM 无头 macOS Recovery (4 vCPU, 4 GiB RAM, AES-NI/AVX2)"]
        Agent["anymacfs-agent (Rust Mach-O: FD LRU 池 / pread-pwrite / diskutil)"]
        Apfs["Apple 原版 XNU + APFS.kext / HFS+"]
        Blk["块设备透传 (O_DIRECT + io_uring / discard)"]
        Agent <--> Apfs
        Apfs <--> Blk
    end

    Rpc <--> Agent
    P9 -.-> Agent

    Disk[("物理 APFS/HFS+ 硬盘 (/dev/sdX) 或磁盘镜像 (.img/.raw/.qcow2)")]
    Blk <--> Disk
```

### Workspace 模块

| Crate | 说明 |
|---|---|
| `crates/anymacfs` | Linux 宿主机主控 CLI、磁盘探测与锁、QEMU/KVM 生命周期、FUSE3 客户端与内置 WebUI |
| `crates/anymacfs-agent` | 交叉编译至 `x86_64-apple-darwin` 的 macOS Guest 代理，封装 `diskutil` 与文件 RPC 服务 |
| `crates/anymacfs-proto` | 宿主机与 Guest 共享的 24B 定长二进制帧协议及控制/数据面消息定义 |
| `crates/anymacfs-dmg` | Apple Recovery 下载、chunklist 校验、UDIF DMG 原地补丁与 OpenCore `boot.img` 构建 |

## 快速开始

### 环境要求

- Linux x86_64，内核开启 KVM（`/dev/kvm`）与 `/dev/fuse`。
- Docker 模式另需 Docker；直接挂载物理块设备或启用 `TAP + vhost-net` 网络加速需 `sudo` 或 `CAP_NET_ADMIN`。

### 本地单文件应用

> 注意：`--cache-dir` 等子命令参数需放在子命令之后。

```bash
# 1. 免 VM 扫描磁盘与镜像中的 APFS / HFS+ 分区
./dist/anymacfs list

# 2. 挂载未加密 APFS（启用 FAST_BOOT 快照与 TAP+vhost-net 加速）
sudo ./dist/anymacfs mount --fast-boot /dev/sdX /mnt/apfs

# 3. 挂载 FileVault 加密 APFS（使用密钥文件）
sudo ./dist/anymacfs mount --fast-boot --key-file ./fv.keyfile /dev/sdX /mnt/apfs

# 4. 启动内置 WebUI（浏览器访问 http://127.0.0.1:8080）
sudo FAST_BOOT=true ./dist/anymacfs web --bind 127.0.0.1 --port 8080

# 5. 安全刷盘弹出
sudo ./dist/anymacfs unmount /mnt/apfs
```

### Docker Compose

使用 [docker/docker-compose.yml](docker/docker-compose.yml) 启动容器挂载或 WebUI：

```bash
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

## 初级版本（v0.1 基线）性能测试数据

### 测试条件

- **硬件与文件系统**：`Lexar SSD THOR PRO 2TB` NVMe（`/home` 为 `btrfs compress=zstd:3`），测试对象为 4 GiB 未加密 APFS 镜像与 4 GiB FileVault 加密 APFS 镜像。
- **压测参数**：`fio`（`libaio`）、`1M` 顺序读写（256 MiB, QD8，写带 `end_fsync=1`）、`4K` 随机读写（64 MiB, QD32, runtime 8s）、`5000` 小文件创建与目录遍历；各阶段卸载重挂以排除页缓存。
- **版本说明**：以下为 **v0.1 初级版本基线**（传输层为 `tap+vhost-net` 或 `slirp`），不含后续 `virtio-vsock` 与 RPC 多路复用流水线优化。

### 表 1：体积与生命周期

| 指标 | Docker (`tap+vhost-net`) | 本地非 Root (`slirp`) | 本地 Root (`tap+vhost-net`) |
|---|---|---|---|
| 交付体积 | 89.6 MiB 镜像 | 16.1 MiB 单文件 | 16.1 MiB 单文件 |
| 免 VM 磁盘扫描 `list`（冷 / 热） | 2772 / 565 ms | 37 / 2.3 ms | 5.2 / 3.0 ms |
| 冷启动挂载 | 85.0 s | 234.4 s | 82.8 s |
| `FAST_BOOT` 热恢复挂载 | 18.8 s | 15.4 s | 15.8 s |
| 安全弹出（热恢复后） | 6.1 s | 1.9 s | 2.0 s |

### 表 2：核心 I/O 与元数据性能（对照 Linux 本机硬盘 `O_DIRECT` = 100%）

| 测试项 | Linux 本机硬盘 (100%) | 本地 Root (`vhost-net`) | Docker (`vhost-net`) | 本地非 Root (`slirp`) |
|---|---|---|---|---|
| 1M 顺序写 (`MB/s`) | 236 * | 223 (95%) / 加密 155 (66%) | 226 (96%) / 加密 235 (100%) | 129 (55%) / 加密 73 (31%) |
| 1M 冷顺序读 (`MB/s`) | 1267 | 485 (38%) / 加密 250 (20%) | 298 (24%) / 加密 273 (22%) | 98 (8%) / 加密 129 (10%) |
| 4K 随机写 (QD32 `IOPS`) | 26,065 | 6,832 (26%) / 加密 7,607 (29%) | 8,823 (34%) / 加密 8,377 (32%) | 6,566 (25%) / 加密 6,291 (24%) |
| 4K 冷随机读 (QD32 `IOPS`) | 18,700 | 5,008 (27%) / 加密 4,326 (23%) | 4,533 (24%) / 加密 3,753 (20%) | 3,805 (20%) / 加密 4,214 (23%) |
| 5000 小文件创建 (`files/s`) | 3,444 | 1,096 (32%) / 加密 1,075 (31%) | 1,120 (33%) / 加密 1,171 (34%) | 353 (10%) / 加密 830 (24%) |
| 5000 文件热遍历 (`files/s`) | 26.1 万 (19 ms) | 8.7 万 (57 ms) | 12.1 万 (41 ms) | 9.2 万 (54 ms) |

> \* 本机硬盘补测期间后台存在多实例并发（`236 MB/s` 顺序写基线偏保守）。初级版本开启 `vhost-net` 后整体约保留本机硬盘 `25% ~ 38%` 性能，后续正通过 `virtio-vsock` 与 RPC 多路复用持续优化。

## 开源协议

本项目基于 Apache License 2.0 开源，详见 [LICENSE](LICENSE)。
