# anymacfs 工程落地方案

> **历史归档提示**：本文档为项目早期 M1–M4 初版架构设计与落地方案归档，仅作历史背景参考。现行跨平台架构（Linux FUSE3 + Windows WinFsp、特权守护服务 + 非特权 UI、双引擎与最新能力）及工程基准请参见 [README.md](../README.md) 与 [docs/engineering-history.md](engineering-history.md)。

## 1. 项目定位与核心目标

`anymacfs` 是一个面向 Linux x86_64 宿主机的开源容器化 APFS（及 HFS+）读写挂载工具，核心目标如下：

1. **原版驱动与完整特性**：利用 QEMU/KVM 运行极简无头 macOS Recovery（Apple 原版 XNU 内核 + 原版 APFS 驱动 + 原生 `diskutil`），完整支持未加密及 FileVault 加密 APFS 移动硬盘的读写、多卷 Container、POSIX 权限、符号链接、硬链接与扩展属性（`xattr`）。
2. **Docker 开箱即用（傻瓜式体验）**：宿主机仅需具备 Docker 与 `/dev/kvm`，无需安装 QEMU、Rust 工具链、macOS SDK 或 FUSE 用户态组件；一条命令即可完成找盘、解密、挂载到宿主机指定目录以及安全弹出。
3. **全链路超高性能优化**：抛弃低效的 `ide-hd`、QEMU SLIRP、JSON 文件传输与默认低配置 FUSE 参数，在块设备直通、CPU 指令集透传、Guest 数据面、容器私有 `TAP + vhost-net`、定长二进制零拷贝 RPC、Linux FUSE3 写回缓存与多核异步环路 6 个环节拉满吞吐与 IOPS。
4. **Apple EULA 100% 合规**：Docker 镜像体积控制在 200 MB 以内，**不包含任何 Apple 专有磁盘或系统文件**；首次运行时由程序在用户本地缓存目录直接从 Apple 官方服务器（`osrecovery.apple.com` / `oscdn.apple.com`）拉取 `BaseSystem.dmg` 并原地改造，缓存持久化复用。

---

## 2. 参考项目调研与复用策略

项目在 `thirdparty/` 下克隆了四个核心参考仓库，各模块复用与规避策略如下：

| 参考仓库 | 关键源码位置 | 复用部分 | 规避 / 改进部分 |
|---|---|---|---|
| **nohajc/anylinuxfs** | `anylinuxfs/src/{cli.rs, cmd_mount.rs, diskutil/linux.rs, devinfo.rs}`、`vmproxy/src/main.rs` | 1. CLI 子命令与交互心智（`list`/`mount`/`unmount`/`status`/`log`/`shell`/`stop`）<br>2. 块设备预检、加密盘密码/keyfile 交互规范、后台生命周期托管<br>3. 严格逆序安全卸载与残留挂载强制清理防挂死机制 | 1. `anylinuxfs` 依赖 `libkrun` 运行 Linux/FreeBSD microVM，无法引导 macOS，改用 QEMU/KVM + OpenCore<br>2. 不走 NFSv3 + `rpcbind`，避免容器端口冲突、`xattr` 缺失与内核 NFS 客户端 `D` 状态卡死风险 |
| **dockur/macos** | `src/install.sh`、`src/boot.sh`、`src/cpu.sh`、`src/display.sh`、`src/install/recovery/patch.py`、`assets/config.plist` | 1. 纯 HTTP 访问 Apple Recovery API 及各代 macOS Board ID 映射表<br>2. 纯用户态 `truncate + sfdisk + mformat + mcopy` 构建 256 MB OpenCore `boot.img`（免 loop 设备与特权构建）<br>3. **`patch.py` 原地等长修改 `BaseSystem.dmg`（UDIF `koly`/`blkx` zlib 块）**：将 `/usr/libexec/recoveryosd` 替换为 `/private/etc/rc.cdrom.sh`，直接通过 `virtio-9p` 挂载执行宿主机注入脚本<br>4. `-display none -vga none` 纯无头与 `Skylake-Client-v4` CPU 配置 | 1. `dockur/macos` 的目标是装入 32–64 GB 完整桌面 macOS（含 `startosinstall`、noVNC、audio），我们彻底砍掉安装阶段与桌面栈，直接驻留 ~800 MB 的 `BaseSystem.dmg` 内存运行时 |
| **kholia/OSX-KVM** | `OpenCore-Boot.sh`、`boot-macOS-headless.sh`、`OpenCore/EFI/OC/Kexts/` | 1. 现代 macOS（Sonoma 14 / Sequoia 15）CPU 参数与 `kvm.ignore_msrs` 检测提示<br>2. OpenCore 最小可用 Kext 组合（`Lilu`、`VirtualSMC`、`AppleMCEReporterDisabler`、`VMHide`、`CryptexFixup`）与 `virtio-net-pci` 实战验证 | 1. 不复用 `opencore-image-ng.sh` 的 `guestfish` 重型构盘方案<br>2. 不使用低性能的 `ich9-ahci` (`ide-hd`) 作为数据盘控制器 |
| **sickcodes/Docker-OSX** | `Dockerfile`、`Dockerfile.naked-auto` | 1. 借鉴 `NOPICKER` 与命令行透传块设备思路 | 1. 坚决规避其 Arch + `Xvfb :99` 假无头方案、10+ GB `libguestfs` 依赖及循环 `sshpass` 启动逻辑 |

