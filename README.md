# anymacfs

简体中文 | [English](README.en.md)

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

在 Linux 电脑上插上 Mac 移动硬盘（APFS / HFS+，包括 FileVault 加密盘），原本无法正常读写。`anymacfs` 在后台静默运行一个精简版苹果官方恢复系统，直接调用**苹果原版系统驱动**安全读写硬盘，并把它映射成 Linux 里的一个普通文件夹，像插普通 U 盘一样即插即用。

---

## 为什么用 anymacfs

- **苹果原版驱动，安全不伤盘**：不依赖第三方逆向猜测的驱动，完整支持 APFS / HFS+、FileVault 密码或密钥解锁、多分区以及完整的文件权限和属性。
- **两种使用方式，开箱即用**：提供 **约 16 MB 单文件本地版**（适合个人桌面，自带网页操作台）与 **约 90 MB Docker 版**（适合服务器和 NAS，不污染系统环境）。
- **秒识盘、快启动、安全弹出**：无需启动后台虚拟机即可秒级扫出 Mac 硬盘；开启快照加速后约 15 秒即可挂好；退出时自动把数据写入硬盘并安全弹出，拔盘不丢文件。
- **合规无版权风险**：项目源码与安装包本身不包含任何苹果专有系统文件。首次运行时，程序会自动从苹果官方服务器下载恢复镜像并保存到你本地的缓存目录，后续直接复用。

---

## 工作原理

```mermaid
flowchart TB
    subgraph Host["你的 Linux 电脑"]
        User["文件管理器 / 命令行 / 浏览器网页控制台"]
        Folder["映射出的普通本地文件夹 (/mnt/apfs)"]
        App["anymacfs 管家程序 (找盘 / 网页管理 / 转发读写 / 快照加速)"]
        User <--> Folder
        User -.-> App
        Folder <--> App
    end

    Channel["内部高速通道 (本地直连，免手动配置)"]

    subgraph VM["后台微型苹果恢复系统 (无界面 / 自动启停)"]
        Helper["内置助手 (解锁加密盘 / 执行读写)"]
        AppleFS["苹果原版系统与 APFS / HFS+ 官方驱动"]
        Helper <--> AppleFS
    end

    Disk[("Mac 移动硬盘 (/dev/sdX) 或磁盘镜像文件")]

    App <--> Channel
    Channel <--> Helper
    AppleFS <--> Disk
```

你在 Linux 文件夹里进行的每次复制、修改和保存，都会由 `anymacfs` 经高速通道转交给后台的苹果官方驱动落到硬盘上；硬盘数据只写一次，不占用双倍磁盘空间，拔盘前自动完成同步。

---

## 3 步快速上手

### 准备条件

- 一台开启了硬件虚拟化（`/dev/kvm`）的 Linux（x86_64）电脑。
- 如需直接挂载物理移动硬盘或开启满速网络模式，需要 `sudo` 权限（或在 Docker 中授予基础权限）。

### 方式一：单文件本地版（推荐个人使用）

> 小提示：`--cache-dir` 等全局选项需要写在子命令（如 `list`、`mount`、`web`）后面。

```bash
# 第 1 步：快速扫描电脑上连接的 Mac 硬盘
./dist/anymacfs list

# 第 2 步：启动网页控制台（推荐），打开浏览器 http://127.0.0.1:8080 即可点鼠标挂载、解锁与弹出
sudo FAST_BOOT=true ./dist/anymacfs web --bind 127.0.0.1 --port 8080
```

如果你习惯纯命令行操作，也可以直接挂载和弹出：

```bash
# 挂载未加密的 Mac 硬盘（开启快照加速）
sudo ./dist/anymacfs mount --fast-boot /dev/sdX /mnt/apfs

# 挂载 FileVault 加密硬盘（配合密钥文件）
sudo ./dist/anymacfs mount --fast-boot --key-file ./fv.keyfile /dev/sdX /mnt/apfs

# 用完后安全弹出硬盘
sudo ./dist/anymacfs unmount /mnt/apfs
```

### 方式二：Docker Compose（推荐服务器 / NAS）

使用仓库自带的 [docker/docker-compose.yml](docker/docker-compose.yml) 一键拉起：

