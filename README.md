# anymacfs

简体中文 | [English](README.en.md)

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

让 Linux 像插普通 U 盘一样直接安全读写 Mac 硬盘（支持普通 Mac 盘与加密盘）。后台静默调用苹果原版系统驱动，安全不伤盘；单文件安装包仅约 16 MB，不含任何苹果版权文件（首次使用时自动从苹果官网拉取恢复镜像并本地缓存）。

## 工作原理

```mermaid
flowchart TB
    User["你的 Linux 电脑 (文件管理器 / 网页控制台)"]
    Folder["普通本地文件夹 (/mnt/apfs)"]
    App["anymacfs (找盘 / 网页界面 / 转发读写)"]
    VM["后台无界面苹果原版系统 (官方磁盘驱动)"]
    Disk[("Mac 移动硬盘或磁盘镜像")]

    User <--> Folder
    User -.-> App
    Folder <--> App
    App <--> VM
    VM <--> Disk
```

所有读写都会直接交给苹果原版驱动落到目标硬盘，不占用双倍磁盘空间，退出时自动刷盘并安全弹出。

## 快速开始

**本地单文件（带网页操作台）：**

```bash
# 启动网页控制台，浏览器访问 http://127.0.0.1:8080 即可点选挂载、解锁与弹出
sudo FAST_BOOT=true ./dist/anymacfs web --port 8080
```

**Docker 一键启动：**

```bash
TARGET=/dev/sdb HOST_MOUNT_POINT=/mnt/apfs FAST_BOOT=true docker compose -f docker/docker-compose.yml up
```

## 初级版本（v0.1）速度参考

在同一块固态硬盘上，对比直接使用 Linux 本机硬盘与 `anymacfs` 初级版本（v0.1）的实际体验：

| 体验项目 | Linux 本机硬盘 | 满速版 (Root / Docker) | 免密码版 (非 Root) |
|---|---|---|---|
| 拷大文件写入 | 236 MB/s * | 约 223~226 MB/s (加密 155~235) | 129 MB/s (加密 73) |
| 拷大文件读取 | 1267 MB/s | 约 298~485 MB/s (加密 250~273) | 98 MB/s (加密 129) |
| 批量建小文件 | 3,444 个/秒 | 约 1,100 个/秒 | 353 个/秒 |
| 开启快照后挂载 | - | 约 16~19 秒 | 约 15 秒 |
| 安全弹出耗时 | - | 约 2~6 秒 | 约 2 秒 |

> \* 本机写入基线测于多任务并发期间，空载会更高；v0.1 满速版整体约发挥本机硬盘 3 成左右实力，新版本持续提速中。

## 开源协议

Apache License 2.0，详见 [LICENSE](LICENSE)。
