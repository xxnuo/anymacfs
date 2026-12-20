use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use nsh_core::{platform::Os, prelude::*};
use nsh_wpui::{self as wp, ThemeMode, WpAccent};

use crate::{
    api::{ApiClient, ApiError},
    types::{
        BusyProcessInfo, DiskListResult, MountRequest, MountedDiskEntry, SessionPhase,
        UnmountRequest, WebSessionSnapshot,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainTab {
    Storage,
    Finder,
    Terminal,
    Advanced,
    ApiLogs,
}

impl MainTab {
    pub fn key(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Finder => "finder",
            Self::Terminal => "terminal",
            Self::Advanced => "advanced",
            Self::ApiLogs => "api_logs",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Storage => "我的硬盘",
            Self::Finder => "文件管理",
            Self::Terminal => "恢复终端",
            Self::Advanced => "快照与高级",
            Self::ApiLogs => "API 与日志",
        }
    }

    pub fn is_advanced_only(self) -> bool {
        matches!(self, Self::Terminal | Self::Advanced | Self::ApiLogs)
    }
}

pub const ACCENT_PRESETS: [(&str, WpAccent); 8] = [
    ("青蓝 Cyan", WpAccent::Cyan),
    ("翠绿 Emerald", WpAccent::Emerald),
    ("钴蓝 Cobalt", WpAccent::Cobalt),
    ("洋红 Magenta", WpAccent::Magenta),
    ("琥珀 Amber", WpAccent::Amber),
    ("绯红 Crimson", WpAccent::Crimson),
    ("紫罗兰 Violet", WpAccent::Violet),
    ("青碧 Teal", WpAccent::Teal),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    pub id: u64,
    pub message: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyModalState {
    pub mount_id: Option<String>,
    pub target: Option<String>,
    pub all: bool,
    pub display_name: String,
    pub message: String,
    pub busy_processes: Vec<BusyProcessInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnplugNotice {
    pub id: String,
    pub display_name: String,
    pub message: String,
}

#[derive(Clone, Copy)]
pub struct AppStore {
    pub api: ApiClient,
    pub status: Signal<WebSessionSnapshot>,
    pub disks: Signal<DiskListResult>,
    pub connected: Signal<bool>,
    pub conn_error: Signal<Option<SharedString>>,
    pub auth_unauthorized: Signal<bool>,
    pub token_input: Signal<SharedString>,
    pub active_tab: Signal<MainTab>,
    pub advanced_mode: Signal<bool>,
    pub theme_mode: Signal<ThemeMode>,
    pub accent: Signal<WpAccent>,
    pub toast: Signal<Option<ToastMessage>>,
    pub toast_seq: Signal<u64>,
    pub finder_path: Signal<SharedString>,
    pub busy_modal: Signal<Option<BusyModalState>>,
    pub pending_unplug_notices: Signal<Vec<UnplugNotice>>,
    pub sticky_ro_map: Signal<HashMap<String, bool>>,
    pub dismissed_error_ids: Signal<HashSet<String>>,
    pub unlock_errors: Signal<HashMap<String, String>>,
    pub unlock_busy: Signal<HashSet<String>>,
    pub action_busy: Signal<bool>,
    pub image_path_input: Signal<SharedString>,
    pub image_ro: Signal<bool>,
    pub protected_expanded: Signal<bool>,
    pub protected_unlocked: Signal<bool>,
    pub refreshing: Signal<bool>,
    pub last_unmount_busy_check_done: Signal<bool>,
}

impl AppStore {
    pub fn create() -> Self {
        let api = ApiClient::from_defaults();
        Self {
            api,
            status: signal(WebSessionSnapshot::default()),
            disks: signal(DiskListResult::default()),
            connected: signal(false),
            conn_error: signal(None),
            auth_unauthorized: signal(false),
            token_input: signal(SharedString::default()),
            active_tab: signal(MainTab::Storage),
            advanced_mode: signal(false),
            theme_mode: signal(ThemeMode::Dark),
            accent: signal(WpAccent::Cyan),
            toast: signal(None),
            toast_seq: signal(0),
            finder_path: signal(SharedString::from("/")),
            busy_modal: signal(None),
            pending_unplug_notices: signal(Vec::new()),
            sticky_ro_map: signal(HashMap::new()),
            dismissed_error_ids: signal(HashSet::new()),
            unlock_errors: signal(HashMap::new()),
            unlock_busy: signal(HashSet::new()),
            action_busy: signal(false),
            image_path_input: signal(SharedString::default()),
            image_ro: signal(false),
            protected_expanded: signal(false),
            protected_unlocked: signal(false),
            refreshing: signal(false),
            last_unmount_busy_check_done: signal(false),
        }
    }

    pub fn is_web(self) -> bool {
        try_os() == Some(Os::Web)
    }

    pub fn is_desktop_native(self) -> bool {
        cfg!(not(target_arch = "wasm32")) && !self.is_web()
    }

    pub fn has_transitional_activity(self) -> bool {
        if self.action_busy.get() {
            return true;
        }
        let s = self.status.get();
        if s.phase.is_transitional() {
            return true;
        }
        s.mounts.iter().any(|m| m.phase.is_transitional())
    }

    pub fn show_toast(self, message: impl Into<String>, is_error: bool) {
        let msg = message.into();
        let next_id = self.toast_seq.with_untracked(|n| n.wrapping_add(1));
        self.toast_seq.set(next_id);
        self.toast.set(Some(ToastMessage {
            id: next_id,
            message: msg.clone(),
            is_error,
        }));
        let toast = self.toast;
        set_timeout(Duration::from_millis(if is_error { 5200 } else { 3600 }), move || {
            let matches = toast.with_untracked(|t| t.as_ref().is_some_and(|x| x.id == next_id));
            if matches {
                toast.set(None);
            }
        });
    }

    pub fn dismiss_toast(self) {
        self.toast.set(None);
    }

    pub fn toggle_theme(self) {
        let next = match self.theme_mode.get_untracked() {
            ThemeMode::Dark => ThemeMode::Light,
            _ => ThemeMode::Dark,
        };
        self.theme_mode.set(next);
        wp::set_mode(next);
        let label = match next {
            ThemeMode::Dark => "已切换为深色 OLED 主题",
            _ => "已切换为浅色主题",
        };
        self.show_toast(label, false);
    }

    pub fn set_accent(self, accent: WpAccent) {
        self.accent.set(accent);
        wp::set_accent(accent);
        let name = ACCENT_PRESETS
            .iter()
            .find(|(_, a)| *a == accent)
            .map(|(n, _)| *n)
            .unwrap_or("自定义");
        self.show_toast(format!("强调色已切换为 {name}"), false);
    }

    pub fn cycle_accent(self) {
        let cur = self.accent.get_untracked();
        let idx = ACCENT_PRESETS
            .iter()
            .position(|(_, a)| *a == cur)
            .unwrap_or(0);
        let (_, next) = ACCENT_PRESETS[(idx + 1) % ACCENT_PRESETS.len()];
        self.set_accent(next);
    }

    pub fn set_advanced_mode(self, enabled: bool) {
        self.advanced_mode.set(enabled);
        if !enabled && self.active_tab.get_untracked().is_advanced_only() {
            self.active_tab.set(MainTab::Storage);
        }
    }

    pub fn navigate_finder(self, path: impl Into<String>) {
        let mut p = path.into();
        if p.trim().is_empty() {
            p = "/".to_owned();
        }
        if !p.starts_with('/') {
            p.insert(0, '/');
        }
        self.finder_path.set(SharedString::from(p));
        self.active_tab.set(MainTab::Finder);
    }

    pub fn is_ro_preferred(self, target: &str, hardware_ro: bool) -> bool {
        if hardware_ro {
            return true;
        }
        self.sticky_ro_map
            .with(|map| map.get(target).copied().unwrap_or(false))
    }

    pub fn set_ro_preferred(self, target: String, ro: bool) {
        self.sticky_ro_map.update(|map| {
            map.insert(target, ro);
        });
    }

    pub fn submit_auth_token(self) {
        let tok = self.token_input.get_untracked().trim().to_owned();
        if tok.is_empty() {
            self.show_toast("请输入 WEB_TOKEN 访问令牌", true);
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
                .unwrap_or_else(|| "已挂载磁盘".to_owned());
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

    pub fn dismiss_unplug_notice(self, id: String) {
        self.pending_unplug_notices
            .update(|list| list.retain(|n| n.id != id));
    }

    pub fn dismiss_busy_modal(self) {
        self.busy_modal.set(None);
    }

    pub fn copy_text(self, value: impl Into<String>, label: &'static str) {
        let val = value.into();
        let store = self;
        spawn(async move {
            let _ = set_clipboard_text(val).await;
            store.show_toast(format!("已复制{label}"), false);
        });
    }

    pub fn open_host_folder(
        self,
        logical_path: Option<String>,
        mount_id: Option<String>,
        host_fallback: Option<String>,
    ) {
        let store = self;
        spawn(async move {
            match store
                .api
                .post_system_open_folder(logical_path.as_deref(), mount_id.as_deref())
                .await
            {
                Ok(_) => {
                    store.show_toast("已在系统文件管理器中打开", false);
                }
                Err(err) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    if store.is_desktop_native()
                        && let Some(ref hp) = host_fallback
                        && std::path::Path::new(hp).is_absolute()
                        && open_path(hp).await.is_ok()
                    {
                        store.show_toast("已在系统文件管理器中打开", false);
                        return;
                    }
                    let _ = host_fallback;
                    store.show_toast(err.to_string(), true);
                }
            }
        });
    }

    pub fn refresh_all(self) {
        let store = self;
        store.refreshing.set(true);
        spawn(async move {
            store.poll_once(true).await;
            store.refreshing.set(false);
        });
    }

    pub fn start_polling(self) {
        let store = self;
        spawn(async move {
            store.api.init_web_endpoint_from_app_url().await;
            store.poll_once(true).await;
            let mut tick: u32 = 0;
            loop {
                let fast = store.status.with_untracked(|s| {
                    s.phase.is_transitional() || s.mounts.iter().any(|m| m.phase.is_transitional())
                });
                let delay_ms = if fast { 800 } else { 2500 };
                timer(Duration::from_millis(delay_ms)).await;
                tick = tick.wrapping_add(1);
                let fetch_disks = !fast || tick.is_multiple_of(3);
                store.poll_once(fetch_disks).await;
            }
        });
    }

    async fn poll_once(self, fetch_disks: bool) {
        match self.api.get_status().await {
            Ok(snap) => {
                // Re-show error record if mount_id is no longer present.
                let active_ids: HashSet<String> =
                    snap.mounts.iter().map(|m| m.mount_id.clone()).collect();
                self.dismissed_error_ids
                    .update(|set| set.retain(|id| active_ids.contains(id)));
                self.status.set(snap);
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
                self.conn_error.set(Some(SharedString::from(err.to_string())));
                return;
            }
        }
        if fetch_disks
            && let Ok(list) = self.api.get_disks().await
        {
            self.disks.set(list);
        }
    }

    pub fn mount_target(self, target: String, read_only: bool) {
        let trimmed = target.trim().to_owned();
        if trimmed.is_empty() {
            self.show_toast("请填写磁盘设备路径或镜像文件路径", true);
            return;
        }
        self.set_ro_preferred(trimmed.clone(), read_only);
        let store = self;
        store.action_busy.set(true);
        spawn(async move {
            let req = MountRequest {
                target: trimmed.clone(),
                read_only: Some(read_only),
                ..MountRequest::default()
            };
            match store.api.post_mount(&req).await {
                Ok(resp) => {
                    let mode_label = if read_only { "只读" } else { "可读写" };
                    let msg = if resp.message.trim().is_empty() {
                        format!("已发起{mode_label}挂载: {trimmed}")
                    } else {
                        resp.message
                    };
                    store.show_toast(msg, false);
                    store.poll_once(true).await;
                }
                Err(err) => {
                    store.show_toast(err.to_string(), true);
                }
            }
            store.action_busy.set(false);
        });
    }

    pub fn unlock_disk(self, mount_id: Option<String>, device: String, passphrase: String) {
        if passphrase.is_empty() {
            let key = mount_id.clone().unwrap_or_else(|| device.clone());
            self.unlock_errors.update(|m| {
                m.insert(key, "请输入 FileVault 密码".to_owned());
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
        spawn(async move {
            let req = crate::types::UnlockRequest {
                mount_id,
                device,
                passphrase,
            };
            match store.api.post_unlock(&req).await {
                Ok(resp) if resp.unlocked => {
                    store.show_toast("FileVault 加密卷解锁成功，正在完成挂载", false);
                    store.poll_once(false).await;
                }
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty() {
                        "密码错误，加密卷解锁失败".to_owned()
                    } else {
                        resp.message
                    };
                    store.unlock_errors.update(|m| {
                        m.insert(key_done.clone(), msg.clone());
                    });
                    store.show_toast(msg, true);
                }
                Err(err) => {
                    let msg = err.to_string();
                    store.unlock_errors.update(|m| {
                        m.insert(key_done.clone(), msg.clone());
                    });
                    store.show_toast(msg, true);
                }
            }
            store.unlock_busy.update(|s| {
                s.remove(&key_done);
            });
        });
    }

    pub fn unmount_disk(self, mount_id: String, display_name: String, force: bool) {
        let store = self;
        store.action_busy.set(true);
        spawn(async move {
            let mid_opt = (!mount_id.trim().is_empty()).then_some(mount_id);
            let req = UnmountRequest {
                mount_id: mid_opt.clone(),
                target: None,
                all: false,
                force,
                stop_vm: true,
            };
            store
                .handle_unmount_result(req, display_name, mid_opt, None, false)
                .await;
            store.action_busy.set(false);
        });
    }

    pub fn unmount_all(self, force: bool) {
        let store = self;
        store.action_busy.set(true);
        spawn(async move {
            let req = UnmountRequest {
                mount_id: None,
                target: None,
                all: true,
                force,
                stop_vm: true,
            };
            store
                .handle_unmount_result(req, "全部已挂载硬盘".to_owned(), None, None, true)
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
        store.action_busy.set(true);
        spawn(async move {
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
                )
                .await;
            store.action_busy.set(false);
        });
    }

    async fn handle_unmount_result(
        self,
        req: UnmountRequest,
        display_name: String,
        mount_id: Option<String>,
        target: Option<String>,
        all: bool,
    ) {
        match self.api.post_unmount(&req).await {
            Ok(resp) => {
                self.busy_modal.set(None);
                let msg = if resp.message.trim().is_empty() {
                    format!("{display_name} 已安全弹出，可安全拔出硬盘")
                } else {
                    resp.message
                };
                let notice_id = mount_id
                    .clone()
                    .unwrap_or_else(|| if all { "all".to_owned() } else { display_name.clone() });
                self.pending_unplug_notices.update(|list| {
                    list.retain(|n| n.id != notice_id);
                    list.push(UnplugNotice {
                        id: notice_id,
                        display_name: display_name.clone(),
                        message: msg.clone(),
                    });
                });
                self.show_toast(msg, false);
                self.poll_once(true).await;
            }
            Err(ApiError::Busy {
                message,
                mount_id: busy_id,
                busy_processes,
            }) => {
                self.busy_modal.set(Some(BusyModalState {
                    mount_id: busy_id.or(mount_id),
                    target,
                    all,
                    display_name,
                    message,
                    busy_processes,
                }));
            }
            Err(err) => {
                self.show_toast(err.to_string(), true);
                self.poll_once(false).await;
            }
        }
    }

    pub fn wake_from_sleep(self) {
        let store = self;
        store.action_busy.set(true);
        spawn(async move {
            match store.api.post_wake().await {
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty() {
                        "已发起热唤醒，正在恢复挂载".to_owned()
                    } else {
                        resp.message
                    };
                    store.show_toast(msg, false);
                    store.poll_once(true).await;
                }
                Err(err) => {
                    store.show_toast(err.to_string(), true);
                }
            }
            store.action_busy.set(false);
        });
    }

    pub fn pick_local_image(self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.is_desktop_native() {
                self.show_toast("当前环境不支持系统文件选择器，请手动输入镜像路径", true);
                return;
            }
            let store = self;
            spawn(async move {
                let dialog = nsh_core::file_dialog::OpenDialog::files()
                    .title("选择 macOS 磁盘镜像")
                    .button_label("选择")
                    .filter(nsh_core::file_dialog::FileFilter::new(
                        "磁盘镜像",
                        ["img", "dmg", "qcow2", "raw", "iso"],
                    ));
                match pick_paths(dialog).await {
                    Ok(Some(paths)) => {
                        if let Some(first) = paths.into_iter().next() {
                            store
                                .image_path_input
                                .set(SharedString::from(first.display().to_string()));
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        store.show_toast(format!("无法打开文件选择器: {err}"), true);
                    }
                }
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.show_toast("浏览器端请直接输入宿主机或容器内的镜像路径", false);
        }
    }
}
