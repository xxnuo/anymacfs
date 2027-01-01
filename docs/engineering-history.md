# anymacfs 工程演进与性能基准记录（Baseline B0 -> 现行基线）

- **当前快照布局版本**：`DEVICE_LAYOUT_REV = 13`（历史 Round 6 Linux 性能基准基线提交：`aaba56e03ad2ee9e3a5366e3a733198703ec140b`）
- **交付产物**：
  - Linux 桌面端：`dist/anymacfs`（纯 Rust `NSH 0.12.0 + nsh-wpui` 原生 GTK4 桌面应用，内嵌裁剪 QEMU 11.2.0 运行时与 WebUI 资源）
  - Linux 静态无头服务端：`dist/anymacfs-server`（`x86_64` `musl` `static-pie`，`0 NEEDED`）
  - Windows 桌面端与 CLI：`dist/windows-x64/anymacfs.exe` + `anymacfs-cli.exe`（便携 ZIP 与内置静默 WinFsp MSI + Windows SCM 守护服务的 Inno Setup 安装包）
  - 最小权限容器镜像：`anymacfs:latest`（`~96 MB`）
- **核心目标**：在 Linux 与 Windows 10/11 上基于 Apple 原版 macOS Recovery 驱动（完整读写）与纯 Rust 零虚拟机只读引擎，实现免内核模块、安全可靠、接近原生硬件上限的 APFS / FileVault / HFS+ / CoreStorage / DMG 挂载与运维管理。

---

## 1. 总体架构与兼容性基石

### 1.1 全链路纯 Rust 架构

- **宿主机引擎（`crates/anymacfs`）**：纯 Rust FUSE3 文件系统实现（写回缓存、16 分片句柄表、目录快照与兄弟目录预取、批量创建/写入/删除微批合并器、32 槽条带预读与动态 BDI 调优）、QEMU/QMP 生命周期编排、宿主机挂载冲突检测与 Axum Web/API 服务（含 REST PTY 终端接口 `/api/v1/terminal/*`）。
- **统一前端（`ui/`）**：纯 Rust `NSH + nsh-wpui` Metro 界面，同一份代码经 `nsh package --target web` 编译为 Web（`dist/anymacfs` 内嵌）并原生编译为 Linux 桌面端 `dist/anymacfs-desktop`（`--browser` 可强制走浏览器），取代旧 `webui/` React/pnpm 前端。
- **纯 Rust 镜像解析（`crates/anymacfs-dmg`）**：从 Apple 官方按需拉取 `BaseSystem.dmg` 并在本地稀疏解包为 `BaseSystem.raw`，不分发任何 Apple 版权文件。
- **二进制多路复用协议（`crates/anymacfs-proto`）**：运行在 `virtio-vsock` 零网络栈之上的多路复用二进制帧协议，支持批量目录、批量写关闭、批量创建、批量删除及控制面 RPC。
- **客体代理（`crates/anymacfs-agent`）**：运行在无头 macOS Sequoia 15.6.1 Recovery 中的零 GC 并发 Rust 代理，直接调用原版 `apfs.kext`、`AES-NI` 硬件加密、`getattrlistbulk(2)`、`clonefile(2)` 与 `fs_snapshot_create(2)`。

### 1.2 双交付形态与 Linux 兼容性矩阵

- **零外部依赖单文件**：`dist/anymacfs` 内置静态 `qemu-system-x86_64`、OpenCore、OVMF、`anymacfs-agent` 及统一 Rust 前端静态资源（`ui/dist-web`，由 `./scripts/build-ui.sh` 构建），仅依赖宿主机 `/dev/kvm` 与 `/dev/fuse`。
- **内核适配范围**：适配 `x86_64` Linux `4.19+`（推荐 `5.4+`），不绑定具体发行版或内核源码树。所有高阶特性在启动时自动探测并优雅回退：
  - 传输通道：`vhost-vsock` -> `TAP + vhost-net` -> `SLIRP`
  - 块设备 I/O：物理块设备（`S_IFBLK`）使用 `cache=none,aio=native`（`O_DIRECT`）；可写镜像文件（`S_IFREG`）使用 `cache=writeback` + `aio=io_uring`（回退 `aio=threads`，保持 `no-flush=false` 刷盘语义）
  - FUSE 能力：`FUSE_MAX_PAGES`、`FOPEN_CACHE_DIR`、动态 BDI `read_ahead_kb`（`128 <-> 2048 KiB`）

---

## 2. 分阶段工程演进里程碑（B0 -> Round 6）

