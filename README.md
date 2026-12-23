# anymacfs

简体中文 | [English](README.en.md)

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

让 Linux 像插普通 U 盘一样直接安全读写 Mac 硬盘（支持普通盘与加密盘）。后台静默调用苹果原版驱动，安全不伤盘；单文件仅约 18 MB，不含任何苹果版权文件（首次使用自动从苹果官网拉取恢复镜像并本地缓存）。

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
flowchart LR
    A["Linux 应用 (/mnt/apfs)"] <--> B["anymacfs (Rust 宿主机引擎): 纯 Rust FUSE3 + 写回缓存 / 预读池"]
    B <--> C["virtio-vsock 零网络栈: 多路复用二进制 RPC"]
    C <--> D["anymacfs-agent (Rust Guest 代理): 零 GC 并发读写 + 1.9ms 克隆"]
    D <--> E[("苹果原版 APFS + 硬盘: 1-2s 快照秒启 / AES-NI / O_DIRECT")]
```

- **全链路纯 Rust 零 GC 加速**：宿主机 `anymacfs`（纯 Rust FUSE3 写回缓存与预读池）与客体 `anymacfs-agent`（零 GC 并发代理、`clonefile` 盘内克隆与批量目录读取）两端全 Rust 实现，消除运行时停顿与多余拷贝。
- **零网络栈直连 + 多路复用**：Docker、本地 root 与非 root 均默认直走 `virtio-vsock` 配合多路复用二进制 RPC，绕过 TCP/IP 协议栈，普通用户免 `sudo` 同样满速。
- **秒级快照 + 原版硬件加速**：无头 Recovery 仅保留苹果原版磁盘驱动并透传 `AES-NI` 硬件加密加速，配合 `FAST_BOOT` 共享内存快照约 **1.2 ~ 2 秒**热挂载（加密盘约 **1.9 ~ 2.5 秒**），底层 `O_DIRECT` 直通硬盘不占双倍空间。
- **单共享 VM 无限多盘挂载与跨盘 Finder**：单一共享虚拟机预置 16 个多队列 `virtio-blk-pci` 热切槽位（12x512B + 4x4Kn，512B/4Kn 共用统一快照），超出或异构扇区自动级联溢出至 `XHCI / USB Hub`（`usb-storage`）。每块盘拥有独立 Host FUSE3 挂载目录、独立 FileVault 异步解锁、独立繁忙检测与安全弹出，内置多根 Finder 支持跨盘与只读到读写复制（实测 4 盘 `RssAnon 1167.7 MiB`、17 盘溢出同驻 `1309.7 MiB`、热重启 `2.1 s`、2 MiB 跨盘复制 `4 ms`、单盘弹出 `736 ms`）。

## 快速开始

```bash
# 方式一：Linux 桌面（X11 / Wayland）零参数启动，自动打开图形控制台与内置 Finder 文件管理器
# （默认开启 1~2 秒极速启动与 ~/MacDrives 挂载目录；直通裸块设备 /dev/sdX 时可加 sudo）
./dist/anymacfs          # 有桌面会话时启动原生 dist/anymacfs-desktop；加 --browser 强制改用浏览器打开 Web 控制台