```bash
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

---

## 初级版本（v0.1）实测速度参考

为了直观评估性能表现，我们在同一台 Linux 电脑的 NVMe 固态硬盘（Lexar 2TB）上，对比了**直接使用 Linux 本机硬盘（视为 100%）**与 `anymacfs` 挂载 4 GB 未加密 / FileVault 加密 APFS 镜像的实际耗时与速度。

> 说明：以下为 **v0.1 初级版本基线数据**（后续版本正在通过直通通道与并发流水线持续提速）。

### 表 1：体积与等待时间

| 对比项目 | Docker 版（满速通道） | 本地非 Root 版（免密码模式） | 本地 Root 版（满速通道） |
|---|---|---|---|
| 安装包体积 | 89.6 MB 镜像 | 16.1 MB 单文件 | 16.1 MB 单文件 |
| 扫出 Mac 硬盘（首次 / 再次） | 2772 / 565 ms | 37 / 2.3 ms | 5.2 / 3.0 ms |
| 首次冷启动挂载 | 85.0 秒 | 234.4 秒 | 82.8 秒 |
| 开启快照后再次挂载 | 18.8 秒 | 15.4 秒 | 15.8 秒 |
| 用完安全弹出 | 6.1 秒 | 1.9 秒 | 2.0 秒 |

### 表 2：读写速度与性能保留比例（以 Linux 本机硬盘为 100%）

| 日常使用场景 | Linux 本机硬盘 (100%) | 本地 Root 版 | Docker 版 | 本地非 Root 版 |
|---|---|---|---|---|
| 大文件写入（1M 顺序写） | 236 MB/s * | 223 MB/s (95%) / 加密 155 (66%) | 226 MB/s (96%) / 加密 235 (100%) | 129 MB/s (55%) / 加密 73 (31%) |
| 大文件读取（1M 冷读） | 1267 MB/s | 485 MB/s (38%) / 加密 250 (20%) | 298 MB/s (24%) / 加密 273 (22%) | 98 MB/s (8%) / 加密 129 (10%) |
| 零碎随机写（4K 小块） | 26,065 次/秒 | 6,832 (26%) / 加密 7,607 (29%) | 8,823 (34%) / 加密 8,377 (32%) | 6,566 (25%) / 加密 6,291 (24%) |
| 零碎随机读（4K 冷读） | 18,700 次/秒 | 5,008 (27%) / 加密 4,326 (23%) | 4,533 (24%) / 加密 3,753 (20%) | 3,805 (20%) / 加密 4,214 (23%) |
| 批量新建 5000 个小文件 | 3,444 个/秒 | 1,096 个/秒 (32%) | 1,120 个/秒 (33%) | 353 个/秒 (10%) |
| 重复浏览 5000 个文件目录 | 19 ms | 57 ms | 41 ms | 54 ms |

> \* 本机硬盘补测期间后台有多个虚拟机并发运行，本机写入基线（`236 MB/s`）偏保守，空载时上限更高。加密盘相比未加密盘在随机读写和新建小文件上基本无额外变慢，仅大文件读取约慢 10% ~ 48%。

### 怎么选最省心

- **导几十 GB 视频素材 / 整盘备份**：选 **本地 Root 版** 或 **Docker 版**，开启满速通道后可发挥本机 NVMe 硬盘约 **25% ~ 38%** 的综合实力，大文件读取可达约 `485 MB/s`。
- **日常临时拷贝照片文档 / 不想输 `sudo` 密码**：选 **本地非 Root 版**，稳定在 `100 MB/s` 左右，免配网络、弹出只要 2 秒。

---

## 常见问题

1. **用它读写 Mac 硬盘安全吗，会不会损坏数据？**
   后台实际运行的是苹果官方自己的系统和 APFS / HFS+ 驱动，不是民间逆向猜测的实现；退出或按 `Ctrl+C` 时会自动完成数据刷盘和磁盘弹出。
2. **项目带了苹果系统文件吗，有没有版权问题？**
   不带任何苹果专有文件。第一次使用时直接从苹果官方服务器下载系统恢复镜像到你本地缓存目录，不随项目分发。
3. **占用内存里的虚拟盘或双倍硬盘空间吗？**
   不占双倍空间。Linux 里看到的挂载文件夹只是映射窗口，所有文件最终只写入目标 Mac 硬盘或镜像本身。

---

<details>
<summary>开发者项目结构（点击展开）</summary>

| 模块路径 | 职责 |
|---|---|
| `crates/anymacfs` | Linux 主控 CLI、硬盘识别与安全锁、虚拟机生命周期托管、FUSE3 客户端与内置 WebUI |
| `crates/anymacfs-agent` | 运行在 macOS 恢复环境中的代理程序，负责解锁卷、挂载管理与高速文件读写 |
| `crates/anymacfs-proto` | 宿主机与恢复系统之间共享的二进制通信协议定义 |
| `crates/anymacfs-dmg` | 苹果官方恢复镜像拉取、校验、原地补丁与引导镜像构建 |

</details>

## 开源协议

本项目基于 Apache License 2.0 开源，详见 [LICENSE](LICENSE)。