| 阶段 | 基线提交 | 核心架构与优化内容 | 关键量化收益 |
|---|---|---|---|
| **Baseline B0** | `9e734ed` | 打通 Docker 与本地双形态、Apple Recovery 自动拉取、OpenCore 无头引导、FileVault 解锁、WebUI 管理台与安全弹出；完成单文件嵌入式运行时打包 | 全链路端到端可用；`FAST_BOOT` 热恢复 `15.4 ~ 18.8 s`，QEMU 私有匿名内存 `RssAnon ~4.0 GiB` |
| **Round 1** | `135ca0c` | Docker / 本地非 root / 本地 root 三场景全面统一至 `virtio-vsock` 零网络栈多路复用二进制 RPC + FUSE3 属性与目录缓存，彻底绕过 TCP/IP 与 SLIRP | 4K 随机写由 `6.6k~8.8k IOPS` 提升至 **`77k~79k IOPS`**（`9x~12x`）；5k 创建由 `353~1.1k/s` 提升至 `3.3k~3.5k/s` |
| **Round 2** | `2c3a4c9` | 纯 Rust 稀疏预解包 `BaseSystem.raw`；以 `virtio-blk-swap`（64 TiB `null-co` 占位盘 + `-incoming` 后端热替换多队列 `virtio-blk-pci num-queues=4,queue-size=256`）取代单队列 USB BOT；通过 `tmpfs` + QMP `x-ignore-shared` 生成 `2.34 MiB` `vmstate.bin` 与 `0444` 只读稀疏 `ram.bin`，恢复期走 `MAP_PRIVATE` CoW + 空闲 30s `process_madvise(MADV_COLD)`；Guest 侧用 `ioreg` + `/sbin/mount_apfs` 替代串行 `diskutil` | 热恢复耗时从 `15~18 s` 压降至 **`1.30 ~ 2.21 s`**（提速 `8x~13x`）；QEMU 私有匿名内存 `RssAnon` 下降 `70%~78%` 至 `881~1,207 MiB`；顺序读翻倍至 `553~590 MB/s` |
| **Round 3** | `5124a18` | 打通 `copy_file_range -> clonefile(2)` 盘内零拷贝写时复制；引入 `getattrlistbulk(2)` + `OP_OPENDIR` 256 KiB 首包捎带；支持虚拟 Apple xattr 与 APFS 本地快照（创建/列表/只读挂载，Guest 启动脚本通过 `/usr/bin/codesign` 注入 `com.apple.developer.vfs.snapshot` 修复 `apfs.kext` `EPERM`）；大流式 I/O 启用 `F_NOCACHE` 控内存；新增空闲自动休眠（`0 MiB` 占存）与 `1.21 s` 热唤醒；快照就绪后自动裁剪 `847 MiB` `BaseSystem.dmg` | 256 MiB 盘内克隆仅 **`1.93 ms`**；外置 USB4 顺序读达 `400~427 MB/s`、4K 随机读 `12.0k~13.0k IOPS`、5k 冷遍历 `36k~39.5k files/s` |
| **Round 4** | `2d4e691` | `S_IFBLK` `O_DIRECT` 优先 `aio=native`；新增原生 `4Kn`（4096B 扇区）独立 `FAST_BOOT` 快照模板；协议新增 `OP_WRITE_CLOSE`、`OP_BATCH_RELEASE` 与无状态 EOF 目录标志；FUSE 侧落地 `DirSnapshotCache`、内联同步快路径、`N+4` 条带预读，并修复并发 `rename` 导致的 `FOPEN_CACHE_DIR` 目录缓存陈旧问题（`2d4e691`） | 原生 `4Kn` 二次热挂载从 `52.8 s` 降至 **`1.26 ~ 1.57 s`**（提速 `33.7x`）；5k 冷遍历压至 `55~78 ms`，热遍历达 `8.1~8.7 ms`（`~612k files/s`） |
| **Round 5** | `01f3caa` | 移除 `OP_WRITE` 热路径每 `64 MiB` 的前台 `F_BARRIERFSYNC` 阻塞与 `raw` 镜像默认 `detect-zeroes=unmap` 扫零开销；新增 `OP_BATCH_WRITE_CLOSE`（`0x3A`）与 `OP_BATCH_OPENDIR`（`0x43`）；实现 `±1` 双向兄弟目录预取、`WriteCloseBatcher`、Guest `QD=1` 零线程跳转直回 vsock、8 读 + 8 写多通道 `AgentPool`、32 槽 `N+1..N+6` 预读及动态 BDI `read_ahead_kb`（`128 <-> 2048 KiB`） | USB4 4K 随机读升至 `14.5k~16.0k IOPS`，冷遍历压至 `47~55 ms`；NVMe 顺序读突破 `820~1,080 MiB/s`；单轮 16 线程压测 `488,857` 次操作 0 错误 |
| **Round 6** | `aaba56e` | 修复动态 BDI 顺序读后切 4K 随机读的降档盲区（取消 `<= 64 KiB` 尺寸限制，`BDI_DEMOTE_RAND_OPS = 6`，且严格门控 `1 MiB` 预读偏移）；分离目标盘缓存（`S_IFBLK` 保持 `cache=none,aio=native`，可写 `S_IFREG` 切换 `cache=writeback` + `aio=io_uring/threads` 且 `no-flush=false`）；`open_files` 升级为 16 分片 `ShardedOpenFiles`；默认开启 `OP_BATCH_CREATE_WRITE_CLOSE`（`0x3B`）与 `OP_BATCH_UNLINK`（`0x2C`）微批合并器与全操作屏障矩阵，并闭环 3 个微秒级并发竞态窗口（`aaba56e`） | 彻底消除 R5 随机读 `1.6k IOPS` 断崖（NVMe 回升至 **`18.3k~20.3k IOPS`**，USB4 达 **`20.7k~21.7k IOPS`**）；USB4 顺序写回升 `+51%~+67%` 至 **`261~265 MiB/s`**；5k 创建提速 `2.2x~2.4x` 至 **`341~368 ms`**（`~14.5k/s`），5k 删除提速至 **`553~630 ms`**（`~9.0k/s`）；5 轮 16 线程混沌压测累计 **`2,559,321` 次操作 0 错误** |

