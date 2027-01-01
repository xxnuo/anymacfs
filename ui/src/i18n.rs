use nsh_core::prelude::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    Zh,
    En,
}

impl Lang {
    pub fn detect_initial() -> Self {
        let primary = untracked(nsh_core::prelude::locale);
        if primary.language().eq_ignore_ascii_case("zh") {
            return Self::Zh;
        }
        let settings = untracked(nsh_core::prelude::locale_settings);
        if settings
            .languages
            .iter()
            .any(|l| l.language().eq_ignore_ascii_case("zh"))
        {
            return Self::Zh;
        }
        Self::En
    }

    pub const fn bcp47(self) -> &'static str {
        match self {
            Self::Zh => "zh-CN",
            Self::En => "en-US",
        }
    }

    pub const fn as_pref_str(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }

    pub fn from_pref_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_cn" | "zh-hans" => Some(Self::Zh),
            "en" | "en-us" | "en_us" => Some(Self::En),
            _ => None,
        }
    }

    pub const fn option_label(self) -> &'static str {
        match self {
            Self::Zh => "中文",
            Self::En => "English",
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh,
        }
    }

    pub const fn is_zh(self) -> bool {
        matches!(self, Self::Zh)
    }

    pub const fn pick<'a>(self, zh: &'a str, en: &'a str) -> &'a str {
        match self {
            Self::Zh => zh,
            Self::En => en,
        }
    }

    pub const fn switcher_label(self) -> &'static str {
        match self {
            Self::Zh => "语言: 中文",
            Self::En => "Lang: EN",
        }
    }

    pub const fn switcher_a11y(self) -> &'static str {
        match self {
            Self::Zh => "切换界面语言（中文 / English）",
            Self::En => "Switch language (Chinese / English)",
        }
    }
}

