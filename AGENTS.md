# AGENTS.md

本文件记录 `anymacfs` 跨平台开发与真机测试中容易踩坑的反直觉约束。详细架构演进与性能基准见 `docs/engineering-history.md`。

## 1. 桌面权限与跨会话隔离（Windows / Linux）

- **特权服务 + 非特权 UI**：桌面端（`anymacfs`）始终以普通登录用户身份运行，通过本机 IPC（Windows `\\.\pipe\io.anymacfs.daemon`、Linux `/run/anymacfs/daemon.sock`）访问后台特权守护服务（`anymacfs-cli daemon`）。
- **禁止在 Session 0 拉起桌面进程**：Windows 服务运行在 `Session 0`（`LocalSystem`）。打开文件夹等桌面交互必须由 `Session 1+` 客户端进程在本地调用 `ShellExecuteExW`；服务端 `has_desktop_gui_session()` 在 `session_id == 0` 时必须拒绝执行（且须排在挂载点匹配、路径逃逸和目标存在性校验之后，避免短路接口安全校验）。
- **Windows UAC Split-Token 目录属主**：提权管理员令牌的 `TokenUser` 是用户个人 SID，但新建对象的默认 `TokenOwner` 是 `BUILTIN\Administrators`（`S-1-5-32-544`）。守护服务不得在只读探针（如 `health` / `list` / `status`）连接时提前创建 `<USERPROFILE>\MacDrives`；仅可在执行未显式指定 `mount_point` 的默认目录挂载时于客户端模拟态按需创建，并将目录 Owner 校准为客户端个人 `TokenUser` SID。

## 2. Windows 远程调试与 E2E 测试（OpenSSH 仅用于开发调试连接）

- **产品零 OpenSSH 依赖**：`anymacfs` 运行期、安装包及宿主机-虚拟机通信（纯 Rust `UserNetBridge` / `virtio-vsock` + 二进制 RPC）均不依赖 OpenSSH；Windows OpenSSH Server 仅用于开发/CI 远程连接测试机。
- **SSH 位于 Session 0 的 GUI 测试跳板**：通过 Windows OpenSSH 登录的终端进程运行在 `Session 0`，无法直接渲染或观察交互式桌面窗口。远程自动化测试真实桌面 UI 时，必须通过交互式计划任务（`schtasks /IT`）配合复制 `SessionId != 0` 的桌面 `explorer.exe` 非提权主令牌（校验 `TokenIsElevated == 0`）在真实用户桌面会话启动被测进程，并在 `finally` 中先 `/End` 再 `/Delete` 计划任务。
- **禁止强杀桌面 `explorer.exe`**：在桌面会话中测试“打开文件夹”后，应通过前后对比枚举新增的 `CabinetWClass` 窗口发送 `WM_CLOSE` 精确关窗以释放挂载点句柄，严禁 `taskkill` 终止用户的桌面 `explorer.exe` 壳进程。
- **测试链接内存峰值与分页文件陷阱**：在 16 GiB 内存 Windows 机器上运行 `cargo test` 时，应传入 `--config profile.test.debug=0 --config profile.dev.debug=0` 关闭巨型测试 PDB 生成；测试机严禁将 Windows `pagefile.sys` 配置在第三方 WinBtrfs（`btrfs.sys`）挂载的分区上，否则高强度内存压缩换页会触发 `MEMORY_MANAGEMENT 0x1A (0x3f)` 页面哈希校验蓝屏。

## 3. `nsh-platform-windows` (`>= 0.11.1`) 窗口特征（上游修复前）

- **双顶层 `NshWindow` 与隐藏宿主窗**：Window Model v2 下，`nsh` 会在同进程内同时创建一个不可见的顶层 `AppView` 宿主窗口和一个真实可见的 `<Window>` 业务主窗口，两者同类名（`NshWindow`）、同标题。枚举或置前主窗口时必须严格要求 `IsWindowVisible(hwnd) != 0` 且为无 owner 顶层有效尺寸窗口，**严禁对 `IsWindowVisible == 0` 的隐藏宿主窗口调用 `ShowWindow`**（否则会弹出空白无渲染死窗）。
- **`WS_EX_NOREDIRECTIONBITMAP` 普遍存在**：在 Windows 11 22H2+ 上，`nsh >= 0.11.1` 对普通不透明 `WindowKind::Normal` 窗口也默认启用 DirectComposition 并设置 `WS_EX_NOREDIRECTIONBITMAP`（`0x00200000`）。不能再用该扩展样式区分隐藏宿主窗与真实主窗；自动化测试对窗口做像素采样防白屏校验时，必须调用 `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT /* 2 */)`。

## 4. 核心引擎与打包红线

- **FUSE 锁序不可违背**：严格遵守 `dir_lookahead -> inodes -> cache` 以及异步句柄 `file.deferred_create -> file.pending_write`，严禁反向持锁或同线程重入 `RwLock::read()`，禁止在 `if let` / `while let` / `match` 条件表达式中直接持锁。
- **内嵌运行时新鲜度与快照版本同步**：构建带 `embedded-runtime` 的发布二进制或 Windows 安装包前，若 `crates/anymacfs-agent` 或 `ui/` 有更新，必须先重编 `x86_64-apple-darwin` target 的 `anymacfs-agent` 并重新执行 `./scripts/build-ui.sh --web-only` 刷新 `ui/dist-web`，切勿直接复用过期的 `.tmp/runtime-bundle*.amfs.zst`。凡修改 `crates/anymacfs-agent` 协议或行为时，须同步递增 `crates/anymacfs/src/qemu/snapshot.rs` 的 `DEVICE_LAYOUT_REV`，自动失效缓存中固化旧版内存 Agent 的 `FAST_BOOT` 快照。
- **跨 Crate 集成测试配置隔离**：Rust 库的 `#[cfg(test)]` 不会在外部集成测试（`tests/*.rs`）或下游 `ui/` crate 测试中被启用；凡涉及宿主机持久化配置（`config.json`、`ui-prefs.json`）的测试，必须在沙箱引擎选项（自定义 `run_dir`）、测试守卫（`ANYMACFS_UI_PREFS_PATH=none`）及 Python E2E/压测脚本（`ANYMACFS_CONFIG_PATH`）显式隔离路径，严禁读写开发机真实 `~/.config/anymacfs/`。
- **`nsh-wpui` 与 `nsh` CLI 版本对齐**：`ui/` 通过相对路径依赖 `../../nsh-wpui`，当 `nsh-wpui` 升级 `nsh-core` 主次版本时，需同步对齐 `ui/Cargo.toml`、`scripts/release.sh` 中的 `NSH_WPUI_REV` 以及本机/构建机的 `nsh` CLI 版本（`nsh upgrade stable`），避免 WebUI WASM 打包报版本不匹配。
