use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use nsh_core::{platform::Os, prelude::*};
use nsh_wpui::{self as wp, ThemeMode};

use crate::{
    api::{ApiClient, ApiError},
    i18n::{self, Lang},
    prefs::UiPreferences,
    types::{
        BusyProcessInfo, DiskHealthInfo, DiskListResult, EngineMode, FsckVolumeRequest,
        FsckVolumeResult, HostDiskInfo, HostMountConflictItem, HostPartitionInfo,
        HotplugPromptEvent, MountRequest, MountedDiskEntry, MountedVolumeStatus,
        ResourceUsageSnapshot, SessionPhase, SetVolumeAccessRequest, TimeMachineTimelineResponse,
        UnmountRequest, UpdatePreferencesRequest, WebSessionSnapshot, is_native_engine,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreference {
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub fn label(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::Zh, Self::System) => "主题: 跟随系统",
            (Lang::Zh, Self::Light) => "主题: 浅色",
            (Lang::Zh, Self::Dark) => "主题: 深色",
            (Lang::En, Self::System) => "Theme: System",
            (Lang::En, Self::Light) => "Theme: Light",
            (Lang::En, Self::Dark) => "Theme: Dark",
        }
    }

    pub const fn short_label(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::Zh, Self::System) => "跟随系统",
            (Lang::Zh, Self::Light) => "浅色",
            (Lang::Zh, Self::Dark) => "深色",
            (Lang::En, Self::System) => "System",
            (Lang::En, Self::Light) => "Light",
            (Lang::En, Self::Dark) => "Dark",
        }
    }

    pub fn from_pref_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn label_zh(self) -> &'static str {
        self.label(Lang::Zh)
    }

    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    pub const fn as_pref_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectedItem {
    Mount(String),
    Volume { mount_id: String, vol_key: String },
    HostDisk(String),
}