### 核心机制验证结论
- `BaseSystem.dmg` 内置原版 XNU、APFS、`diskutil`、`/sbin/mount_9p` 与 `AppleVirtIO`（`virtio-net-pci`、`virtio-blk-pci`、`virtio-9p-pci`），但不含完整版 `/sbin/nfsd` 与 `/usr/sbin/sshd`。
- 因此，通过 `patch.py` 同款机制跳过 `recoveryosd` 后，经 `virtio-9p-pci` 直接在 Recovery 中拉起单文件自包含的 `anymacfs-agent`，即可实现 **~1 GB 极小底座 + 零图形界面 + 原版 APFS 驱动 + 实时升级 Agent 无需重打包 DMG**。

---

## 3. 总体架构与技术栈选型

### 3.1 系统数据面与控制面拓扑

```text
+-----------------------------------------------------------------------------------+
| Linux Host                                                                        |
|   用户 / 应用程序  <──>  /mnt/apfs  (Docker bind mount: :rshared, 纯内核传播零拷贝)   |
+-----------------------------------------▲-----------------------------------------+
                                          │ 第 6 跳: 内核挂载传播 (:rshared)
+-----------------------------------------┴-----------------------------------------+
| Docker Container (--device /dev/kvm --device /dev/fuse --device /dev/net/tun)     |
|                                                                                   |
|  [anymacfs (Host/Container Orchestrator, Rust)]                                   |
|    ├── 1. 磁盘预检与独占加锁 (sysfs + GPT GUID + flock)                              |
|    ├── 2. 缓存初始化 (/cache: Apple BaseSystem.dmg 原地补丁 + OpenCore boot.img)   |
|    ├── 3. QEMU 进程 & QMP 生命周期托管 (冷启动 / FAST_BOOT=1 热快照)                  |
|    ├── 4. virtio-9p 只读目录映射 (/run/anymacfs-9p -> launch.sh + anymacfs-agent)   |
|    ├── 5. 控制面客户端 (加密鉴权 Token -> list/unlock/mount/unmount/eject/shutdown)  |
|    └── 6. 第 5 跳: Linux FUSE3 客户端 (WritebackCache + Splice + ReaddirPlus)       |
|             ▲                                                                     |
|             │ 第 4 跳: 容器私有 TAP + vhost-net 多队列 (10.99.0.1 <-> 10.99.0.2)     |
|             │         MTU=9000 + 4~8条 TCP 连接池 + 24B定长二进制帧协议               |
|             ▼                                                                     |
|  [QEMU/KVM Micro-macOS (x86_64, -display none -vga none, 4 vCPU, 4 GB RAM)]      |
|    ├── OVMF + OpenCore (boot.img, 256MB, ShowPicker=false)                        |
|    ├── BaseSystem.dmg (Sequoia 15 / Sonoma 14, readonly, 原地 patch 跳过 UI)        |
|    ├── virtio-9p-pci (tag=anymacfs) -> /Volumes/anymacfs/                         |
|    ├── [anymacfs-agent (Rust, x86_64-apple-darwin)]                               |
|    │     ├── 静态配 IP (en0=10.99.0.2) + 内核 sysctl 调优                           |
|    │     ├── diskutil apfs list/unlock/mount/unmount/eject                        |
|    │     └── 第 3 跳: 无锁 FD LRU 池 + pread/pwrite + ReaddirPlus 打包               |
|    └── 第 2 跳: KVM Skylake-Client-v4 (+aes,+avx2,+invtsc) + 原版 APFS.kext         |
+-----------------------------------------▲-----------------------------------------+
                                          │ 第 1 跳: nvme / virtio-blk-pci (iothread, cache=none, io_uring)
+-----------------------------------------┴-----------------------------------------+
| 物理 APFS 移动硬盘 (/dev/sdX -> /dev/target) 或 磁盘镜像 (.img/.raw/.qcow2)          |
+-----------------------------------------------------------------------------------+
```

### 3.2 技术栈选择：全 Rust Cargo Workspace

| 组件 | 选型 | 说明 |
|---|---|---|
| **容器主控 & FUSE3 端 (`anymacfs`)** | **Rust** | 原生控制 Linux 系统调用（`flock`、`ioctl` 扇区探测、`netlink`/`tuntap` 配置）、`fuser` / `fuse3`（支持 `WritebackCache`、零拷贝 `splice`、`ReaddirPlus` 与多线程异步消费 `/dev/fuse`）、`tokio` 异步多路复用与 QMP 客户端 |
| **macOS Guest 代理 (`anymacfs-agent`)** | **Rust (`x86_64-apple-darwin`)** | 热路径无 GC 停顿、确定性微秒级延迟、极低常驻内存；直接调用 `libc::pread`/`pwrite`/`getdirentries`/`fgetxattr`/`fsetxattr` 与 `diskutil` |
| **交叉编译方案** | **`cargo-zigbuild` + macOS SDK `.tbd` stub** | Docker 多阶段构建期在 Linux 上纯用户态交叉编译出标准 Mach-O x86_64 二进制，无需 macOS 宿主机；使用 `rcodesign` / `ldid` 进行 ad-hoc 签名 |
| **共享协议 & DMG 处理 (`anymacfs-proto`, `anymacfs-dmg`)** | **Rust** | 宿主机与 Guest 共享同一套强类型 24B 帧协议定义；原生 `flate2` + `plist` 实现 Apple Recovery 下载、chunklist 校验与 UDIF DMG 原地补丁，运行镜像无需 Python |

