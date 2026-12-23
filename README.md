# anymacfs

简体中文 | [English](README.en.md)

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

让 Linux 像插普通 U 盘一样直接安全读写 Mac 硬盘（支持普通盘与加密盘）。后台静默调用苹果原版驱动，安全不伤盘；单文件仅约 18 MB，不含任何苹果版权文件（首次使用自动从苹果官网拉取恢复镜像并本地缓存）。

## 对比其他方案

| 方案 | 支持格式 | 读写能力 | 加密盘 (FileVault) | 写盘安全性 | 费用与开源 | 上手与维护 |
|---|---|---|---|---|---|---|
| **anymacfs（本方案）** | APFS / HFS+ / exFAT / FAT32 / ISO9660 / UDF | 完整读写（光盘与 DMG 只读） | 原生支持 | 苹果原版驱动，可靠不伤盘 | 免费开源 | 单文件 / Docker 开箱即用，自带网页控制台，不挑内核 |
| **apfs-fuse** | 仅 APFS | 仅只读（不能写） | 仅只读 | 只读不改数据 | 免费开源 | 需自行安装或编译，无法写入 |
| **linux-apfs-rw** | 仅 APFS | 实验性写入 | 不支持完整加密写 | 逆向驱动，写盘有损盘风险 | 免费开源 | 需编译内核模块，升级内核易失效 |
| **商业闭源驱动（如 Paragon）** | APFS / HFS+（通常分售） | 完整读写 | 受限 / 部分不支持 | 第三方闭源驱动 | 付费闭源 | 依赖内核模块，新 Linux 内核适配滞后 |
| **Linux 自带（hfsplus）** | 仅老旧 HFS+ | 开日志时默认只读 | 不支持 | 仅限老格式 | 系统自带 | 免安装，但完全不识别现代 APFS 硬盘 |

> 一句话总结：想在 Linux 上免费、安全、开箱即用地完整读写现代 Mac 硬盘（尤其是 APFS 与 FileVault 加密盘），anymacfs 直接调用苹果原版驱动，既避免逆向写盘风险，也不用折腾 Linux 内核模块。

## 架构与高性能设计

```mermaid
flowchart LR
    A["Linux 应用 (/mnt/apfs)"] <--> B["anymacfs (Rust 宿主机引擎): 纯 Rust FUSE3 + 写回缓存 / 预读池"]
    B <--> C["virtio-vsock 零网络栈: 多路复用二进制 RPC"]
    C <--> D["anymacfs-agent (Rust Guest 代理): 零 GC 并发读写 + 1.9ms 克隆"]
    D <--> E[("苹果原版 APFS + 硬盘: 1-2s 快照秒启 / AES-NI / O_DIRECT")]
```

- **全链路纯 Rust 零 GC 加速**：宿主机 `anymacfs`（纯 Rust FUSE3 写回缓存与预读池）与客体 `anymacfs-agent`（零 GC 并发代理、`clonefile` 盘内克隆与批量目录读取）两端全 Rust 实现，消除运行时停顿与多余拷贝。
- **零网络栈直连 + 多路复用**：Docker、本地 root 与非 root 均默认直走 `virtio-vsock` 配合多路复用二进制 RPC，绕过 TCP/IP 协议栈，普通用户免 `sudo` 同样满速。
- **秒级快照 + 原版硬件加速**：无头 Recovery 仅保留苹果原版磁盘驱动并透传 `AES-NI` 硬件加密加速，配合 `FAST_BOOT` 共享内存快照约 **1.2 ~ 2 秒**热挂载（加密盘约 **1.9 ~ 2.5 秒**），底层 `O_DIRECT` 直通硬盘不占双倍空间。
- **单共享 VM 无限多盘挂载**：单一共享虚拟机预置 16 个多队列 `virtio-blk-pci` 热切槽位（12x512B + 4x4Kn，512B/4Kn 共用统一快照），超出或异构扇区自动级联溢出至 `XHCI / USB Hub`（`usb-storage`）。每块盘拥有独立 Host FUSE3 挂载目录、独立 FileVault 异步解锁、独立繁忙检测与安全弹出（实测 4 盘 `RssAnon 1167.7 MiB`、17 盘溢出同驻 `1309.7 MiB`、热重启 `2.1 s`、单盘弹出 `736 ms`）。

## 快速开始