pub fn volume_key(v: &MountedVolumeStatus) -> String {
    if !v.dev.trim().is_empty() {
        v.dev.trim().to_owned()
    } else if !v.uuid.trim().is_empty() {
        v.uuid.trim().to_owned()
    } else if !v.name.trim().is_empty() {
        v.name.trim().to_owned()
    } else {
        format!("vol-{}", v.vol_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    UnmountDisk {
        mount_id: String,
        display_name: String,
    },
    UnmountAll,
    CancelMount {
        mount_id: String,
        display_name: String,
    },
    ForceUnmount {
        mount_id: Option<String>,
        target: Option<String>,
        all: bool,
        display_name: String,
    },
    MountProtectedDisk {
        target: String,
        display_name: String,
        read_only: bool,
        is_system_disk: bool,
    },
    FsckRepair {
        mount_id: String,
        device: String,
        volume_name: String,
    },
    SleepNow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmModalState {
    pub action: ConfirmAction,
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub danger: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusyAction {
    Unmount,
    Sleep,
    MountAutoUnmount { target: String, read_only: bool },
    FsckRepair { mount_id: String, device: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConflictModalState {
    pub target: String,
    pub read_only: bool,
    pub message: String,
    pub can_auto_unmount: bool,
    pub blocked_reason: Option<String>,
    pub host_conflicts: Vec<HostMountConflictItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyModalState {
    pub action: BusyAction,
    pub mount_id: Option<String>,
    pub target: Option<String>,
    pub all: bool,
    pub display_name: String,
    pub message: String,
    pub busy_processes: Vec<BusyProcessInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayNotice {
    pub seq: u64,
    pub message: SharedString,
    pub tone: wp::ErrorBarTone,
}

pub fn is_apple_candidate_disk(disk: &HostDiskInfo) -> bool {
    if disk.is_system_disk {
        return false;
    }
    if disk.has_apple_fs {
        return true;
    }
    // When running in portable fallback mode without the privileged background daemon, raw sector
    // access fails (`access_denied = true`) so APFS/HFS+ partitions cannot be inspected directly.
    // Keep external/removable drives >= 64 MiB visible so users see the background-service hint.
    disk.access_denied
        && (disk.usb_external || disk.removable)
        && disk.partitions.is_empty()
        && disk.size_bytes >= 64 * 1024 * 1024
}

pub fn is_image_target(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    let is_block_device = t.starts_with("/dev/")
        || lower.starts_with(r"\\.\physicaldrive")
        || lower.starts_with(r"\\?\physicaldrive")
        || lower.starts_with(r"\\.\harddisk")
        || lower.starts_with(r"\\?\harddisk");
    if !is_block_device {
        return true;
    }
    [
        ".dmg", ".img", ".qcow2", ".raw", ".bin", ".dd", ".vmdk", ".vhdx", ".vhd", ".iso", ".cdr",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

pub fn is_readonly_image_extension(path: &str) -> bool {
    let lower = path.trim().to_ascii_lowercase();
    [".dmg", ".iso", ".cdr"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

pub fn is_host_partition_format_forced_ro(fs_type: &str) -> bool {
    matches!(
        fs_type.trim().to_ascii_lowercase().as_str(),
        "ntfs" | "cd9660" | "iso9660" | "apple_iso" | "udf"
    )
}

pub fn is_host_partition_non_mountable(p: &HostPartitionInfo) -> bool {
    p.fs_type.trim().eq_ignore_ascii_case("efi")
        || p.type_guid
            .trim()
            .eq_ignore_ascii_case("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")
}

pub fn can_toggle_mounted_volume_ro(
    entry: &MountedDiskEntry,
    vol: &MountedVolumeStatus,
) -> bool {
    vol.can_toggle_read_only
        && !(entry.read_only
            || is_native_engine(entry.engine.as_deref())
            || entry.active_snapshot.is_some()
            || vol.locked
            || is_host_partition_format_forced_ro(&vol.fs_type))
}

pub fn volume_access_busy_key(mount_id: &str, vol: &MountedVolumeStatus) -> String {
    format!("{}:{}", mount_id.trim(), volume_key(vol))
}

pub fn tm_timeline_key(mount_id: &str, dev: &str) -> String {
    format!("{}:{}", mount_id.trim(), dev.trim())
}

pub fn fsck_volume_key(mount_id: &str, dev: &str) -> String {
    format!("{}:{}", mount_id.trim(), dev.trim())
}

#[derive(Clone, Copy)]
pub struct AppStore {
    pub root_owner: Owner,
    pub api: ApiClient,
    pub status: Signal<WebSessionSnapshot>,
    pub resources: Signal<ResourceUsageSnapshot>,
    pub disks: Signal<DiskListResult>,
    pub disk_health_map: Signal<HashMap<String, DiskHealthInfo>>,
    pub disk_health_loading: Signal<HashSet<String>>,
    pub disk_health_attempted: Signal<HashSet<String>>,
    pub tm_timelines: Signal<HashMap<String, TimeMachineTimelineResponse>>,
    pub tm_loading: Signal<HashSet<String>>,
    pub tm_attempted: Signal<HashSet<String>>,
    pub fsck_busy: Signal<HashSet<String>>,
    pub fsck_results: Signal<HashMap<String, FsckVolumeResult>>,
    pub connected: Signal<bool>,
    pub conn_error: Signal<Option<SharedString>>,
    pub auth_unauthorized: Signal<bool>,
    pub token_input: Signal<SharedString>,
    pub show_settings: Signal<bool>,
    pub show_image_modal: Signal<bool>,
    pub selected_item: Signal<Option<SelectedItem>>,
    pub main_window_open: Signal<bool>,
    pub tray_popup_open: Signal<bool>,
    pub hotplug_prompt_enabled: Signal<bool>,
    pub dismissed_hotplug_seq: Signal<u64>,
    pub last_notified_hotplug_seq: Signal<u64>,
    pub theme_pref: Signal<ThemePreference>,
    pub theme_mode: Memo<ThemeMode>,
    pub lang: Signal<Lang>,
    pub confirm_modal: Signal<Option<ConfirmModalState>>,
    pub busy_modal: Signal<Option<BusyModalState>>,
    pub host_conflict_modal: Signal<Option<HostConflictModalState>>,
    pub tray_notice: Signal<Option<TrayNotice>>,
    pub tray_notice_seq: Signal<u64>,
    pub last_mount_phases: Signal<HashMap<String, SessionPhase>>,
    pub sticky_ro_map: Signal<HashMap<String, bool>>,
    pub partition_ro_prefs: Signal<HashMap<(String, u32), bool>>,
    pub volume_access_busy: Signal<HashSet<String>>,
    pub dismissed_error_ids: Signal<HashSet<String>>,
    pub unlock_errors: Signal<HashMap<String, String>>,
    pub unlock_busy: Signal<HashSet<String>>,
    pub action_busy: Signal<bool>,
    pub busy_targets: Signal<HashSet<String>>,
    pub backend_mode: Signal<crate::backend::BackendMode>,
    pub reconnecting_daemon: Signal<bool>,
    pub image_path_input: Signal<SharedString>,
    pub image_ro: Signal<bool>,
    pub images_expanded: Signal<bool>,
    pub system_disks_expanded: Signal<bool>,
    pub system_disks_unlocked: Signal<HashSet<String>>,
    pub refreshing: Signal<bool>,
    pub quitting: Signal<bool>,
    pub idle_timeout_override: Signal<Option<u64>>,
    pub engine_mode_override: Signal<Option<EngineMode>>,
    pub default_mount_ro_override: Signal<Option<bool>>,
    pub local_default_ro_explicit: Signal<bool>,
    pub persisted_ro_volumes_by_target: Signal<BTreeMap<String, Vec<String>>>,
    pub cached_logs: Signal<Vec<String>>,
    pub prefs_synced: Signal<bool>,
    pub poll_seq: Signal<u64>,
    pub last_applied_poll_seq: Signal<u64>,
}

impl AppStore {
    pub fn create() -> Self {
        let api = ApiClient::from_defaults();
        let initial_backend_mode = crate::backend::native_backend()
            .map(|b| b.backend_mode())
            .unwrap_or(crate::backend::BackendMode::Http);
        let prefs = crate::prefs::load_prefs();
        let initial_lang = prefs.parse_lang().unwrap_or_else(Lang::detect_initial);
        let initial_theme = prefs.parse_theme().unwrap_or(ThemePreference::System);
        let initial_hotplug = prefs.hotplug_alerts_enabled.unwrap_or(true);
        let initial_default_ro = prefs.default_mount_read_only;
        let initial_engine_override = initial_default_ro.map(|ro| {
            if ro {
                EngineMode::Auto
            } else {
                EngineMode::Vm
            }
        });
        let theme_pref = signal(initial_theme);
        let theme_mode = computed(move || match theme_pref.get() {
            ThemePreference::System => {
                if dark() {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                }
            }
            ThemePreference::Light => ThemeMode::Light,
            ThemePreference::Dark => ThemeMode::Dark,
        });
        Self {
            root_owner: Owner::current(),
            api,
            status: signal(WebSessionSnapshot::default()),
            resources: signal(ResourceUsageSnapshot::default()),
            disks: signal(DiskListResult::default()),
            disk_health_map: signal(HashMap::new()),
            disk_health_loading: signal(HashSet::new()),
            disk_health_attempted: signal(HashSet::new()),
            tm_timelines: signal(HashMap::new()),
            tm_loading: signal(HashSet::new()),
            tm_attempted: signal(HashSet::new()),
            fsck_busy: signal(HashSet::new()),
            fsck_results: signal(HashMap::new()),
            connected: signal(false),
            conn_error: signal(None),
            auth_unauthorized: signal(false),
            token_input: signal(SharedString::default()),
            show_settings: signal(false),
            show_image_modal: signal(false),
            selected_item: signal(None),
            main_window_open: signal(!crate::backend::startup_minimized()),
            tray_popup_open: signal(false),
            hotplug_prompt_enabled: signal(initial_hotplug),
            dismissed_hotplug_seq: signal(0),
            last_notified_hotplug_seq: signal(0),
            theme_pref,
            theme_mode,
            lang: signal(initial_lang),
            confirm_modal: signal(None),
            busy_modal: signal(None),
            host_conflict_modal: signal(None),
            tray_notice: signal(None),
            tray_notice_seq: signal(0),
            last_mount_phases: signal(HashMap::new()),
            sticky_ro_map: signal(HashMap::new()),
            partition_ro_prefs: signal(HashMap::new()),
            volume_access_busy: signal(HashSet::new()),
            dismissed_error_ids: signal(HashSet::new()),
            unlock_errors: signal(HashMap::new()),
            unlock_busy: signal(HashSet::new()),
            action_busy: signal(false),
            busy_targets: signal(HashSet::new()),
            backend_mode: signal(initial_backend_mode),
            reconnecting_daemon: signal(false),
            image_path_input: signal(SharedString::default()),
            image_ro: signal(initial_default_ro.unwrap_or(true)),
            images_expanded: signal(false),
            system_disks_expanded: signal(false),
            system_disks_unlocked: signal(HashSet::new()),
            refreshing: signal(false),
            quitting: signal(false),
            idle_timeout_override: signal(None),
            engine_mode_override: signal(initial_engine_override),
            default_mount_ro_override: signal(initial_default_ro),
            local_default_ro_explicit: signal(initial_default_ro.is_some()),
            persisted_ro_volumes_by_target: signal(BTreeMap::new()),
            cached_logs: signal(Vec::new()),
            prefs_synced: signal(false),
            poll_seq: signal(0),
            last_applied_poll_seq: signal(0),
        }
    }

    pub fn persist_ui_prefs(self) {
        let prefs = UiPreferences {
            lang: Some(self.lang.get_untracked().as_pref_str().to_owned()),
            theme: Some(self.theme_pref.get_untracked().as_pref_str().to_owned()),
            default_mount_read_only: self.default_mount_ro_override.get_untracked(),
            hotplug_alerts_enabled: Some(self.hotplug_prompt_enabled.get_untracked()),
        };
        crate::prefs::save_prefs(&prefs);
    }

    pub fn set_hotplug_prompt_enabled(self, enabled: bool) {
        self.hotplug_prompt_enabled.set(enabled);
        self.persist_ui_prefs();
    }

    pub fn default_mount_read_only(self) -> bool {
        if let Some(ro) = self.default_mount_ro_override.get() {
            return ro;
        }
        if let Some(mode) = self.engine_mode_override.get() {
            return mode != EngineMode::Vm;
        }
        self.status.with(|s| {
            !matches!(
                s.default_engine
                    .as_deref()
                    .map(|v| v.trim().to_ascii_lowercase())
                    .as_deref(),
                Some("vm")
            )
        })
    }

    pub fn set_default_mount_read_only(self, ro: bool) {
        self.default_mount_ro_override.set(Some(ro));
        self.local_default_ro_explicit.set(true);
        self.engine_mode_override
            .set(Some(if ro { EngineMode::Auto } else { EngineMode::Vm }));
        if !is_readonly_image_extension(self.image_path_input.get_untracked().as_ref()) {
            self.image_ro.set(ro);
        }
        self.persist_ui_prefs();
        if self.is_direct_backend() || self.connected.get_untracked() {
            let store = self;
            store.spawn_root(async move {
                let req = UpdatePreferencesRequest {
                    default_read_only: Some(ro),
                    ..Default::default()
                };
                let _ = store.api.post_preferences(&req).await;
            });
        }
    }

    pub fn effective_engine_mode(self) -> EngineMode {
        if let Some(mode) = self.engine_mode_override.get() {
            return mode;
        }
        self.status
            .with(|s| EngineMode::from_api_str(s.default_engine.as_deref()))
    }

    pub fn set_engine_mode(self, mode: EngineMode) {
        let ro = mode != EngineMode::Vm;
        self.engine_mode_override.set(Some(mode));
        self.default_mount_ro_override.set(Some(ro));
        self.local_default_ro_explicit.set(true);
        self.persist_ui_prefs();
    }

    pub fn is_web(self) -> bool {
        try_os() == Some(Os::Web)
    }

    pub fn is_desktop_native(self) -> bool {
        cfg!(not(target_arch = "wasm32")) && !self.is_web()
    }

    pub fn is_direct_backend(self) -> bool {
        crate::backend::native_backend().is_some()
    }

    pub fn is_target_busy(self, key: &str) -> bool {
        if self.action_busy.get() {
            return true;
        }
        let trimmed = key.trim();
        !trimmed.is_empty() && self.busy_targets.with(|set| set.contains(trimmed))
    }

    pub fn has_any_busy_target(self) -> bool {
        self.action_busy.get() || self.busy_targets.with(|set| !set.is_empty())
    }

    pub fn begin_target_busy(self, key: &str) -> Option<String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let owned = trimmed.to_owned();
        self.busy_targets.update(|set| {
            set.insert(owned.clone());
        });
        Some(owned)
    }

    pub fn end_target_busy(self, key: Option<String>) {
        if let Some(k) = key {
            self.busy_targets.update(|set| {
                set.remove(&k);
            });
        }
    }

    pub fn is_system_disk_unlocked(self, path: &str) -> bool {
        let trimmed = path.trim();
        !trimmed.is_empty() && self.system_disks_unlocked.with(|set| set.contains(trimmed))
    }

    pub fn set_system_disk_unlocked(self, path: String, unlocked: bool) {
        let trimmed = path.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.system_disks_unlocked.update(|set| {
            if unlocked {
                set.insert(trimmed);
            } else {
                set.remove(&trimmed);
            }
        });
    }

    pub fn preferred_ro_for_hotplug(self, device: &str) -> bool {
        let hardware_ro = self.disks.with_untracked(|list| {
            list.disks
                .iter()
                .find(|d| d.path.trim() == device.trim())
                .is_some_and(|d| d.read_only || d.format_read_only)
        });
        self.is_ro_preferred(device, hardware_ro)
    }

    pub fn reconnect_daemon(self) {
        if self.reconnecting_daemon.get_untracked() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(backend) = crate::backend::native_backend() else {
                self.show_error(self.lang.get_untracked().pick(
                    "当前未运行于桌面本地后端模式",
                    "Not running in desktop native backend mode",
                ));
                return;
            };
            self.reconnecting_daemon.set(true);
            let store = self;
            store.spawn_root(async move {
                let lang = store.lang.get_untracked();
                let backend_bg = std::sync::Arc::clone(&backend);
                let result =
                    crate::backend::run_blocking(move || backend_bg.try_reconnect_daemon()).await;
                store.backend_mode.set(backend.backend_mode());
                match result {
                    Ok(true) => {
                        store.show_success(lang.pick(
                            "已连接后台守护服务，正在刷新磁盘列表",
                            "Connected to background service, refreshing drives",
                        ));
                        store.poll_once(true).await;
                    }
                    Ok(false) => {
                        store.show_warning(lang.pick(
                            "未检测到运行中的后台守护服务，请先启动服务后再试",
                            "Background service not detected. Start the service and try again.",
                        ));
                    }
                    Err(err) => {
                        store.show_error(i18n::localize_backend_text(lang, &err));
                    }
                }
                store.reconnecting_daemon.set(false);
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.show_warning(self.lang.get_untracked().pick(
                "仅桌面端支持热重连后台守护服务",
                "Reconnecting to the background service is only available in the desktop app",
            ));
        }
    }

    pub(crate) fn spawn_root(self, future: impl std::future::Future<Output = ()> + 'static) {
        self.root_owner.run(move || {
            let _ = spawn(future);
        });
    }

    pub fn has_transitional_activity(self) -> bool {
        if self.has_any_busy_target() {
            return true;
        }
        let s = self.status.get();
        if s.phase.is_transitional() {
            return true;
        }
        s.mounts.iter().any(|m| m.phase.is_transitional())
    }

    pub fn mounted_count(self) -> usize {
        self.status.with(|s| {
            let n = s
                .mounts
                .iter()
                .filter(|m| m.phase == SessionPhase::Mounted)
                .count();
            if n == 0 && s.phase == SessionPhase::Mounted {
                1
            } else {
                n
            }
        })
    }

    pub fn status_pill_text(self) -> String {
        let lang = self.lang.get();
        if self.auth_unauthorized.get() {
            return lang.pick("需要认证", "Auth required").to_owned();
        }
        if self.has_transitional_activity() {
            return lang.pick("处理中...", "Working...").to_owned();
        }
        let count = self.mounted_count();
        if count > 0 {
            return i18n::mounted_count_pill(lang, count);
        }
        if self.status.with(|s| s.auto_slept) {
            return lang
                .pick("已休眠 · 内存已释放", "Sleeping · RAM freed")
                .to_owned();
        }
        if !self.connected.get() && self.conn_error.with(Option::is_some) {
            return lang.pick("后端离线", "Offline").to_owned();
        }
        lang.pick("待命 · 内存已释放", "Standby · RAM freed")
            .to_owned()
    }

    pub fn set_lang(self, lang: Lang) {
        if self.lang.get_untracked() != lang {
            self.lang.set(lang);
            self.persist_ui_prefs();
        }
    }

    pub fn toggle_lang(self) {
        let next = self.lang.get_untracked().toggle();
        self.set_lang(next);
    }

    fn push_notice(
        self,
        message: impl Into<String>,
        kind: wp::ToastKind,
        timeout: Option<Duration>,
    ) {
        let msg = message.into();
        if !self.is_desktop_native() || self.main_window_open.get_untracked() {
            let toast = match kind {
                wp::ToastKind::Success => wp::Toast::new(msg.clone()).success(),
                wp::ToastKind::Warning => wp::Toast::new(msg.clone()).warning(),
                wp::ToastKind::Error => wp::Toast::new(msg.clone()).error(),
                _ => wp::Toast::new(msg.clone()).info(),
            };
            let toast = match timeout {
                Some(dur) => toast.timeout(Some(dur)),
                None => toast,
            };
            let _ = wp::toast_with(toast);
        }

        let tone = match kind {
            wp::ToastKind::Success => wp::ErrorBarTone::Success,
            wp::ToastKind::Warning => wp::ErrorBarTone::Warning,
            wp::ToastKind::Error => wp::ErrorBarTone::Error,
            _ => wp::ErrorBarTone::Info,
        };
        let seq = self.tray_notice_seq.get_untracked().wrapping_add(1);
        self.tray_notice_seq.set(seq);
        self.tray_notice.set(Some(TrayNotice {
            seq,
            message: SharedString::from(msg),
            tone,
        }));
        let auto_clear = if matches!(kind, wp::ToastKind::Error) {
            None
        } else {
            Some(timeout.unwrap_or_else(|| Duration::from_millis(u64::from(wp::TOAST_TIMEOUT_MS))))
        };
        if let Some(dur) = auto_clear {
            let store = self;
            store.spawn_root(async move {
                timer(dur).await;
                if store.tray_notice_seq.get_untracked() == seq {
                    store.tray_notice.set(None);
                }
            });
        }
    }

    pub fn show_info(self, message: impl Into<String>) {
        self.push_notice(message, wp::ToastKind::Info, None);
    }

    pub fn show_success(self, message: impl Into<String>) {
        self.push_notice(message, wp::ToastKind::Success, None);
    }

    pub fn show_success_with_timeout(self, message: impl Into<String>, timeout: Duration) {
        self.push_notice(message, wp::ToastKind::Success, Some(timeout));
    }

    pub fn show_warning(self, message: impl Into<String>) {
        self.push_notice(message, wp::ToastKind::Warning, None);
    }

    pub fn show_error(self, message: impl Into<String>) {
        self.push_notice(message, wp::ToastKind::Error, None);
    }

    pub fn show_toast(self, message: impl Into<String>, is_error: bool) {
        if is_error {
            self.show_error(message);
        } else {
            self.show_info(message);
        }
    }

    pub fn dismiss_tray_notice(self) {
        self.tray_notice.set(None);
    }

    pub fn dismiss_toast(self) {
        wp::dismiss_all_toasts();
        self.tray_notice.set(None);
    }

    pub fn set_theme_pref(self, pref: ThemePreference) {
        if self.theme_pref.get_untracked() != pref {
            self.theme_pref.set(pref);
            self.persist_ui_prefs();
        }
    }

    pub fn toggle_theme(self) {
        let next = self.theme_pref.get_untracked().next();
        self.set_theme_pref(next);
    }

    pub fn build_diagnostics_report(&self) -> String {
        let logs = self.cached_logs.get_untracked();
        self.build_diagnostics_report_with_logs(&logs)
    }

    pub fn build_diagnostics_report_with_logs(&self, recent_logs: &[String]) -> String {
        let status = self.status.get_untracked();
        let res = self.resources.get_untracked();
        let disks = self.disks.get_untracked();
        let mode = self.backend_mode.get_untracked();
        let connected = self.connected.get_untracked();
        let auth_unauth = self.auth_unauthorized.get_untracked();
        let conn_err = self.conn_error.get_untracked();
        let idle_timeout = self
            .idle_timeout_override
            .get_untracked()
            .unwrap_or(status.idle_timeout_secs);
        let default_ro = self
            .default_mount_ro_override
            .get_untracked()
            .unwrap_or_else(|| {
                !matches!(
                    status
                        .default_engine
                        .as_deref()
                        .map(|v| v.trim().to_ascii_lowercase())
                        .as_deref(),
                    Some("vm")
                )
            });

        let mode_str = match mode {
            crate::backend::BackendMode::Daemon => "Daemon (Privileged Background Service)",
            crate::backend::BackendMode::InProcess => "InProcess (Local Compatibility Engine)",
            crate::backend::BackendMode::Http => "Http (Remote Web API)",
        };
        let conn_str = if auth_unauth {
            "Unauthorized (WEB_TOKEN required)"
        } else if connected {
            "Connected"
        } else {
            "Offline"
        };
        let runtime_mode = if status.runtime_mode.trim().is_empty() {
            "unknown"
        } else {
            status.runtime_mode.as_str()
        };
        let access_denied_count = disks.disks.iter().filter(|d| d.access_denied).count();

        let mut out = String::new();
        out.push_str("=== AnyMacFS Diagnostics Report ===\n");
        out.push_str(&format!("App Version: {}\n", env!("CARGO_PKG_VERSION")));
        out.push_str(&format!("Connection Mode: {mode_str}\n"));
        out.push_str(&format!("Connection Status: {conn_str}\n"));
        if let Some(err) = conn_err {
            out.push_str(&format!("Last Connection Error: {err}\n"));
        }
        out.push_str(&format!("Runtime Mode: {runtime_mode}\n"));
        out.push_str(&format!(
            "Privileged Backend: {}\n",
            mode == crate::backend::BackendMode::Daemon || status.effective_uid == 0
        ));
        out.push_str(&format!("Hardware Acceleration (KVM/WHPX): {}\n", status.kvm_available));
        out.push_str(&format!("Idle Timeout (secs): {idle_timeout}\n"));
        out.push_str(&format!(
            "Default Mount Mode: {}\n",
            if default_ro { "Read-Only" } else { "Read-Write" }
        ));
        out.push_str(&format!(
            "Resources: vm_running={}, cpu={:.1}%, rss={} / {}\n",
            res.vm_running,
            res.cpu_pct_x10 as f32 / 10.0,
            crate::types::format_bytes(res.memory_rss_bytes),
            crate::types::format_bytes(res.memory_total_bytes),
        ));
        out.push_str(&format!(
            "Host Disks Detected: {} (access_denied={})\n",
            disks.disks.len(),
            access_denied_count
        ));

        let mounts = &status.mounts;
        out.push_str(&format!("\n--- Mounted Drives ({}) ---\n", mounts.len()));
        if mounts.is_empty() {
            out.push_str("(none)\n");
        } else {
            for m in mounts {
                let eng = m.engine.as_deref().unwrap_or("unknown");
                let access = if m.read_only { "RO" } else { "RW" };
                out.push_str(&format!(
                    "- [{}] {} | target={} | mount_point={} | phase={:?} | engine={} | mode={}\n",
                    m.mount_id, m.display_name, m.target, m.mount_point, m.phase, eng, access
                ));
                if let Some(ref snap) = m.active_snapshot {
                    out.push_str(&format!("    active_snapshot={snap}\n"));
                }
                if let Some(ref err) = m.error {
                    out.push_str(&format!("    error={err}\n"));
                }
                for v in &m.volumes {
                    let v_mode = if v.read_only { "RO" } else { "RW" };
                    out.push_str(&format!(
                        "    * vol#{} {} ({}) fs={} mode={} locked={} path={}\n",
                        v.vol_id,
                        v.name,
                        v.dev,
                        v.fs_type,
                        v_mode,
                        v.locked,
                        v.mount_point
                            .as_deref()
                            .unwrap_or(v.mount_subpath.as_str()),
                    ));
                }
            }
        }

        let tail_start = recent_logs.len().saturating_sub(80);
        let tail = &recent_logs[tail_start..];
        out.push_str(&format!("\n--- Recent Logs (last {}) ---\n", tail.len()));
        if tail.is_empty() {
            out.push_str("(none)\n");
        } else {
            for line in tail {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    pub fn open_settings(self) {
        self.show_settings.set(true);
    }

    pub fn close_settings(self) {
        self.show_settings.set(false);
    }

    pub fn select_mount(self, mount_id: String) {
        self.selected_item.set(Some(SelectedItem::Mount(mount_id)));
        self.show_settings.set(false);
    }

    pub fn select_volume(self, mount_id: String, vol_key: String) {
        self.selected_item
            .set(Some(SelectedItem::Volume { mount_id, vol_key }));
        self.show_settings.set(false);
    }

    pub fn select_host_disk(self, path: String) {
        self.selected_item.set(Some(SelectedItem::HostDisk(path)));
        self.show_settings.set(false);
    }

    pub fn effective_selection(self) -> Option<SelectedItem> {
        let mounts = self.active_mounts();
        let disks = self.disks.with(|d| d.disks.clone());
        let current = self.selected_item.get();
        if let Some(sel) = current {
            match &sel {
                SelectedItem::Mount(id) if mounts.iter().any(|m| m.mount_id == *id) => {
                    return Some(sel);
                }
                SelectedItem::Volume { mount_id, vol_key } => {
                    if let Some(entry) = mounts.iter().find(|m| m.mount_id == *mount_id) {
                        if entry.phase == SessionPhase::Mounted
                            && entry.volumes.iter().any(|v| volume_key(v) == *vol_key)
                        {
                            return Some(sel);
                        }
                        return Some(SelectedItem::Mount(mount_id.clone()));
                    }
                }
                SelectedItem::HostDisk(p) if disks.iter().any(|d| d.path.trim() == p.trim()) => {
                    return Some(sel);
                }
                _ => {}
            }
        }
        if let Some(first_mount) = mounts.first() {
            return Some(SelectedItem::Mount(first_mount.mount_id.clone()));
        }
        if let Some(first_ext) = disks.iter().find(|d| is_apple_candidate_disk(d)) {
            return Some(SelectedItem::HostDisk(first_ext.path.clone()));
        }
        None
    }

    pub fn external_host_disks(self) -> Vec<HostDiskInfo> {
        let mounted: HashSet<String> = self
            .active_mounts()
            .into_iter()
            .filter(|m| m.phase != SessionPhase::Error)
            .map(|m| m.target.trim().to_owned())
            .collect();
        self.disks.with(|d| {
            d.disks
                .iter()
                .filter(|disk| !mounted.contains(disk.path.trim()))
                .filter(|disk| is_apple_candidate_disk(disk))
                .cloned()
                .collect()
        })
    }

    pub fn system_host_disks(self) -> Vec<HostDiskInfo> {
        let mounted: HashSet<String> = self
            .active_mounts()
            .into_iter()
            .filter(|m| m.phase != SessionPhase::Error)
            .map(|m| m.target.trim().to_owned())
            .collect();
        self.disks.with(|d| {
            d.disks
                .iter()
                .filter(|disk| !mounted.contains(disk.path.trim()))
                .filter(|disk| !is_apple_candidate_disk(disk))
                .cloned()
                .collect()
        })
    }

    pub fn mounted_devices(self) -> Vec<MountedDiskEntry> {
        self.active_mounts()
            .into_iter()
            .filter(|m| !is_image_target(&m.target))
            .collect()
    }

    pub fn mounted_images(self) -> Vec<MountedDiskEntry> {
        self.active_mounts()
            .into_iter()
            .filter(|m| is_image_target(&m.target))
            .collect()
    }

    pub fn active_hotplug_event(self) -> Option<HotplugPromptEvent> {
        if !self.hotplug_prompt_enabled.get() {
            return None;
        }
        let dismissed = self.dismissed_hotplug_seq.get();
        let ev = self.status.with(|s| s.recent_hotplug_event.clone())?;
        if ev.seq == 0 || ev.seq <= dismissed {
            return None;
        }
        let already_mounted = self
            .active_mounts()
            .iter()
            .any(|m| m.target.trim() == ev.device.trim() && m.phase == SessionPhase::Mounted);
        if already_mounted {
            return None;
        }
        Some(ev)
    }

    pub fn dismiss_hotplug(self, seq: u64) {
        self.dismissed_hotplug_seq.update(|cur| {
            if seq > *cur {
                *cur = seq;
            }
        });
    }

    pub fn is_ro_preferred(self, target: &str, hardware_ro: bool) -> bool {
        if hardware_ro {
            return true;
        }
        self.sticky_ro_map
            .with(|map| map.get(target).copied())
            .unwrap_or_else(|| self.default_mount_read_only())
    }

    pub fn set_ro_preferred(self, target: String, ro: bool) {
        self.sticky_ro_map.update(|map| {
            map.insert(target, ro);
        });
    }

    pub fn is_partition_ro_effective(
        self,
        disk: &HostDiskInfo,
        part: &HostPartitionInfo,
    ) -> bool {
        if self.is_ro_preferred(&disk.path, disk.read_only || disk.format_read_only)
            || is_host_partition_format_forced_ro(&part.fs_type)
        {
            return true;
        }
        let key = (disk.path.trim().to_owned(), part.index);
        self.partition_ro_prefs
            .with(|map| map.get(&key).copied().unwrap_or(false))
    }

    pub fn set_partition_ro_pref(self, disk_path: String, part_index: u32, ro: bool) {
        let key = (disk_path.trim().to_owned(), part_index);
        self.partition_ro_prefs.update(|map| {
            if ro {
                map.insert(key, true);
            } else {
                map.remove(&key);
            }
        });
    }

    pub fn configured_ro_partitions_for_target(self, target: &str) -> Vec<u32> {
        let trimmed = target.trim();
        let mut out: Vec<u32> = self.partition_ro_prefs.with(|map| {
            map.iter()
                .filter(|((path, _), ro)| **ro && path.trim() == trimmed)
                .map(|((_, idx), _)| *idx)
                .collect()
        });
        out.sort_unstable();
        out
    }

    pub fn is_volume_access_busy(self, mount_id: &str, vol: &MountedVolumeStatus) -> bool {
        let key = volume_access_busy_key(mount_id, vol);
        self.volume_access_busy.with(|s| s.contains(&key))
    }

    pub fn set_mounted_volume_read_only(
        self,
        mount_id: String,
        vol: MountedVolumeStatus,
        read_only: bool,
    ) {
        let busy_key = volume_access_busy_key(&mount_id, &vol);
        if self.volume_access_busy.with_untracked(|s| s.contains(&busy_key)) {
            return;
        }
        let busy_key_done = busy_key.clone();
        self.volume_access_busy.update(|s| {
            s.insert(busy_key);
        });
        let store = self;
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            let req = SetVolumeAccessRequest {
                mount_id: (!mount_id.trim().is_empty()).then_some(mount_id.clone()),
                vol_id: Some(vol.vol_id),
                device: (!vol.dev.trim().is_empty()).then_some(vol.dev.clone()),
                read_only,
            };
            match store.api.post_volume_access(&req).await {
                Ok(resp) => {
                    store.status.update(|snap| {
                        let apply_vol = |vols: &mut [MountedVolumeStatus]| {
                            for v in vols.iter_mut() {
                                let matches_resp = (resp.vol_id != 0 && v.vol_id == resp.vol_id)
                                    || (!resp.device.trim().is_empty()
                                        && v.dev.trim() == resp.device.trim());
                                let matches_req = v.vol_id == vol.vol_id
                                    && (vol.dev.trim().is_empty()
                                        || v.dev.trim() == vol.dev.trim());
                                if matches_resp || matches_req {
                                    v.read_only = resp.read_only;
                                    v.can_toggle_read_only = resp.can_toggle_read_only;
                                }
                            }
                        };
                        if snap.mounts.is_empty() {
                            apply_vol(&mut snap.volumes);
                        } else {
                            for m in &mut snap.mounts {
                                if m.mount_id == mount_id
                                    || (!resp.mount_id.trim().is_empty()
                                        && m.mount_id == resp.mount_id)
                                {
                                    apply_vol(&mut m.volumes);
                                }
                            }
                        }
                    });
                    let name = if !resp.name.trim().is_empty() {
                        resp.name.as_str()
                    } else if !vol.name.trim().is_empty() {
                        vol.name.as_str()
                    } else {
                        vol.dev.as_str()
                    };
                    store.show_success(i18n::volume_access_updated_toast(
                        lang,
                        name,
                        resp.read_only,
                    ));
                    store.poll_once(false).await;
                }
                Err(err) => {
                    store.show_error(err.display_localized(lang));
                }
            }
            store.volume_access_busy.update(|s| {
                s.remove(&busy_key_done);
            });
        });
    }

    pub fn submit_auth_token(self) {
        let tok = self.token_input.get_untracked().trim().to_owned();
        if tok.is_empty() {
            self.show_error(
                self.lang
                    .get_untracked()
                    .pick("请输入 WEB_TOKEN 访问令牌", "Please enter WEB_TOKEN"),
            );
            return;
        }
        self.api.token.set(Some(SharedString::from(tok)));
        self.auth_unauthorized.set(false);
        self.conn_error.set(None);
        self.refresh_all();
    }

    pub fn clear_auth_token(self) {
        self.token_input.set(SharedString::default());
        self.api.token.set(None);
        self.auth_unauthorized.set(false);
        self.refresh_all();
    }

    pub fn active_mounts(self) -> Vec<MountedDiskEntry> {
        let snap = self.status.get();
        let dismissed = self.dismissed_error_ids.get();
        if snap.mounts.is_empty() && snap.phase != SessionPhase::Idle {
            let target = snap.target.clone().unwrap_or_default();
            let display_name = std::path::Path::new(target.trim())
                .file_stem()
                .or_else(|| std::path::Path::new(target.trim()).file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    self.lang
                        .get_untracked()
                        .pick("已挂载磁盘", "Mounted Drive")
                        .to_owned()
                });
            let locked_devices = snap
                .volumes
                .iter()
                .filter(|v| v.locked)
                .map(|v| v.dev.clone())
                .collect();
            let synthetic = MountedDiskEntry {
                mount_id: String::new(),
                slot_serial: None,
                disk_bus: Some(snap.disk_bus.clone()),
                engine: snap.engine.clone(),
                phase: snap.phase,
                target,
                display_name,
                mount_point: snap.mount_point.clone(),
                finder_root: "/".to_owned(),
                host_usage_hint: Some(snap.host_usage_hint.clone()),
                read_only: snap.read_only,
                ignore_permissions: snap.ignore_permissions,
                active_snapshot: snap.active_snapshot.clone(),
                locked_devices,
                stage: snap.stage.clone(),
                stage_detail: snap.stage_detail.clone(),
                stage_pct: snap.stage_pct,
                volumes: snap.volumes.clone(),
                stats: snap.stats,
                error: snap.error.clone(),
            };
            if synthetic.phase == SessionPhase::Error && dismissed.contains(&synthetic.mount_id) {
                return Vec::new();
            }
            return vec![synthetic];
        }
        snap.mounts
            .into_iter()
            .filter(|m| !(m.phase == SessionPhase::Error && dismissed.contains(&m.mount_id)))
            .collect()
    }

    pub fn dismiss_error_mount(self, mount_id: String) {
        self.dismissed_error_ids.update(|set| {
            set.insert(mount_id);
        });
    }

    pub fn dismiss_busy_modal(self) {
        self.busy_modal.set(None);
    }

    pub fn dismiss_confirm_modal(self) {
        self.confirm_modal.set(None);
    }

    pub fn request_unmount_disk(self, mount_id: String, display_name: String) {
        let lang = self.lang.get_untracked();
        self.confirm_modal.set(Some(ConfirmModalState {
            title: lang
                .pick("确认安全弹出硬盘？", "Safely eject drive?")
                .to_owned(),
            message: i18n::eject_confirm_message(lang, &display_name),
            confirm_label: lang.pick("确认弹出", "Eject").to_owned(),
            danger: true,
            action: ConfirmAction::UnmountDisk {
                mount_id,
                display_name,
            },
        }));
    }

    pub fn request_unmount_all(self) {
        let lang = self.lang.get_untracked();
        self.confirm_modal.set(Some(ConfirmModalState {
            title: lang
                .pick("确认弹出全部硬盘？", "Eject all drives?")
                .to_owned(),
            message: lang
                .pick(
                    "即将安全断开所有已连接的硬盘和镜像。请先确保所有文件已保存。",
                    "Safely disconnect all mounted drives and disk images? Make sure all files are saved.",
                )
                .to_owned(),
            confirm_label: lang.pick("全部弹出", "Eject All").to_owned(),
            danger: true,
            action: ConfirmAction::UnmountAll,
        }));
    }

    pub fn request_cancel_mount(self, mount_id: String, display_name: String) {
        let lang = self.lang.get_untracked();
        self.confirm_modal.set(Some(ConfirmModalState {
            title: lang
                .pick("确认取消连接？", "Cancel connection?")
                .to_owned(),
            message: i18n::cancel_confirm_message(lang, &display_name),
            confirm_label: lang.pick("确认取消", "Cancel Connection").to_owned(),
            danger: false,
            action: ConfirmAction::CancelMount {
                mount_id,
                display_name,
            },
        }));
    }

    pub fn request_force_unmount(
        self,
        mount_id: Option<String>,
        target: Option<String>,
        all: bool,
        display_name: String,
    ) {
        let lang = self.lang.get_untracked();
        self.busy_modal.set(None);
        self.confirm_modal.set(Some(ConfirmModalState {
            title: lang.pick("确认强制弹出？", "Force eject?").to_owned(),
            message: i18n::force_unmount_confirm_message(lang, &display_name),
            confirm_label: lang.pick("仍然强制弹出", "Force Eject Anyway").to_owned(),
            danger: true,
            action: ConfirmAction::ForceUnmount {
                mount_id,
                target,
                all,
                display_name,
            },
        }));
    }

    pub fn request_mount_protected_disk(
        self,
        target: String,
        display_name: String,
        read_only: bool,
        is_system_disk: bool,
    ) {
        let lang = self.lang.get_untracked();
        let (title, message) = if is_system_disk {
            (
                lang.pick("确认挂载系统硬盘？", "Mount system disk?")
                    .to_owned(),
                i18n::mount_system_disk_confirm_message(lang, &display_name),
            )
        } else {
            (
                lang.pick("高风险操作确认", "High-risk action").to_owned(),
                i18n::mount_other_disk_confirm_message(lang, &display_name),
            )
        };
        self.confirm_modal.set(Some(ConfirmModalState {
            title,
            message,
            confirm_label: lang.pick("确认挂载", "Mount Anyway").to_owned(),
            danger: true,
            action: ConfirmAction::MountProtectedDisk {
                target,
                display_name,
                read_only,
                is_system_disk,
            },
        }));
    }

    pub fn request_fsck_repair(
        self,
        mount_id: String,
        device: String,
        volume_name: String,
        display_name: String,
    ) {
        let lang = self.lang.get_untracked();
        self.confirm_modal.set(Some(ConfirmModalState {
            title: lang
                .pick("确认执行离线文件系统修复？", "Run offline filesystem repair?")
                .to_owned(),
            message: i18n::fsck_repair_confirm_message(lang, &display_name, &volume_name),
            confirm_label: lang.pick("确认离线修复", "Run Offline Repair").to_owned(),
            danger: true,
            action: ConfirmAction::FsckRepair {
                mount_id,
                device,
                volume_name,
            },
        }));
    }

    pub fn request_sleep_now(self) {
        if self.mounted_count() == 0 {
            self.sleep_now();
            return;
        }
        let lang = self.lang.get_untracked();
        self.confirm_modal.set(Some(ConfirmModalState {
            title: lang
                .pick("确认休眠并释放内存？", "Sleep and free memory?")
                .to_owned(),
            message: lang
                .pick(
                    "这将先安全断开当前已打开的硬盘并释放后台占用的内存；之后可随时一键唤醒恢复。",
                    "This safely disconnects mounted drives and frees background VM memory. You can wake and restore anytime.",
                )
                .to_owned(),
            confirm_label: lang.pick("确认释放内存", "Free Memory").to_owned(),
            danger: false,
            action: ConfirmAction::SleepNow,
        }));
    }

    pub fn confirm_pending_action(self) {
        let Some(modal) = self.confirm_modal.get_untracked() else {
            return;
        };
        self.confirm_modal.set(None);
        match modal.action {
            ConfirmAction::UnmountDisk {
                mount_id,
                display_name,
            } => self.unmount_disk(mount_id, display_name, false),
            ConfirmAction::UnmountAll => self.unmount_all(false),
            ConfirmAction::CancelMount {
                mount_id,
                display_name,
            } => self.cancel_mount(mount_id, display_name),
            ConfirmAction::ForceUnmount {
                mount_id,
                target,
                all,
                display_name,
            } => {
                let store = self;
                let target_key = if all {
                    None
                } else {
                    mount_id
                        .as_deref()
                        .or(target.as_deref())
                        .and_then(|k| store.begin_target_busy(k))
                };
                if target_key.is_none() {
                    store.action_busy.set(true);
                }
                store.spawn_root(async move {
                    let req = UnmountRequest {
                        mount_id: mount_id.clone(),
                        target: target.clone(),
                        all,
                        force: true,
                        stop_vm: true,
                    };
                    store
                        .handle_unmount_result(req, display_name, mount_id, target, all, true)
                        .await;
                    if target_key.is_some() {
                        store.end_target_busy(target_key);
                    } else {
                        store.action_busy.set(false);
                    }
                });
            }
            ConfirmAction::MountProtectedDisk {
                target, read_only, ..
            } => self.mount_target(target, read_only),
            ConfirmAction::FsckRepair {
                mount_id, device, ..
            } => self.run_volume_fsck(mount_id, device, true, true),
            ConfirmAction::SleepNow => self.sleep_now(),
        }
    }

    pub fn dismiss_host_conflict_modal(self) {
        self.host_conflict_modal.set(None);
    }

    pub fn confirm_auto_unmount_and_mount(self) {
        let Some(modal) = self.host_conflict_modal.get_untracked() else {
            return;
        };
        if !modal.can_auto_unmount {
            return;
        }
        self.host_conflict_modal.set(None);
        self.mount_target_inner(modal.target, modal.read_only, true);
    }

    pub fn retry_mount_busy(self) {
        let Some(modal) = self.busy_modal.get_untracked() else {
            return;
        };
        match modal.action {
            BusyAction::MountAutoUnmount { target, read_only } => {
                self.busy_modal.set(None);
                self.mount_target_inner(target, read_only, true);
            }
            BusyAction::FsckRepair { mount_id, device } => {
                self.busy_modal.set(None);
                self.run_volume_fsck(mount_id, device, true, true);
            }
            _ => {}
        }
    }

    pub fn run_volume_fsck(self, mount_id: String, device: String, repair: bool, confirm: bool) {
        let mid = mount_id.trim().to_owned();
        let dev = device.trim().to_owned();
        if mid.is_empty() || dev.is_empty() {
            return;
        }
        let key = fsck_volume_key(&mid, &dev);
        if self.fsck_busy.with_untracked(|s| s.contains(&key)) {
            return;
        }
        let store = self;
        store.spawn_root(async move {
            if store.fsck_busy.with_untracked(|s| s.contains(&key)) {
                return;
            }
            store.fsck_busy.update(|s| {
                s.insert(key.clone());
            });
            let req = FsckVolumeRequest {
                mount_id: Some(mid.clone()),
                device: Some(dev.clone()),
                repair,
                confirm,
            };
            let lang = store.lang.get_untracked();
            match store.api.post_fsck(&req).await {
                Ok(res) => {
                    let summary_loc = i18n::localize_backend_text(lang, &res.summary);
                    let is_ok = res.clean || res.repaired;
                    let has_warning = res.warning.as_deref().is_some_and(|w| !w.trim().is_empty());
                    store.fsck_results.update(|m| {
                        m.insert(key.clone(), res);
                    });
                    if is_ok && !has_warning {
                        store.show_success(summary_loc);
                    } else {
                        store.show_warning(summary_loc);
                    }
                    if repair {
                        store.poll_once(true).await;
                    }
                }
                Err(ApiError::Busy {
                    message,
                    busy_processes,
                    ..
                }) => {
                    store.busy_modal.set(Some(BusyModalState {
                        action: BusyAction::FsckRepair {
                            mount_id: mid.clone(),
                            device: dev.clone(),
                        },
                        mount_id: Some(mid),
                        target: None,
                        all: false,
                        display_name: dev,
                        message: i18n::localize_backend_text(lang, &message),
                        busy_processes,
                    }));
                }
                Err(err) => {
                    store.show_error(err.display_localized(lang));
                }
            }
            store.fsck_busy.update(|s| {
                s.remove(&key);
            });
        });
    }

    pub fn copy_text(self, value: impl Into<String>, label: &'static str) {
        let val = value.into();
        let store = self;
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            match set_clipboard_text(val).await {
                nsh_core::element::ClipboardWrite::Failed => {
                    store.show_error(i18n::copy_failed_toast(lang, label));
                }
                nsh_core::element::ClipboardWrite::Written
                | nsh_core::element::ClipboardWrite::Requested => {
                    store.show_success(i18n::copied_toast(lang, label));
                }
            }
        });
    }

    fn normalize_local_open_path(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let bytes = trimmed.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Some(format!("{trimmed}\\"));
        }
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return Some(trimmed.to_owned());
        }
        std::path::Path::new(trimmed)
            .is_absolute()
            .then(|| trimmed.to_owned())
    }

    pub fn open_host_folder(
        self,
        logical_path: Option<String>,
        mount_id: Option<String>,
        host_fallback: Option<String>,
    ) {
        let store = self;
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            let normalized_local = host_fallback
                .as_deref()
                .and_then(Self::normalize_local_open_path);
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(backend) = crate::backend::native_backend() {
                if let Some(ref hp) = normalized_local {
                    match backend.open_path(hp) {
                        Ok(()) => {
                            store.show_success(
                                lang.pick("已在系统文件管理器中打开", "Opened in file manager"),
                            );
                        }
                        Err(err) => {
                            store.show_error(i18n::localize_backend_text(lang, &err));
                        }
                    }
                    return;
                }
            }
            match store
                .api
                .post_system_open_folder(logical_path.as_deref(), mount_id.as_deref())
                .await
            {
                Ok(_) => {
                    store.show_success(
                        lang.pick("已在系统文件管理器中打开", "Opened in file manager"),
                    );
                }
                Err(err) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    if store.is_desktop_native()
                        && let Some(ref hp) = normalized_local
                        && open_path(hp).await.is_ok()
                    {
                        store.show_success(
                            lang.pick("已在系统文件管理器中打开", "Opened in file manager"),
                        );
                        return;
                    }
                    let _ = normalized_local;
                    store.show_error(err.display_localized(lang));
                }
            }
        });
    }

    pub fn refresh_all(self) {
        let store = self;
        store.refreshing.set(true);
        store.spawn_root(async move {
            store.tm_attempted.update(|s| {
                s.clear();
            });
            store.poll_once(true).await;
            store.refreshing.set(false);
        });
    }

    pub fn start_polling(self) {
        let store = self;
        store.spawn_root(async move {
            store.api.init_web_endpoint_from_app_url().await;
            store.poll_once(true).await;
            let mut prev_connected = store.connected.get_untracked();
            let (mut prev_topo_seq, mut prev_mounts_sig) = store.status.with_untracked(|s| {
                (
                    s.disk_topology_seq,
                    s.mounts
                        .iter()
                        .map(|m| (m.mount_id.clone(), m.phase, m.volumes.len()))
                        .collect::<Vec<_>>(),
                )
            });
            loop {
                let fast = store.status.with_untracked(|s| {
                    s.phase.is_transitional() || s.mounts.iter().any(|m| m.phase.is_transitional())
                });
                let delay_ms = if fast { 800 } else { 2500 };
                timer(Duration::from_millis(delay_ms)).await;
                store.poll_once(false).await;
                let is_connected = store.connected.get_untracked();
                let (new_topo_seq, new_mounts_sig) = store.status.with_untracked(|s| {
                    (
                        s.disk_topology_seq,
                        s.mounts
                            .iter()
                            .map(|m| (m.mount_id.clone(), m.phase, m.volumes.len()))
                            .collect::<Vec<_>>(),
                    )
                });
                let should_fetch_disks = is_connected
                    && (!prev_connected
                        || new_topo_seq != prev_topo_seq
                        || new_mounts_sig != prev_mounts_sig);
                prev_connected = is_connected;
                prev_topo_seq = new_topo_seq;
                prev_mounts_sig = new_mounts_sig;
                if should_fetch_disks {
                    store.fetch_disks_only().await;
                }
            }
        });
    }

    async fn fetch_disks_only(self) {
        if let Ok(list) = self.api.get_disks().await {
            self.disks.set(list);
        }
    }

    pub fn fetch_disk_health(self, device: String, refresh: bool) {
        let dev = device.trim().to_owned();
        if dev.is_empty() || is_image_target(&dev) {
            return;
        }
        if self.disk_health_loading.with_untracked(|s| s.contains(&dev)) {
            return;
        }
        if !refresh
            && (self.disk_health_map.with_untracked(|m| m.contains_key(&dev))
                || self
                    .disk_health_attempted
                    .with_untracked(|s| s.contains(&dev)))
        {
            return;
        }
        let store = self;
        store.spawn_root(async move {
            if store.disk_health_loading.with_untracked(|s| s.contains(&dev)) {
                return;
            }
            if !refresh
                && (store.disk_health_map.with_untracked(|m| m.contains_key(&dev))
                    || store
                        .disk_health_attempted
                        .with_untracked(|s| s.contains(&dev)))
            {
                return;
            }
            store.disk_health_loading.update(|s| {
                s.insert(dev.clone());
            });
            store.disk_health_attempted.update(|s| {
                s.insert(dev.clone());
            });
            match store.api.get_disk_health(&dev, refresh).await {
                Ok(resp) => {
                    store.disk_health_map.update(|m| {
                        m.insert(dev.clone(), resp.health);
                    });
                }
                Err(err) => {
                    if refresh {
                        store.show_error(err.display_localized(store.lang.get_untracked()));
                    }
                }
            }
            store.disk_health_loading.update(|s| {
                s.remove(&dev);
            });
        });
    }

    pub fn fetch_timemachine_timeline(
        self,
        mount_id: String,
        device: Option<String>,
        refresh: bool,
    ) {
        let mid = mount_id.trim().to_owned();
        if mid.is_empty() {
            return;
        }
        let dev_clean = device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let key = tm_timeline_key(&mid, dev_clean.as_deref().unwrap_or(""));
        if self.tm_loading.with_untracked(|s| s.contains(&key)) {
            return;
        }
        if !refresh
            && (self.tm_timelines.with_untracked(|m| m.contains_key(&key))
                || self.tm_attempted.with_untracked(|s| s.contains(&key)))
        {
            return;
        }
        let store = self;
        store.spawn_root(async move {
            if store.tm_loading.with_untracked(|s| s.contains(&key)) {
                return;
            }
            if !refresh
                && (store.tm_timelines.with_untracked(|m| m.contains_key(&key))
                    || store.tm_attempted.with_untracked(|s| s.contains(&key)))
            {
                return;
            }
            store.tm_loading.update(|s| {
                s.insert(key.clone());
            });
            store.tm_attempted.update(|s| {
                s.insert(key.clone());
            });
            match store
                .api
                .get_timemachine_timeline(Some(&mid), dev_clean.as_deref())
                .await
            {
                Ok(resp) => {
                    store.tm_timelines.update(|m| {
                        m.insert(key.clone(), resp);
                    });
                }
                Err(err) => {
                    if refresh {
                        store.show_error(err.display_localized(store.lang.get_untracked()));
                    }
                }
            }
            store.tm_loading.update(|s| {
                s.remove(&key);
            });
        });
    }

    async fn fetch_preferences_only(self) {
        if let Ok(prefs) = self.api.get_preferences().await {
            self.persisted_ro_volumes_by_target
                .set(prefs.read_only_volumes_by_target);
            if !self.local_default_ro_explicit.get_untracked()
                && self.default_mount_ro_override.get_untracked().is_none()
                && let Some(ro) = prefs.default_read_only
            {
                self.default_mount_ro_override.set(Some(ro));
                self.engine_mode_override.set(Some(if ro {
                    EngineMode::Auto
                } else {
                    EngineMode::Vm
                }));
                if !is_readonly_image_extension(self.image_path_input.get_untracked().as_ref()) {
                    self.image_ro.set(ro);
                }
            }
            self.prefs_synced.set(true);
        }
    }

    fn next_poll_seq(self) -> u64 {
        let next = self.poll_seq.get_untracked().wrapping_add(1);
        self.poll_seq.set(next);
        next
    }

    fn should_apply_poll_result(self, seq: u64) -> bool {
        let last = self.last_applied_poll_seq.get_untracked();
        if seq < last {
            return false;
        }
        self.last_applied_poll_seq.set(seq);
        true
    }

    async fn poll_once(self, fetch_disks: bool) {
        let my_seq = self.next_poll_seq();
        let status_res = self.api.get_status().await;
        if !self.should_apply_poll_result(my_seq) {
            return;
        }
        match status_res {
            Ok(snap) => {
                let active_ids: HashSet<String> =
                    snap.mounts.iter().map(|m| m.mount_id.clone()).collect();
                self.dismissed_error_ids
                    .update(|set| set.retain(|id| active_ids.contains(id)));

                let lang = self.lang.get_untracked();
                if let Some(ref ev) = snap.recent_hotplug_event {
                    let prev_seq = self.last_notified_hotplug_seq.get_untracked();
                    if ev.seq > prev_seq && ev.seq > self.dismissed_hotplug_seq.get_untracked() {
                        self.last_notified_hotplug_seq.set(ev.seq);
                        if self.hotplug_prompt_enabled.get_untracked()
                            && self.is_desktop_native()
                        {
                            crate::tray::notify_hotplug(
                                ev,
                                lang,
                                self.main_window_open.get_untracked(),
                                self.tray_popup_open,
                            );
                        }
                    }
                }

                let prev_phases = self.last_mount_phases.get_untracked();
                let mut next_phases = HashMap::with_capacity(snap.mounts.len());
                let notify_bg = self.is_desktop_native()
                    && self.hotplug_prompt_enabled.get_untracked()
                    && !self.main_window_open.get_untracked();
                for m in &snap.mounts {
                    next_phases.insert(m.mount_id.clone(), m.phase);
                    if notify_bg
                        && let Some(prev) = prev_phases.get(&m.mount_id).copied()
                        && prev != m.phase
                    {
                        match (prev, m.phase) {
                            (SessionPhase::Booting, SessionPhase::Mounted) => {
                                crate::tray::notify_desktop(
                                    &format!("anymacfs-mounted-{}", m.mount_id),
                                    lang.pick("硬盘已连接", "Drive Connected"),
                                    &i18n::notify_mounted_body(lang, &m.display_name),
                                );
                            }
                            (SessionPhase::Booting, SessionPhase::Locked) => {
                                crate::tray::notify_desktop(
                                    &format!("anymacfs-locked-{}", m.mount_id),
                                    lang.pick("需要输入磁盘密码", "Password Required"),
                                    &i18n::notify_locked_body(lang, &m.display_name),
                                );
                            }
                            (SessionPhase::Booting | SessionPhase::Locked, SessionPhase::Error) => {
                                let err_text = m
                                    .error
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                    .map(|s| i18n::localize_backend_text(lang, s))
                                    .unwrap_or_else(|| {
                                        lang.pick("未知错误", "Unknown error").to_owned()
                                    });
                                crate::tray::notify_desktop(
                                    &format!("anymacfs-error-{}", m.mount_id),
                                    lang.pick("硬盘连接失败", "Connection Failed"),
                                    &format!("{}: {err_text}", m.display_name),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                self.last_mount_phases.set(next_phases);

                let prev_idle = self.status.with_untracked(|s| s.idle_timeout_secs);
                let mut status_snap = snap;
                if let Some(ov) = self.idle_timeout_override.get_untracked()
                    && (status_snap.idle_timeout_secs == ov
                        || status_snap.idle_timeout_secs != prev_idle)
                {
                    self.idle_timeout_override.set(None);
                }
                let resources = status_snap.resources;
                status_snap.resources = ResourceUsageSnapshot::default();
                if self.resources.get_untracked() != resources {
                    self.resources.set(resources);
                }
                if self.status.get_untracked() != status_snap {
                    self.status.set(status_snap);
                }
                self.connected.set(true);
                self.auth_unauthorized.set(false);
                self.conn_error.set(None);
            }
            Err(ApiError::Http {
                status: 401,
                message,
                ..
            }) => {
                self.connected.set(false);
                self.auth_unauthorized.set(true);
                self.conn_error.set(Some(SharedString::from(message)));
                return;
            }
            Err(err) => {
                self.connected.set(false);
                self.auth_unauthorized.set(false);
                let lang = self.lang.get_untracked();
                self.conn_error
                    .set(Some(SharedString::from(err.display_localized(lang))));
                return;
            }
        }
        if fetch_disks {
            self.fetch_disks_only().await;
            self.fetch_preferences_only().await;
        } else if !self.prefs_synced.get_untracked() {
            self.fetch_preferences_only().await;
        }
    }

    pub fn mount_target(self, target: String, read_only: bool) {
        self.mount_target_inner(target, read_only, false);
    }

    fn mount_target_inner(
        self,
        target: String,
        read_only: bool,
        auto_unmount_host_conflicts: bool,
    ) {
        let trimmed = target.trim().to_owned();
        if trimmed.is_empty() {
            self.show_error(self.lang.get_untracked().pick(
                "请填写磁盘设备路径或镜像文件路径",
                "Please enter a device or disk image path",
            ));
            return;
        }
        let effective_ro = read_only || is_readonly_image_extension(&trimmed);
        self.set_ro_preferred(trimmed.clone(), effective_ro);
        let engine = if effective_ro {
            "auto".to_owned()
        } else {
            "vm".to_owned()
        };
        let read_only_partitions = if effective_ro {
            Vec::new()
        } else {
            self.configured_ro_partitions_for_target(&trimmed)
        };
        let store = self;
        let busy_key = store.begin_target_busy(&trimmed);
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            let req = MountRequest {
                target: trimmed.clone(),
                read_only: Some(effective_ro),
                engine: Some(engine),
                read_only_partitions,
                auto_unmount_host_conflicts,
                ..MountRequest::default()
            };
            match store.api.post_mount(&req).await {
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty()
                        || resp.message.contains("/api/")
                        || resp.message.contains("轮询")
                    {
                        lang.pick("正在连接硬盘，请稍候...", "Connecting drive, please wait...")
                            .to_owned()
                    } else {
                        i18n::localize_backend_text(lang, &resp.message)
                    };
                    if let Some(mid) = resp.mount_id {
                        store.selected_item.set(Some(SelectedItem::Mount(mid)));
                    }
                    store.host_conflict_modal.set(None);
                    store.busy_modal.set(None);
                    store.show_image_modal.set(false);
                    store.show_settings.set(false);
                    store.show_info(msg);
                    store.poll_once(true).await;
                }
                Err(ApiError::HostConflict {
                    message,
                    can_auto_unmount,
                    blocked_reason,
                    host_conflicts,
                }) => {
                    store.show_image_modal.set(false);
                    store.host_conflict_modal.set(Some(HostConflictModalState {
                        target: trimmed,
                        read_only: effective_ro,
                        message: i18n::localize_backend_text(lang, &message),
                        can_auto_unmount,
                        blocked_reason: blocked_reason
                            .map(|s| i18n::localize_backend_text(lang, &s)),
                        host_conflicts,
                    }));
                }
                Err(ApiError::Busy {
                    message,
                    busy_processes,
                    ..
                }) => {
                    store.show_image_modal.set(false);
                    store.busy_modal.set(Some(BusyModalState {
                        action: BusyAction::MountAutoUnmount {
                            target: trimmed.clone(),
                            read_only: effective_ro,
                        },
                        mount_id: None,
                        target: Some(trimmed),
                        all: false,
                        display_name: lang
                            .pick("宿主机冲突分区", "Host Conflict Partitions")
                            .to_owned(),
                        message: i18n::localize_backend_text(lang, &message),
                        busy_processes,
                    }));
                }
                Err(err) => {
                    store.show_error(err.display_localized(lang));
                }
            }
            store.end_target_busy(busy_key);
        });
    }

    pub fn unlock_disk(self, mount_id: Option<String>, device: String, passphrase: String) {
        self.unlock_disk_clearing(mount_id, device, passphrase, None);
    }

    pub fn unlock_disk_clearing(
        self,
        mount_id: Option<String>,
        device: String,
        passphrase: String,
        clear_signal: Option<Signal<SharedString>>,
    ) {
        let lang = self.lang.get_untracked();
        if passphrase.is_empty() {
            let key = mount_id.clone().unwrap_or_else(|| device.clone());
            self.unlock_errors.update(|m| {
                m.insert(
                    key,
                    lang.pick("请输入磁盘密码", "Please enter the disk password")
                        .to_owned(),
                );
            });
            return;
        }
        let key = mount_id.clone().unwrap_or_else(|| device.clone());
        let key_done = key.clone();
        self.unlock_errors.update(|m| {
            m.remove(&key);
        });
        self.unlock_busy.update(|s| {
            s.insert(key.clone());
        });
        let store = self;
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            let req = crate::types::UnlockRequest {
                mount_id,
                device,
                passphrase,
                skip_locked: false,
            };
            match store.api.post_unlock(&req).await {
                Ok(resp) if resp.unlocked => {
                    if let Some(sig) = clear_signal {
                        let _ = sig.try_set(SharedString::default());
                    }
                    store.show_success(lang.pick(
                        "密码正确，正在打开硬盘...",
                        "Password accepted, opening drive...",
                    ));
                    store.poll_once(false).await;
                }
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty() {
                        lang.pick("密码不正确，请重试", "Incorrect password, please try again")
                            .to_owned()
                    } else {
                        i18n::localize_backend_text(lang, &resp.message)
                    };
                    store.unlock_errors.update(|m| {
                        m.insert(key_done.clone(), msg.clone());
                    });
                    store.show_error(msg);
                }
                Err(err) => {
                    let msg = err.display_localized(lang);
                    store.unlock_errors.update(|m| {
                        m.insert(key_done.clone(), msg.clone());
                    });
                    store.show_error(msg);
                }
            }
            store.unlock_busy.update(|s| {
                s.remove(&key_done);
            });
        });
    }

    pub fn skip_locked_volumes(self, mount_id: String) {
        let key = mount_id.clone();
        let key_done = key.clone();
        self.unlock_errors.update(|m| {
            m.remove(&key);
        });
        self.unlock_busy.update(|s| {
            s.insert(key.clone());
        });
        let store = self;
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            let mid_opt = (!mount_id.trim().is_empty()).then_some(mount_id);
            let req = crate::types::UnlockRequest {
                mount_id: mid_opt,
                device: String::new(),
                passphrase: String::new(),
                skip_locked: true,
            };
            match store.api.post_unlock(&req).await {
                Ok(resp) if resp.unlocked => {
                    let msg = if resp.message.trim().is_empty() {
                        lang.pick(
                            "已跳过加密分区，正在打开未加密分区",
                            "Skipped encrypted volume; opening unencrypted volumes",
                        )
                        .to_owned()
                    } else {
                        i18n::localize_backend_text(lang, &resp.message)
                    };
                    store.show_success(msg);
                    store.poll_once(false).await;
                }
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty() {
                        lang.pick("暂时无法跳过加密分区", "Cannot skip encrypted volume right now")
                            .to_owned()
                    } else {
                        i18n::localize_backend_text(lang, &resp.message)
                    };
                    store.unlock_errors.update(|m| {
                        m.insert(key_done.clone(), msg.clone());
                    });
                    store.show_error(msg);
                }
                Err(err) => {
                    let msg = err.display_localized(lang);
                    store.unlock_errors.update(|m| {
                        m.insert(key_done.clone(), msg.clone());
                    });
                    store.show_error(msg);
                }
            }
            store.unlock_busy.update(|s| {
                s.remove(&key_done);
            });
        });
    }

    pub fn cancel_mount(self, mount_id: String, display_name: String) {
        let store = self;
        let busy_key = store.begin_target_busy(&mount_id);
        if busy_key.is_none() {
            store.action_busy.set(true);
        }
        store.spawn_root(async move {
            let mid_opt = (!mount_id.trim().is_empty()).then_some(mount_id);
            let req = UnmountRequest {
                mount_id: mid_opt.clone(),
                target: None,
                all: false,
                force: false,
                stop_vm: true,
            };
            store
                .handle_unmount_result(req, display_name, mid_opt, None, false, false)
                .await;
            if busy_key.is_some() {
                store.end_target_busy(busy_key);
            } else {
                store.action_busy.set(false);
            }
        });
    }

    pub fn unmount_disk(self, mount_id: String, display_name: String, force: bool) {
        let store = self;
        let busy_key = store.begin_target_busy(&mount_id);
        if busy_key.is_none() {
            store.action_busy.set(true);
        }
        store.spawn_root(async move {
            let mid_opt = (!mount_id.trim().is_empty()).then_some(mount_id);
            let req = UnmountRequest {
                mount_id: mid_opt.clone(),
                target: None,
                all: false,
                force,
                stop_vm: true,
            };
            store
                .handle_unmount_result(req, display_name, mid_opt, None, false, true)
                .await;
            if busy_key.is_some() {
                store.end_target_busy(busy_key);
            } else {
                store.action_busy.set(false);
            }
        });
    }

    pub fn unmount_all(self, force: bool) {
        let store = self;
        store.action_busy.set(true);
        store.spawn_root(async move {
            let req = UnmountRequest {
                mount_id: None,
                target: None,
                all: true,
                force,
                stop_vm: true,
            };
            store
                .handle_unmount_result(
                    req,
                    store
                        .lang
                        .get_untracked()
                        .pick("全部已挂载硬盘", "All mounted drives")
                        .to_owned(),
                    None,
                    None,
                    true,
                    true,
                )
                .await;
            store.action_busy.set(false);
        });
    }

    pub fn retry_unmount_busy(self, force: bool) {
        let Some(modal) = self.busy_modal.get_untracked() else {
            return;
        };
        if force {
            self.busy_modal.set(None);
        }
        let store = self;
        let busy_key = if modal.all {
            None
        } else {
            modal
                .mount_id
                .as_deref()
                .or(modal.target.as_deref())
                .and_then(|k| store.begin_target_busy(k))
        };
        if busy_key.is_none() {
            store.action_busy.set(true);
        }
        store.spawn_root(async move {
            let req = UnmountRequest {
                mount_id: modal.mount_id.clone(),
                target: modal.target.clone(),
                all: modal.all,
                force,
                stop_vm: true,
            };
            store
                .handle_unmount_result(
                    req,
                    modal.display_name,
                    modal.mount_id,
                    modal.target,
                    modal.all,
                    true,
                )
                .await;
            if busy_key.is_some() {
                store.end_target_busy(busy_key);
            } else {
                store.action_busy.set(false);
            }
        });
    }

    async fn handle_unmount_result(
        self,
        req: UnmountRequest,
        display_name: String,
        mount_id: Option<String>,
        target: Option<String>,
        all: bool,
        show_unplug_notice: bool,
    ) {
        let lang = self.lang.get_untracked();
        match self.api.post_unmount(&req).await {
            Ok(resp) => {
                self.busy_modal.set(None);
                let msg = if resp.message.trim().is_empty() {
                    if show_unplug_notice {
                        i18n::eject_done_toast(lang, &display_name)
                    } else {
                        lang.pick("已取消连接", "Connection cancelled").to_owned()
                    }
                } else {
                    i18n::localize_backend_text(lang, &resp.message)
                };
                if show_unplug_notice {
                    self.show_success_with_timeout(msg.clone(), Duration::from_secs(8));
                    if self.is_desktop_native()
                        && self.hotplug_prompt_enabled.get_untracked()
                        && !self.main_window_open.get_untracked()
                    {
                        let notice_id = mount_id.clone().unwrap_or_else(|| {
                            if all {
                                "all".to_owned()
                            } else {
                                display_name.clone()
                            }
                        });
                        crate::tray::notify_desktop(
                            &format!("anymacfs-eject-{notice_id}"),
                            lang.pick("可安全拔出硬盘", "Safe to Unplug"),
                            &msg,
                        );
                    }
                } else {
                    self.show_info(msg);
                }
                self.poll_once(true).await;
            }
            Err(ApiError::Busy {
                message,
                mount_id: busy_id,
                busy_processes,
            }) => {
                self.busy_modal.set(Some(BusyModalState {
                    action: BusyAction::Unmount,
                    mount_id: busy_id.or(mount_id),
                    target,
                    all,
                    display_name,
                    message: i18n::localize_backend_text(lang, &message),
                    busy_processes,
                }));
            }
            Err(err) => {
                self.show_error(err.display_localized(lang));
                self.poll_once(false).await;
            }
        }
    }

    pub fn wake_from_sleep(self) {
        let store = self;
        store.action_busy.set(true);
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            match store.api.post_wake().await {
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty()
                        || resp.message.contains("/api/")
                        || resp.message.contains("轮询")
                    {
                        lang.pick(
                            "正在唤醒并重新连接硬盘，请稍候...",
                            "Waking and reconnecting drives, please wait...",
                        )
                        .to_owned()
                    } else {
                        i18n::localize_backend_text(lang, &resp.message)
                    };
                    store.show_info(msg);
                    store.poll_once(true).await;
                }
                Err(err) => {
                    store.show_error(err.display_localized(lang));
                }
            }
            store.action_busy.set(false);
        });
    }

    pub fn sleep_now(self) {
        let store = self;
        store.action_busy.set(true);
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            match store.api.sleep_now().await {
                Ok(resp) => {
                    let msg = resp
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .map(|m| i18n::localize_backend_text(lang, &m))
                        .unwrap_or_else(|| {
                            lang.pick(
                                "已释放虚拟机内存，进入待命休眠状态",
                                "VM memory freed; entering standby sleep",
                            )
                            .to_owned()
                        });
                    store.show_success(msg);
                    store.poll_once(true).await;
                }
                Err(ApiError::Busy {
                    message,
                    mount_id,
                    busy_processes,
                }) => {
                    store.busy_modal.set(Some(BusyModalState {
                        action: BusyAction::Sleep,
                        mount_id,
                        target: None,
                        all: true,
                        display_name: lang
                            .pick("全部已挂载硬盘", "All mounted drives")
                            .to_owned(),
                        message: i18n::localize_backend_text(lang, &message),
                        busy_processes,
                    }));
                }
                Err(err) => {
                    store.show_error(err.display_localized(lang));
                }
            }
            store.action_busy.set(false);
        });
    }

    pub fn request_safe_quit(self) {
        if self.quitting.get_untracked() {
            return;
        }
        self.quitting.set(true);
        self.show_info(self.lang.get_untracked().pick(
            "正在安全同步磁盘并退出...",
            "Syncing drives safely and quitting...",
        ));
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.spawn_root(async move {
                crate::backend::run_blocking(|| crate::backend::run_quit_hook()).await;
                nsh_core::element::desktop::quit();
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.quitting.set(false);
        }
    }

    pub fn save_idle_timeout(self, secs: u64) {
        let store = self;
        store.spawn_root(async move {
            let lang = store.lang.get_untracked();
            match store.api.post_idle_settings(secs).await {
                Ok(resp) => {
                    store.idle_timeout_override.set(Some(resp.idle_timeout_secs));
                    let label =
                        crate::views::settings::idle_label_lang(resp.idle_timeout_secs, lang);
                    store.show_success(i18n::idle_updated_toast(lang, &label));
                    store.poll_once(false).await;
                }
                Err(err) => {
                    store.show_error(err.display_localized(lang));
                }
            }
        });
    }

    pub fn pick_local_image(self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.is_desktop_native() {
                self.show_image_modal.set(true);
                return;
            }
            let store = self;
            store.spawn_root(async move {
                let lang = store.lang.get_untracked();
                let dialog = nsh_core::file_dialog::FileDialog::new()
                    .title(lang.pick("选择 macOS 磁盘镜像", "Select macOS Disk Image"))
                    .button_label(lang.pick("选择", "Select"))
                    .filter(nsh_core::file_dialog::FileFilter::new(
                        lang.pick("磁盘镜像", "Disk Images"),
                        [
                            "img", "raw", "qcow2", "dmg", "vmdk", "vhdx", "vhd", "iso", "cdr",
                            "bin", "dd",
                        ],
                    ));
                match dialog.open_file().await {
                    Ok(Some(first)) => {
                        let path_str = first.display().to_string();
                        if is_readonly_image_extension(&path_str) {
                            store.image_ro.set(true);
                        } else {
                            store.image_ro.set(store.default_mount_read_only());
                        }
                        store.image_path_input.set(SharedString::from(path_str));
                        store.show_image_modal.set(true);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        store.show_error(i18n::file_picker_error(lang, &err));
                        store.show_image_modal.set(true);
                    }
                }
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.show_image_modal.set(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::Size as Viewport;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    #[test]
    fn theme_preference_cycles_and_volume_key_priority() {
        assert_eq!(ThemePreference::System.next(), ThemePreference::Light);
        assert_eq!(ThemePreference::Light.next(), ThemePreference::Dark);
        assert_eq!(ThemePreference::Dark.next(), ThemePreference::System);
        for pref in [
            ThemePreference::System,
            ThemePreference::Light,
            ThemePreference::Dark,
        ] {
            assert!(!pref.label(Lang::Zh).is_empty());
            assert!(!pref.label(Lang::En).is_empty());
        }

        let mut vol = MountedVolumeStatus {
            vol_id: 7,
            dev: " disk2s1 ".into(),
            uuid: "UUID-1".into(),
            name: "Data".into(),
            ..Default::default()
        };
        assert_eq!(volume_key(&vol), "disk2s1");
        vol.dev.clear();
        assert_eq!(volume_key(&vol), "UUID-1");
        vol.uuid.clear();
        assert_eq!(volume_key(&vol), "Data");
        vol.name.clear();
        assert_eq!(volume_key(&vol), "vol-7");
    }

    #[test]
    fn disk_and_image_target_classification_rules() {
        let mut disk = HostDiskInfo {
            path: "/dev/sdb".into(),
            size_bytes: 512 * 1024 * 1024,
            usb_external: true,
            ..Default::default()
        };
        assert!(!is_apple_candidate_disk(&disk));
        disk.has_apple_fs = true;
        assert!(is_apple_candidate_disk(&disk));
        disk.is_system_disk = true;
        assert!(!is_apple_candidate_disk(&disk));

        // Unreadable external disk >= 64 MiB is an Apple candidate even when a co-resident
        // exFAT/NTFS partition is mounted on the host (prompt to elevate).
        let locked_ext = HostDiskInfo {
            path: r"\\.\PhysicalDrive2".into(),
            size_bytes: 128 * 1024 * 1024,
            usb_external: true,
            access_denied: true,
            ..Default::default()
        };
        assert!(is_apple_candidate_disk(&locked_ext));

        let locked_hybrid_ext = HostDiskInfo {
            mounted_on_host: true,
            ..locked_ext.clone()
        };
        assert!(is_apple_candidate_disk(&locked_hybrid_ext));

        let tiny_locked = HostDiskInfo {
            size_bytes: 16 * 1024 * 1024,
            ..locked_ext
        };
        assert!(!is_apple_candidate_disk(&tiny_locked));

        assert!(!is_image_target(""));
        assert!(!is_image_target("/dev/sdb"));
        assert!(!is_image_target(r"\\.\PhysicalDrive1"));
        assert!(!is_image_target(r"\\?\Harddisk0Partition1"));
        assert!(is_image_target("/home/user/mac.dmg"));
        assert!(is_image_target(r"C:\images\disk.qcow2"));
        assert!(is_image_target("/dev/shm/test.img"));

        assert!(is_readonly_image_extension("Archive.DMG"));
        assert!(is_readonly_image_extension("installer.iso"));
        assert!(is_readonly_image_extension("master.cdr"));
        assert!(!is_readonly_image_extension("disk.qcow2"));

        assert!(is_host_partition_format_forced_ro("ntfs"));
        assert!(is_host_partition_format_forced_ro(" ISO9660 "));
        assert!(is_host_partition_format_forced_ro("cd9660"));
        assert!(is_host_partition_format_forced_ro("apple_iso"));
        assert!(is_host_partition_format_forced_ro("UDF"));
        assert!(!is_host_partition_format_forced_ro("apfs"));
        assert!(!is_host_partition_format_forced_ro("hfs+"));
        assert!(!is_host_partition_format_forced_ro("exfat"));

        assert!(is_host_partition_non_mountable(&HostPartitionInfo {
            fs_type: "EFI".into(),
            ..Default::default()
        }));
        assert!(is_host_partition_non_mountable(&HostPartitionInfo {
            type_guid: "c12a7328-f81f-11d2-ba4b-00a0c93ec93b".into(),
            ..Default::default()
        }));
        assert!(!is_host_partition_non_mountable(&HostPartitionInfo {
            fs_type: "apfs".into(),
            type_guid: "7C3457EF-0000-11AA-AA11-00306543ECAC".into(),
            ..Default::default()
        }));

        let rw_entry = MountedDiskEntry {
            mount_id: "m-rw".into(),
            engine: Some("vm".into()),
            read_only: false,
            ..Default::default()
        };
        let rw_vol = MountedVolumeStatus {
            vol_id: 1,
            fs_type: "apfs".into(),
            can_toggle_read_only: true,
            ..Default::default()
        };
        assert!(can_toggle_mounted_volume_ro(&rw_entry, &rw_vol));
        assert!(!can_toggle_mounted_volume_ro(
            &rw_entry,
            &MountedVolumeStatus {
                can_toggle_read_only: false,
                ..rw_vol.clone()
            }
        ));
        assert!(!can_toggle_mounted_volume_ro(
            &MountedDiskEntry {
                read_only: true,
                ..rw_entry.clone()
            },
            &rw_vol
        ));
        assert!(!can_toggle_mounted_volume_ro(
            &MountedDiskEntry {
                engine: Some("native".into()),
                ..rw_entry.clone()
            },
            &rw_vol
        ));
        assert!(!can_toggle_mounted_volume_ro(
            &MountedDiskEntry {
                active_snapshot: Some("snap-1".into()),
                ..rw_entry.clone()
            },
            &rw_vol
        ));
        assert!(!can_toggle_mounted_volume_ro(
            &rw_entry,
            &MountedVolumeStatus {
                locked: true,
                ..rw_vol.clone()
            }
        ));
        assert!(!can_toggle_mounted_volume_ro(
            &rw_entry,
            &MountedVolumeStatus {
                fs_type: "ntfs".into(),
                ..rw_vol
            }
        ));
    }

    #[test]
    fn app_store_state_transitions_engine_selection_and_hotplug_dismissal() {
        #[component]
        fn StateTestHarness() -> impl IntoElement {
            let store = AppStore::create();

            // 1. Default mount mode starts as Read-Only, reflects backend default_engine,
            //    and honors explicit user selection while syncing non-RO image_ro.
            assert!(store.default_mount_read_only());
            assert!(store.image_ro.get());
            assert_eq!(store.effective_engine_mode(), EngineMode::Auto);
            store.status.update(|s| {
                s.default_engine = Some("vm".into());
            });
            assert!(!store.default_mount_read_only());
            assert_eq!(store.effective_engine_mode(), EngineMode::Vm);

            store.image_path_input.set(SharedString::from("/data/rw.img"));
            store.set_default_mount_read_only(false);
            assert!(!store.default_mount_read_only());
            assert!(!store.image_ro.get());

            store.image_path_input.set(SharedString::from("/data/app.dmg"));
            store.image_ro.set(true);
            store.set_default_mount_read_only(false);
            assert!(store.image_ro.get());

            store.set_default_mount_read_only(true);
            assert!(store.default_mount_read_only());
            store.set_engine_mode(EngineMode::Native);
            assert_eq!(store.effective_engine_mode(), EngineMode::Native);
            assert!(store.default_mount_read_only());

            // 2. Sticky RO preference falls back to default_mount_read_only and honors hardware RO.
            assert!(store.is_ro_preferred("/dev/sdb", false));
            store.set_default_mount_read_only(false);
            assert!(!store.is_ro_preferred("/dev/sdb", false));
            assert!(store.is_ro_preferred("/dev/sdb", true));
            store.set_ro_preferred("/dev/sdb".into(), true);
            assert!(store.is_ro_preferred("/dev/sdb", false));

            // 2b. Per-partition RO prefs are forced read-only in RO mode or for RO formats,
            //     and preserve sorted indices in RW mode.
            let multi_disk = HostDiskInfo {
                path: "/dev/sdy".into(),
                ..Default::default()
            };
            let part_apfs = HostPartitionInfo {
                index: 2,
                fs_type: "apfs".into(),
                ..Default::default()
            };
            let part_exfat = HostPartitionInfo {
                index: 4,
                fs_type: "exfat".into(),
                ..Default::default()
            };
            let part_ntfs = HostPartitionInfo {
                index: 3,
                fs_type: "ntfs".into(),
                ..Default::default()
            };
            store.set_ro_preferred("/dev/sdy".into(), true);
            store.set_partition_ro_pref("/dev/sdy".into(), 4, true);
            store.set_partition_ro_pref("/dev/sdy".into(), 2, false);
            assert!(store.is_partition_ro_effective(&multi_disk, &part_apfs));
            assert!(store.is_partition_ro_effective(&multi_disk, &part_exfat));
            assert!(store.is_partition_ro_effective(&multi_disk, &part_ntfs));
            store.set_ro_preferred("/dev/sdy".into(), false);
            assert!(!store.is_partition_ro_effective(&multi_disk, &part_apfs));
            assert!(store.is_partition_ro_effective(&multi_disk, &part_exfat));
            assert!(store.is_partition_ro_effective(&multi_disk, &part_ntfs));
            store.set_partition_ro_pref("/dev/sdy".into(), 2, true);
            assert_eq!(
                store.configured_ro_partitions_for_target("/dev/sdy"),
                vec![2, 4]
            );
            store.set_partition_ro_pref("/dev/sdy".into(), 2, false);
            assert_eq!(
                store.configured_ro_partitions_for_target("/dev/sdy"),
                vec![4]
            );

            // 3. Status pill & mounted_count transitions across Idle -> Booting -> Mounted -> AutoSlept.
            store.lang.set(Lang::En);
            assert_eq!(store.status_pill_text(), "Standby · RAM freed");
            store.status.update(|s| {
                s.phase = SessionPhase::Booting;
            });
            assert!(store.has_transitional_activity());
            assert_eq!(store.status_pill_text(), "Working...");

            store.status.update(|s| {
                s.phase = SessionPhase::Mounted;
                s.mounts = vec![
                    MountedDiskEntry {
                        mount_id: "m-1".into(),
                        phase: SessionPhase::Mounted,
                        target: "/dev/sdb".into(),
                        display_name: "ExternalSSD".into(),
                        ..Default::default()
                    },
                    MountedDiskEntry {
                        mount_id: "m-err".into(),
                        phase: SessionPhase::Error,
                        target: "/tmp/bad.img".into(),
                        display_name: "BadImg".into(),
                        error: Some("boom".into()),
                        ..Default::default()
                    },
                ];
            });
            assert!(!store.has_transitional_activity());
            assert_eq!(store.mounted_count(), 1);
            assert_eq!(store.status_pill_text(), "1 mounted");
            assert_eq!(store.mounted_devices().len(), 1);
            assert_eq!(store.mounted_images().len(), 1);

            // Dismissing error mount hides it from active_mounts.
            store.dismiss_error_mount("m-err".into());
            assert_eq!(store.active_mounts().len(), 1);
            assert_eq!(store.mounted_images().len(), 0);
            assert_eq!(
                store.effective_selection(),
                Some(SelectedItem::Mount("m-1".into()))
            );

            // 4. Hotplug event filtering & dismissal.
            store.status.update(|s| {
                s.recent_hotplug_event = Some(HotplugPromptEvent {
                    seq: 5,
                    device: "/dev/sdc".into(),
                    model: "USB SSD".into(),
                    size_bytes: 500_000_000_000,
                    has_apple_fs: true,
                    fs_summary: "APFS".into(),
                    detected_at_ms: 1000,
                });
            });
            assert_eq!(
                store.active_hotplug_event().map(|e| e.seq),
                Some(5)
            );
            store.dismiss_hotplug(5);
            assert!(store.active_hotplug_event().is_none());

            // 5. Confirm modal & theme/lang toggles.
            store.request_unmount_disk("m-1".into(), "ExternalSSD".into());
            assert!(matches!(
                store.confirm_modal.get().map(|m| m.action),
                Some(ConfirmAction::UnmountDisk { .. })
            ));
            store.dismiss_confirm_modal();
            assert!(store.confirm_modal.get().is_none());

            store.toggle_lang();
            assert_eq!(store.lang.get(), Lang::Zh);
            store.toggle_theme();
            assert_eq!(store.theme_pref.get(), ThemePreference::Light);

            // 6. Out-of-order poll_once sequence guard drops stale responses.
            let seq1 = store.next_poll_seq();
            let seq2 = store.next_poll_seq();
            assert!(seq2 > seq1);
            assert!(store.should_apply_poll_result(seq2));
            assert_eq!(store.last_applied_poll_seq.get_untracked(), seq2);
            assert!(!store.should_apply_poll_result(seq1));
            assert_eq!(store.last_applied_poll_seq.get_untracked(), seq2);
            let seq3 = store.next_poll_seq();
            assert!(store.should_apply_poll_result(seq3));
            assert_eq!(store.last_applied_poll_seq.get_untracked(), seq3);

            // 7. Per-disk system protection unlock does not unlock other system disks.
            assert!(!store.is_system_disk_unlocked("/dev/nvme0n1"));
            assert!(!store.is_system_disk_unlocked("/dev/nvme1n1"));
            store.set_system_disk_unlocked("/dev/nvme0n1".into(), true);
            assert!(store.is_system_disk_unlocked("/dev/nvme0n1"));
            assert!(!store.is_system_disk_unlocked("/dev/nvme1n1"));
            store.set_system_disk_unlocked("/dev/nvme0n1".into(), false);
            assert!(!store.is_system_disk_unlocked("/dev/nvme0n1"));

            // 8. Per-target busy tracking only marks the active disk busy.
            let k_a = store.begin_target_busy("/dev/sdb");
            assert!(store.is_target_busy("/dev/sdb"));
            assert!(!store.is_target_busy("/dev/sdc"));
            assert!(store.has_any_busy_target());
            store.end_target_busy(k_a);
            assert!(!store.is_target_busy("/dev/sdb"));
            assert!(!store.has_any_busy_target());

            // 9. Hotplug preferred RO follows default mount mode and hardware RO.
            store.set_default_mount_read_only(true);
            assert!(store.preferred_ro_for_hotplug("/dev/sdz"));
            store.set_default_mount_read_only(false);
            assert!(!store.preferred_ro_for_hotplug("/dev/sdz"));
            store.disks.set(DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdz".into(),
                    read_only: true,
                    ..Default::default()
                }],
                guest_disks: None,
            });
            assert!(store.preferred_ro_for_hotplug("/dev/sdz"));

            // 10. Diagnostics report includes version, connection mode, idle timeout, mounts, and last <= 80 logs.
            store.backend_mode.set(crate::backend::BackendMode::Daemon);
            store.connected.set(true);
            store.status.update(|s| {
                s.runtime_mode = "native".into();
                s.idle_timeout_secs = 900;
                s.mounts = vec![MountedDiskEntry {
                    mount_id: "m-diag".into(),
                    display_name: "DiagDisk".into(),
                    target: "/dev/sdb".into(),
                    mount_point: "/mnt/diag".into(),
                    phase: SessionPhase::Mounted,
                    engine: Some("vm".into()),
                    read_only: false,
                    volumes: vec![MountedVolumeStatus {
                        vol_id: 1,
                        name: "DiagVol".into(),
                        dev: "disk4s1".into(),
                        fs_type: "apfs".into(),
                        read_only: false,
                        mount_subpath: "/mnt/diag/DiagVol".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }];
            });
            let many_logs: Vec<String> = (1..=95)
                .map(|i| format!("INFO log-line-{i}"))
                .collect();
            store.cached_logs.set(many_logs);
            let report = store.build_diagnostics_report();
            assert!(report.contains("AnyMacFS Diagnostics Report"));
            assert!(report.contains("Daemon (Privileged Background Service)"));
            assert!(report.contains("Runtime Mode: native"));
            assert!(report.contains("Idle Timeout (secs): 900"));
            assert!(report.contains("DiagDisk"));
            assert!(report.contains("DiagVol"));
            assert!(report.contains("Recent Logs (last 80)"));
            assert!(!report.contains("log-line-15\n"));
            assert!(report.contains("log-line-16"));
            assert!(report.contains("log-line-95"));

            view().child(text("state-tests-ok"))
        }

        let mut config = EngineConfig {
            viewport: Viewport::new(px(400.0), px(300.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<StateTestHarness>())
        };
        config.environment.os = Os::Linux;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app.wait_for("text:state-tests-ok").unwrap();
    }

    #[test]
    fn normalize_local_open_path_handles_drive_letters_and_paths() {
        assert_eq!(AppStore::normalize_local_open_path("M:").as_deref(), Some(r"M:\"));
        assert_eq!(AppStore::normalize_local_open_path(r"M:\Vol").as_deref(), Some(r"M:\Vol"));
        assert_eq!(AppStore::normalize_local_open_path("m:/Vol").as_deref(), Some("m:/Vol"));
        #[cfg(unix)]
        assert_eq!(
            AppStore::normalize_local_open_path("/home/alice/MacDrives/Disk").as_deref(),
            Some("/home/alice/MacDrives/Disk")
        );
        #[cfg(windows)]
        {
            assert_eq!(
                AppStore::normalize_local_open_path("/home/alice/MacDrives/Disk"),
                None
            );
            assert_eq!(
                AppStore::normalize_local_open_path(r"C:\Users\alice\MacDrives\Disk").as_deref(),
                Some(r"C:\Users\alice\MacDrives\Disk")
            );
            assert_eq!(
                AppStore::normalize_local_open_path(r"\\server\share\Disk").as_deref(),
                Some(r"\\server\share\Disk")
            );
        }
        assert_eq!(AppStore::normalize_local_open_path(""), None);
        assert_eq!(AppStore::normalize_local_open_path("relative/path"), None);
    }
}
