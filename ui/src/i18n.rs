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
        _ => {}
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

pub fn eject_done_toast(lang: Lang, display_name: &str) -> String {
    if lang.is_zh() {
        format!("{display_name} 已安全弹出，可安全拔出硬盘")
    } else {
        format!("{display_name} safely ejected. You may unplug the drive.")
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
            "当前以普通用户运行，无权直接读写物理块设备 {path}（已通过系统设备信息识别分区）。挂载物理移动硬盘需要管理员权限。"
        )
    } else {
        format!(
            "Running as a standard user without raw access to {path} (partitions read from system metadata). Administrator privileges are required to mount physical drives."
        )
    }
}

pub fn format_readonly_desc(lang: Lang, detail: Option<&str>) -> String {
    match (lang, detail) {
        (Lang::Zh, Some(d)) => {
            format!("该格式仅支持只读挂载（{d}），已锁定为只读保护模式。")
        }
        (Lang::Zh, None) => "该格式仅支持只读挂载，已锁定为只读保护模式。".to_owned(),
        (Lang::En, Some(d)) => {
            format!("This format supports read-only access only ({d}). Read-only protection is locked on.")
        }
        (Lang::En, None) => {
            "This format supports read-only access only. Read-only protection is locked on.".to_owned()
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
            "“{name}”是电脑的系统内置硬盘，直接挂载存在极高风险。如果只是查看文件，强烈建议保持“只读保护”。确定继续吗？"
        )
    } else {
        format!(
            "\"{name}\" is an internal system disk. Mounting it carries high risk. Keep Read-Only enabled if you only need to view files. Continue?"
        )
    }
}

pub fn mount_other_disk_confirm_message(lang: Lang, name: &str) -> String {
    if lang.is_zh() {
        format!(
            "“{name}”不是常规 Mac 外置硬盘，可能正由系统使用。强行接管可能影响系统或数据，建议保持“只读保护”。确定继续吗？"
        )
    } else {
        format!(
            "\"{name}\" is not a standard external Mac drive and may be in use by the host. Keep Read-Only enabled to reduce risk. Continue?"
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
