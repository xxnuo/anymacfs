pub mod api;
pub mod state;
pub mod types;
pub mod views;

use nsh_core::{
    Size as WindowSize,
    element::desktop::window as app_window,
    prelude::*,
};
use nsh_wpui::{self as wp, AppBarMode, BadgeVariant, IconName, ThemeMode, WpAccent, tokens};

pub use state::{AppStore, MainTab};
use types::{SessionPhase, format_bytes};

#[component]
pub fn AnymacfsApp() -> impl IntoElement {
    app_window()
        .id("main")
        .title("AnyMacFS")
        .default_size(WindowSize::new(px(1220.0), px(820.0)))
        .content(anymacfs_body)
}

#[native_module("anymacfs-ui/native")]
fn native(registry: &mut Registry) {
    registry.register::<AnymacfsApp>();
}

fn anymacfs_body() -> impl IntoElement {
    wp::init_with(ThemeMode::Dark, WpAccent::Cyan);
    let store = AppStore::create();
    store.start_polling();

    let appbar_open = signal(false);

    view()
        .relative()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .text_color(move || tokens::foreground())
        .child(metro_top_bar(store))
        .child(when(
            move || store.has_transitional_activity(),
            || wp::performance_progress_bar().active(true),
        ))
        .child(status_alerts_strip(store))
        .child(toast_banner(store))
        .child(metro_nav_tabs(store))
        .child(
            view()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex_col()
                .child(dynamic(move || match store.active_tab.get() {
                    MainTab::Storage => views::storage::storage_view(store),
                    MainTab::Finder => views::finder::finder_view(store),
                    MainTab::Terminal => views::terminal_view::terminal_view(store),
                    MainTab::Advanced => views::advanced::advanced_view(store),
                    MainTab::ApiLogs => views::advanced::api_logs_view(store),
                })),
        )
        .child(
            wp::application_bar()
                .mode(AppBarMode::Default)
                .open(move || Some(appbar_open.get()))
                .on_open_change(move |v: &bool| appbar_open.set(*v))
                .child(
                    wp::app_bar_button()
                        .label("刷新磁盘")
                        .icon(IconName::Refresh)
                        .on_press(move || store.refresh_all()),
                )
                .child(
                    wp::app_bar_button()
                        .label("全部弹出")
                        .icon(IconName::ControlEject)
                        .disabled(move || {
                            store.action_busy.get() || store.active_mounts().len() < 2
                        })
                        .on_press(move || store.unmount_all(false)),
                )
                .child(
                    wp::app_bar_button()
                        .label("选择镜像")
                        .icon(IconName::File)
                        .on_press(move || {
                            store.active_tab.set(MainTab::Storage);
                            store.pick_local_image();
                        }),
                )
                .child(
                    wp::app_bar_button()
                        .label("浏览文件")
                        .icon(IconName::FolderOpen)
                        .on_press(move || store.navigate_finder("/")),
                )
                .child(
                    wp::app_bar_menu_item()
                        .label(move || match store.theme_mode.get() {
                            ThemeMode::Dark => SharedString::from("切换为浅色主题"),
                            _ => SharedString::from("切换为深色 OLED 主题"),
                        })
                        .on_press(move || store.toggle_theme()),
                )
                .child(
                    wp::app_bar_menu_item()
                        .label("切换主题强调色")
                        .on_press(move || store.cycle_accent()),
                )
                .child(
                    wp::app_bar_menu_item()
                        .label(move || {
                            if store.advanced_mode.get() {
                                SharedString::from("关闭高级模式")
                            } else {
                                SharedString::from("开启高级模式")
                            }
                        })
                        .on_press(move || {
                            let cur = store.advanced_mode.get_untracked();
                            store.set_advanced_mode(!cur);
                        }),
                ),
        )
        .child(wp::toaster())
}

