use nsh_base::{Terminal, TerminalApi, TerminalEvent, terminal};
use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, tokens};

use crate::{api::ApiError, state::AppStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermTarget {
    Guest,
    Container,
}

impl TermTarget {
    pub fn key(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::Container => "container",
        }
    }

    pub fn label_zh(self, runtime_mode: &str) -> &'static str {
        match self {
            Self::Guest => "macOS 恢复环境终端",
            Self::Container => {
                if runtime_mode == "container" {
                    "容器终端"
                } else {
                    "宿主机终端"
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermStatus {
    Disconnected,
    Connecting,
    Connected,
    Exited(i32),
    Error(String),
}

impl TermStatus {
    pub fn label_zh(&self) -> String {
        match self {
            Self::Disconnected => "未连接".to_owned(),
            Self::Connecting => "连接中".to_owned(),
            Self::Connected => "已连接".to_owned(),
            Self::Exited(code) => format!("已退出 ({code})"),
            Self::Error(_) => "未启动或连接失败".to_owned(),
        }
    }

    pub fn variant(&self) -> BadgeVariant {
        match self {
            Self::Disconnected => BadgeVariant::Default,
            Self::Connecting => BadgeVariant::Warning,
            Self::Connected => BadgeVariant::Success,
            Self::Exited(_) => BadgeVariant::Warning,
            Self::Error(_) => BadgeVariant::Danger,
        }
    }
}

pub const QUICK_COMMANDS: [&str; 4] = ["diskutil list", "diskutil apfs list", "mount", "df -h"];

pub fn command_bytes(cmd: &str) -> Vec<u8> {
    let mut v = cmd.as_bytes().to_vec();
    v.push(b'\n');
    v
}

pub fn decode_poll_hex(data_hex: &str) -> Vec<u8> {
    if data_hex.is_empty() {
        return Vec::new();
    }
    hex::decode(data_hex.trim()).unwrap_or_default()
}

fn close_sid_detached(store: AppStore, sid: String) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(backend) = crate::backend::native_backend() {
        std::thread::spawn(move || {
            let body = serde_json::to_vec(&serde_json::json!({ "session_id": sid }))
                .unwrap_or_default();
            let _ = backend.request("POST", "/api/v1/terminal/close", body);
        });
        return;
    }
    if let Some(mut v) = store.pending_terminal_closes.try_get() {
        v.push(sid);
        let _ = store.pending_terminal_closes.try_set(v);
    }
}

#[derive(Clone)]
struct TermCtl {
    store: AppStore,
    target: Signal<TermTarget>,
    status: Signal<TermStatus>,
    session_id: Signal<Option<String>>,
    connect_seq: Signal<u64>,
    session_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    active_sid: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    cols: Signal<u16>,
    rows: Signal<u16>,
    auto_tried: Signal<bool>,
    term_ref: ComponentRef<Terminal>,
}

impl TermCtl {
    fn write_out(&self, bytes: &[u8]) -> bool {
        match self.term_ref.api::<TerminalApi>() {
            Some(api) => {
                api.write_bytes(bytes);
                true
            }
            None => false,
        }
    }

    fn send_input(&self, bytes: Vec<u8>) {
        let Some(sid) = self
            .active_sid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return;
        };
        let api = self.store.api;
        spawn(async move {
            let _ = api.terminal_input(&sid, &bytes).await;
        });
    }

    fn disconnect(&self, status: TermStatus) {
        self.session_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let sid_opt = self
            .active_sid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(sid) = sid_opt {
            close_sid_detached(self.store, sid);
        }
        let _ = self.session_id.try_set(None);
        let _ = self.status.try_set(status);
    }

    fn connect(&self) {
        self.disconnect(TermStatus::Connecting);
        let next = self.connect_seq.try_get().unwrap_or(0).wrapping_add(1).max(1);
        let _ = self.connect_seq.try_set(next);
    }

    async fn poll_loop(self, sid: String, my_gen: u64) {
        let api = self.store.api;
        let mut failures = 0u8;
        loop {
            if self.session_gen.load(std::sync::atomic::Ordering::SeqCst) != my_gen {
                return;
            }
            let res = api.terminal_poll(&sid, 12000).await;
            if self.session_gen.load(std::sync::atomic::Ordering::SeqCst) != my_gen {
                return;
            }
            match res {
                Ok(resp) => {
                    failures = 0;
                    let bytes = decode_poll_hex(&resp.data_hex);
                    if !bytes.is_empty() && !self.write_out(&bytes) {
                        close_sid_detached(self.store, sid);
                        return;
                    }
                    if let Some(code) = resp.exited {
                        *self.active_sid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let _ = self.session_id.try_set(None);
                        let _ = self.status.try_set(TermStatus::Exited(code));
                        close_sid_detached(self.store, sid);
                        return;
                    }
                }
                Err(ApiError::Http { status: 404, .. }) => {
                    *self.active_sid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let _ = self.session_id.try_set(None);
                    let _ = self
                        .status
                        .try_set(TermStatus::Error("终端会话已结束".to_owned()));
                    return;
                }
                Err(err) => {
                    failures += 1;
                    if failures >= 3 {
                        *self.active_sid.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let _ = self.session_id.try_set(None);
                        let _ = self.status.try_set(TermStatus::Error(err.to_string()));
                        return;
                    }
                }
            }
        }
    }

    fn switch_target(&self, target: TermTarget) {
        if self.target.try_get() == Some(target) {
            return;
        }
        let _ = self.target.try_set(target);
        if let Some(api) = self.term_ref.api::<TerminalApi>() {
            api.reset();
        }
        self.connect();
    }
}

pub fn terminal_view(store: AppStore) -> AnyElement {
    let term_ref = component_ref::<Terminal>();
    let initial_target = if untracked(|| store.mounted_count() > 0) {
        TermTarget::Guest
    } else {
        TermTarget::Container
    };
    let ctl = TermCtl {
        store,
        target: signal(initial_target),
        status: signal(TermStatus::Disconnected),
        session_id: signal(None),
        connect_seq: signal(0u64),
        session_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        active_sid: std::sync::Arc::new(std::sync::Mutex::new(None)),
        cols: signal(80),
        rows: signal(24),
        auto_tried: signal(false),
        term_ref,
    };
    effect({
        let ctl = ctl.clone();
        move || {
            let seq = ctl.connect_seq.get();
            if seq == 0 {
                return;
            }
            let my_gen = ctl.session_gen.load(std::sync::atomic::Ordering::SeqCst);
            let target = ctl.target.get_untracked();
            let cols = ctl.cols.get_untracked();
            let rows = ctl.rows.get_untracked();
            let ctl_task = ctl.clone();
            spawn(async move {
                let api = ctl_task.store.api;
                let opened = api.terminal_open(target.key(), cols, rows).await;
                if ctl_task.session_gen.load(std::sync::atomic::Ordering::SeqCst) != my_gen {
                    if let Ok(r) = opened {
                        close_sid_detached(ctl_task.store, r.session_id);
                    }
                    return;
                }
                let sid = match opened {
                    Ok(r) if r.ok && !r.session_id.is_empty() => r.session_id,
                    Ok(_) => {
                        let _ = ctl_task
                            .status
                            .try_set(TermStatus::Error("终端会话创建失败".to_owned()));
                        return;
                    }
                    Err(err) => {
                        let _ = ctl_task.status.try_set(TermStatus::Error(err.to_string()));
                        return;
                    }
                };
                *ctl_task.active_sid.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                let _ = ctl_task.session_id.try_set(Some(sid.clone()));
                let _ = ctl_task.status.try_set(TermStatus::Connected);
                ctl_task.poll_loop(sid, my_gen).await;
            });
        }
    });
    let cleanup_gen = std::sync::Arc::clone(&ctl.session_gen);
    let cleanup_sid = std::sync::Arc::clone(&ctl.active_sid);
    cleanup(move || {
        cleanup_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let sid_opt = cleanup_sid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(sid) = sid_opt {
            close_sid_detached(store, sid);
        }
    });

    view()
        .w_full()
        .flex_1()
        .min_h_0()
        .flex_col()
        .p(px(tokens::SPACE_4))
        .gap(px(tokens::SPACE_3))
        .bg(move || tokens::background())
        .child(toolbar(ctl.clone()))
        .child(when(
            {
                let ctl = ctl.clone();
                move || ctl.status.with(|s| matches!(s, TermStatus::Error(_)))
            },
            {
                let ctl = ctl.clone();
                move || {
                    view()
                        .w_full()
                        .px(px(tokens::SPACE_3))
                        .py(px(tokens::SPACE_2))
                        .bg(move || tokens::surface())
                        .border_1()
                        .border_color(move || tokens::border())
                        .border_l(px(tokens::ACCENT_BAR))
                        .border_l_color(move || tokens::danger())
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(tokens::SPACE_2))
                        .child(
                            text({
                                let ctl = ctl.clone();
                                move || match ctl.status.get() {
                                    TermStatus::Error(msg) => msg,
                                    _ => String::new(),
                                }
                            })
                            .text_size(px(tokens::TYPE_CAPTION))
                            .text_color(move || tokens::danger()),
                        )
                        .child(when(
                            {
                                let ctl = ctl.clone();
                                move || ctl.target.get() == TermTarget::Guest
                            },
                            {
                                let ctl = ctl.clone();
                                move || {
                                    let switch_label = if ctl
                                        .store
                                        .status
                                        .with_untracked(|s| s.runtime_mode == "container")
                                    {
                                        "切换到容器终端"
                                    } else {
                                        "切换到宿主机终端"
                                    };
                                    let ctl_press = ctl.clone();
                                    wp::button(switch_label)
                                        .secondary()
                                        .small()
                                        .on_press(move || {
                                            ctl_press.switch_target(TermTarget::Container);
                                        })
                                }
                            },
                        ))
                }
            },
        ))
        .child(quick_bar(ctl.clone()))
        .child(
            view()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex_col()
                .bg(move || tokens::surface())
                .border_1()
                .border_color(move || tokens::border())
                .p(px(tokens::SPACE_2))
                .child(
                    terminal()
                        .component_ref(&term_ref)
                        .accessibility_label("终端")
                        .flex_1()
                        .on_data({
                            let ctl = ctl.clone();
                            move |data: &SharedString| {
                                ctl.send_input(data.as_bytes().to_vec());
                            }
                        })
                        .on_resize({
                            let ctl = ctl.clone();
                            move |ev: &TerminalEvent| {
                                let TerminalEvent::Resize(cols, rows) = ev else {
                                    return;
                                };
                                let c = (*cols).clamp(1, u16::MAX as u32) as u16;
                                let r = (*rows).clamp(1, u16::MAX as u32) as u16;
                                let _ = ctl.cols.try_set(c);
                                let _ = ctl.rows.try_set(r);
                                let sid_opt = ctl
                                    .active_sid
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone();
                                if let Some(sid) = sid_opt {
                                    let api = ctl.store.api;
                                    spawn(async move {
                                        let _ = api.terminal_resize(&sid, c, r).await;
                                    });
                                } else if !ctl.auto_tried.try_get().unwrap_or(true) {
                                    let _ = ctl.auto_tried.try_set(true);
                                    ctl.connect();
                                }
                            }
                        }),
                ),
        )
        .into_element()
}

fn target_button(ctl: TermCtl, target: TermTarget) -> AnyElement {
    let ctl_lbl = ctl.clone();
    let ctl_var = ctl.clone();
    let ctl_press = ctl;
    wp::button(move || {
        let mode = ctl_lbl.store.status.with(|s| s.runtime_mode.clone());
        target.label_zh(&mode)
    })
    .preserve_case(true)
    .small()
    .variant(move || {
        if ctl_var.target.get() == target {
            wp::ButtonVariant::Primary
        } else {
            wp::ButtonVariant::Secondary
        }
    })
    .on_press(move || ctl_press.switch_target(target))
    .into_element()
}

fn toolbar(ctl: TermCtl) -> AnyElement {
    let ctl_badge_txt = ctl.clone();
    let ctl_badge_var = ctl.clone();
    let ctl_reconn = ctl.clone();
    let ctl_disc = ctl.clone();
    let ctl_clr = ctl.clone();
    view()
        .w_full()
        .px(px(tokens::SPACE_3))
        .py(px(tokens::SPACE_2))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_2))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(target_button(ctl.clone(), TermTarget::Guest))
                .child(target_button(ctl, TermTarget::Container)),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(
                    wp::badge(move || ctl_badge_txt.status.with(|s| s.label_zh()))
                        .variant(move || ctl_badge_var.status.with(|s| s.variant())),
                )
                .child(
                    wp::button("重连")
                        .primary()
                        .small()
                        .on_press(move || ctl_reconn.connect()),
                )
                .child(
                    wp::button("断开")
                        .secondary()
                        .small()
                        .on_press(move || ctl_disc.disconnect(TermStatus::Disconnected)),
                )
                .child(wp::button("清屏").secondary().small().on_press(move || {
                    if let Some(api) = ctl_clr.term_ref.api::<TerminalApi>() {
                        api.reset();
                    }
                })),
        )
        .into_element()
}

fn quick_bar(ctl: TermCtl) -> AnyElement {
    let mut row = view()
        .w_full()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(tokens::SPACE_2))
        .child(wp::caption("快捷命令"));
    for cmd in QUICK_COMMANDS {
        let ctl_dis = ctl.clone();
        let ctl_press = ctl.clone();
        row = row.child(
            wp::button(cmd)
                .preserve_case(true)
                .secondary()
                .small()
                .disabled(move || ctl_dis.session_id.with(|s| s.is_none()))
                .on_press(move || ctl_press.send_input(command_bytes(cmd))),
        );
    }
    row.into_element()
}
