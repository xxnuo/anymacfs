use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use nsh_core::{platform::Os, prelude::*};
use nsh_wpui::{self as wp, ThemeMode};

use crate::{
    api::{ApiClient, ApiError},
    types::{
        BusyProcessInfo, DiskListResult, HostDiskInfo, HostMountConflictItem, HotplugPromptEvent,
        MountRequest, MountedDiskEntry, SessionPhase, UnmountRequest, WebSessionSnapshot,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    Overview,
    Files,
    Terminal,
}

impl DetailTab {
    pub fn key(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Files => "files",
            Self::Terminal => "terminal",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Overview => "卷与概览",
            Self::Files => "文件",
            Self::Terminal => "终端",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectedItem {
    Mount(String),
    HostDisk(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    pub id: u64,
    pub message: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusyAction {
    Unmount,
    Sleep,
    MountAutoUnmount { target: String, read_only: bool },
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
pub struct UnplugNotice {
    pub id: String,
    pub display_name: String,
    pub message: String,
}

pub fn is_apple_candidate_disk(disk: &HostDiskInfo) -> bool {
    if disk.is_system_disk {
        return false;
    }
    if disk.has_apple_fs {
        return true;
    }
    disk.access_denied
        && (disk.usb_external || disk.removable)
        && !disk.mounted_on_host
        && disk.partitions.is_empty()
        && disk.size_bytes >= 64 * 1024 * 1024
}

pub fn is_image_target(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    if !t.starts_with("/dev/") {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    [".dmg", ".img", ".qcow2", ".raw", ".iso"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

#[derive(Clone, Copy)]
pub struct AppStore {
    pub root_owner: Owner,
    pub api: ApiClient,
    pub status: Signal<WebSessionSnapshot>,
    pub disks: Signal<DiskListResult>,
    pub connected: Signal<bool>,
    pub conn_error: Signal<Option<SharedString>>,
    pub auth_unauthorized: Signal<bool>,
    pub token_input: Signal<SharedString>,
    pub detail_tab: Signal<DetailTab>,
    pub show_settings: Signal<bool>,
    pub show_image_modal: Signal<bool>,
    pub selected_item: Signal<Option<SelectedItem>>,
    pub main_window_open: Signal<bool>,
    pub tray_popup_open: Signal<bool>,
    pub hotplug_prompt_enabled: Signal<bool>,
    pub dismissed_hotplug_seq: Signal<u64>,
    pub last_notified_hotplug_seq: Signal<u64>,
    pub theme_mode: Signal<ThemeMode>,
    pub toast: Signal<Option<ToastMessage>>,
    pub toast_seq: Signal<u64>,
    pub finder_path: Signal<SharedString>,
    pub busy_modal: Signal<Option<BusyModalState>>,
    pub host_conflict_modal: Signal<Option<HostConflictModalState>>,
    pub pending_unplug_notices: Signal<Vec<UnplugNotice>>,
    pub sticky_ro_map: Signal<HashMap<String, bool>>,
    pub dismissed_error_ids: Signal<HashSet<String>>,
    pub unlock_errors: Signal<HashMap<String, String>>,
    pub unlock_busy: Signal<HashSet<String>>,
    pub action_busy: Signal<bool>,
    pub elevating: Signal<bool>,
    pub image_path_input: Signal<SharedString>,
    pub image_ro: Signal<bool>,
    pub system_disks_expanded: Signal<bool>,
    pub system_disks_unlocked: Signal<bool>,
    pub refreshing: Signal<bool>,
    pub quitting: Signal<bool>,
    pub idle_timeout_override: Signal<Option<u64>>,
    pub pending_terminal_closes: Signal<Vec<String>>,
}

impl AppStore {
    pub fn create() -> Self {
        let api = ApiClient::from_defaults();
        Self {
            root_owner: Owner::current(),
            api,
            status: signal(WebSessionSnapshot::default()),
            disks: signal(DiskListResult::default()),
            connected: signal(false),
            conn_error: signal(None),
            auth_unauthorized: signal(false),
            token_input: signal(SharedString::default()),
            detail_tab: signal(DetailTab::Overview),
            show_settings: signal(false),
            show_image_modal: signal(false),
            selected_item: signal(None),
            main_window_open: signal(!crate::backend::startup_minimized()),
            tray_popup_open: signal(false),
            hotplug_prompt_enabled: signal(true),
            dismissed_hotplug_seq: signal(0),
            last_notified_hotplug_seq: signal(0),
            theme_mode: signal(ThemeMode::Dark),
            toast: signal(None),
            toast_seq: signal(0),
            finder_path: signal(SharedString::from("/")),
            busy_modal: signal(None),
            host_conflict_modal: signal(None),
            pending_unplug_notices: signal(Vec::new()),
            sticky_ro_map: signal(HashMap::new()),
            dismissed_error_ids: signal(HashSet::new()),
            unlock_errors: signal(HashMap::new()),
            unlock_busy: signal(HashSet::new()),
            action_busy: signal(false),
            elevating: signal(false),
            image_path_input: signal(SharedString::default()),
            image_ro: signal(false),
            system_disks_expanded: signal(false),
            system_disks_unlocked: signal(false),
            refreshing: signal(false),
            quitting: signal(false),
            idle_timeout_override: signal(None),
            pending_terminal_closes: signal(Vec::new()),
        }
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

    pub(crate) fn spawn_root(self, future: impl std::future::Future<Output = ()> + 'static) {
        self.root_owner.run(move || {
            let _ = spawn(future);
        });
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
        if self.auth_unauthorized.get() {
            return "需要认证".to_owned();
        }
        if self.has_transitional_activity() {
            return "处理中...".to_owned();
        }
        let count = self.mounted_count();
        if count > 0 {
            return format!("已挂载 {count} 盘");
        }
        if self.status.with(|s| s.auto_slept) {
            return "已休眠 · 内存已释放".to_owned();
        }
        if !self.connected.get() && self.conn_error.with(Option::is_some) {
            return "后端离线".to_owned();
        }
        "待命 · 内存已释放".to_owned()
    }

    pub fn show_toast(self, message: impl Into<String>, is_error: bool) {
        let msg = message.into();
        let next_id = self.toast_seq.with_untracked(|n| n.wrapping_add(1));
        self.toast_seq.set(next_id);
        self.toast.set(Some(ToastMessage {
            id: next_id,
            message: msg,
            is_error,
        }));
        let toast = self.toast;
        self.root_owner.run(move || {
            set_timeout(
                Duration::from_millis(if is_error { 5200 } else { 3600 }),
                move || {
                    let matches =
                        toast.with_untracked(|t| t.as_ref().is_some_and(|x| x.id == next_id));
                    if matches {
                        toast.set(None);
                    }
                },
            );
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
    }

    pub fn open_settings(self) {
        self.show_settings.set(true);
    }

    pub fn close_settings(self) {
        self.show_settings.set(false);
    }

    pub fn preferred_finder_path_for_mount(entry: &MountedDiskEntry) -> String {
        let unlocked_vols: Vec<_> = entry
            .volumes
            .iter()
            .filter(|v| !v.locked)
            .collect();
        if unlocked_vols.len() == 1
            && let Some(fp) = unlocked_vols[0]
                .finder_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return fp.to_owned();
        }
        let root = entry.finder_root.trim();
        if root.is_empty() {
            "/".to_owned()
        } else {
            root.to_owned()
        }
    }

    pub fn sync_finder_path_for_selection(self, force_when_root: bool) {
        let cur = self.finder_path.get_untracked().to_string();
        let target_entry = match self.effective_selection() {
            Some(SelectedItem::Mount(mid)) => self
                .active_mounts()
                .into_iter()
                .find(|m| m.mount_id == mid && m.phase == SessionPhase::Mounted),
            _ => {
                let mounted: Vec<_> = self
                    .active_mounts()
                    .into_iter()
                    .filter(|m| m.phase == SessionPhase::Mounted)
                    .collect();
                if mounted.len() == 1 {
                    mounted.into_iter().next()
                } else {
                    None
                }
            }
        };
        let Some(entry) = target_entry else {
            return;
        };
        let root = entry.finder_root.trim_end_matches('/');
        let inside_entry = !root.is_empty()
            && (cur.trim_end_matches('/') == root || cur.starts_with(&format!("{root}/")));
        if (force_when_root && cur == "/") || (!root.is_empty() && !inside_entry && cur != "/") {
            let next = Self::preferred_finder_path_for_mount(&entry);
            if next != cur {
                self.finder_path.set(SharedString::from(next));
            }
        }
    }

    pub fn select_mount(self, mount_id: String) {
        let entry_opt = self
            .active_mounts()
            .into_iter()
            .find(|m| m.mount_id == mount_id && m.phase == SessionPhase::Mounted);
        if let Some(entry) = entry_opt {
            let cur = self.finder_path.get_untracked().to_string();
            let root = entry.finder_root.trim_end_matches('/');
            let inside = !root.is_empty()
                && (cur.trim_end_matches('/') == root || cur.starts_with(&format!("{root}/")));
            if !inside {
                self.finder_path
                    .set(SharedString::from(Self::preferred_finder_path_for_mount(&entry)));
            }
        }
        self.selected_item.set(Some(SelectedItem::Mount(mount_id)));
        self.show_settings.set(false);
    }

    pub fn set_detail_tab(self, tab: DetailTab) {
        if tab == DetailTab::Files {
            self.sync_finder_path_for_selection(true);
        }
        self.detail_tab.set(tab);
    }

    pub fn select_host_disk(self, path: String) {
        self.selected_item.set(Some(SelectedItem::HostDisk(path)));
        self.show_settings.set(false);
        if self.detail_tab.get_untracked() == DetailTab::Files {
            self.detail_tab.set(DetailTab::Overview);
        }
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

    pub fn navigate_finder(self, path: impl Into<String>) {
        let mut p = path.into();
        if p.trim().is_empty() {
            p = "/".to_owned();
        }
        if !p.starts_with('/') {
            p.insert(0, '/');
        }
        self.finder_path.set(SharedString::from(p));
        self.show_settings.set(false);
        self.detail_tab.set(DetailTab::Files);
    }

    pub fn open_main_to_files(self, path: impl Into<String>) {
        self.navigate_finder(path);
        self.tray_popup_open.set(false);
        self.main_window_open.set(true);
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
        if let BusyAction::MountAutoUnmount { target, read_only } = modal.action {
            self.busy_modal.set(None);
            self.mount_target_inner(target, read_only, true);
        }
    }

    pub fn copy_text(self, value: impl Into<String>, label: &'static str) {
        let val = value.into();
        let store = self;
        store.spawn_root(async move {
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
        store.spawn_root(async move {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(backend) = crate::backend::native_backend()
                && let Some(ref hp) = host_fallback
                && std::path::Path::new(hp).is_absolute()
                && let Ok(()) = backend.open_path(hp)
            {
                store.show_toast("已在系统文件管理器中打开", false);
                return;
            }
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
        store.spawn_root(async move {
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

    async fn poll_once(self, fetch_disks: bool) {
        match self.api.get_status().await {
            Ok(snap) => {
                let active_ids: HashSet<String> =
                    snap.mounts.iter().map(|m| m.mount_id.clone()).collect();
                self.dismissed_error_ids
                    .update(|set| set.retain(|id| active_ids.contains(id)));

                if let Some(ref ev) = snap.recent_hotplug_event {
                    let prev_seq = self.last_notified_hotplug_seq.get_untracked();
                    if ev.seq > prev_seq && ev.seq > self.dismissed_hotplug_seq.get_untracked() {
                        self.last_notified_hotplug_seq.set(ev.seq);
                        if self.hotplug_prompt_enabled.get_untracked()
                            && self.is_desktop_native()
                        {
                            crate::tray::notify_hotplug(
                                ev,
                                self.main_window_open.get_untracked(),
                                self.tray_popup_open,
                            );
                        }
                    }
                }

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
        if fetch_disks {
            self.fetch_disks_only().await;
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
            self.show_toast("请填写磁盘设备路径或镜像文件路径", true);
            return;
        }
        self.set_ro_preferred(trimmed.clone(), read_only);
        let store = self;
        store.action_busy.set(true);
        store.spawn_root(async move {
            let req = MountRequest {
                target: trimmed.clone(),
                read_only: Some(read_only),
                auto_unmount_host_conflicts,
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
                    if let Some(mid) = resp.mount_id {
                        store.selected_item.set(Some(SelectedItem::Mount(mid)));
                    }
                    store.host_conflict_modal.set(None);
                    store.busy_modal.set(None);
                    store.show_image_modal.set(false);
                    store.show_settings.set(false);
                    store.detail_tab.set(DetailTab::Overview);
                    store.show_toast(msg, false);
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
                        read_only,
                        message,
                        can_auto_unmount,
                        blocked_reason,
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
                            read_only,
                        },
                        mount_id: None,
                        target: Some(trimmed),
                        all: false,
                        display_name: "宿主机冲突分区".to_owned(),
                        message,
                        busy_processes,
                    }));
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
        store.spawn_root(async move {
            let req = crate::types::UnlockRequest {
                mount_id,
                device,
                passphrase,
                skip_locked: false,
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
                        "已跳过加密卷，正在挂载未加密卷".to_owned()
                    } else {
                        resp.message
                    };
                    store.show_toast(msg, false);
                    store.poll_once(false).await;
                }
                Ok(resp) => {
                    let msg = if resp.message.trim().is_empty() {
                        "无法跳过加密卷".to_owned()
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

    pub fn cancel_mount(self, mount_id: String, display_name: String) {
        let store = self;
        store.action_busy.set(true);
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
            store.action_busy.set(false);
        });
    }

    pub fn unmount_disk(self, mount_id: String, display_name: String, force: bool) {
        let store = self;
        store.action_busy.set(true);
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
            store.action_busy.set(false);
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
                .handle_unmount_result(req, "全部已挂载硬盘".to_owned(), None, None, true, true)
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
        show_unplug_notice: bool,
    ) {
        match self.api.post_unmount(&req).await {
            Ok(resp) => {
                self.busy_modal.set(None);
                let msg = if resp.message.trim().is_empty() {
                    if show_unplug_notice {
                        format!("{display_name} 已安全弹出，可安全拔出硬盘")
                    } else {
                        "已取消挂载".to_owned()
                    }
                } else {
                    resp.message
                };
                if show_unplug_notice {
                    let notice_id = mount_id.clone().unwrap_or_else(|| {
                        if all {
                            "all".to_owned()
                        } else {
                            display_name.clone()
                        }
                    });
                    self.pending_unplug_notices.update(|list| {
                        list.retain(|n| n.id != notice_id);
                        list.push(UnplugNotice {
                            id: notice_id,
                            display_name: display_name.clone(),
                            message: msg.clone(),
                        });
                    });
                }
                self.show_toast(msg, false);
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
        store.spawn_root(async move {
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

    pub fn sleep_now(self) {
        let store = self;
        store.action_busy.set(true);
        store.spawn_root(async move {
            match store.api.sleep_now().await {
                Ok(resp) => {
                    let msg = resp
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "已释放虚拟机内存，进入待命休眠状态".to_owned());
                    store.show_toast(msg, false);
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
                        display_name: "全部已挂载硬盘".to_owned(),
                        message,
                        busy_processes,
                    }));
                }
                Err(err) => {
                    store.show_toast(err.to_string(), true);
                }
            }
            store.action_busy.set(false);
        });
    }

    pub fn request_elevate_restart(self) {
        if self.elevating.get_untracked() {
            return;
        }
        let store = self;
        store.elevating.set(true);
        store.spawn_root(async move {
            match store.api.post_system_elevate().await {
                Ok(resp) if resp.launched => {
                    let msg = resp
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "已启动管理员权限实例，正在切换窗口".to_owned());
                    store.show_toast(msg, false);
                    #[cfg(not(target_arch = "wasm32"))]
                    if store.is_desktop_native() {
                        crate::backend::run_blocking(|| crate::backend::run_quit_hook()).await;
                        nsh_core::element::desktop::quit();
                    }
                }
                Ok(resp) if resp.already_root => {
                    let msg = resp
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "当前已具备管理员权限".to_owned());
                    store.show_toast(msg, false);
                    store.poll_once(true).await;
                }
                Ok(resp) if resp.cancelled => {
                    let msg = resp
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "已取消管理员授权".to_owned());
                    store.show_toast(msg, false);
                }
                Ok(resp) => {
                    let msg = resp
                        .message
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| "管理员权限实例未启动".to_owned());
                    store.show_toast(msg, true);
                }
                Err(err) => {
                    store.show_toast(err.to_string(), true);
                }
            }
            store.elevating.set(false);
        });
    }

    pub fn request_safe_quit(self) {
        if self.quitting.get_untracked() {
            return;
        }
        self.quitting.set(true);
        self.show_toast("正在安全同步磁盘并退出...", false);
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
            match store.api.post_idle_settings(secs).await {
                Ok(resp) => {
                    store.idle_timeout_override.set(Some(resp.idle_timeout_secs));
                    store.show_toast(
                        format!(
                            "自动释放设置已更新: {}",
                            crate::views::settings::idle_label(resp.idle_timeout_secs)
                        ),
                        false,
                    );
                    store.poll_once(false).await;
                }
                Err(err) => {
                    store.show_toast(err.to_string(), true);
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
                            store.show_image_modal.set(true);
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        store.show_toast(format!("无法打开文件选择器: {err}"), true);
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