```bash
# 方式一：Linux 桌面（X11 / Wayland）零参数启动，自动打开图形控制台
# （默认开启 1~2 秒极速启动与 ~/MacDrives 挂载目录；直通裸块设备 /dev/sdX 时可加 sudo）
./dist/anymacfs

# 方式二：Docker 零配置启动，浏览器打开 http://127.0.0.1:8080 即可一键挂载与管理磁盘
docker compose -f docker/docker-compose.yml up
```

**统一 Rust 前端**：Web 与 Linux 桌面端共用 `ui/` 中的纯 Rust `NSH + nsh-wpui`（Metro 风格界面，已取代旧 `webui/` React/pnpm 前端）。`./scripts/build-ui.sh` 产出 `ui/dist-web/`（`nsh package --target web`，嵌入 `dist/anymacfs`）与 `dist/anymacfs-desktop`。

## 支持格式

- **镜像格式（QEMU 10.2.4 实测支持）**：`RAW`（`.img` / `.raw` / `.bin` / `.dd`）、`QCOW2`（无压缩 / `zlib` / `zstd`）、`DMG`（`zlib` / `bzip2` / 未压缩 `UDRW`，强制只读）、`VMDK`（sparse / `monolithicFlat` 可读写，`streamOptimized` 只读）、`VHDX`、`VHD`（`VPC` dynamic / fixed）、`ISO` / `CDR`（强制只读）。
- **文件系统（macOS Sequoia 15.6.1 Recovery 实测）**：`APFS`（含 FileVault 加密卷）、`HFS+`、`exFAT`、`FAT32`、`ISO9660`（`cd9660`，只读）、`UDF`（只读）。
- **当前限制**：Sequoia 15.6.1 Recovery 中缺失 `mount_ntfs`，暂不支持 NTFS 挂载；加密 / `LZFSE` / `LZMA` / `ADC` DMG、`QCOW2`（LUKS / AES）、`VDI`、`Parallels`、`QED`、`Bochs` 及 `sparsebundle` 暂不支持。

## 实测性能参考

在同一块外接物理 SSD 上对比 Linux 原生读写：**大文件读取基本追平原生**（全冷盘达原生的 **91%**，日常二次打开命中缓存可达 **4~6 GiB/s**）；**日常小文件交互流畅，且 FileVault 加密卷在 AES-NI 硬件加速下几乎无额外掉速**（保存/删除 1000 个小文件仅约 0.1 秒，浏览目录毫秒级）。主要差距在**大文件持续写入**（日常拷贝含落盘约原生的 **52%~56%**）和**首次冷盘批量读小文件**（亚秒级，二次访问即回落到毫秒级）。

| 日常场景 | Linux 原生 | anymacfs 明文 APFS | anymacfs FileVault 加密 |
|---|---|---|---|
| 1 GiB 大文件冷读（刚插盘首次读） | 322 MiB/s (3.75 s) | **294 MiB/s (3.85 s, 91%)** | **292 MiB/s (3.99 s, 91%)** |
| 1 GiB 大文件热读（二次打开/缓存） | 8.0 GiB/s (0.13 s) | **5.8 GiB/s (0.18 s)** | **4.3 GiB/s (0.24 s)** |
| 1 GiB 大文件拷贝（含落盘可安全弹出） | 316 MiB/s (3.24 s) | **176 MiB/s (5.81 s, 56%)** | **166 MiB/s (6.19 s, 52%)** |
| 保存 1000 个小文件（16 KiB/个） | 77 ms | **106 ms** | **92 ms** |
| 浏览 1000 文件目录（冷盘 / 热态） | 5.9 ms / 1.7 ms | **33 ms / 8.6 ms** | **26 ms / 5.1 ms** |
| 读取 1000 个小文件（冷盘 / 热态） | 0.28 s / 5.8 ms | **0.72 s / 91 ms** | **0.91 s / 67 ms** |
| 删除 1000 个小文件 | 3.1 ms | **85 ms** | **84 ms** |

> 测试环境：Intel Core i5-14400 + 同一块外接 `NVME USB 3.2`（5 Gbps）物理移动硬盘，全量不可压缩随机数据；冷盘项均经彻底卸载并关闭虚拟机清空全部缓存后实测。同盘非苹果 `exFAT` 分区如需极限读写，建议直接用 Linux 原生挂载。完整压测数据与工程演进记录见 [docs/engineering-history.md](docs/engineering-history.md)。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE)。
