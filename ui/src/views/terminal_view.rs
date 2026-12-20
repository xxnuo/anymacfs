use nsh_base::{Terminal, TerminalApi, TerminalEvent, terminal};
use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, IconName, tokens};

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

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Guest => "macOS Recovery 终端 (guest)",
            Self::Container => "宿主机 / 容器终端 (container)",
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
            Self::Error(_) => "虚拟机未启动/错误".to_owned(),
        }
    }

    pub fn variant(&self) -> BadgeVariant {
        match self {
            Self::Disconnected => BadgeVariant::Info,
            Self::Connecting => BadgeVariant::Warning,
            Self::Connected => BadgeVariant::Success,
            Self::Exited(_) => BadgeVariant::Warning,
            Self::Error(_) => BadgeVariant::Danger,
        }
    }
}

pub const QUICK_COMMANDS: [&str; 4] = ["diskutil list", "diskutil apfs list", "mount", "df -h"];

/// Bytes of a quick command as typed at the shell prompt.
pub fn command_bytes(cmd: &str) -> Vec<u8> {
    let mut v = cmd.as_bytes().to_vec();
    v.push(b'\n');
    v
}

/// Decodes the poll payload; invalid hex yields no bytes.
pub fn decode_poll_hex(data_hex: &str) -> Vec<u8> {
    if data_hex.is_empty() {
        return Vec::new();
    }
    hex::decode(data_hex.trim()).unwrap_or_default()
}

#[derive(Clone, Copy)]
struct TermCtl {
    store: AppStore,
    target: Signal<TermTarget>,
    status: Signal<TermStatus>,
    session_id: Signal<Option<String>>,
    session_gen: Signal<u64>,
    cols: Signal<u16>,
    rows: Signal<u16>,
    auto_tried: Signal<bool>,
    term_ref: ComponentRef<Terminal>,
}

impl TermCtl {
    fn write_out(self, bytes: &[u8]) -> bool {
        match self.term_ref.api::<TerminalApi>() {
            Some(api) => {
                api.write_bytes(bytes);
                true
            }
            None => false,
        }
    }

    fn send_input(self, bytes: Vec<u8>) {
        let Some(sid) = self.session_id.get_untracked() else {
            return;
        };
        let api = self.store.api;
        spawn(async move {
            let _ = api.terminal_input(&sid, &bytes).await;
        });
    }

    /// Invalidates the running poll loop and closes the backend session.
    fn disconnect(self, status: TermStatus) {
        self.session_gen.update(|g| *g = g.wrapping_add(1));
        if let Some(sid) = self.session_id.get_untracked() {
            let api = self.store.api;
            spawn(async move {
                let _ = api.terminal_close(&sid).await;
            });
        }
        self.session_id.set(None);
        self.status.set(status);
    }

    fn connect(self) {
        self.disconnect(TermStatus::Connecting);
        let my_gen = self.session_gen.get_untracked();
        let target = self.target.get_untracked();
        let cols = self.cols.get_untracked();
        let rows = self.rows.get_untracked();
        let ctl = self;
        spawn(async move {
            let api = ctl.store.api;
            let opened = api.terminal_open(target.key(), cols, rows).await;
            if ctl.session_gen.get_untracked() != my_gen {
                if let Ok(r) = opened {
                    let _ = api.terminal_close(&r.session_id).await;
                }
                return;
            }
            let sid = match opened {
                Ok(r) if r.ok && !r.session_id.is_empty() => r.session_id,
                Ok(_) => {
                    ctl.status.set(TermStatus::Error("终端会话创建失败".to_owned()));
                    return;
                }
                Err(err) => {
                    ctl.status.set(TermStatus::Error(err.to_string()));
                    return;
                }
            };
            ctl.session_id.set(Some(sid.clone()));
            ctl.status.set(TermStatus::Connected);
            ctl.poll_loop(sid, my_gen).await;
        });
    }

    async fn poll_loop(self, sid: String, my_gen: u64) {
        let api = self.store.api;
        let mut failures = 0u8;
        loop {
            if self.session_gen.get_untracked() != my_gen {
                return;
            }
            let res = api.terminal_poll(&sid, 12000).await;
            if self.session_gen.get_untracked() != my_gen {
                return;
            }
            match res {
                Ok(resp) => {
                    failures = 0;
                    let bytes = decode_poll_hex(&resp.data_hex);
                    if !bytes.is_empty() && !self.write_out(&bytes) {
                        // View was dropped: stop and release the session.
                        let _ = api.terminal_close(&sid).await;
                        return;
                    }
                    if let Some(code) = resp.exited {
                        self.session_id.set(None);
                        self.status.set(TermStatus::Exited(code));
                        let _ = api.terminal_close(&sid).await;
                        return;
                    }
                }
                Err(ApiError::Http { status: 404, .. }) => {
                    self.session_id.set(None);
                    self.status.set(TermStatus::Error("终端会话已结束或不存在".to_owned()));
                    return;
                }
                Err(err) => {
                    failures += 1;
                    if failures >= 3 {
                        self.session_id.set(None);
                        self.status.set(TermStatus::Error(err.to_string()));
                        return;
                    }
                }
            }
        }
    }

    fn switch_target(self, target: TermTarget) {
        if self.target.get_untracked() == target {
            return;
        }
        self.target.set(target);
        if let Some(api) = self.term_ref.api::<TerminalApi>() {
            api.reset();
        }
        self.connect();
    }
}