fn metro_top_bar(store: AppStore) -> AnyElement {
    let platform_label = computed(move || {
        let mode = store.status.with(|s| s.runtime_mode.clone());
        if mode == "container" {
            "DOCKER 容器"
        } else if store.is_desktop_native() {
            "LINUX 桌面端"
        } else {
            "WEB 控制台"
        }
    });

    let mounted_count = computed(move || {
        store.status.with(|s| {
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
    });

    let traffic_summary = computed(move || {
        store.status.with(|s| {
            let (read_b, write_b) = if s.mounts.is_empty() {
                (s.stats.read_bytes, s.stats.write_bytes)
            } else {
                s.mounts.iter().fold((0_u64, 0_u64), |(r, w), m| {
                    (r.saturating_add(m.stats.read_bytes), w.saturating_add(m.stats.write_bytes))
                })
            };
            format!(
                "已挂载 {} 盘 · 读 {} / 写 {}",
                mounted_count.get(),
                format_bytes(read_b),
                format_bytes(write_b)
            )
        })
    });

    view()
        .w_full()
        .px(px(tokens::SPACE_6))
        .py(px(tokens::SPACE_3))
        .bg(move || tokens::chrome())
        .border_b_1()
        .border_color(move || tokens::border())
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .flex_col()
                .gap(px(tokens::SPACE_1))
                .child(
                    text("ANYMACFS · MACOS 原生文件系统引擎")
                        .text_size(px(tokens::TYPE_KICKER))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || tokens::accent()),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::badge(move || platform_label.get()).variant(BadgeVariant::Info))
                        .child(
                            wp::badge(move || {
                                if !store.connected.get() {
                                    "后端未连接"
                                } else if store.status.with(|s| s.kvm_available) {
                                    "KVM 就绪"
                                } else {
                                    "KVM 不可用"
                                }
                            })
                            .variant(BadgeVariant::Default),
                        )
                        .child(
                            text(move || traffic_summary.get())
                                .text_size(px(tokens::TYPE_CAPTION))
                                .font_family(tokens::font_mono())
                                .tabular_nums()
                                .text_color(move || tokens::subtle()),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_3))
                .child(
                    wp::button(move || match store.theme_mode.get() {
                        ThemeMode::Dark => "浅色主题",
                        _ => "深色主题",
                    })
                    .small()
                    .on_press(move || store.toggle_theme()),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::caption(move || {
                            if store.advanced_mode.get() {
                                "高级模式: 开"
                            } else {
                                "高级模式: 关"
                            }
                        }))
                        .child(
                            view().w(px(86.0)).flex_shrink_0().child(
                                wp::toggle_switch("")
                                    .accessibility_label("高级模式")
                                    .show_state_label(false)
                                    .checked(move || Some(store.advanced_mode.get()))
                                    .on_change(move |v: &bool| store.set_advanced_mode(*v)),
                            ),
                        ),
                ),
        )
        .into_element()
}