pub fn localize_backend_text(lang: Lang, raw: &str) -> String {
    let trimmed = raw.trim();
    if lang.is_zh() {
        return raw.to_owned();
    }
    match trimmed {
        "未探测" => return "Unprobed".to_owned(),
        "未格式化" => return "Unformatted".to_owned(),
        "外置磁盘" => return "External Disk".to_owned(),
        "已弹出" => return "Ejected".to_owned(),
        "已安全弹出" => return "Safely ejected".to_owned(),
        "已取消挂载" => return "Connection cancelled".to_owned(),
        "已跳过加密卷，正在挂载未加密卷" => {
            return "Skipped encrypted volume; mounting unencrypted volumes".to_owned();
        }
        "正在同步缓存并安全弹出..." => {
            return "Syncing cache and safely ejecting...".to_owned();
        }
        "正在准备虚拟机并挂载文件系统..." => {
            return "Preparing VM and mounting filesystems...".to_owned();
        }
        "正在连接..." => return "Connecting...".to_owned(),
        "正在处理..." => return "Processing...".to_owned(),
        "挂载失败" => return "Mount failed".to_owned(),
        "未知错误" => return "Unknown error".to_owned(),
        "当前为只读模式，无法切换为可读写" => {
            return "Read-Only mode is active; cannot switch to Read-Write".to_owned();
        }
        "该分区为只读格式，无法切换为可读写" => {
            return "This volume format is read-only and cannot be switched to Read-Write"
                .to_owned();
        }
        "快照只读模式下无法切换读写状态" => {
            return "Cannot change read/write access while mounted from a snapshot".to_owned();
        }
        "开源 Rust 只读驱动仅支持只读模式" => {
            return "Open-source Rust read-only driver supports read-only mode only".to_owned();
        }
        "未找到指定分区" => return "Specified volume not found".to_owned(),
        "无法切换分区读写状态" => {
            return "Unable to change volume read/write access".to_owned();
        }
        "当前卷已处于目标状态" => {
            return "Volume is already in the requested access mode".to_owned();
        }
        "当前处于只读模式或该分区格式仅支持只读，固定为只读状态" => {
            return "Read-Only mode is active or this volume format is read-only only".to_owned();
        }
        "当前控制器不支持动态切换分区读写状态" => {
            return "Current controller does not support toggling volume access dynamically"
                .to_owned();
        }
        "当前控制器不支持文件系统体检与修复" => {
            return "Current controller does not support filesystem verification and repair"
                .to_owned();
        }
        "原生只读引擎不支持 fsck_apfs/fsck_hfs，请以 macOS 虚拟机模式挂载后再执行体检或修复" => {
            return "Native read-only engine does not support fsck_apfs/fsck_hfs; mount with the macOS VM driver first"
                .to_owned();
        }
        "macOS Recovery 虚拟机未运行，无法执行文件系统体检或修复" => {
            return "macOS Recovery VM is not running; unable to run filesystem check or repair"
                .to_owned();
        }
        "离线修复需先卸载卷并写入磁盘，请显式确认 confirm=true" => {
            return "Offline repair unmounts the volume and writes to disk; explicit confirmation is required"
                .to_owned();
        }
        "只读挂载或快照会话不支持离线修复，请先以读写模式挂载实时卷" => {
            return "Read-only or snapshot sessions do not support offline repair; mount the live volume read-write first"
                .to_owned();
        }
        "文件系统体检通过，卷状态正常" => {
            return "Filesystem check passed; volume appears OK".to_owned();
        }
        "文件系统体检通过，未发现异常" => {
            return "Filesystem check passed; no issues found".to_owned();
        }
        "文件系统已成功修复，卷状态恢复正常" => {
            return "Filesystem repaired successfully; volume is healthy".to_owned();
        }
        "文件系统状态正常，无需修复" => {
            return "Filesystem is healthy; no repair needed".to_owned();
        }
        "文件系统修复失败，卷仍存在损坏" => {
            return "Filesystem repair failed; volume still has errors".to_owned();
        }
        "文件系统未能完成完整校验，建议以离线模式修复" => {
            return "Volume could not be verified completely; offline repair is recommended"
                .to_owned();
        }
        "文件系统体检发现潜在问题，建议执行离线修复" => {
            return "Potential filesystem issues found; offline repair is recommended".to_owned();
        }
        "文件系统修复未能完全验证，请查看详细日志" => {
            return "Filesystem repair could not be fully verified; inspect the log".to_owned();
        }
        "Guest Agent 未执行离线修复模式，请升级 anymacfs-agent 后重试" => {
            return "Guest Agent did not run offline repair mode; update anymacfs-agent and retry"
                .to_owned();
        }
        "macOS Recovery 虚拟机未运行，无法查询快照" => {
            return "macOS Recovery VM is not running; unable to list snapshots".to_owned();
        }
        "macOS Recovery 虚拟机未运行，无法创建快照" => {
            return "macOS Recovery VM is not running; unable to create snapshot".to_owned();
        }
        "缺少参数 device" | "缺少参数 device，且当前未发现已挂载的 APFS 卷" => {
            return "Missing device parameter and no mounted APFS volume was found".to_owned();
        }
        "挂载目录不存在或不可访问" => {
            return "Mount directory does not exist or is inaccessible".to_owned();
        }
        "当前没有已挂载的硬盘" | "当前未挂载任何磁盘" => {
            return "No drives are currently mounted".to_owned();
        }
        "缺少或无效的 WEB_TOKEN"
        | "缺少或无效的 WEB_TOKEN 认证令牌（请使用 Authorization: Bearer <token> 或 ?token=<token>）" => {
            return "Missing or invalid WEB_TOKEN authentication token".to_owned();
        }
        "未找到匹配的目标分区" => return "No matching target volume found".to_owned(),
        "存在正在启动、解锁或弹出中的硬盘"
        | "存在正在启动、解锁或弹出中的硬盘，请稍后再休眠" => {
            return "A drive is currently starting, unlocking, or ejecting; please wait before sleeping"
                .to_owned();
        }
        "正在切回实时只读 APFS 卷" => {
            return "Switching back to live read-only APFS volume".to_owned();
        }
        "正在切回实时可读写 APFS 卷" => {
            return "Switching back to live read-write APFS volume".to_owned();
        }
        "当前运行于无图形桌面或后台服务会话，无法打开系统文件管理器" => {
            return "Cannot open file manager in a headless or background service session"
                .to_owned();
        }
        "该硬盘或镜像已在挂载列表中" => {
            return "This drive or disk image is already mounted".to_owned();
        }
        "请求参数 target 不能为空" => return "Target path cannot be empty".to_owned(),
        "device 与 passphrase 均不能为空" => {
            return "Device and password cannot be empty".to_owned();
        }
        "密码正确，正在打开硬盘..." => {
            return "Password accepted, opening drive...".to_owned();
        }
        "密码错误，加密卷解锁失败" => {
            return "Incorrect password; failed to unlock encrypted volume".to_owned();
        }
        "已跳过加密分区，正在打开未加密分区"
        | "已跳过加密卷，正在仅挂载同盘未加密卷" => {
            return "Skipped encrypted volume; opening unencrypted volumes".to_owned();
        }
        "当前无等待解锁的虚拟机会话" => {
            return "No active VM session waiting for unlock".to_owned();
        }
        "无法跳过加密卷" => return "Unable to skip encrypted volume".to_owned(),
        "不支持的镜像格式" => return "Unsupported disk image format".to_owned(),
        "路径包含非法空字符" => return "Path contains invalid null character".to_owned(),
        "不允许越界路径" | "目标路径超出挂载目录范围" => {
            return "Path escapes the mount directory".to_owned();
        }
        "快照名称不能为空，且不能包含 '/' 或空字符"
        | "快照名称不能包含 '/' 或空字符" => {
            return "Snapshot name is invalid and cannot contain '/' or null characters".to_owned();
        }
        "安全弹出完成，可安全拔出硬盘" => {
            return "Safely ejected. You may unplug the drive.".to_owned();
        }
        "有程序正在使用该硬盘中的文件，为防止数据损坏已暂停弹出。请先关闭相关程序后再重试。" => {
            return "Applications are still using files on this drive. Close them and try again."
                .to_owned();
        }
        "有程序正在使用已挂载硬盘中的文件，为防止数据损坏已暂停休眠。" => {
            return "Applications are still using mounted drives; sleep paused to protect data."
                .to_owned();
        }
        "正在连接硬盘，请稍候..." => return "Connecting drive, please wait...".to_owned(),
        "正在唤醒并重新连接硬盘，请稍候..." => {
            return "Waking and reconnecting drives, please wait...".to_owned();
        }
        "正在唤醒并重新连接硬盘，请勿重复请求" => {
            return "Already waking and reconnecting drives".to_owned();
        }
        "正在取消挂载并释放设备..." => {
            return "Cancelling connection and releasing device...".to_owned();
        }
        "正在将缓存数据安全刷入物理硬盘..." => {
            return "Flushing cached writes safely to drive...".to_owned();
        }
        "正在检查磁盘锁与安全状态..." => {
            return "Checking drive locks and safety state...".to_owned();
        }
        "当前无活动挂载，存储引擎已处于休眠状态" => {
            return "No active mounts; storage engine is already sleeping".to_owned();
        }
        "当前会话不处于自动休眠状态" => {
            return "Session is not currently sleeping".to_owned();
        }
        "当前无已挂载或历史目标磁盘，请先挂载磁盘" => {
            return "No mounted or recent target drive available".to_owned();
        }
        "未找到上次挂载配置，无法执行热唤醒"
        | "未找到有效的休眠磁盘配置，无法执行热唤醒" => {
            return "No previous mount configuration found to wake".to_owned();
        }
        "未注入挂载控制器" => return "Mount controller is not initialized".to_owned(),
        "未识别文件系统" => return "Unrecognized filesystem".to_owned(),
        "磁盘镜像不支持 SMART 健康检测" => {
            return "SMART health monitoring is not supported for disk images".to_owned();
        }
        "虚拟磁盘不支持 SMART 健康检测" => {
            return "SMART health monitoring is not supported for virtual disks".to_owned();
        }
        "读取 SMART 健康信息需要特权后台服务或管理员权限" => {
            return "Background service or administrator privileges are required to read SMART health"
                .to_owned();
        }
        "读取完整 SMART 健康信息需要特权后台服务或管理员权限"
        | "读取完整 SMART 健康信息需要管理员或后台服务权限" => {
            return "Background service or administrator privileges are required for full SMART health"
                .to_owned();
        }
        "磁盘当前处于休眠/待机状态，已跳过唤醒以保护磁盘" => {
            return "Drive is in standby/sleep mode; wake skipped to protect the drive".to_owned();
        }
        "当前设备不支持 SMART 健康信息查询" => {
            return "SMART health telemetry is not supported on this device".to_owned();
        }
        "当前设备或 USB 桥接芯片不支持 SMART 健康信息查询" => {
            return "SMART health telemetry is not supported on this device or USB bridge"
                .to_owned();
        }
        "未安装 smartctl（smartmontools），无法读取完整 SMART 数据" => {
            return "smartctl (smartmontools) is not installed; full SMART data unavailable"
                .to_owned();
        }
        "未安装 smartctl（smartmontools），仅展示系统传感器基础信息" => {
            return "smartctl is not installed; showing basic system sensor metrics only".to_owned();
        }
        "smartctl 查询超时，已回退展示系统基础信息" => {
            return "smartctl query timed out; showing basic system info".to_owned();
        }
        "未找到对应的物理块设备或无法读取 SMART 信息" => {
            return "Physical block device not found or SMART telemetry unavailable".to_owned();
        }
        "仅获取到系统传感器基础信息" => {
            return "Showing basic system sensor metrics only".to_owned();
        }
        "请求参数 device 不能为空" => return "Device parameter cannot be empty".to_owned(),
        _ => {}
    }
    if let Some(rest) = trimmed.strip_prefix("挂载目录不存在或不可访问: ") {
        return format!("Mount directory does not exist or is inaccessible: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("不支持的镜像格式: ") {
        return format!("Unsupported disk image format: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("未找到对应的已挂载硬盘会话: ") {
        return format!("Mounted drive session not found: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("目标路径不存在: ") {
        return format!("Target path does not exist: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("打开系统文件管理器失败: ") {
        return format!("Failed to open file manager: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("安全卸载失败: ") {
        return format!("Safe eject failed: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("休眠释放内存失败: ") {
        return format!("Failed to sleep and free memory: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("无效的 JSON 请求体: ") {
        return format!("Invalid JSON request body: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("正在以只读方式重新挂载 APFS 快照 '") {
        let snap = rest.trim_end_matches('\'');
        return format!("Remounting APFS snapshot '{snap}' read-only");
    }
    if let Some(rest) = trimmed.strip_prefix("检测到目标 ") {
        if let Some(target) = rest.strip_suffix(" 的关联分区已在宿主机挂载，需您确认后才能安全卸载并继续挂载") {
            return format!(
                "Partitions of {target} are mounted by the host. Confirm to safely unmount them and continue."
            );
        }
        if let Some(target) = rest.strip_suffix(" 的关联分区已在宿主机挂载，当前无法自动卸载") {
            return format!(
                "Partitions of {target} are mounted by the host and cannot be unmounted automatically."
            );
        }
    }
    if let Some(rest) = trimmed.strip_prefix("已将 ") {
        if let Some(name) = rest.strip_suffix(" 设为只读") {
            return format!("{name} set to Read-Only");
        }
        if let Some(name) = rest.strip_suffix(" 设为可读写") {
            return format!("{name} set to Read-Write");
        }
        if let Some(name) = rest.strip_suffix(" 切换为只读") {
            return format!("{name} switched to Read-Only");
        }
        if let Some(name) = rest.strip_suffix(" 切换为可读写") {
            return format!("{name} switched to Read-Write");
        }
    }
    if trimmed.contains("已开始挂载流程") || trimmed.contains("/api/") || trimmed.contains("轮询")
    {
        return "Connecting drive, please wait...".to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("静态 QEMU 未编译 ") {
        let driver = rest.strip_suffix(" 驱动").unwrap_or(rest);
        return format!("Static QEMU does not include the {driver} driver");
    }
    if let Some(name) = trimmed.strip_suffix(" 已安全弹出") {
        return format!("{name} safely ejected");
    }
    if trimmed == "检测到关联分区已挂载，需确认后安全卸载" {
        return "Host-mounted partitions detected; confirm to safely unmount them first."
            .to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("网络请求失败: ") {
        return format!("Network error: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("响应解析失败: ") {
        return format!("Response parse error: {rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("文件系统体检发现异常（退出码 ") {
        let code = rest.split('）').next().unwrap_or(rest);
        return format!("Filesystem check found issues (exit code {code}); offline repair is recommended");
    }
    if let Some(rest) = trimmed.strip_prefix("文件系统修复未完成（退出码 ") {
        let code = rest.split('）').next().unwrap_or(rest);
        return format!("Filesystem repair did not complete (exit code {code}); inspect the log");
    }
    if let Some(rest) = trimmed.strip_prefix("请求失败 (HTTP ") {
        return format!("Request failed (HTTP {rest}");
    }
    raw.to_owned()
}

pub fn mounted_count_pill(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("已挂载 {count} 盘")
    } else if count == 1 {
        "1 mounted".to_owned()
    } else {
        format!("{count} mounted")
    }
}

pub fn partition_count(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("{count} 个分区")
    } else if count == 1 {
        "1 volume".to_owned()
    } else {
        format!("{count} volumes")
    }
}

pub fn partition_count_value(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("{count} 个")
    } else {
        count.to_string()
    }
}

pub fn tray_tooltip_mounted(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("AnyMacFS - 已挂载 {count} 块磁盘")
    } else if count == 1 {
        "AnyMacFS - 1 drive mounted".to_owned()
    } else {
        format!("AnyMacFS - {count} drives mounted")
    }
}

pub fn hotplug_banner_title(lang: Lang, model: &str, size: &str, fs: &str) -> String {
    if lang.is_zh() {
        format!("检测到新插入移动硬盘: {model} ({size} · {fs})")
    } else {
        format!("New drive detected: {model} ({size} · {fs})")
    }
}

pub fn tray_hotplug_title(lang: Lang, model: &str, size: &str) -> String {
    if lang.is_zh() {
        format!("新插入: {model} ({size})")
    } else {
        format!("Plugged in: {model} ({size})")
    }
}

pub fn copied_toast(lang: Lang, label: &str) -> String {
    if lang.is_zh() {
        format!("已复制{label}")
    } else {
        format!("Copied {label}")
    }
}

pub fn copy_failed_toast(lang: Lang, label: &str) -> String {
    if lang.is_zh() {
        format!("复制{label}失败，无法访问系统剪贴板")
    } else {
        format!("Failed to copy {label}: clipboard unavailable")
    }
}

pub fn eject_done_toast(lang: Lang, display_name: &str) -> String {
    if lang.is_zh() {
        format!("{display_name} 已安全弹出，可安全拔出硬盘")
    } else {
        format!("{display_name} safely ejected. You may unplug the drive.")
    }
}

pub fn volume_access_updated_toast(lang: Lang, name: &str, read_only: bool) -> String {
    match (lang, read_only) {
        (Lang::Zh, true) => format!("已将 {name} 设为只读"),
        (Lang::Zh, false) => format!("已将 {name} 设为可读写"),
        (Lang::En, true) => format!("{name} set to Read-Only"),
        (Lang::En, false) => format!("{name} set to Read-Write"),
    }
}

pub fn idle_updated_toast(lang: Lang, label: &str) -> String {
    if lang.is_zh() {
        format!("自动释放设置已更新: {label}")
    } else {
        format!("Auto-release timeout updated: {label}")
    }
}

pub fn file_picker_error(lang: Lang, err: &str) -> String {
    if lang.is_zh() {
        format!("无法打开文件选择器: {err}")
    } else {
        format!("Unable to open file picker: {err}")
    }
}

pub fn snapshot_created_toast(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("已创建快照 {name}")
    } else {
        format!("Snapshot created: {name}")
    }
}

pub fn snapshot_mounted_toast(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("已以快照 {name} 只读挂载")
    } else {
        format!("Mounted snapshot {name} (read-only)")
    }
}

pub fn snapshot_mode_title(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("当前处于快照只读模式: {name}")
    } else {
        format!("Snapshot read-only mode: {name}")
    }
}

pub fn unencrypted_volumes_hint(lang: Lang, names: &str) -> String {
    if lang.is_zh() {
        format!(
            "检测到这块硬盘还有未加密的分区: {names}。如果不记得密码，可以点击“跳过加密分区”，直接打开未加密的分区。"
        )
    } else {
        format!(
            "Unencrypted volumes found on this drive: {names}. If you don't have the password, choose \"Skip encrypted\" to open them directly."
        )
    }
}

pub fn storage_summary_text(lang: Lang, used: &str, total: &str, free: &str) -> String {
    if lang.is_zh() {
        format!("已用 {used} / {total} · 可用 {free}")
    } else {
        format!("Used {used} / {total} · Free {free}")
    }
}

pub fn volume_used_of_total(lang: Lang, used: &str, total: &str) -> String {
    if lang.is_zh() {
        format!("已用 {used} / {total}")
    } else {
        format!("Used {used} / {total}")
    }
}

pub fn volume_free_text(lang: Lang, free: &str) -> String {
    if lang.is_zh() {
        format!("可用 {free}")
    } else {
        format!("Free {free}")
    }
}

pub fn access_denied_desc(lang: Lang, path: &str) -> String {
    if lang.is_zh() {
        format!(
            "当前未连接 AnyMacFS 特权后台服务，无权直接读写物理块设备 {path}。请启动后台守护服务后再挂载物理移动硬盘。"
        )
    } else {
        format!(
            "AnyMacFS background service is not running, so raw access to {path} is unavailable. Start the background service to mount physical drives."
        )
    }
}

pub fn format_readonly_desc(lang: Lang, detail: Option<&str>) -> String {
    match (lang, detail) {
        (Lang::Zh, Some(d)) => {
            format!("该格式仅支持只读挂载（{d}），已锁定为只读模式。")
        }
        (Lang::Zh, None) => "该格式仅支持只读挂载，已锁定为只读模式。".to_owned(),
        (Lang::En, Some(d)) => {
            format!("This format supports read-only access only ({d}). Read-Only mode is locked on.")
        }
        (Lang::En, None) => {
            "This format supports read-only access only. Read-Only mode is locked on.".to_owned()
        }
    }
}

pub fn eject_confirm_message(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("即将安全断开“{name}”。请先确保没有正在复制或未保存的文件。")
    } else {
        format!("Safely disconnect \"{name}\"? Make sure no files are being copied or left unsaved.")
    }
}

pub fn cancel_confirm_message(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("将停止连接“{name}”，不会修改硬盘中的任何数据。")
    } else {
        format!("Stop connecting \"{name}\"? No data on the drive will be modified.")
    }
}

pub fn force_unmount_confirm_message(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!(
            "仍有程序正在使用“{name}”。强制弹出可能导致未保存的文件损坏或丢失，确定继续吗？"
        )
    } else {
        format!(
            "Processes are still using \"{name}\". Force ejecting may corrupt or lose unsaved files. Continue?"
        )
    }
}

pub fn mount_system_disk_confirm_message(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!(
            "“{name}”是电脑的系统内置硬盘，直接挂载存在极高风险。如果只是查看文件，强烈建议保持“只读模式”。确定继续吗？"
        )
    } else {
        format!(
            "\"{name}\" is an internal system disk. Mounting it carries high risk. Keep Read-Only mode enabled if you only need to view files. Continue?"
        )
    }
}

pub fn mount_other_disk_confirm_message(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!(
            "“{name}”不是常规 Mac 外置硬盘，可能正由系统使用。强行接管可能影响系统或数据，建议保持“只读模式”。确定继续吗？"
        )
    } else {
        format!(
            "\"{name}\" is not a standard external Mac drive and may be in use by the host. Keep Read-Only mode enabled to reduce risk. Continue?"
        )
    }
}