---

## 4. 全链路 6 跳极致性能优化方案

### 第 1 跳：物理盘 -> QEMU 块设备层（消灭模拟开销与双缓存）
- **控制器选择（实测择优）**：
  - 优先评估 `nvme`（`-drive id=target,if=none,file=/dev/target,format=raw,cache=none,aio=io_uring,discard=unmap,detect-zeroes=unmap -device nvme,drive=target,serial=ANYMACFS01`），macOS 原生 `IONVMeFamily` 驱动对 NVMe 多队列与低延迟 IOPS 支持成熟；
  - 备选对比 `virtio-blk-pci` + 独立 IO 线程（`-object iothread,id=io0 -device virtio-blk-pci,drive=target,iothread=io0,num-queues=4,queue-size=256`），脱离 QEMU BQL 全局锁；
  - M1 阶段在当前宿主机实测 Sequoia Recovery 下 `nvme` 与 `virtio-blk-pci` 的兼容性、4K IOPS 与顺序带宽，选定默认高优控制器（并保留环境变量切换）。
- **零双缓存与异步 I/O**：强制 `cache=none`（`O_DIRECT` 绕过宿主机 Page Cache）；启动时探测内核与 seccomp 是否允许 `io_uring_setup`，允许则使用 `aio=io_uring`，否则自动回落 `aio=native`（`libaio`），避免回落低效的 `aio=threads`。
- **物理扇区透传**：通过 Linux `ioctl`（`BLKSSZGET`、`BLKPBSZGET`）读取物理盘真实 `logical_block_size` 和 `physical_block_size` 并传入 QEMU `logical_block_size` / `physical_block_size` 参数，避免 4Kn 移动硬盘出现 RMW（读-改-写）性能雪崩。
- **物理 TRIM 透传**：开启 `discard=unmap`，外置 SSD 删除文件后自动下发 UNMAP/TRIM，防止掉速。

### 第 2 跳：KVM / CPU / 内存虚拟化层（释放 FileVault 硬件加速）
- **加密卷硬件指令集全透传**：FileVault / APFS 硬件加密强依赖 AES-NI 与 AVX2/PCLMULQDQ，QEMU CPU 参数显式透传：
  ```text
  -cpu Skylake-Client-v4,vendor=GenuineIntel,vmx=off,vmware-cpuid-freq=on,-pdpe1gb,+invtsc,+aes,+pclmulqdq,+avx,+avx2,+fma,+bmi1,+bmi2,+ssse3,+sse4.2,+popcnt,+xsave,+xsaveopt,+xgetbv1,+movbe,+rdrand,check
  ```
  （若宿主为较老不支持 AVX2 的 CPU，则自动探测宿主机 `/proc/cpuinfo` 特性集合并回退到 `Haswell-noTSX` 或剔除缺失指令。）
- **合理核心与缓存配额**：默认 `CPU_CORES=4`、`RAM_SIZE=4G`，让 macOS UBC（Unified Buffer Cache）、APFS B-Tree 节点缓存与 VirtIO 网络/存储中断并行不抢占；Recovery 环境无 Spotlight (`mds`) 索引守护进程，零后台磁盘抖动。
- **主板与电源裁减**：
  ```text
  -machine q35,accel=kvm,kernel-irqchip=on
  -global ICH9-LPC.disable_s3=1
  -global ICH9-LPC.disable_s4=1
  -global ICH9-LPC.acpi-pci-hotplug-with-bridge-support=off
  -display none -vga none -audio none
  ```
  彻底移除显卡、声卡及 `usb-tablet`（避免 QEMU 持续产生 USB HID 轮询定时器中断）。
- **大页内存自动探测**：若容器内挂载了 `/dev/hugepages` 且空闲页充足，自动添加 `-mem-path /dev/hugepages -mem-prealloc` 降低 EPT TLB Miss。

### 第 3 跳：macOS Guest 数据面服务（无锁并发 + 零分配）
- **线程模型与缓冲池**：`anymacfs-agent` 使用 Tokio 多线程运行时（Worker 线程数匹配 vCPU）+ 阻塞文件 I/O 线程池；预分配 1 MB 对齐读写缓冲池，热路径零堆分配。
- **FD LRU 句柄缓存**：维护并发无锁分片 FD 池（按 Inode/Path 索引，保留最近打开的 1024 个文件描述符），对同一文件的高并发随机/顺序读写直接走 `libc::pread` / `libc::pwrite`，不反复 `open`/`close`。
- **目录预取打包（`ReaddirPlus`）**：处理目录扫描时在 macOS 本地单次遍历完成 `readdir` + `fstatat`，打包全部目录项属性，消除跨 VM 逐个 `stat` 的网络往返。
- **写聚合屏障策略**：普通 `Write` 请求写入 macOS 内核页缓存即返回，仅在客户端显式发起 `Fsync`、`Flush`（`close`）或安全卸载时执行 `fsync`/`F_FULLFSYNC`，避免逐块刷盘拖垮随机写吞吐。