fn status_alerts_strip(store: AppStore) -> AnyElement {
    view()
        .w_full()
        .flex_col()
        .child(when(
            move || store.auth_unauthorized.get(),
            move || {
                view()
                    .w_full()
                    .px(px(tokens::SPACE_6))
                    .py(px(tokens::SPACE_3))
                    .bg(move || tokens::surface())
                    .border_b_1()
                    .border_color(move || tokens::border())
                    .border_l(px(tokens::ACCENT_BAR))
                    .border_l_color(move || tokens::warning())
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(tokens::SPACE_3))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                text("需要 WEB_TOKEN 访问令牌认证")
                                    .text_size(px(tokens::TYPE_BODY))
                                    .text_color(move || tokens::warning()),
                            )
                            .child(wp::caption(move || {
                                store
                                    .conn_error
                                    .get()
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "请输入服务端打印的 WEB_TOKEN 后重试。".to_owned())
                            })),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .child(
                                view().w(px(260.0)).child(
                                    wp::password_box()
                                        .placeholder("输入 WEB_TOKEN 访问令牌")
                                        .value(move || Some(store.token_input.get()))
                                        .on_change(move |v: &SharedString| {
                                            store.token_input.set(v.clone())
                                        }),
                                ),
                            )
                            .child(
                                wp::button("验证并连接")
                                    .primary()
                                    .small()
                                    .on_press(move || store.submit_auth_token()),
                            )
                            .child(
                                wp::button("清除")
                                    .small()
                                    .on_press(move || store.clear_auth_token()),
                            ),
                    )
            },
        ))
        .child(when(
            move || {
                !store.auth_unauthorized.get()
                    && !store.connected.get()
                    && store.conn_error.with(Option::is_some)
            },
            move || {
                view()
                    .w_full()
                    .px(px(tokens::SPACE_6))
                    .py(px(tokens::SPACE_2))
                    .bg(move || tokens::surface())
                    .border_b_1()
                    .border_color(move || tokens::border())
                    .border_l(px(tokens::ACCENT_BAR))
                    .border_l_color(move || tokens::danger())
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(tokens::SPACE_3))
                    .child(
                        view()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                text(move || {
                                    let err = store
                                        .conn_error
                                        .get()
                                        .map(|s| s.to_string())
                                        .unwrap_or_else(|| "无法连接到 AnyMacFS 后端".to_owned());
                                    format!("后端未连接: {err}")
                                })
                                .text_size(px(tokens::TYPE_CAPTION))
                                .text_color(move || tokens::danger()),
                            )
                            .child(wp::caption(
                                "请先在宿主机启动后端服务（sudo ./dist/anymacfs），或检查 API 地址与认证令牌。",
                            )),
                    )
                    .child(
                        view()
                            .flex_row()
                            .gap(px(tokens::SPACE_2))
                            .child(
                                wp::button("复制启动命令")
                                    .small()
                                    .on_press(move || {
                                        store.copy_text("sudo ./dist/anymacfs", "启动命令")
                                    }),
                            )
                            .child(
                                wp::button("重试")
                                    .small()
                                    .on_press(move || store.refresh_all()),
                            ),
                    )
            },
        ))
        .child(when(
            move || store.connected.get() && store.status.with(|s| !s.kvm_available),
            move || {
                view()
                    .w_full()
                    .px(px(tokens::SPACE_6))
                    .py(px(tokens::SPACE_2))
                    .bg(move || tokens::surface())
                    .border_b_1()
                    .border_color(move || tokens::border())
                    .border_l(px(tokens::ACCENT_BAR))
                    .border_l_color(move || tokens::warning())
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(tokens::SPACE_3))
                    .child(
                        text("KVM 硬件虚拟化不可用，请确认 /dev/kvm 与 /dev/fuse 权限。")
                            .text_size(px(tokens::TYPE_CAPTION))
                            .text_color(move || tokens::warning()),
                    )
                    .child(
                        wp::button("复制 sudo ./dist/anymacfs")
                            .small()
                            .on_press(move || {
                                store.copy_text("sudo ./dist/anymacfs", "启动命令")
                            }),
                    )
            },
        ))
        .into_element()
}

