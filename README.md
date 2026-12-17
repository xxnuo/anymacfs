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
        Fuse["FUSE3 客户端 (写回缓存 / 热目录直命中)"]
        App <--> Fuse
    end

    Link["高速跨 VM 通道 (virtio-vsock / vhost-net + 多路复用二进制 RPC)"]

    subgraph Guest["无头 macOS Recovery (QEMU/KVM + AES-NI 硬件加速)"]
        Agent["anymacfs-agent (并发文件代理 / 加密卷解锁)"]
        Apfs["Apple 原版 APFS / HFS+ 驱动 (无桌面干扰)"]
        Agent <--> Apfs
    end

    Disk[("Mac 移动硬盘或镜像 (O_DIRECT 直通)")]

    Fuse <--> Link
    Link <--> Agent
    Apfs <--> Disk
```

- **高速传输与缓存**：自动择优 `virtio-vsock`、`vhost-net` 或免特权通道，配合多路复用二进制 RPC 与 FUSE3 本地缓存，减少跨 VM 往返。
- **原版驱动 + 硬件加速**：无头 Recovery 仅保留苹果原版磁盘驱动并透传硬件加密加速（AES-NI），配合 `FAST_BOOT` 快照约 15 秒热恢复。
- **零双缓存直通**：底层 `O_DIRECT` 直通目标硬盘，不占双倍空间，退出自动刷盘安全弹出。

## 快速开始

```bash
# 方式一：本地单文件启动网页控制台，浏览器打开 http://127.0.0.1:8080 即可挂载、解锁与弹出
sudo FAST_BOOT=true ./dist/anymacfs web --port 8080

# 方式二：Docker 一键挂载
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

## 初级版（v0.1）速度速览

在同一块固态硬盘上，对比直接使用 Linux 本机硬盘与 `anymacfs` v0.1 的实际表现：

| 体验项目 | Linux 本机硬盘 | 满速版 (Root / Docker) | 免密码版 (非 Root) |
|---|---|---|---|
| 拷大文件写入 | 236 MB/s * | 约 223~226 MB/s | 129 MB/s |
| 拷大文件读取 | 1267 MB/s | 约 298~485 MB/s | 98 MB/s |
| 批量建小文件 | 3,444 个/秒 | 约 1,100 个/秒 | 353 个/秒 |
| 挂载 / 安全弹出 | - | 约 16~19 秒 / 2~6 秒 | 约 15 秒 / 2 秒 |

> \* 本机写入基线测于多任务并发期间，空载会更高；v0.1 满速版整体约发挥本机固态硬盘 3 成左右实力（加密盘随机读写几乎无额外损耗），新版本持续提速中。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE)。