### 第 4 跳：VM <-> Docker 容器传输通道（虚拟网线拉满 10Gbps+）
- **容器私有 `TAP + vhost-net` 多队列**（仅存在于容器自己的 Network Namespace 内，不碰宿主机网络/网桥/iptables）：
  - 容器启动时在 netns 内创建点对点 TAP 设备 `tap0`（配置 `10.99.0.1/30`，Guest 静态配置 `10.99.0.2/30`，0 秒跳过 DHCP 等待）：
  ```text
  -netdev tap,id=net0,ifname=tap0,script=no,downscript=no,vhost=on,queues=4
  -device virtio-net-pci,netdev=net0,mq=on,vectors=10,csum=on,gso=on,guest_tso4=on,host_tso4=on,mrg_rxbuf=on,rx_queue_size=1024,tx_queue_size=1024
  ```
  - 当运行环境缺少 `/dev/net/tun` 或 `NET_ADMIN` 时，自动优雅降级为 QEMU `user` (SLIRP) 并打印性能降级提示。
- **巨帧与内核 TCP 栈调优**：
  - 两侧同时提升 MTU（M1 实测 `AppleVirtIONet` 稳定上限，目标 `MTU 9000`），数据包开销降至 1/6；
  - macOS Guest 启动时执行 `sysctl` 调优：
    ```text
    kern.ipc.maxsockbuf=16777216
    net.inet.tcp.sendspace=4194304
    net.inet.tcp.recvspace=4194304
    net.inet.tcp.rfc1323=1
    net.inet.tcp.delayed_ack=0
    ```
  - 容器侧同步配置 socket `SO_SNDBUF`/`SO_RCVBUF` 与 `TCP_NODELAY`。
- **多连接并发复用**：宿主机与 Guest 之间建立 **4–8 条持久化 TCP 连接池**（并支持按 `Read`/`Write`/`Meta` 通道隔离，彻底消灭大文件传输阻塞小文件 `stat` 的队头阻塞）。

### 第 5 跳：Docker 容器 Linux FUSE3 挂载层（榨干现代内核特性）
利用现代 Linux 内核（含当前宿主 7.3）的完整 FUSE3 能力集：
- **核心挂载参数与协商 Capabilities**：
  - `FUSE_CAP_WRITEBACK_CACHE`：由 Linux 内核页缓存聚合小写入并批量下发，大幅提升顺序写与覆盖写性能；
  - `max_write = 1048576`（1 MB，对应内核 `max_pages = 256`）+ `max_read = 1048576` + `max_readahead = 1048576`（甚至 2–4 MB）；
  - `FUSE_CAP_ASYNC_READ` + `FUSE_CAP_PARALLEL_DIROPS`：允许并发预读与并发目录操作；
  - `FUSE_SPLICE_READ` / `FUSE_SPLICE_WRITE` / `FUSE_SPLICE_MOVE`：在 `/dev/fuse` 与 TCP socket 之间利用内核管道零拷贝转发 payload；
  - `FUSE_CAP_READDIRPLUS` + `FUSE_CAP_READDIRPLUS_AUTO`：一次读取整页目录项及属性；
  - **独占挂载激进缓存策略**：因为容器独占该移动硬盘（无外部同时修改），设置较长 `EntryTimeout` / `AttrTimeout` / `NegativeTimeout`（如 `30s`–`60s`），并在 FUSE 写操作成功时主动失效对应缓存，使重复 `ls`/`find`/`git status` 直接命中内核 `dcache`（0 次跨 VM 往返）。
- **前瞻特性 `FUSE over io_uring`**：在内核支持（Linux >= 6.14，当前宿主机为 7.3）且 libfuse 3.17+ 可用时，支持开启 `--over-io-uring` / 自动协商每核无锁环，进一步压缩极限 4K 随机 IOPS 延迟。
- **傻瓜式权限与兼容参数**：默认 `-o allow_other,default_permissions`（或 `IGNORE_PERMISSIONS=true` 时跳过权限检查并统一映射为 `PUID`/`PGID`），挂载 APFS 时默认带 `noowners`，确保宿主机普通用户直接读写 macOS 分区中原有文件。

### 第 6 跳：容器 -> 宿主机传播与秒级热启动
- **零拷贝目录暴露**：容器通过 `-v /mnt/apfs:/mnt/apfs:rshared` 将 FUSE 挂载点直接传播回宿主机内核 VFS 挂载树，宿主机访问零额外跳转开销。
- **Phase 2 秒级热启动（`FAST_BOOT=1`）**：
  - `BaseSystem.dmg` 首次冷启动完成到 `anymacfs-agent` 就绪（尚未挂载任何目标盘）时，通过 QMP 执行 `migrate` 将虚拟机内存状态流式压缩保存至 `/cache/vmstate.bin.zst`（配合 `boot.img` 与只读 `BaseSystem.dmg` 上的 qcow2 轻量 overlay）；
  - 后续每次运行开启 `FAST_BOOT=1` 时，QEMU `-incoming` 1.5–3 秒热恢复到 Agent 已监听端口的状态，随后通过 QMP `blockdev-add` + `device_add usb-storage`（或已验证支持热插拔的控制器）动态热接入移动硬盘，立即解锁挂载。

---

## 5. 控制面与数据面二进制协议设计