fn toast_banner(store: AppStore) -> AnyElement {
    when(
        move || store.toast.with(Option::is_some),
        move || {
            let is_err = computed(move || store.toast.with(|t| t.as_ref().is_some_and(|x| x.is_error)));
            view()
                .w_full()
                .px(px(tokens::SPACE_6))
                .py(px(tokens::SPACE_2))
                .bg(move || {
                    if is_err.get() {
                        tokens::danger()
                    } else {
                        tokens::accent()
                    }
                })
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    text(move || {
                        store
                            .toast
                            .get()
                            .map(|t| t.message)
                            .unwrap_or_default()
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .text_color(move || tokens::on_accent()),
                )
                .child(
                    wp::button("关闭")
                        .small()
                        .on_press(move || store.dismiss_toast()),
                )
        },
    )
    .into_element()
}

fn metro_nav_tabs(store: AppStore) -> AnyElement {
    let tabs = computed(move || {
        if store.advanced_mode.get() {
            vec![
                MainTab::Storage,
                MainTab::Finder,
                MainTab::Terminal,
                MainTab::Advanced,
                MainTab::ApiLogs,
            ]
        } else {
            vec![MainTab::Storage, MainTab::Finder]
        }
    });

    scroll()
        .horizontal()
        .scrollbar(false)
        .w_full()
        .border_b_1()
        .border_color(move || tokens::border())
        .bg(move || tokens::background())
        .child(
            view()
                .role(AccessibilityRole::Tablist)
                .flex_row()
                .items_end()
                .px(px(tokens::SPACE_6))
                .pt(px(tokens::SPACE_3))
                .gap(px(tokens::SPACE_6))
                .child(each(
                    tabs,
                    |t: &MainTab| t.key(),
                    move |tab_sig, _| {
                        let tab = tab_sig.get_untracked();
                        let is_active = computed(move || store.active_tab.get() == tab);
                        view()
                            .role(AccessibilityRole::Tab)
                            .focusable(true)
                            .cursor_pointer()
                            .pb(px(tokens::SPACE_2))
                            .border_b(px(tokens::ACCENT_BAR))
                            .border_b_color(move || {
                                if is_active.get() {
                                    tokens::accent()
                                } else {
                                    AdaptiveColor::TRANSPARENT
                                }
                            })
                            .accessibility_state(move || AccessibilityState {
                                selected: is_active.get(),
                                ..AccessibilityState::default()
                            })
                            .on_press(move || store.active_tab.set(tab))
                            .child(
                                text(tab.label_zh())
                                    .number_of_lines(1)
                                    .text_size(px(24.0))
                                    .font_family(tokens::font_display())
                                    .font_weight(FontWeight::LIGHT)
                                    .text_color(move || {
                                        if is_active.get() {
                                            tokens::foreground()
                                        } else {
                                            tokens::dim()
                                        }
                                    }),
                            )
                    },
                )),
        )
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::{Size as Viewport, platform::Os};
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    fn start_app() -> Headless {
        let mut config = EngineConfig {
            viewport: Viewport::new(px(1220.0), px(820.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<AnymacfsApp>())
        };
        config.environment.os = Os::Linux;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app
    }

    #[test]
    fn app_renders_metro_shell_without_panic() {
        let mut app = start_app();
        app.wait_for("text:ANYMACFS · MACOS 原生文件系统引擎").unwrap();
        app.wait_for("text:我的硬盘").unwrap();
        app.wait_for("text:文件管理").unwrap();
        app.wait_for("text:当前没有活动挂载").unwrap();
        app.wait_for_gone("text:恢复终端", std::time::Duration::from_millis(50))
            .unwrap();
    }

    #[test]
    fn advanced_mode_and_tab_switching_work() {
        let mut app = start_app();
        app.press("role:switch[高级模式]").unwrap();
        app.wait_for("text:恢复终端").unwrap();
        app.wait_for("text:快照与高级").unwrap();
        app.wait_for("text:API 与日志").unwrap();

        app.press("text:文件管理").unwrap();
        app.wait_for("text:当前路径: /").unwrap();

        app.press("text:恢复终端").unwrap();
        app.wait_for("text:连接 / 重连").unwrap();

        app.press("role:switch[高级模式]").unwrap();
        app.wait_for("text:当前没有活动挂载").unwrap();
        app.wait_for_gone("text:恢复终端", std::time::Duration::from_millis(100))
            .unwrap();

        app.press("text:浅色主题").unwrap();
        app.wait_for("text:深色主题").unwrap();
    }

    #[test]
    fn url_and_token_parsing_handles_web_origin() {
        let (origin, token) =
            api::parse_app_url_origin_and_token("http://192.168.1.5:8080/?token=abc%2B123&foo=bar#x");
        assert_eq!(origin.as_deref(), Some("http://192.168.1.5:8080"));
        assert_eq!(token.as_deref(), Some("abc+123"));
        assert_eq!(
            api::normalize_api_base("http://127.0.0.1:9090/some/path"),
            "http://127.0.0.1:9090"
        );
    }

    #[component]
    fn AuthPromptHarness() -> impl IntoElement {
        wp::init();
        let store = AppStore::create();
        store.auth_unauthorized.set(true);
        store.conn_error.set(Some(SharedString::from("缺少或无效的 WEB_TOKEN")));
        view()
            .size_full()
            .flex_col()
            .child(metro_top_bar(store))
            .child(status_alerts_strip(store))
    }

    #[test]
    fn auth_prompt_shown_on_401_hides_offline_alert() {
        let mut config = EngineConfig {
            viewport: Viewport::new(px(1220.0), px(820.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<AuthPromptHarness>())
        };
        config.environment.os = Os::Linux;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app.wait_for("text:需要 WEB_TOKEN 访问令牌认证").unwrap();
        app.wait_for("text:验证并连接").unwrap();
        app.wait_for_gone("text:复制启动命令", std::time::Duration::from_millis(50))
            .unwrap();
    }
}