# 方式二：Docker 零配置启动，浏览器打开 http://127.0.0.1:8080 即可一键挂载与网页传输文件
docker compose -f docker/docker-compose.yml up
```

**统一 Rust 前端**：Web 与 Linux 桌面端共用 `ui/` 中的纯 Rust `NSH + nsh-wpui`（Metro 风格界面，已取代旧 `webui/` React/pnpm 前端）。`./scripts/build-ui.sh` 产出 `ui/dist-web/`（`nsh package --target web`，嵌入 `dist/anymacfs`）与 `dist/anymacfs-desktop`。恢复终端走 REST PTY 接口：`/api/v1/terminal/{open,input,poll,resize,close}`。

## 实测性能参考

使用统一压测参数（`256 MiB` 顺序、`64 MiB / 8s` 4K 随机、`5000` 小文件，阶段间真实卸载并执行 `POSIX_FADV_DONTNEED` 驱逐页缓存，保证 100% 物理冷读），在同一块硬件上对照 Linux 原生文件系统（`100%` 基准）：

### 1. 外接物理 USB4 移动硬盘（最贴近日常插拔场景）

| 测试项目 | Linux 原生 ext4 / LUKS2 | anymacfs 明文 APFS (本地 / Docker) | anymacfs FileVault 加密 | 相对原生水平 |
|---|---|---|---|---|
| 快照热挂载 | 0.13 s / 0.56 s | **1.26 ~ 2.04 s** *(含原生 4Kn 1.26 s)* | **1.97 ~ 2.30 s** | 1~2 秒级即插即用 |
| 大文件读取 (顺序冷读) | 442 / 441 MiB/s | **430 ~ 435 MiB/s** | **427 ~ 432 MiB/s** | **97% ~ 98.5%**（接近外接盘上限） |
| 大文件写入 (顺序写) | 391 / 406 MiB/s | **224 ~ 262 MiB/s** | **248 ~ 265 MiB/s** | **57% ~ 67%**（加密零降速） |
| 4K 随机写 | 109.5k IOPS (ext4) | **74.6k ~ 80.9k IOPS** | **78.1k ~ 80.8k IOPS** | **68% ~ 74%**（加密零掉速） |
| 4K 随机读 (冷读) | 7.5k / 6.9k IOPS | **20.9k ~ 21.5k IOPS** | **20.7k ~ 21.7k IOPS** | **278% ~ 317%** *(自适应 BDI 避免预读放大)* |
| 5k 小文件 (创建 / 冷遍历 / 热遍历 / 删除) | ext4: 113k / 187k / 694k / - /s | **13.6k~14.2k / 77.3k~85.2k / 520k~601k / 7.9k~8.8k /s** | **13.6k~14.5k / 73.8k~84.8k / 533k~641k / 8.3k~9.0k /s** | 热遍历达原生 **75% ~ 92%**，`stat` 达 **850k~886k /s** |

### 2. 内置高速 PCIe NVMe 镜像（动态 BDI 上限与 APFS 克隆）

| 测试项目 | Linux 原生 btrfs (100%) | anymacfs (本地 / Docker) | 相对原生 |
|---|---|---|---|
| 大文件读取 (顺序读) | 1,610 MiB/s | **853 ~ 931 MiB/s** *(冷读)* / **1,662 MiB/s** *(动态 BDI 升档)* | **53% ~ 58%** *(冷)* / **103%** *(温)* |
| 4K 随机读 (冷读) | 3.3k IOPS | **13.9k ~ 20.3k IOPS** *(顺序读后自动降档)* | **428% ~ 625%** |
| 4K 随机写 | 73.5k IOPS | **73.0k ~ 78.8k IOPS** | **99% ~ 107%** |
| 256 MiB 盘内克隆 (`cp --reflink`) | 2.01 ms | **1.93 ms** | **104%**（原生 APFS 写时复制） |

### 3. 多分区物理移动硬盘日常体验实测（日常热态加速 vs 全冷盘落盘）

测试平台：Intel Core i5-14400 + 外接物理 `NVME USB 3.2` SSD（`uas 5000M`，同盘混分 `exFAT` + 明文 `APFS` + `FileVault` 加密 `APFS`），全量使用不可压缩随机数据；冷盘阶段间彻底卸载并停止 QEMU 以清空全部 4 GiB macOS UBC 与宿主机 `drop_caches=3`，并经 `/sys/block/sdb/stat` 校验 `1 GiB` 冷读物理读盘量为 `1024 ~ 1049 MiB`。

**日常热态 / 加速后体验：**

| 日常场景 | Linux 原生 exFAT | anymacfs 明文 APFS | anymacfs FileVault 加密 | anymacfs exFAT |
|---|---|---|---|---|
| 拷贝 1 GiB 大文件（含 `fsync+sync` 可安全弹出） | 3.24 s (316.4 MiB/s) | **5.81 s (176.3 MiB/s, 56%)** | **6.19 s (165.5 MiB/s, 52%)** | 9.72 s (105.3 MiB/s, 33%) |
| 热态重读 1 GiB（L1 宿主机页缓存） | 8,028 MiB/s (0.13 s) | **5,831 MiB/s (0.18 s, 73%)** | **4,259 MiB/s (0.24 s, 53%)** | **7,143 MiB/s (0.14 s, 89%)** |
| 二级缓存重读 1 GiB（清宿主机缓存，macOS UBC） | — | **372.2 MiB/s (2.75 s)** | **419.1 MiB/s (2.44 s)** | **342.3 MiB/s (2.99 s)** |
| 保存 1000×16KiB 小文件（无全局 `sync`） | 77.2 ms (12.9k/s) | **105.6 ms (9.5k/s, 73%)** | **91.5 ms (10.9k/s, 84%)** | 110.5 ms (9.1k/s, 70%) |
| 热态 `stat` 1000 文件（L1 / L2，0 物理读） | 1.73 ms | **8.64 ms (L2, 116k/s)** | **8.15 ms (L1) / 5.12 ms (L2, 195k/s)** | 9.10 ms (L2, 110k/s) |
| 热态读取 1000×16KiB（L1 / L2，0 物理读） | 5.76 ms | **91.3 ms (L1) / 191.2 ms (L2)** | **67.3 ms (L1) / 169.9 ms (L2)** | 90.9 ms (L1) / 206.9 ms (L2) |
| 删除 1000 小文件（无全局 `sync`） | 3.10 ms | **85.4 ms** | **84.3 ms** | 92.3 ms |

**全冷盘 / 强制落盘体验：**

| 场景 | Linux 原生 exFAT | anymacfs 明文 APFS | anymacfs FileVault 加密 | anymacfs exFAT |
|---|---|---|---|---|
| 1 GiB 全冷盘顺序读（物理读 `1024~1049 MiB`） | 321.8 MiB/s (3.75 s) | **294.3 MiB/s (3.85 s, 91%)** | **292.2 MiB/s (3.99 s, 91%)** | 276.1 MiB/s (4.23 s, 86%) |
| 1 GiB 强制落盘顺序写（`end_fsync=1`） | 322.7 MiB/s (3.75 s) | **113.9 MiB/s (9.49 s, 35%)** | **116.5 MiB/s (9.24 s, 36%)** | 89.2 MiB/s (11.99 s, 28%) |
| 1000×16KiB 创建落盘（`+fsync+sync`） | 0.291 s (3.4k/s) | **0.435 s (2.3k/s, 67%)** | **0.467 s (2.1k/s, 62%)** | 1.370 s (0.7k/s, 21%) |
| 1000 文件全冷盘 `stat` / 读取 / 落盘删 | 5.9 ms / 0.282 s / 123 ms | **33.0 ms / 0.719 s / 355 ms** | **25.8 ms / 0.910 s / 282 ms** | 50.0 ms / 0.555 s / 235 ms |
| 全冷盘随机 4K 读（QD1 / QD32，互不重叠冷块） | 5.3k / 33.1k IOPS | **2.5k / 14.5k IOPS** | **2.9k / 22.4k IOPS** | 2.4k / 3.6k IOPS |

> 说明：在 AES-NI 硬件加速下，FileVault 加密卷与明文卷冷读及日常交互几乎无差距；APFS 强制落盘大文件写实测触发 2× 底层写放大（`2048 MiB`）；同盘非苹果 `exFAT` 分区如需极限并发读写，建议直接用 Linux 原生内核挂载。

- **外接盘接近跑满**：USB4 移动盘物理冷读达原生 **97% ~ 98.5%**（明文与加密均约 `427~435 MiB/s`），4K 随机读达 **20.7k ~ 21.7k IOPS**，256 MiB 盘内写时复制仅 **1.93 ms**。
- **零权同速与低内存**：本地非 root、本地 root 与 Docker 三形态全走 8 通道 `virtio-vsock`，原生 `4Kn` 硬盘同样支持 **1.26 s** 快照秒启；流式读写期间 QEMU 私有匿名内存稳定在 **~0.9 ~ 1.1 GiB**。
- **严苛稳定性验证**：完整 6 轮调优过程、已排除的死胡同与 5 轮累计 **256 万次** 16 线程混沌并发零错误验证记录，详见 [工程演进与基准记录](docs/engineering-history.md)。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE)。