---

## 3. 实证排除的技术方案与内核安全红线

以下路线均经过真机实测验证并明确否决，后续迭代不应重复尝试：

1. **`ivshmem-plain` PCI BAR2 共享内存数据面（NO-GO）**
   - 实测现象：在 macOS Sequoia 15.6.1 Recovery（`Darwin 24.6.0`）下 PCI 枚举与 `x-ignore-shared` 快照均可跑通，但 Recovery 无 `sysextd`、无 `/dev/mem`、`task_for_pid(0)` 拒绝，用户态无论未签名、ad-hoc 签名或注入 DriverKit/IOKit 权限，`IOServiceOpen` 均返回 `kIOReturnUnsupported (0xe00002c7)`。
   - 结论：不引入第三方 `.kext` 的前提下无法在用户态映射 BAR2，数据面继续坚持 `vhost-vsock`。
2. **`vblk-shm`（`MAP_SHARED` 文件 + 第二块 `virtio-blk-pci` `/dev/rdisk0` + 24B vsock 门铃，NO-GO）**
   - 实测现象：虽然 64/64 轮 SHA-256 一致性与 `69.1 ms` 快照恢复全部通过，但 Guest -> Host 写入仅 `194 ~ 664 MiB/s`（`cache=unsafe` 亦仅 `1.38 ~ 1.70 GiB/s`），比 `vhost-vsock`（`G->H 3.86 ~ 5.60 GiB/s`、`H->G 6.78 ~ 7.30 GiB/s`）慢 `3x ~ 20x`；4K RTT 达 `50 ~ 73 us`，慢于 `vhost-vsock` 的 `22 ~ 31 us`。
   - 结论：无任何吞吐或延迟优势，直接放弃。
3. **Linux `7.3.8` `FUSE-over-io_uring` 内核死锁红线**
   - 实测现象：开启 `/sys/module/fuse/parameters/enable_uring=Y` 时，Linux `7.3.8` `fs/fuse/dev_uring.c` 在 `FRRS_FUSE_REQ (state=3)` 下会触发不可中断 D 态内核级死锁，持续刷屏 `ent-req-queue ... state=3` 且导致调用终端永久冻结，仅重启宿主机可恢复。
   - 结论：永久保持 `ANYMACFS_FUSE_IO_URING=0` 默认关闭，且程序绝不自动修改 `/sys/module/fuse/parameters/enable_uring`（维持 `N`）。
4. **可写 `.img` 文件强制 `O_DIRECT`（`cache=none`）与热路径内联 `64 MiB` `F_BARRIERFSYNC`**
   - 实测现象：对普通文件强制 `cache=none` 在宿主机 `btrfs` / `exFAT` 上触发排他 `inode_lock` 串行化，顺序写跌至 `38 ~ 164 MiB/s` 且 `p99` 延迟飙升至秒级；写热路径每 `64 MiB` 强制 `F_BARRIERFSYNC` 亦人为制造刷盘停顿。
   - 结论：`S_IFBLK` 裸物理盘保留 `cache=none,aio=native`，可写 `S_IFREG` 镜像使用 `cache=writeback`（保留 `no-flush=false`）；刷盘屏障仅在显式 `FUSE_FLUSH` / `FUSE_FSYNC` / 安全卸载时执行。