控制面与数据面共享统一、极简的 **24 字节定长小端二进制帧头**（完全零序列化框架开销，载荷直接贴在帧头后传输）：

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         Magic (0x414D)        |    Version    |    Opcode     |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                             Flags                             |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                                                               |
+                          Request ID                           +
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                         Payload Length                        |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                       Status / Aux Value                      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                       Payload (N bytes)                       |
```

- **认证握手（`OP_AUTH`）**：容器启动时生成一个 32 字节随机 `AGENT_TOKEN` 并随 `virtio-9p` 临时启动文件（或启动后首包）写入，Agent 仅接受携带合法 Token 的连接，防止网络栈内未授权访问；加密卷密码仅在 `OP_AUTH` 后的控制通道内传输。
- **控制面操作码（`0x01`–`0x1F`）**：
  - `0x01 OP_PING`：健康探活与性能参数协商（返回 Guest CPU/RAM/MTU/sysctls 状态）
  - `0x02 OP_LIST_DISKS`：调用 `diskutil list -plist` + `diskutil apfs list -plist`，返回物理盘、APFS Container 及全部 Volume 元数据（UUID、名称、Role、大小、加密状态、是否锁定）
  - `0x03 OP_UNLOCK_VOLUME`：传递 passphrase（流式写入 `diskutil apfs unlockVolume <dev> -stdinpassphrase`），支持输错返回明确错误码并重试
  - `0x04 OP_MOUNT_VOLUMES`：按 `READ_ONLY` / `IGNORE_PERMISSIONS` / `VOLUME` 策略挂载指定数据卷（`mount -t apfs` / `diskutil mount`），返回每个卷对应的 Guest 内部根路径与 `statfs` 信息
  - `0x05 OP_UNMOUNT_ALL`：阻塞等待活跃写请求排空 -> 全局 `sync` -> 逐卷 `diskutil unmount` -> `diskutil unmountDisk` -> `diskutil eject`
  - `0x06 OP_FSCK_CHECK`：只读或卸载状态下触发 `fsck_apfs` 体检并流式回传结果
  - `0x0F OP_SHUTDOWN`：通知 Agent 干净退出并执行 `halt -q`
- **数据面操作码（`0x20`–`0x4F`）**：
  - 节点与元数据：`LOOKUP`、`GETATTR`、`SETATTR`（uid/gid/mode/mtime/size/flags）、`READLINK`、`SYMLINK`、`MKNOD`、`MKDIR`、`UNLINK`、`RMDIR`、`RENAME`（支持 `RENAME_EXCHANGE`/`NOREPLACE` 语义）、`LINK`、`STATFS`
  - 文件句柄与零拷贝 I/O：`OPEN`（返回 64-bit `fh`）、`READ`（直接回传裸字节流，无二次拷贝）、`WRITE`（直接落 `pwrite`）、`FLUSH`、`RELEASE`、`FSYNC`、`FALLOCATE`
  - 目录流：`OPENDIR`、`READDIRPLUS`（一次批量打包文件名 + inode + `stat` 元数据）、`RELEASEDIR`
  - 扩展属性（APFS 专属强项）：`GETXATTR`、`LISTXATTR`、`SETXATTR`、`REMOVEXATTR`

---

## 6. APFS 移动硬盘处理与数据安全防损坏机制

### 6.1 宿主机免启动 VM 快速找盘（`anymacfs list`）
- 容器以 `--privileged -v /dev:/dev:ro`（或读写模式）运行 `anymacfs list` 时，直接扫描 `/sys/block/`（过滤 `sd*`、`nvme*`、`mmcblk*`、`loop*`），解析磁盘型号、容量、是否可移动（`/sys/block/<dev>/removable`）以及 GPT 分区表：
  - APFS Container GUID：`7C3457EF-0000-11AA-AA11-00306543ECAC`
  - HFS+ GUID：`48465300-0000-11AA-AA11-00306543ECAC`
  - CoreStorage GUID：`53746F72-6167-11AA-AA11-00306543ECAC`
- 直接高亮标出可移动 APFS 磁盘并打印下一条可复制执行的挂载命令，非可移动系统盘默认折叠或警告。

### 6.2 多卷 Container 映射与过滤规则
透传整块盘给 macOS 后，Agent 解析 `diskutil apfs list -plist`：
- **自动过滤系统辅助卷**：默认跳过 Role 为 `Preboot`、`Recovery`、`VM`、`Update`、`xART`、`Hardware`、`iSCPreboot` 的卷，仅挂载数据卷（`None`、`Data`、`User` 等）；
- **单数据卷**：直接将其映射为 `/mnt/apfs` 根目录（最符合移动硬盘直觉）；
- **多数据卷**：当同一 APFS Container 内存在多个用户数据卷（且未指定 `VOLUME`）时，在 `/mnt/apfs` 下自动按卷名创建虚拟子目录 `/mnt/apfs/<VolumeName>` 分别路由到底层对应挂载点；若指定 `VOLUME=<name|uuid>` 则仅将目标卷挂到 `/mnt/apfs`。

### 6.3 加密移动硬盘（FileVault / APFS 加密）安全解锁
- **输入方式（优先级从高到低）**：
  1. Keyfile：挂载 `-v ./keyfile:/keyfile:ro`（或指定 `KEY_FILE` 路径）；
  2. 环境变量：`-e PASSPHRASE=...`（适合 NAS/Compose 无人值守）；
  3. 终端交互：若容器以 `-it` 运行，Agent 返回存在锁定卷后，宿主 CLI 隐藏回显提示输入密码（支持输错重试 3 次，无需重启 VM）。
- **密码安全边界**：密码绝不写入磁盘镜像、绝不通过 QEMU 命令行参数或环境变量注入 Guest、绝不打印到日志；仅通过带 Token 鉴权的内部控制面发送给 Agent，由 Agent 通过管道写入 `diskutil apfs unlockVolume <dev> -stdinpassphrase` 的标准输入。

### 6.4 写保护与防脏盘四重红线
1. **独占锁与宿主机冲突检查**：挂载目标盘（或镜像文件）前执行 `flock(LOCK_EX | LOCK_NB)` 防止多容器并发写同一设备；检查 `/proc/mounts`（包括对应分区的 mount 状态），若宿主机已挂载且非只读模式则直接拒绝。
2. **三层硬隔离只读模式（`READ_ONLY=true`）**：同时在 QEMU 层添加 `readonly=on`、macOS 层以 `rdonly` 挂载、FUSE3 层强制 `ro`，物理阻断任何写穿透。
3. **严格逆序优雅退出**：容器主进程捕获 `SIGINT`/`SIGTERM` 后，严格按序执行：
   1. `umount` 宿主机可见的 FUSE3 挂载点（若进程仍占用，等待宽限期或输出占用提示并执行延迟卸载避免僵死）；
   2. 通知 Agent 执行 `OP_UNMOUNT_ALL`（等待未决 FUSE 请求落盘 -> `sync` -> `diskutil unmountDisk` -> `diskutil eject` 确认返回值 0）；
   3. QMP 发送 `system_powerdown` 并在超时后 `quit`，等待 QEMU 子进程彻底退出；
   4. 释放设备 `flock` 并清理临时目录，最后在终端输出可安全拔盘提示。
4. **启动残留自愈**：启动时若发现 `/mnt/apfs` 存在上次异常断电遗留的孤立 FUSE 挂载点（`Transport endpoint is not connected`），自动先执行 `fusermount3 -uz` 清理后再挂载。

---

## 7. Docker 封装、环境变量与傻瓜式使用方式

### 7.1 多阶段 Dockerfile 架构（运行镜像 < 200 MB，零 Apple 资产）
1. **Stage 1 (`builder`)**：基于 Rust 官方镜像 + `cargo-zigbuild` + macOS SDK `.tbd` stub（如 `phracker/MacOSX-SDKs` 裁剪精简符号表），同时编译：
   - `x86_64-unknown-linux-gnu`（或 `musl`）的 `anymacfs`
   - `x86_64-apple-darwin` 的 `anymacfs-agent` + ad-hoc 签名
2. **Stage 2 (`assets`)**：拉取纯开源固件与引导组件（复用 `dockur/macos` 验证过的组件源）：
   - `acidanthera/OpenCorePkg`（RELEASE EFI 树 + `macserial.linux`）
   - `LongQT-sea/OpenCore-ISO`（VM 用 `ACPI`/`Kexts` 模板）
   - `Carnations-Botanica/VMHide`（`VMHide.kext`）
   - `kholia/OSX-KVM` 的 `OVMF_CODE.fd` 与 `OVMF_VARS.fd`
3. **Stage 3 (`runtime`)**：基于 `debian:bookworm-slim`（或较新内核同步的 Testing/Trixie Slim 以获得最新 `fuse3 >= 3.17` 特性）：
   - 仅安装 `qemu-system-x86`（或裁剪版）、`ovmf`、`fdisk` (`sfdisk`)、`mtools`、`fuse3`、`iproute2`、`ca-certificates`、`tini`
   - 拷贝 `anymacfs`、`anymacfs-agent`、开源 `OpenCore` 模板和 `OVMF` 固件

### 7.2 环境变量规范

| 变量 | 默认值 | 说明 |
|---|---|---|
| `TARGET` | `/dev/target` | 容器内待挂载块设备或镜像文件路径 |
| `MOUNT_POINT` | `/mnt/apfs` | 容器内 FUSE 挂载目录（建议宿主机用 `:rshared` 映射） |
| `MACOS_VERSION` | `sequoia` | Recovery 版本：`sequoia` (15) / `sonoma` (14) / `ventura` (13) |
| `PUID` / `PGID` | `0` / `0` | 宿主机映射用户 UID/GID |
| `IGNORE_PERMISSIONS` | `true` | 为 `true` 时挂载忽略 macOS UID 501 权限限制，统一归属 `PUID/PGID` |
| `READ_ONLY` | `false` | `true` 时全链路物理级只读保护 |
| `PASSPHRASE` | 空 | FileVault 加密卷非交互密码（空且有 TTY 时交互式询问） |
| `KEY_FILE` | 空 | 加密卷密钥文件路径（如 `/keyfile`） |
| `VOLUME` | 空 | 仅挂载指定名称或 UUID 的 APFS 卷 |
| `CPU_CORES` | `4` | 分配给 micro-macOS 的 vCPU 核心数 |
| `RAM_SIZE` | `4G` | 分配给 micro-macOS 的内存大小 |
| `DISK_BUS` | `auto` | 块设备控制器：`auto` / `nvme` / `virtio-blk` / `sata` |
| `FAST_BOOT` | `false` | Phase 2：开启 QMP 内存快照热恢复 + 热插拔（2–3 秒就绪） |
| `CACHE_DIR` | `/cache` | 缓存 `BaseSystem.dmg`、`boot.img` 与快照的持久化卷路径 |
| `DEBUG` | `false` | 开启 QEMU 串口、OpenCore 调试与 Agent 详细日志 |

### 7.3 傻瓜式用户入口设计

1. **找盘**：
   ```bash
   docker run --rm --privileged -v /dev:/dev:ro ghcr.io/anymacfs/anymacfs list
   ```
2. **一键读写挂载（全速 `TAP + vhost-net` 模式）**：
   ```bash
   docker run --rm -it \
     --device /dev/kvm \
     --device /dev/fuse \
     --device /dev/net/tun \
     --device /dev/sdb:/dev/target \
     --cap-add SYS_ADMIN --cap-add NET_ADMIN \
     --security-opt apparmor:unconfined \
     -e PUID=$(id -u) -e PGID=$(id -g) \
     -v anymacfs-cache:/cache \
     -v /mnt/apfs:/mnt/apfs:rshared \
     ghcr.io/anymacfs/anymacfs
   ```
3. **`docker-compose.yml`（NAS / 固定服务场景）**：
   预设 `stop_grace_period: 30s` 保障优雅弹出，内置 `anymacfs-cache` 命名卷。
4. **单脚本封装 `scripts/anymacfs.sh`**：
   提供约 60 行零依赖 Bash 脚本，让终端用户直接运行：
   ```bash
   ./anymacfs.sh list
   ./anymacfs.sh mount /dev/sdb /mnt/apfs
   ./anymacfs.sh umount /mnt/apfs
   ```

---

## 8. 仓库目录结构规划

```text
anymacfs/
├── Cargo.toml                  # Workspace 根配置
├── crates/
│   ├── anymacfs/               # Linux 宿主机/容器编排 CLI + FUSE3 客户端
│   │   └── src/
│   │       ├── main.rs         # 子命令入口 (list/mount/unmount/status/shell/cache/bench)
│   │       ├── disk/           # sysfs 枚举、GPT GUID 解析、ioctl 扇区探测、flock、mounts 检测
│   │       ├── net/            # 容器私有 TAP/vhost-net 创建、自动降级 SLIRP、连接池
│   │       ├── qemu/           # QEMU 启动参数构造、QMP 客户端、内存快照与热插拔
│   │       ├── fuse/           # Linux FUSE3 实现 (WritebackCache, Splice, ReaddirPlus, xattr)
│   │       └── lifecycle.rs    # 信号拦截、优雅卸载编排、残留清理
│   ├── anymacfs-agent/         # macOS Guest 代理 (x86_64-apple-darwin)
│   │   └── src/
│   │       ├── main.rs         # 网络初始化、sysctl 调优、TCP 服务与 Token 鉴权
│   │       ├── diskutil.rs     # diskutil plist 解析、FileVault 解锁、挂载与弹出
│   │       ├── fs_ops.rs       # 无锁 FD LRU 池、pread/pwrite、ReaddirPlus、xattr
│   │       └── server.rs       # 多连接二进制 RPC 调度器
│   ├── anymacfs-dmg/           # Apple Recovery 下载、chunklist 校验、UDIF DMG 原地补丁、OpenCore boot.img 构建
│   └── anymacfs-proto/         # 24B 帧编解码与控制面/数据面协议定义
├── assets/
│   ├── opencore/               # 精简无头 config.plist 模板（含 VMHide / amfi_get_out_of_my_way）
│   └── guest/                  # launch.sh 模板（负责 mount_9p 后拉起 anymacfs-agent）
├── docker/
│   ├── Dockerfile              # 多阶段构建（交叉编译 Rust + 轻量运行环境）
│   ├── docker-compose.yml      # 开箱即用 Compose 模板
│   └── entrypoint.sh           # 容器默认环境变量映射与信号透传
├── scripts/
│   └── anymacfs.sh             # 宿主机傻瓜式一键包装脚本
├── docs/
│   └── plan.md                 # 本工程落地方案
└── thirdparty/                 # 参考项目源码（已配置 .gitignore）
```

---

## 9. 分阶段实施路线（M1–M4）与量化压测验收标准

### M1：核心底座与无头启动 PoC
- **交付物**：
  - 初始化 Rust Workspace 与 `anymacfs-dmg`（实现拉取 Sonoma 14 / Sequoia 15 `BaseSystem.dmg` + UDIF 原地补丁 + `sfdisk`/`mtools` 生成 `boot.img`）；
  - 跑通 `cargo-zigbuild` 在 Linux 上交叉编译 `anymacfs-agent` (`x86_64-apple-darwin`)；
  - 编写基础 `Dockerfile`，在本机 Docker + `/dev/kvm` 下纯无头（`-display none -vga none`）启动 Recovery，自动挂载 `virtio-9p` 并运行 `anymacfs-agent`；
  - 建立容器私有 `TAP + vhost-net` 网络（`10.99.0.1 <-> 10.99.0.2`），跑通控制面 `OP_PING` 与 `OP_LIST_DISKS` 返回真实 `diskutil` JSON/plist 结果；
  - 实测对比 `nvme` vs `virtio-blk-pci`、Sequoia 15 vs Sonoma 14 以及 `kvm.ignore_msrs` 在本机上的实际表现。

### M2：全链路数据面 & APFS 端到端读写 MVP
- **交付物**：
  - 完成 `anymacfs-proto` 24B 帧协议、`anymacfs-agent` 无锁 FD 池与 POSIX+`xattr` 实现；
  - 完成 `anymacfs` FUSE3 客户端（全特性开启：`WritebackCache`、`max_write=1M`、`Splice`、`ReaddirPlus`、独占缓存、多连接并发池）；
  - 完成 `OP_UNLOCK_VOLUME`（未加密 & FileVault 加密卷交互解锁 / `PASSPHRASE` / `KEY_FILE`）；
  - 在本机用生成的**未加密 APFS 镜像**和 **FileVault 加密 APFS 镜像**完成 `fio` 基准压测、POSIX 权限/symlink/hardlink/xattr 测试以及严格优雅卸载后的 `fsck_apfs` 零错检验。

### M3：傻瓜式工程化与数据安全加固
- **交付物**：
  - 实现 `anymacfs list` 免启动 VM 快速识别可移动 APFS 磁盘；
  - 完善多数据卷 Container 路由、三层 `READ_ONLY` 保护、`flock` 独占锁、残留 FUSE 挂载自愈与 `SIGINT`/`SIGTERM` 优雅弹出；
  - 补齐 `docker-compose.yml` 与 `scripts/anymacfs.sh` 一键脚本，打磨清晰简洁的中文/英文终端交互提示。

### M4：极致启动加速（`FAST_BOOT=1`）与极限调优
- **交付物**：
  - 实现 QMP 外部内存快照生成与 2–3 秒热恢复，配合 `usb-storage`（`nec-usb-xhci`）或可控总线热插拔目标块设备；
  - 验证并适配 Linux 6.14+ / libfuse 3.17+ `FUSE over io_uring`（本机为 Linux 7.3 内核），完成热点剖析与二次压测。

### 量化压测验收指标（M2/M4 通过标准）
在 Docker + KVM 环境下使用内存盘（`tmpfs` 后端镜像）或高速 NVMe 镜像运行标准 `fio` 基准：
1. **大文件顺序读/写（1 MB 块，QD8）**：未加密场景目标逼近物理后端带宽 **85%–95%**（NVMe/内存盘基准目标 **>= 800 MB/s**）；加密盘在开启 AES-NI 透传后保持高吞吐不发生软件解密塌方；
2. **4K 随机读/写（QD32）**：开启 `WritebackCache` 后随机写吞吐与 IOPS 较同步直写提升一个数量级以上；
3. **万级小文件元数据遍历**：`find` / `rsync -n` 首次建缓存快速返回，二次命中 Linux dcache 达到 **毫秒级**（0 次跨 VM 请求）；
4. **生命周期与一致性**：冷启动全自动就绪 <= 25s（`FAST_BOOT=1` 热恢复 <= 4s）；100 次挂载-读写-`Ctrl+C` 弹出循环后对镜像运行 `fsck_apfs -n` 保持 **0 错误**。

---

## 10. M1 首测风险清单与应对预案

1. **宿主机 `kvm.ignore_msrs` 当前为 `N`**
   - **现状**：实测当前宿主机 `/sys/module/kvm/parameters/ignore_msrs` 为 `N`。
   - **验证与预案**：M1 优先实测 OpenCore 1.0.7 + `VMHide.kext` + `Skylake-Client-v4` 在 `ignore_msrs=N` 下是否能平稳引导；若 Apple 内核访问未实现 MSR 导致 Guest Panic，容器启动前自动检测该参数并给出一步修复提示（`echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs` 及持久化配置）。
2. **`BaseSystem.dmg` 原地补丁跨版本字节匹配**
   - **现状**：`dockur/macos` 的 `patch.py` 依赖匹配 `rc.cdrom.sh` 固定注释文本与 `/usr/libexec/recoveryosd`。
   - **验证与预案**：M1 下载真实 Sonoma 14 与 Sequoia 15 `BaseSystem.dmg` 验证匹配结果；若新版本 Apple 修改了注释换行或内容，改为定位 `rc.cdrom.sh` 中实际存在的等长注释区段，并做严格 SHA256/字节验证与回退提示。
3. **Recovery 中运行未签名 Mach-O（AMFI / SIP）**
   - **预案**：在无头 OpenCore `config.plist` 中默认设置 `csr-active-config` 关闭 SIP 并注入 `boot-args: amfi_get_out_of_my_way=1 keepsyms=1 -lilubeta -wegbeta vmhState=enabled`，同时构建期对 `anymacfs-agent` 做 ad-hoc 签名，确保零拦截启动。
4. **`AppleVirtIONet` 巨帧 MTU 上限与稳定度**
   - **预案**：M1 直接在容器 `TAP + vhost-net` 下实测 MTU 1500 / 4096 / 9000 的吞吐与丢包率，取 Apple 驱动无丢包的最大稳定 MTU（如驱动上限低于 9000 则自动协商适配并写入常量）。
5. **`nvme` vs `virtio-blk-pci` 在 Recovery 中的稳定性与热插拔**
   - **预案**：M1 冷启动对比 `nvme` 与 `virtio-blk-pci (iothread)` 的 `fio` 数据和稳定性；M4 热恢复阶段若 PCI 设备热插拔在 macOS 上存在 ACPI 刷新延迟，改用挂载在 `nec-usb-xhci` 下的 `usb-storage`（或 `usb-uas`）热插拔，macOS 对 USB 存储热插拔原生零驱动支持最稳。
6. **Docker 默认 seccomp 策略拦截 `io_uring_setup`**
   - **预案**：容器内程序启动时先试探 `io_uring_setup` 系统调用，支持则 QEMU 启用 `aio=io_uring`、FUSE 探索 `FUSE over io_uring`；若返回 `EPERM`，自动静默降级为 QEMU `aio=native` 与多线程 FUSE3 `splice`，绝不因环境权限差异报错退出。