pub fn notify_mounted_body(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("{name} 已挂载，可打开文件")
    } else {
        format!("{name} is mounted and ready to open")
    }
}

pub fn notify_locked_body(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!("{name} 已加密，点击托盘输入密码")
    } else {
        format!("{name} is encrypted. Click the tray icon to enter the password.")
    }
}

pub fn images_section_title(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        if count > 0 {
            format!("磁盘镜像 ({count})")
        } else {
            "磁盘镜像".to_owned()
        }
    } else if count > 0 {
        format!("Disk Images ({count})")
    } else {
        "Disk Images".to_owned()
    }
}

pub fn non_mac_section_title(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("其他非 Mac 磁盘 ({count})")
    } else {
        format!("Other Non-Mac Disks ({count})")
    }
}

pub fn disk_health_status_label(lang: Lang, status: &str) -> &'static str {
    match status.trim().to_ascii_lowercase().as_str() {
        "healthy" => lang.pick("健康", "Healthy"),
        "warning" => lang.pick("警告", "Warning"),
        "critical" => lang.pick("严重", "Critical"),
        "standby" => lang.pick("休眠", "Standby"),
        "permission_denied" => lang.pick("需后台服务权限", "Permission Required"),
        _ => lang.pick("不支持", "Unsupported"),
    }
}