5. **压低 Guest `RAM_SIZE` 至 `2048 MiB`**
   - 实测现象：触发 Sequoia Recovery `memorystatus_vm_pressure_level=2`，引发 XNU UBC 缓存剧烈驱逐，APFS 读吞吐暴跌 `6x ~ 13x`。
   - 结论：维持 `4096 MiB` 虚拟内存配额，通过 `0444` 只读 `ram.bin` `MAP_PRIVATE` CoW + 流式 `16 MiB` `F_NOCACHE` 将真实私有脏内存 `RssAnon` 稳定控制在 `~0.9 ~ 1.1 GiB`。
6. **Alpine `musl` 容器底座替换为标准 glibc Linux**
   - 实测结论：`anymacfs` 与内置 `qemu-system-x86_64` 均为零依赖静态二进制，I/O 通道直走宿主机内核 `kvm`/`fuse`/`vhost-vsock`，更换基础镜像性能差异 `< 1%`，无实质收益。
7. **FUSE 锁序与卸载安全红线（防止死锁残留无响应挂载点卡死桌面服务，提交 `4810d08`）**
   - 实测现象：`anymacfs` FUSE 端到端测试（`r4_dir` / `apple_xattr` / `r4_swb`）发生死锁后，若强杀（`SIGKILL`）测试进程，内核中处于 `request_wait_answer` 的线程会转入不可中断 `D` 态并继续持有 `/dev/fuse` fd；即便执行 `fusermount3 -u -z` 摘除路径，`/sys/fs/fuse/connections/<id>` 仍活跃无人消费，导致监听 `/proc/self/mountinfo` 的桌面服务（如 `gvfsd-trash`）探测挂载点时阻塞，进而级联卡死 `Thunar` 等文件管理器。
   - 根因拆解：
     - **Rust Edition 2021 `if let` 临时守卫重入自死锁**：`op_opendir` 使用 `if let Some(...) = self.cache.read().unwrap().get_dir_snapshot(...)` 将 `RwLockReadGuard` 持有至整个 `if let` 块结束，块内调用 `maybe_spawn_sibling_dir_lookahead()` 再次获取 `self.cache.read()`；在 Linux 写优先 `std::sync::RwLock` 下，只要并发存在 `cache.write()` 即触发自死锁。
     - **`inodes` / `cache` AB-BA 锁序反转**：`try_dispatch_inline(FUSE_LOOKUP)` 与 `op_lookup` 在持有 `cache.read()` 时获取 `inodes.write()`，与全局 `inodes -> cache` 锁序相反。
     - **`pending_write` / `deferred_create` 异步互斥锁 AB-BA 反转**：`flush_pending_write_for_handle` 曾先锁 `pending_write` 再调用 `materialize_deferred_create`（锁 `deferred_create`），与 `op_release` 的 `deferred_create -> pending_write` 锁序相反。
     - **卸载与测试 `Drop` 隐患**：`FuseSessionHandle::unmount` 在 `drain_pending()` 之后才关闭 `_master_fd`；测试 `Drop` 在 `tokio-rt-worker` 线程上先取消 worker 再同步执行 `unmount_path`。
   - **防回退硬规范**：
     - **全局锁序不可违背**：`dir_lookahead -> inodes -> cache`；异步文件句柄锁 `file.deferred_create -> file.pending_write`（其后再接 `inodes -> cache`），**严禁任何反向持锁或同线程重入 `RwLock::read()`**。
     - **禁止在 `if let` / `while let` / `match` 条件中直接持锁**：凡是块内会调用 `self.*` 或再获取任何锁的代码，必须先用独立 `let` 语句或短作用域 `{ ... }` 拷贝/取出数据并释放锁守卫。
     - **卸载与测试清理**：`FuseSessionHandle::unmount` 必须在 worker 退出后、`drain_pending()` 前提前释放 `_master_fd`；所有真实挂载测试的 `Drop` 兜底必须在独立 OS 线程先执行 `unmount_path`，再丢弃 `FuseSessionHandle`。
     - **回归门禁**：保留 `fuse::fs::tests::no_deadlock_cached_opendir_and_lookup_under_concurrent_cache_and_inode_writes` 与 `no_deadlock_flush_pending_write_racing_with_deferred_create_release`（5 秒超时）。
     - **应急恢复**：若开发环境再次出现无响应 FUSE 连接（非 `io_uring` 模式），查看 `/sys/fs/fuse/connections/*/waiting` 并执行 `echo 1 > /sys/fs/fuse/connections/<id>/abort` 即可立刻唤醒所有卡死进程（用户可 abort 自己拥有的连接，无需重启）。

---

## 4. Round 6（`aaba56e`）最终稳定性验证与双硬件基准

### 4.1 稳定性与一致性门禁汇总

