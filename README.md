# anymacfs

简体中文 | [English](README.en.md)

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

让 Linux 像插普通 U 盘一样直接安全读写 Mac 硬盘（支持普通盘与加密盘）。后台静默调用苹果原版驱动，安全不伤盘；单文件仅约 16 MB，不含任何苹果版权文件（首次使用自动从苹果官网拉取恢复镜像并本地缓存）。

## 对比其他方案

| 方案 | 支持格式 | 读写能力 | 加密盘 (FileVault) | 写盘安全性 | 费用与开源 | 上手与维护 |
|---|---|---|---|---|---|---|
| **anymacfs（本方案）** | APFS / HFS+ 等 macOS 全格式 | 完整读写 | 原生支持 | 苹果原版驱动，可靠不伤盘 | 免费开源 | 单文件 / Docker 开箱即用，自带网页控制台，不挑内核 |
| **apfs-fuse** | 仅 APFS | 仅只读（不能写） | 仅只读 | 只读不改数据 | 免费开源 | 需自行安装或编译，无法写入 |
| **linux-apfs-rw** | 仅 APFS | 实验性写入 | 不支持完整加密写 | 逆向驱动，写盘有损盘风险 | 免费开源 | 需编译内核模块，升级内核易失效 |
| **商业闭源驱动（如 Paragon）** | APFS / HFS+（通常分售） | 完整读写 | 受限 / 部分不支持 | 第三方闭源驱动 | 付费闭源 | 依赖内核模块，新 Linux 内核适配滞后 |
| **Linux 自带（hfsplus）** | 仅老旧 HFS+ | 开日志时默认只读 | 不支持 | 仅限老格式 | 系统自带 | 免安装，但完全不识别现代 APFS 硬盘 |

> 一句话总结：想在 Linux 上免费、安全、开箱即用地完整读写现代 Mac 硬盘（尤其是 APFS 与 FileVault 加密盘），anymacfs 直接调用苹果原版驱动，既避免逆向写盘风险，也不用折腾 Linux 内核模块。

## 架构与高性能设计

```mermaid
flowchart TB
    subgraph Host["Linux 宿主机 (anymacfs, Rust)"]
        App["应用 / 文件管理器 (/mnt/apfs)"]
        Fuse["FUSE3 客户端 (写回缓存 / 预读池 / 盘内克隆)"]
        App <--> Fuse
    end

    Link["高速跨 VM 通道 (默认 virtio-vsock + 多路复用二进制 RPC)"]

    subgraph Guest["无头 macOS Recovery (QEMU/KVM + 共享内存秒级快照 + AES-NI)"]
        Agent["anymacfs-agent (并发代理 / 加密解锁 / APFS 快照与克隆)"]
        Apfs["Apple 原版 APFS / HFS+ 驱动 (无桌面干扰)"]
        Agent <--> Apfs
    end

    Disk[("Mac 移动硬盘或镜像 (O_DIRECT 直通)")]

    Fuse <--> Link
    Link <--> Agent
    Apfs <--> Disk
```

- **高速传输与缓存**：Docker、本地 root 与非 root 均默认直走 `virtio-vsock` 免网桥高速通道，配合多路复用二进制 RPC 与 FUSE3 本地缓存，减少跨 VM 往返，并支持 APFS 盘内写时复制（`cp --reflink`）。
- **原版驱动 + 硬件加速**：无头 Recovery 仅保留苹果原版磁盘驱动并透传硬件加密加速（AES-NI），配合 `FAST_BOOT` 快照约 **1.2 ~ 2 秒**即可热挂载就绪（加密盘约 **1.9 ~ 2.5 秒**）。
- **零双缓存直通**：底层 `O_DIRECT` 直通目标硬盘，不占双倍空间，退出自动刷盘安全弹出。

## 快速开始

```bash
# 方式一：本地单文件启动网页控制台，浏览器打开 http://127.0.0.1:8080 即可挂载、解锁与弹出
sudo FAST_BOOT=true ./dist/anymacfs web --port 8080

# 方式二：Docker 一键挂载
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

## 实测性能参考

使用统一压测参数（`256 MiB` 顺序、`64 MiB / 8s` 4K 随机、`5000` 小文件，阶段间真实卸载清缓存），在同一块硬件上对照 Linux 原生文件系统（`100%` 基准）：

### 1. 外接物理 USB4 移动硬盘（最贴近日常插拔场景）

| 测试项目 | Linux 原生 ext4 / exFAT | anymacfs 明文 APFS (本地 / Docker) | anymacfs FileVault 加密 | 相对原生水平 |
|---|---|---|---|---|
| 快照热挂载 | 0.13 s (加密 0.56 s) | **1.16 ~ 1.82 s** | **1.87 ~ 2.50 s** | 1~2 秒级即插即用 |
| 大文件读取 (顺序读) | 442 / 435 MB/s | **404 ~ 427 MB/s** | **399 ~ 402 MB/s** | **91% ~ 98%**（接近外接盘上限） |
| 大文件写入 (顺序写) | 391 / 371 MB/s | **243 MB/s** | **239 ~ 242 MB/s** | **59% ~ 66%**（加密几乎无降速） |
| 4K 随机写 | 109.5k / 97.7k IOPS | **81.6k ~ 84.4k IOPS** | **81.3k ~ 85.0k IOPS** | **75% ~ 86%**（加密无掉速） |
| 4K 随机读 | 7.5k / 6.4k IOPS | **12.0k ~ 13.0k IOPS** | **12.4k ~ 12.9k IOPS** | **160% ~ 202%** *(绕过预读放大)* |
| 5k 小文件 (创建 / 冷遍历 / 热遍历) | exFAT: 22.5k / 79.0k / 290.5k /s | 3.9k~4.3k / 38.2k~39.5k / 183k~201k /s | 4.1k~4.2k / 36.1k~39.4k / 171k~205k /s | 对比 exFAT 约 **18% / 49% / 66%** |

### 2. 内置高速 PCIe NVMe 镜像（高带宽上限与 APFS 克隆）

| 测试项目 | Linux 原生 btrfs (100%) | anymacfs (本地 / Docker) | 相对原生 |
|---|---|---|---|
| 大文件写入 (顺序写) | 397 MB/s | 237 ~ 383 MB/s | **60% ~ 97%**（Docker 接近原生） |
| 大文件读取 (顺序读) | 1,610 MB/s | 629 ~ 662 MB/s | **39% ~ 41%** |
| 4K 随机写 | 73.5k IOPS | 73.7k ~ 78.7k IOPS | **100% ~ 107%** |
| 256 MB 盘内克隆 (`cp --reflink`) | 2.01 ms | **1.93 ms** | **104%**（原生 APFS 写时复制） |

- **外接盘接近跑满**：USB4 移动盘顺序读达原生 **91% ~ 98%**（明文与加密均约 `400~427 MB/s`），256 MB 盘内写时复制仅 **1.93 ms**。
- **非 root 免权同速**：本地非 root、本地 root 与 Docker 三形态全走 `virtio-vsock`，吞吐表现拉齐，非 root 热挂载仅 **1.16 s**。
- **真实架构边界**：差距主要在高频同步建小文件（约 exFAT 的 18% / ext4 的 4%）与 1.6 GB/s 级内置盘单流顺序读（受限于单流约 `650 MB/s` 上限）。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE)。