pub fn disk_health_source_label(lang: Lang, source: &str) -> Option<&'static str> {
    match source.trim().to_ascii_lowercase().as_str() {
        "smartctl" => Some("smartctl"),
        "win_nvme_ioctl" => Some(lang.pick("NVMe 原生", "NVMe IOCTL")),
        "win_storage_ioctl" => Some(lang.pick("系统存储接口", "Storage IOCTL")),
        "win_reliability_counter" => Some(lang.pick("Windows 可靠性计数器", "Reliability Counter")),
        "linux_sysfs" => Some(lang.pick("系统传感器", "Linux sysfs")),
        _ => None,
    }
}

pub fn format_power_on_hours(lang: Lang, hours: u64) -> String {
    let days = hours / 24;
    if lang.is_zh() {
        if days > 0 {
            format!("{hours} 小时（约 {days} 天）")
        } else {
            format!("{hours} 小时")
        }
    } else if days > 0 {
        format!("{hours} hrs ({days} days)")
    } else {
        format!("{hours} hrs")
    }
}

pub fn format_power_cycles(lang: Lang, cycles: u64) -> String {
    if lang.is_zh() {
        format!("{cycles} 次")
    } else {
        format!("{cycles}")
    }
}

pub fn disk_health_wear_summary(lang: Lang, percentage_used: u8) -> String {
    let used = percentage_used.min(100);
    let remaining = 100u8.saturating_sub(used);
    if lang.is_zh() {
        format!("剩余 {remaining}%（已磨损 {used}%）")
    } else {
        format!("{remaining}% left ({used}% used)")
    }
}