- **单元测试**：`cargo test --workspace` **`318 / 318` 全部通过**（`anymacfs` 205、`anymacfs-agent` 65、`anymacfs-dmg` 27、`anymacfs-proto` 21）。
- **高并发混沌压测**：连续 5 轮 16 线程混合并发压测（覆盖默认开启的延迟创建/删除微批、`rename`、`link`、`symlink`、`xattr`、正/逆序 `scandir`、`fsync`、`copy_file_range`/`clonefile`、`truncate`、`shutil.rmtree`），累计 **`2,559,321` 次并发操作 0 错误**（0 `ENOENT` / 0 `ENOTEMPTY` / 0 `EIO`），`12,050 / 12,050` 文件 SHA-256 校验通过，`fsck_apfs -n rc=0`。
- **内存与快照不可变性**：`256 MiB` 顺序写 + `256 MiB` 顺序读期间，QEMU `RssAnon` 峰值 **`1,088.5 MiB`**（`< 1,350 MiB` 上限）；`ram.bin` 全程保持 `0444` 只读权限且 SHA-256 零变化；全部 12 组物理盘/NVMe 压测后 `fsck_apfs` 均返回 `rc=0`。
- **冷读真实性口径**：在可写 `.img` 镜像场景下，阶段间显式执行 `os.fsync` + `POSIX_FADV_DONTNEED` 驱逐宿主机页缓存，确保 `256M Seq Read`、`4K Rand Read` 与 `5k Cold Walk` 均为 100% 真实物理闪存冷读。

### 4.2 外接物理 USB4 移动硬盘（`ASM246X`, `5000M UAS`, 对比 Linux 原生 `100%`）

| 场景 / 卷类型 | 热挂载 (ms) | 256M 顺序写 (MiB/s) | 256M 顺序读冷 (MiB/s) | 4K 随机写 (MiB/s) | 4K 随机读冷 (IOPS) | 5k 创建 (ms) | 5k 冷遍历 (ms) | 5k 热遍历 (ms) | 5k 删除 (ms) | `fsck_apfs` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **Linux 原生 ext4 (100%)** | 130 | 390.84 | 442.14 | 427.78 | 7,524 | 44.4 | 26.8 | 7.2 | - | - |
| **Linux 原生 LUKS2 (100%)** | 560 | 405.71 | 441.38 | 2,255.14* | 6,855 | 48.6 | 30.1 | 7.2 | - | - |
| `docker` / Plain | 1,675.3 | 260.96 (`66.8%`) | 429.53 (`97.1%`) | 311.39 (`72.8%`) | 21,363 (`283.9%`) | 352.1 | 64.7 | 9.6 | 565.8 | `rc=0` |
| `docker` / FileVault | 2,296.1 | 262.56 (`64.7%`) | 432.43 (`98.0%`) | 305.29 | 21,718 (`316.8%`) | 347.1 | 59.0 | 7.8 | 559.8 | `rc=0` |
| `native` / Plain | 1,397.5 | 261.76 (`67.0%`) | **435.37 (`98.5%`)** | **316.00 (`73.9%`)** | 21,455 (`285.2%`) | 352.9 | 64.4 | 8.5 | 630.4 | `rc=0` |
| `native` / FileVault | 2,018.1 | 248.30 (`61.2%`) | 427.38 (`96.8%`) | 315.63 | 21,523 (`314.0%`) | **343.8** | 64.1 | 9.4 | **553.4** | `rc=0` |
| `native_root` / Plain | 2,036.5 | 223.97 (`57.3%`) | 433.16 (`98.0%`) | 291.58 (`68.2%`) | 20,904 (`277.8%`) | 367.9 | **58.7** | 8.3 | 597.3 | `rc=0` |
| `native_root` / FileVault | 1,967.7 | **264.74 (`65.3%`)** | 429.53 (`97.3%`) | 312.50 | 20,659 (`301.4%`) | 366.8 | 67.8 | 8.2 | 599.1 | `rc=0` |

> 注：外置盘 `S_IFBLK` 整盘 GPT、裸 APFS 分区与原生 `4Kn`（4096B 扇区）热挂载均在 **`1.26 ~ 1.41 s`**；`5k Stat` 稳定在 `5.6 ~ 6.6 ms`（`755k ~ 886k files/s`，零跨 VM RPC）。Linux 原生 LUKS2 4K 随机写因宿主机页缓存聚合呈现 `2,255 MiB/s`。

### 4.3 内置高速 PCIe NVMe（`chattr +C`, 严格冷读与动态 BDI 实测）