pub fn terminal_view(store: AppStore) -> AnyElement {
    let term_ref = component_ref::<Terminal>();
    let ctl = TermCtl {
        store,
        target: signal(TermTarget::Guest),
        status: signal(TermStatus::Disconnected),
        session_id: signal(None),
        session_gen: signal(0),
        cols: signal(80),
        rows: signal(24),
        auto_tried: signal(false),
        term_ref,
    };

    view()
        .w_full()
        .flex_1()
        .min_h_0()
        .flex_col()
        .p(px(tokens::SPACE_4))
        .gap(px(tokens::SPACE_3))
        .bg(move || tokens::background())
        .child(toolbar(ctl))
        .child(quick_bar(ctl))
        .child(
            view()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex_col()
                .bg(move || tokens::surface())
                .border_2()
                .border_color(move || tokens::border())
                .p(px(tokens::SPACE_2))
                .child(
                    terminal()
                        .component_ref(&term_ref)
                        .accessibility_label("恢复终端")
                        .flex_1()
                        .on_data(move |data: &SharedString| {
                            ctl.send_input(data.as_bytes().to_vec());
                        })
                        .on_resize(move |ev: &TerminalEvent| {
                            let TerminalEvent::Resize(cols, rows) = ev else {
                                return;
                            };
                            let c = (*cols).clamp(1, u16::MAX as u32) as u16;
                            let r = (*rows).clamp(1, u16::MAX as u32) as u16;
                            ctl.cols.set(c);
                            ctl.rows.set(r);
                            if let Some(sid) = ctl.session_id.get_untracked() {
                                let api = ctl.store.api;
                                spawn(async move {
                                    let _ = api.terminal_resize(&sid, c, r).await;
                                });
                            } else if !ctl.auto_tried.get_untracked() {
                                ctl.auto_tried.set(true);
                                ctl.connect();
                            }
                        }),
                ),
        )
        .into_element()
}

fn target_button(ctl: TermCtl, target: TermTarget) -> AnyElement {
    wp::button(target.label_zh())
        .small()
        .variant(move || {
            if ctl.target.get() == target {
                wp::ButtonVariant::Primary
            } else {
                wp::ButtonVariant::Secondary
            }
        })
        .on_press(move || ctl.switch_target(target))
        .into_element()
}

fn toolbar(ctl: TermCtl) -> AnyElement {
    view()
        .w_full()
        .p(px(tokens::SPACE_3))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::accent())
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(wp::wp_icon(IconName::Terminal).size(18.0))
                .child(wp::title("恢复终端"))
                .child(target_button(ctl, TermTarget::Guest))
                .child(target_button(ctl, TermTarget::Container)),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(
                    wp::badge(move || ctl.status.with(|s| s.label_zh()))
                        .variant(move || ctl.status.with(|s| s.variant())),
                )
                .child(wp::caption(move || {
                    ctl.status.with(|s| match s {
                        TermStatus::Error(m) => m.clone(),
                        _ => String::new(),
                    })
                }))
                .child(
                    wp::button("连接 / 重连")
                        .primary()
                        .small()
                        .on_press(move || ctl.connect()),
                )
                .child(
                    wp::button("断开")
                        .small()
                        .on_press(move || ctl.disconnect(TermStatus::Disconnected)),
                )
                .child(wp::button("清屏").small().on_press(move || {
                    if let Some(api) = ctl.term_ref.api::<TerminalApi>() {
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
        .child(wp::caption("快捷诊断"));
    for cmd in QUICK_COMMANDS {
        row = row.child(
            wp::button(cmd)
                .small()
                .disabled(move || ctl.session_id.with(|s| s.is_none()))
                .on_press(move || ctl.send_input(command_bytes(cmd))),
        );
    }
    row.into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::{Size as Viewport, platform::Os};
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    #[component]
    fn TermHarness() -> impl IntoElement {
        wp::init();
        view()
            .size_full()
            .flex_col()
            .child(terminal_view(AppStore::create()))
    }

    #[test]
    fn terminal_view_renders_without_panic() {
        let mut config = EngineConfig {
            viewport: Viewport::new(px(1220.0), px(820.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<TermHarness>())
        };
        config.environment.os = Os::Linux;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app.wait_for("text:恢复终端").unwrap();
        app.wait_for("text:连接 / 重连").unwrap();
        app.wait_for("text:diskutil apfs list").unwrap();
        app.wait_for("text:df -h").unwrap();
    }

    #[test]
    fn status_labels_and_helpers() {
        assert_eq!(TermStatus::Disconnected.label_zh(), "未连接");
        assert_eq!(TermStatus::Connecting.label_zh(), "连接中");
        assert_eq!(TermStatus::Connected.label_zh(), "已连接");
        assert_eq!(TermStatus::Exited(3).label_zh(), "已退出 (3)");
        assert_eq!(TermStatus::Error("x".into()).label_zh(), "虚拟机未启动/错误");
        assert_eq!(command_bytes("mount"), b"mount\n".to_vec());
        assert_eq!(decode_poll_hex("6869"), b"hi".to_vec());
        assert!(decode_poll_hex("zz").is_empty());
        assert_eq!(TermTarget::Guest.key(), "guest");
        assert_eq!(TermTarget::Container.key(), "container");
    }
}