pub fn tm_format_badge(lang: Lang, format: &str) -> &'static str {
    match format.trim() {
        "hfs_backupdb" => lang.pick("HFS+ 时间机器", "HFS+ Time Machine"),
        _ => lang.pick("APFS 时间机器", "APFS Time Machine"),
    }
}

pub fn tm_backup_count_label(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("{count} 个备份点")
    } else if count == 1 {
        "1 backup".to_owned()
    } else {
        format!("{count} backups")
    }
}

pub fn tm_day_group_count(lang: Lang, count: usize) -> String {
    if lang.is_zh() {
        format!("{count} 个时间点")
    } else if count == 1 {
        "1 snapshot".to_owned()
    } else {
        format!("{count} snapshots")
    }
}

pub fn tm_entry_kind_badge(lang: Lang, kind: &str) -> &'static str {
    match kind.trim() {
        "apfs_local" => lang.pick("本地快照", "Local Snapshot"),
        "hfs_backupdb" => lang.pick("HFS+ 备份", "HFS+ Backup"),
        _ => lang.pick("备份", "Backup"),
    }
}

pub fn tm_time_span_summary(lang: Lang, earliest_iso: Option<&str>, latest_iso: Option<&str>) -> String {
    let fmt_iso = |iso: &str| iso.replace('T', " ");
    match (
        earliest_iso.map(str::trim).filter(|s| !s.is_empty()),
        latest_iso.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(early), Some(late)) if early != late => {
            if lang.is_zh() {
                format!("跨度 {} ~ {}", fmt_iso(early), fmt_iso(late))
            } else {
                format!("Span {} ~ {}", fmt_iso(early), fmt_iso(late))
            }
        }
        (Some(only), _) | (_, Some(only)) => {
            if lang.is_zh() {
                format!("时间点 {}", fmt_iso(only))
            } else {
                format!("At {}", fmt_iso(only))
            }
        }
        (None, None) => String::new(),
    }
}

pub fn fsck_repair_confirm_message(lang: Lang, display_name: &str, volume_name: &str) -> String {
    if lang.is_zh() {
        format!(
            "将短暂卸载此硬盘（{display_name} / {volume_name}）执行 fsck 修复并自动重新挂载，请先关闭占用文件。"
        )
    } else {
        format!(
            "This will briefly unmount this drive ({display_name} / {volume_name}) to run fsck repair and automatically remount it. Please close any open files first."
        )
    }
}

pub fn fsck_status_label(lang: Lang, clean: bool, repaired: bool) -> &'static str {
    if repaired {
        lang.pick("已修复", "Repaired")
    } else if clean {
        lang.pick("健康正常", "Healthy")
    } else {
        lang.pick("发现异常", "Issues Found")
    }
}