| 指标 | Linux 原生 btrfs (100%) | anymacfs Round 6 (`aaba56e`) | 说明 |
|---|---:|---:|---|
| 动态 BDI 顺序读 #1（冷读） | 1,610.06 MiB/s | `861.95 MiB/s`（`native_root` FV 达 `930.91 MiB/s`） | 严格 `POSIX_FADV_DONTNEED` 物理闪存冷读，自动由 `128 KiB` 升档至 `2048 KiB` |
| 顺序读后立即 4K 随机读（冷读） | 3,251 IOPS (`12.7 MiB/s`) | **`18,312 ~ 20,318 IOPS`**（`71.5 ~ 79.4 MiB/s`） | 6 次非顺序读自动降档回 `128 KiB`，彻底消除 R5 `1.6k IOPS` 断崖 |
| 动态 BDI 顺序读 #2（温升档） | 1,610.06 MiB/s | **`1,662.34 MiB/s`** | 自动重升 `2048 KiB`，跑满原生单流上限 |
| 4K 随机写 | 73.5k IOPS (`287.1 MiB/s`) | **`73.0k ~ 78.8k IOPS`**（`285 ~ 308 MiB/s`） | 达原生 `99% ~ 107%` |
| 5k 创建 / 冷遍历 / 热遍历 / 删除 | 57.2 / 68.3 / 6.8 / - ms | **`341~400` / `60~85` / `8.1~9.1` / `597~672` ms** | 延迟创建/删除微批默认开启，冷遍历接近或超越原生 `btrfs` |
| 256 MiB 盘内克隆（`cp --reflink`） | 2.01 ms | **`1.93 ms`** | 原生 APFS `clonefile(2)` 写时复制（`104%`） |

---

## 5. 多盘共享 VM 架构升级与实机验证

- **统一共享 VM 与无限槽位**：将 `DEVICE_LAYOUT_REV` 升至 `11`，512B 与 4Kn 共用单一 `{ver}-{cores}c-{ram}m` 快照模板；预置 16 个多队列 `virtio-blk-pci` `blockdev-reopen` 极速热切槽位（12x512B + 4x4Kn，只读盘自动套用临时稀疏 QCOW2 v3 叠加层且原盘 `O_RDONLY`），超出或异构扇区自动溢出至 `nec-usb-xhci`（`p2=15,p3=15`）点分路径级联 `usb-hub` + `usb-storage`。
- **协议、代理与编排隔离**：`anymacfs-proto` / `anymacfs-agent` 新增 `OP_PROBE_DISK_SLOT`（`0x12`）、`OP_UNMOUNT_DISK`（`0x13`）与 `OP_SYNC_VOLUMES`（`0x14`），按 `vol_id` 精确刷盘/释放 FD 而不影响其他已挂载盘；宿主机 `LiveWebController` 按 `mount_id` 维护独立 FUSE3 挂载目录、独立 FileVault 异步解锁、独立 `409 mount_busy` 与安全弹出（末盘弹出且 `stop_vm=true` 时关闭共享 VM 释放内存）；内置 Finder 支持虚拟多根 `/`、跨盘 symlink 逃逸隔离及 RO->RW 跨盘复制。
- **FileVault 解锁后自动挂载竞态修复**：macOS Sequoia 在 `diskutil apfs unlockVolume -nomount` 后仍会由 `diskarbitrationd` 自动挂载加密卷，原流程调用 `/sbin/umount` 会触发重新锁定（`errno=13/5`），且 Sequoia `mount_apfs` 拒绝 `mount -u -o rdonly`（`EINVAL/66`）。现改为原地接管已自动挂载的加密卷（按需 `mount -u -o [rdonly,][noowners]`，若只读原地降级被内核拒绝则仍保留 `noowners` 并由 QEMU `O_RDONLY` 叠加层 + Agent `EROFS` + 宿主机 FUSE/Finder 三重强制只读），同时 `send_error_disk` 透传 UTF-8 错误消息。
- **实测关键指标**：
  - **4 盘混挂**（多卷 APFS RW + FileVault 异步解锁 RW + `0444` HFS+ RO + HFS+ RW）：单 QEMU `RssAnon 1167.7 MiB`，热重启 `2.1 s`，RO 原盘 SHA-256 零变化，2 MiB 跨盘复制 `4 ms`，单盘安全弹出 `736 ms`。
  - **17 盘溢出压测**（12x `virtio-blk` + 5x `usb-storage` 同驻单 QEMU）：`RssAnon 1309.7 MiB`，第 17 盘读写与 SHA-256 一致，全量安全弹出 `14.4 s` 零残留 QEMU/FUSE。
  - **Docker 多盘烟雾测试**：双盘同时挂载、跨盘 256 KiB 复制 SHA-256 一致与独立弹出均通过（容器端口映射需显式传入 `-e WEB_BIND=0.0.0.0`）。

---

## 6. 跨平台演进、守护服务架构与读写访问控制收口

