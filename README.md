# anymacfs

简体中文 | [English](README.en.md)

> A lightweight Rust tool for plug-and-play, full R/W mounting of APFS and any macOS-supported filesystem via microVM using macOS built-in support.

让 Linux 像插普通 U 盘一样直接安全读写 Mac 硬盘（支持普通盘与加密盘）。后台静默调用苹果原版驱动，安全不伤盘；单文件仅约 16 MB，不含任何苹果版权文件（首次使用自动从苹果官网拉取恢复镜像并本地缓存）。

## 对比其他方案

| 方案 | 完整读写与加密盘 | 数据安全性 | 体积与部署 | 易用性 |
|---|---|---|---|---|
| **anymacfs（本方案）** | 完整读写 + 原生支持 FileVault | 苹果原版驱动，安全可靠 | 单文件 ~16 MB（自动缓存官方恢复包） | 开箱即用、自带网页操作台、直接变本地文件夹 |
| 开源逆向驱动（`apfs-fuse` / `linux-apfs-rw`） | 仅只读，或写盘/加密盘支持受限 | 民间逆向实现，写盘有损坏风险 | 轻量，但需随内核编译维护 | 新内核易失效，折腾成本高 |
| 商业闭源驱动（如 Paragon） | 支持较好，但付费闭源 | 闭源第三方实现 | 依赖内核模块 | 付费授权，Linux 新内核适配慢 |
| 完整 macOS 虚拟机（如 Docker-OSX） | 支持 | 苹果原版驱动 | 需安装 30~60 GB 完整桌面系统 | 安装繁琐，无法直接当本地文件夹用 |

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

所有读写直接交给苹果原版驱动落到目标硬盘，不占双倍磁盘空间，退出自动刷盘并安全弹出。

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