pub fn fsck_meta_summary(
    lang: Lang,
    mode: &str,
    duration_ms: u64,
    remounted: bool,
) -> String {
    let secs = duration_ms as f64 / 1000.0;
    let dur = if duration_ms < 1000 {
        format!("{duration_ms} ms")
    } else {
        format!("{secs:.2}s")
    };
    let mode_label = if mode == "repair" {
        lang.pick("离线修复", "Offline Repair")
    } else {
        lang.pick("在线体检", "Online Verify")
    };
    if mode == "repair" {
        let remount_label = if remounted {
            lang.pick("已自动重挂", "Remounted")
        } else {
            lang.pick("未自动重挂", "Not Remounted")
        };
        format!("{mode_label} · {dur} · {remount_label}")
    } else {
        format!("{mode_label} · {dur}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_cjk(s: &str) -> bool {
        s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
    }

    #[test]
    fn lang_metadata_and_toggle() {
        assert_eq!(Lang::Zh.bcp47(), "zh-CN");
        assert_eq!(Lang::En.bcp47(), "en-US");
        assert!(Lang::Zh.is_zh());
        assert!(!Lang::En.is_zh());
        assert_eq!(Lang::Zh.toggle(), Lang::En);
        assert_eq!(Lang::En.toggle(), Lang::Zh);
        assert_eq!(Lang::Zh.pick("中", "EN"), "中");
        assert_eq!(Lang::En.pick("中", "EN"), "EN");
        assert!(has_cjk(Lang::Zh.switcher_label()));
        assert!(!has_cjk(Lang::En.switcher_label()));
        assert!(has_cjk(Lang::Zh.switcher_a11y()));
        assert!(!has_cjk(Lang::En.switcher_a11y()));
    }

    #[test]
    fn locale_completeness_en_and_zh_cn_all_helpers() {
        let pairs: Vec<(&str, String, String)> = vec![
            (
                "mounted_count_pill(1)",
                mounted_count_pill(Lang::Zh, 1),
                mounted_count_pill(Lang::En, 1),
            ),
            (
                "mounted_count_pill(3)",
                mounted_count_pill(Lang::Zh, 3),
                mounted_count_pill(Lang::En, 3),
            ),
            (
                "partition_count(1)",
                partition_count(Lang::Zh, 1),
                partition_count(Lang::En, 1),
            ),
            (
                "partition_count(2)",
                partition_count(Lang::Zh, 2),
                partition_count(Lang::En, 2),
            ),
            (
                "partition_count_value",
                partition_count_value(Lang::Zh, 4),
                partition_count_value(Lang::En, 4),
            ),
            (
                "tray_tooltip_mounted(1)",
                tray_tooltip_mounted(Lang::Zh, 1),
                tray_tooltip_mounted(Lang::En, 1),
            ),
            (
                "tray_tooltip_mounted(2)",
                tray_tooltip_mounted(Lang::Zh, 2),
                tray_tooltip_mounted(Lang::En, 2),
            ),
            (
                "hotplug_banner_title",
                hotplug_banner_title(Lang::Zh, "SSD", "1 TB", "APFS"),
                hotplug_banner_title(Lang::En, "SSD", "1 TB", "APFS"),
            ),
            (
                "tray_hotplug_title",
                tray_hotplug_title(Lang::Zh, "SSD", "1 TB"),
                tray_hotplug_title(Lang::En, "SSD", "1 TB"),
            ),
            (
                "copied_toast",
                copied_toast(Lang::Zh, "path"),
                copied_toast(Lang::En, "path"),
            ),
            (
                "copy_failed_toast",
                copy_failed_toast(Lang::Zh, "path"),
                copy_failed_toast(Lang::En, "path"),
            ),
            (
                "eject_done_toast",
                eject_done_toast(Lang::Zh, "MacSSD"),
                eject_done_toast(Lang::En, "MacSSD"),
            ),
            (
                "volume_access_updated_toast(ro)",
                volume_access_updated_toast(Lang::Zh, "Archive", true),
                volume_access_updated_toast(Lang::En, "Archive", true),
            ),
            (
                "volume_access_updated_toast(rw)",
                volume_access_updated_toast(Lang::Zh, "Archive", false),
                volume_access_updated_toast(Lang::En, "Archive", false),
            ),
            (
                "idle_updated_toast",
                idle_updated_toast(Lang::Zh, "5 min"),
                idle_updated_toast(Lang::En, "5 min"),
            ),
            (
                "file_picker_error",
                file_picker_error(Lang::Zh, "cancelled"),
                file_picker_error(Lang::En, "cancelled"),
            ),
            (
                "snapshot_created_toast",
                snapshot_created_toast(Lang::Zh, "snap1"),
                snapshot_created_toast(Lang::En, "snap1"),
            ),
            (
                "snapshot_mounted_toast",
                snapshot_mounted_toast(Lang::Zh, "snap1"),
                snapshot_mounted_toast(Lang::En, "snap1"),
            ),
            (
                "snapshot_mode_title",
                snapshot_mode_title(Lang::Zh, "snap1"),
                snapshot_mode_title(Lang::En, "snap1"),
            ),
            (
                "unencrypted_volumes_hint",
                unencrypted_volumes_hint(Lang::Zh, "Data"),
                unencrypted_volumes_hint(Lang::En, "Data"),
            ),
            (
                "storage_summary_text",
                storage_summary_text(Lang::Zh, "10 GiB", "100 GiB", "90 GiB"),
                storage_summary_text(Lang::En, "10 GiB", "100 GiB", "90 GiB"),
            ),
            (
                "volume_used_of_total",
                volume_used_of_total(Lang::Zh, "10 GiB", "100 GiB"),
                volume_used_of_total(Lang::En, "10 GiB", "100 GiB"),
            ),
            (
                "volume_free_text",
                volume_free_text(Lang::Zh, "90 GiB"),
                volume_free_text(Lang::En, "90 GiB"),
            ),
            (
                "access_denied_desc",
                access_denied_desc(Lang::Zh, "/dev/sdb"),
                access_denied_desc(Lang::En, "/dev/sdb"),
            ),
            (
                "format_readonly_desc(Some)",
                format_readonly_desc(Lang::Zh, Some("UDZO")),
                format_readonly_desc(Lang::En, Some("UDZO")),
            ),
            (
                "format_readonly_desc(None)",
                format_readonly_desc(Lang::Zh, None),
                format_readonly_desc(Lang::En, None),
            ),
            (
                "eject_confirm_message",
                eject_confirm_message(Lang::Zh, "MacSSD"),
                eject_confirm_message(Lang::En, "MacSSD"),
            ),
            (
                "cancel_confirm_message",
                cancel_confirm_message(Lang::Zh, "MacSSD"),
                cancel_confirm_message(Lang::En, "MacSSD"),
            ),
            (
                "force_unmount_confirm_message",
                force_unmount_confirm_message(Lang::Zh, "MacSSD"),
                force_unmount_confirm_message(Lang::En, "MacSSD"),
            ),
            (
                "mount_system_disk_confirm_message",
                mount_system_disk_confirm_message(Lang::Zh, "nvme0n1"),
                mount_system_disk_confirm_message(Lang::En, "nvme0n1"),
            ),
            (
                "mount_other_disk_confirm_message",
                mount_other_disk_confirm_message(Lang::Zh, "sda"),
                mount_other_disk_confirm_message(Lang::En, "sda"),
            ),
            (
                "notify_mounted_body",
                notify_mounted_body(Lang::Zh, "MacSSD"),
                notify_mounted_body(Lang::En, "MacSSD"),
            ),
            (
                "notify_locked_body",
                notify_locked_body(Lang::Zh, "MacSSD"),
                notify_locked_body(Lang::En, "MacSSD"),
            ),
            (
                "images_section_title(0)",
                images_section_title(Lang::Zh, 0),
                images_section_title(Lang::En, 0),
            ),
            (
                "images_section_title(2)",
                images_section_title(Lang::Zh, 2),
                images_section_title(Lang::En, 2),
            ),
            (
                "non_mac_section_title",
                non_mac_section_title(Lang::Zh, 1),
                non_mac_section_title(Lang::En, 1),
            ),
        ];

        for (name, zh, en) in pairs {
            assert!(!zh.is_empty(), "{name}: zh empty");
            assert!(!en.is_empty(), "{name}: en empty");
            assert_ne!(zh, en, "{name}: zh and en must differ");
            assert!(has_cjk(&zh), "{name}: expected Chinese characters in `{zh}`");
            assert!(
                !has_cjk(&en),
                "{name}: unexpected Chinese characters leaked into English `{en}`"
            );
        }

        // English singular/plural grammar checks.
        assert_eq!(partition_count(Lang::En, 1), "1 volume");
        assert_eq!(partition_count(Lang::En, 2), "2 volumes");
        assert_eq!(tray_tooltip_mounted(Lang::En, 1), "AnyMacFS - 1 drive mounted");
        assert_eq!(tray_tooltip_mounted(Lang::En, 3), "AnyMacFS - 3 drives mounted");
    }

    #[test]
    fn localize_backend_text_translates_known_chinese_messages_to_english() {
        let cases = [
            ("未探测", "Unprobed"),
            ("未格式化", "Unformatted"),
            ("外置磁盘", "External Disk"),
            ("已弹出", "Ejected"),
            ("已安全弹出", "Safely ejected"),
            ("已取消挂载", "Connection cancelled"),
            (
                "已跳过加密卷，正在挂载未加密卷",
                "Skipped encrypted volume; mounting unencrypted volumes",
            ),
            (
                "正在同步缓存并安全弹出...",
                "Syncing cache and safely ejecting...",
            ),
            (
                "正在准备虚拟机并挂载文件系统...",
                "Preparing VM and mounting filesystems...",
            ),
            ("正在连接...", "Connecting..."),
            ("正在处理...", "Processing..."),
            ("挂载失败", "Mount failed"),
            ("未知错误", "Unknown error"),
            (
                "已开始挂载流程，请轮询 /api/v1/status",
                "Connecting drive, please wait...",
            ),
            (
                "静态 QEMU 未编译 vdi 驱动",
                "Static QEMU does not include the vdi driver",
            ),
            ("MacSSD 已安全弹出", "MacSSD safely ejected"),
            (
                "检测到关联分区已挂载，需确认后安全卸载",
                "Host-mounted partitions detected; confirm to safely unmount them first.",
            ),
            ("网络请求失败: timeout", "Network error: timeout"),
            ("响应解析失败: eof", "Response parse error: eof"),
            ("请求失败 (HTTP 500)", "Request failed (HTTP 500)"),
            ("已将 Archive 设为只读", "Archive set to Read-Only"),
            ("已将 Archive 设为可读写", "Archive set to Read-Write"),
            ("已将 Data 切换为只读", "Data switched to Read-Only"),
            ("已将 Data 切换为可读写", "Data switched to Read-Write"),
            (
                "当前为只读模式，无法切换为可读写",
                "Read-Only mode is active; cannot switch to Read-Write",
            ),
            (
                "该分区为只读格式，无法切换为可读写",
                "This volume format is read-only and cannot be switched to Read-Write",
            ),
            (
                "快照只读模式下无法切换读写状态",
                "Cannot change read/write access while mounted from a snapshot",
            ),
            (
                "开源 Rust 只读驱动仅支持只读模式",
                "Open-source Rust read-only driver supports read-only mode only",
            ),
            ("未找到指定分区", "Specified volume not found"),
            (
                "无法切换分区读写状态",
                "Unable to change volume read/write access",
            ),
            (
                "当前卷已处于目标状态",
                "Volume is already in the requested access mode",
            ),
            (
                "当前处于只读模式或该分区格式仅支持只读，固定为只读状态",
                "Read-Only mode is active or this volume format is read-only only",
            ),
            (
                "macOS Recovery 虚拟机未运行，无法查询快照",
                "macOS Recovery VM is not running; unable to list snapshots",
            ),
            (
                "缺少参数 device",
                "Missing device parameter and no mounted APFS volume was found",
            ),
            (
                "挂载目录不存在或不可访问",
                "Mount directory does not exist or is inaccessible",
            ),
            (
                "挂载目录不存在或不可访问: /mnt/x",
                "Mount directory does not exist or is inaccessible: /mnt/x",
            ),
            ("当前没有已挂载的硬盘", "No drives are currently mounted"),
            (
                "缺少或无效的 WEB_TOKEN",
                "Missing or invalid WEB_TOKEN authentication token",
            ),
            ("未找到匹配的目标分区", "No matching target volume found"),
            (
                "存在正在启动、解锁或弹出中的硬盘",
                "A drive is currently starting, unlocking, or ejecting; please wait before sleeping",
            ),
            (
                "磁盘镜像不支持 SMART 健康检测",
                "SMART health monitoring is not supported for disk images",
            ),
            (
                "虚拟磁盘不支持 SMART 健康检测",
                "SMART health monitoring is not supported for virtual disks",
            ),
            (
                "读取 SMART 健康信息需要特权后台服务或管理员权限",
                "Background service or administrator privileges are required to read SMART health",
            ),
            (
                "磁盘当前处于休眠/待机状态，已跳过唤醒以保护磁盘",
                "Drive is in standby/sleep mode; wake skipped to protect the drive",
            ),
            (
                "文件系统体检通过，卷状态正常",
                "Filesystem check passed; volume appears OK",
            ),
            (
                "文件系统已成功修复，卷状态恢复正常",
                "Filesystem repaired successfully; volume is healthy",
            ),
            (
                "原生只读引擎不支持 fsck_apfs/fsck_hfs，请以 macOS 虚拟机模式挂载后再执行体检或修复",
                "Native read-only engine does not support fsck_apfs/fsck_hfs; mount with the macOS VM driver first",
            ),
            (
                "离线修复需先卸载卷并写入磁盘，请显式确认 confirm=true",
                "Offline repair unmounts the volume and writes to disk; explicit confirmation is required",
            ),
            (
                "只读挂载或快照会话不支持离线修复，请先以读写模式挂载实时卷",
                "Read-only or snapshot sessions do not support offline repair; mount the live volume read-write first",
            ),
        ];

        for (raw, expected_en) in cases {
            assert_eq!(localize_backend_text(Lang::Zh, raw), raw);
            let en = localize_backend_text(Lang::En, raw);
            assert_eq!(en, expected_en, "raw={raw}");
            assert!(!has_cjk(&en), "CJK leaked into English for `{raw}`: `{en}`");
        }

        for st in [
            "healthy",
            "warning",
            "critical",
            "standby",
            "permission_denied",
            "unsupported",
        ] {
            assert!(has_cjk(disk_health_status_label(Lang::Zh, st)));
            assert!(!has_cjk(disk_health_status_label(Lang::En, st)));
        }
        assert!(has_cjk(&format_power_on_hours(Lang::Zh, 48)));
        assert!(!has_cjk(&format_power_on_hours(Lang::En, 48)));
        assert!(has_cjk(&disk_health_wear_summary(Lang::Zh, 12)));
        assert!(!has_cjk(&disk_health_wear_summary(Lang::En, 12)));

        assert!(has_cjk(tm_format_badge(Lang::Zh, "apfs_snapshots")));
        assert!(!has_cjk(tm_format_badge(Lang::En, "apfs_snapshots")));
        assert!(has_cjk(tm_format_badge(Lang::Zh, "hfs_backupdb")));
        assert!(!has_cjk(tm_format_badge(Lang::En, "hfs_backupdb")));
        assert!(has_cjk(&tm_backup_count_label(Lang::Zh, 3)));
        assert!(!has_cjk(&tm_backup_count_label(Lang::En, 3)));
        assert_eq!(tm_backup_count_label(Lang::En, 1), "1 backup");
        assert!(has_cjk(&tm_day_group_count(Lang::Zh, 2)));
        assert!(!has_cjk(&tm_day_group_count(Lang::En, 2)));
        assert_eq!(tm_day_group_count(Lang::En, 1), "1 snapshot");
        for kind in ["apfs_backup", "apfs_local", "hfs_backupdb"] {
            assert!(has_cjk(tm_entry_kind_badge(Lang::Zh, kind)));
            assert!(!has_cjk(tm_entry_kind_badge(Lang::En, kind)));
        }
        assert!(has_cjk(&tm_time_span_summary(
            Lang::Zh,
            Some("2026-12-20T09:00:00"),
            Some("2026-12-28T14:30:15"),
        )));
        assert!(!has_cjk(&tm_time_span_summary(
            Lang::En,
            Some("2026-12-20T09:00:00"),
            Some("2026-12-28T14:30:15"),
        )));

        assert!(has_cjk(&fsck_repair_confirm_message(Lang::Zh, "MacSSD", "Data")));
        assert!(!has_cjk(&fsck_repair_confirm_message(Lang::En, "MacSSD", "Data")));
        assert!(has_cjk(fsck_status_label(Lang::Zh, true, false)));
        assert!(!has_cjk(fsck_status_label(Lang::En, true, false)));
        assert!(has_cjk(fsck_status_label(Lang::Zh, true, true)));
        assert!(!has_cjk(fsck_status_label(Lang::En, true, true)));
        assert!(has_cjk(fsck_status_label(Lang::Zh, false, false)));
        assert!(!has_cjk(fsck_status_label(Lang::En, false, false)));
        assert!(has_cjk(&fsck_meta_summary(Lang::Zh, "repair", 1500, true)));
        assert!(!has_cjk(&fsck_meta_summary(Lang::En, "repair", 1500, true)));
    }
}