### 6.1 双引擎挂载模式收敛与 Windows 传输/文件系统流水线优化

- **双引擎产品收敛**：桌面端与 CLI 挂载模式收敛为清晰的双路线——**只读模式（纯 Rust 只读驱动 `anymacfs-ro`）**实现零虚拟机、毫秒级挂载 APFS / FileVault / HFS+ / DMG；**读写模式（macOS Recovery 驱动）**通过无头 macOS Recovery + 原版 `apfs.kext` 提供完整读写、本地快照与克隆支持。
- **Windows `UserNetBridge` 与 WinFsp 流水线优化**：
  - 优化 `smoltcp` 用户态网络桥接事件循环与 MTU 9000 数据通道，消除冗余轮询与缓冲拷贝；
  - 改进 WinFsp 读写缓存、目录分页与 WHPX IOThread 协同，屏蔽 QEMU 控制台弹窗，并对实验性 WHPX 快照路径加门控开关。

### 6.2 跨平台特权后台守护服务 + 非特权桌面 UI 架构

- **权限分离与零 TCP 本地 IPC**：桌面端（`anymacfs`）始终以普通登录用户身份运行，通过平台原生本地 IPC 连接后台特权守护服务（`anymacfs-cli daemon`）：
  - **Linux**：Unix Domain Socket（`/run/anymacfs/daemon.sock`），基于内核 `SO_PEERCRED` 校验本地调用方 UID/GID（支持 `root`、同 UID、systemd-logind 活跃用户及非 systemd 桌面用户，拒绝 `nobody` 与无关系统账号），并按调用方用户目录自动推导默认 `MacDrives` 挂载根目录。
  - **Windows**：命名管道（`\\.\pipe\io.anymacfs.daemon`）+ Windows SCM 服务（`--windows-service`），采用受保护 DACL + Medium Integrity Label + `PIPE_REJECT_REMOTE_CLIENTS`；延迟至首帧读取后执行 `ImpersonateNamedPipeClient`，消除读取前模拟态竞态。
- **Session 0 / Session 1 隔离与 `MacDrives` 属主校准**：
  - 服务端通过 `ProcessIdToSessionId` 识别 `Session 0`，在“打开文件夹”接口完成挂载点匹配、路径逃逸及目标存在性校验后再拒绝 `Session 0` 桌面弹窗，桌面端直接在用户交互会话本地唤起文件管理器；
  - 禁止在只读探针（`health` / `status` / `list`）阶段提前创建 `<USERPROFILE>\MacDrives`，仅在默认目录挂载时于客户端模拟态按需建目录，并将 UAC Split-Token 下默认的 `BUILTIN\Administrators` 属主校准为客户端个人 `TokenUser` SID；
  - WinFsp RO/RW 挂载动态调用 `FspFileSystemSetMountPointEx` 注入自相对 `Everyone` 安全描述符，确保普通用户桌面进程可顺畅读写由 `LocalSystem` 服务创建的挂载点。
- **运行期热重连**：桌面端引入守护服务连接池与运行期热重连机制，后台服务重启后 UI 可无感恢复通信与状态同步，同时保持 CLI 前台独立挂载与 `RUN_DIR` 隔离语义不被后台服务串扰。

### 6.3 读写模式下的分区级独立只读/读写开关与跨平台压测

- **全链路 `VolumeAccessTable` 管控**：在读写模式（`read_only=false`）下支持为单个 GPT 分区或 APFS/HFS+ 卷独立设置只读保护，涵盖挂载前预设（CLI `--read-only-partition` / `--read-only-volume` 与 UI 挂载前勾选）与运行期免重启热切换（`POST /api/v1/volumes/access`）。
- **多层强制写保护**：宿主机 FUSE3 / WinFsp 与客体 `anymacfs-agent` 同步生效，在热切换为只读前先刷盘落盘，随后拒绝一切写入、重命名、属性修改与删除（返回 `EROFS` / `STATUS_MEDIA_WRITE_PROTECTED`），切换回读写即刻恢复；只读镜像、快照及全盘只读挂载保持不可变锁定。
- **跨平台 6 阶段真实数据集压测套件与内核修复**：构建覆盖多卷混合读写、并发创建/重命名/大文件校验、运行期动态 RO/RW 热切换与恢复一致性的 6 阶段真实数据集验证套件，在 Linux 与 Windows 双平台排查并闭环了 FUSE/WinFsp 缓存失效、热切换写屏障与目录句柄状态同步等底层缺陷。

### 6.4 全链路健壮性与体验收口

- **休眠唤醒与快照切换 `PEER_MOUNT_BASE` 保留**：在 `MountParams` 与 `PEER_MOUNT_BASE` 任务局部变量中持久化客户端默认挂载根目录，并在 `POST /api/v1/idle/sleep` -> `POST /api/v1/wake` 及 `POST /api/v1/snapshots/mount`（保持共享 VM 温启动 `stop_vm=false`）全链路完整透传，避免唤醒或切快照后挂载路径漂移回守护服务默认目录或丢失分区只读配置。
- **CLI `volume-access` 对齐与打包/停服加固**：新增 `anymacfs-cli volume-access` 子命令（支持 `--mount-id` / `--volume` / `--vol-id` / `--read-only` / `--read-write` / `--json`），默认走守护服务本地 IPC 并支持 `--api-url` HTTP 回退；完善 systemd / Windows 服务安全停服与卸载超时保护。
- **原子持久化配置与设置页诊断能力**：新增 `config_store` 原子写盘（同目录临时文件 + `sync_all` + POSIX `rename` / Windows `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`）及 `GET/POST /api/v1/settings/preferences`，统一持久化空闲休眠时长、默认只读偏好与按目标盘记忆的分区只读列表；设置页补充守护服务运行状态卡片与诊断信息脱敏导出。
- **Windows 宿主机卷热变更感知**：补齐 Windows 侧后台拓扑监控，通过 Win32 `GetLogicalDrives()` 盘符位掩码替代无效的 `/proc/self/mountinfo` 读取，使 Windows 宿主机盘符/卷增删能够实时递增 `disk_topology_seq` 并触发界面刷新。

---

## 7. 存储健康诊断、Time Machine 时间线、`fsck` 安全修复与发布级打磨

- **跨平台磁盘健康 / SMART 遥测**：新增 `GET /api/v1/disks/health`（带 30 秒缓存与 `refresh=true` 强制刷新）与 `anymacfs health <DEVICE> [--refresh] [--json]`，综合 Linux `smartctl`/sysfs 与 Windows NVMe/Storage IOCTL/Reliability Counter 采集温度、健康状态、磨损度（`percentage_used`）、可用备用空间（`available_spare`）、通电时长与介质错误；对磁盘镜像与虚拟盘自动优雅降级为 `status="unsupported"`、`interface_type="Image"|"Virtual"`。
- **Time Machine 备份时间线浏览器**：新增 `GET /api/v1/timemachine/timeline`，同时支持解析 APFS Time Machine 快照（`com.apple.TimeMachine.YYYY-MM-DD-HHMMSS.{backup|local}`）与传统 HFS+ `Backups.backupdb` 目录树，按日期分组与时间点排序展示，支持在 UI 中一键只读挂载任意历史时间点并浏览恢复。
- **在线 `fsck_apfs` / `fsck_hfs` 体检与安全离线修复（`DEVICE_LAYOUT_REV = 13`）**：
  - 协议与 Guest 代理（`anymacfs-proto` / `anymacfs-agent`）新增 `OP_FSCK_CHECK`，支持在线只读体检（`live=true, repair=false`）与离线修复（`live=false, repair=true`），并同步将 `DEVICE_LAYOUT_REV` 递增至 `13` 以自动失效旧版内存 Agent 固化的 `FAST_BOOT` 快照。
  - 宿主机 `POST /api/v1/fsck` 与 CLI `anymacfs fsck [--repair --yes]` 对离线修复执行严格安全门禁：强制要求显式确认（`confirm=true` / `--yes`）、拒绝只读或快照会话、先检测宿主机占用进程（占用则 `409` 阻止），随后按“刷盘 -> 卸载宿主机 FUSE/WinFsp -> 卸载 macOS 卷（保留 QEMU 槽位）-> 执行修复 -> 清理旧会话并自动重挂”闭环执行。
- **WebUI 静态资源 `gzip` 与 `ETag` 缓存加速**：`web/assets` 为 `>= 512 B` 可压缩静态资源（含 ~16 MiB `nsh.*.wasm` 与入口 `index.html`）提供带 LRU 内存缓存的按需 `gzip` 内容协商、`Vary: Accept-Encoding`、弱/强 `ETag` 与 `If-None-Match` -> `304 Not Modified` 零正文响应；入口 HTML/manifest 设为 `no-cache`，内容指纹资产（`nsh.*.wasm`、`assets/*`、`browser.<hex>/*`）设为 `public, max-age=31536000, immutable`。
- **界面框架升级与 Windows 安装包收口**：统一前端升级对齐 `nsh 0.12.0` 与最新 `nsh-wpui`，彻底移除早期已废弃的客户端在线提权接口（统一由后台特权守护服务承接）；Windows Inno Setup 安装包与守护服务脚本对齐注册/启停 Windows SCM 特权服务、静默 WinFsp MSI 及桌面快捷方式，实现普通用户开箱即用。
