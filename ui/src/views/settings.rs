use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, tokens};

use crate::state::AppStore;

pub const IDLE_PRESETS: [(&str, u64); 5] = [
    ("1 分钟", 60),
    ("5 分钟 (默认)", 300),
    ("15 分钟", 900),
    ("30 分钟", 1800),
    ("不自动释放", 0),
];

pub fn idle_label(secs: u64) -> String {
    match secs {
        0 => "不自动释放".to_owned(),
        s if s % 60 == 0 => format!("{} 分钟", s / 60),
        s => format!("{s} 秒"),
    }
}

pub fn filter_logs(lines: &[String], keyword: &str) -> Vec<String> {
    let k = keyword.trim().to_lowercase();
    if k.is_empty() {
        return lines.to_vec();
    }
    lines
        .iter()
        .filter(|l| l.to_lowercase().contains(&k))
        .cloned()
        .collect()
}

pub fn settings_view(store: AppStore) -> AnyElement {
    view()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .child(
            view()
                .w_full()
                .px(px(tokens::SPACE_6))
                .py(px(tokens::SPACE_4))
                .bg(move || tokens::surface())
                .border_b_1()
                .border_color(move || tokens::border())
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text("设置与日志")
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(wp::caption("内存释放策略、热插拔提示与运行日志")),
                )
                .child(
                    wp::button("返回")
                        .secondary()
                        .small()
                        .on_press(move || store.close_settings()),
                ),
        )
        .child(
            scroll()
                .w_full()
                .flex_1()
                .min_h_0()
                .child(
                    view()
                        .w_full()
                        .flex_col()
                        .p(px(tokens::SPACE_6))
                        .gap(px(tokens::SPACE_4))
                        .child(idle_memory_section(store))
                        .child(hotplug_section(store))
                        .child(logs_section(store))
                        .child(web_auth_section(store)),
                ),
        )
        .into_element()
}

fn section_card(
    title_text: &'static str,
    caption_text: &'static str,
    content: impl IntoElement,
) -> AnyElement {
    wp::card()
        .bordered(true)
        .w_full()
        .child(
            wp::card_header()
                .child(wp::card_title(title_text))
                .child(wp::card_description(caption_text)),
        )
        .child(wp::card_content().child(content))
        .into_element()
}

fn idle_memory_section(store: AppStore) -> AnyElement {
    let active_timeout = computed(move || {
        store
            .idle_timeout_override
            .get()
            .unwrap_or_else(|| store.status.with(|s| s.idle_timeout_secs))
    });
    let vm_state = computed(move || {
        if store.mounted_count() > 0 {
            "运行中（有活动挂载）"
        } else if store.status.with(|s| s.auto_slept) {
            "已休眠 · 内存已释放"
        } else {
            "待命 · 内存已释放"
        }
    });

    let mut presets_group = wp::toggle_group()
        .small()
        .horizontal()
        .accessibility_label("自动释放内存超时时间")
        .value(move || Some(vec![SharedString::from(active_timeout.get().to_string())]))
        .on_change(move |vals: &Vec<SharedString>| {
            if let Some(secs) = vals.first().and_then(|s| s.parse::<u64>().ok())
                && secs != active_timeout.get_untracked()
            {
                store.save_idle_timeout(secs);
            }
        });
    for (label, secs) in IDLE_PRESETS {
        presets_group = presets_group.child(wp::toggle_group_item(secs.to_string(), label));
    }

    section_card(
        "常驻与内存释放",
        "无活动挂载超过设定时间后自动停止虚拟机并释放内存，随时可一键唤醒。",
        view()
            .w_full()
            .flex_col()
            .gap(px(tokens::SPACE_3))
            .child(
                view()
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
                            .child(wp::caption("当前虚拟机状态"))
                            .child(
                                wp::badge(move || vm_state.get()).variant(move || {
                                    if store.mounted_count() > 0 {
                                        BadgeVariant::Success
                                    } else {
                                        BadgeVariant::Info
                                    }
                                }),
                            )
                            .child(wp::caption(move || {
                                format!("· 超时: {}", idle_label(active_timeout.get()))
                            })),
                    )
                    .child(
                        wp::button("立即释放内存")
                            .secondary()
                            .small()
                            .disabled(move || {
                                store.action_busy.get()
                                    || store.has_transitional_activity()
                                    || store.mounted_count() == 0
                            })
                            .on_press(move || store.request_sleep_now()),
                    ),
            )
            .child(presets_group),
    )
}

fn hotplug_section(store: AppStore) -> AnyElement {
    section_card(
        "热插拔提示",
        "插入新硬盘时在界面顶部提示；窗口隐藏到托盘时，同时推送新硬盘、挂载完成、需要解锁、连接失败与可安全拔出系统桌面通知。",
        crate::views::compact_toggle(
            "启用热插拔提示",
            move || store.hotplug_prompt_enabled.get(),
            false,
            "已开启",
            "已关闭",
            move |v| store.hotplug_prompt_enabled.set(v),
        ),
    )
}

fn logs_section(store: AppStore) -> AnyElement {
    let lines = signal(Vec::<String>::new());
    let filter = signal(SharedString::default());
    let loading = signal(false);
    let filtered = computed(move || lines.with(|l| filter_logs(l, &filter.get())));

    let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let alive_cleanup = std::sync::Arc::clone(&alive);
    cleanup(move || alive_cleanup.store(false, std::sync::atomic::Ordering::Relaxed));
    let refresh = {
        let alive = std::sync::Arc::clone(&alive);
        move || {
            let alive_req = std::sync::Arc::clone(&alive);
            let _ = loading.try_set(true);
            spawn(async move {
                match store.api.get_logs(300).await {
                    Ok(resp) => {
                        let _ = lines.try_set(resp.lines);
                    }
                    Err(err) => {
                        if alive_req.load(std::sync::atomic::Ordering::Relaxed) {
                            store.show_error(err.to_string());
                        }
                    }
                }
                let _ = loading.try_set(false);
            });
        }
    };
    refresh();
    spawn(async move {
        loop {
            timer(std::time::Duration::from_millis(2000)).await;
            if !alive.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            if let Ok(resp) = store.api.get_logs(300).await {
                if !alive.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let _ = lines.try_set(resp.lines);
            }
        }
    });

    section_card(
        "运行日志",
        "最近 300 行后端运行日志（已脱敏）。",
        view()
            .w_full()
            .flex_col()
            .gap(px(tokens::SPACE_3))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(tokens::SPACE_2))
                    .child(
                        view().flex_1().min_w(px(200.0)).child(
                            wp::input()
                                .small()
                                .placeholder("关键字过滤")
                                .value(move || Some(filter.get()))
                                .on_change(move |v: &SharedString| filter.set(v.clone())),
                        ),
                    )
                    .child(
                        wp::button("刷新日志")
                            .secondary()
                            .small()
                            .disabled(move || loading.get())
                            .on_press(refresh),
                    )
                    .child(
                        wp::button("复制日志")
                            .secondary()
                            .small()
                            .on_press(move || {
                                store.copy_text(filtered.get_untracked().join("\n"), "日志")
                            }),
                    ),
            )
            .child(
                scroll()
                    .w_full()
                    .h(px(232.0))
                    .scrollbar(true)
                    .bg(move || tokens::background())
                    .border_1()
                    .border_color(move || tokens::border())
                    .py(px(8.0))
                    .px(px(tokens::SPACE_3))
                    .child(
                        view()
                            .w_full()
                            .flex_col()
                            .gap(px(0.0))
                            .child(when(
                                move || filtered.with(Vec::is_empty),
                                || wp::caption("暂无日志"),
                            ))
                            .child(each(
                                move || {
                                    filtered
                                        .get()
                                        .into_iter()
                                        .enumerate()
                                        .collect::<Vec<(usize, String)>>()
                                },
                                |(i, l): &(usize, String)| format!("{i}:{l}"),
                                |sig, _| {
                                    text(move || sig.get().1)
                                        .font_family(tokens::font_mono())
                                        .text_size(px(12.0))
                                        .line_height(px(18.0))
                                        .text_color(move || tokens::foreground())
                                },
                            )),
                    ),
            ),
    )
}

fn web_auth_section(store: AppStore) -> AnyElement {
    let show_web_auth = computed(move || store.is_web() && store.auth_unauthorized.get());

    when(
        move || show_web_auth.get(),
        move || {
            section_card(
                "Web 访问令牌",
                "当前浏览器会话尚未认证，请输入服务端配置的 WEB_TOKEN。",
                view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(tokens::SPACE_2))
                    .child(
                        view().flex_1().min_w(px(220.0)).child(
                            wp::password_box()
                                .small()
                                .placeholder("输入 WEB_TOKEN 访问令牌")
                                .value(move || Some(store.token_input.get()))
                                .on_change(move |v: &SharedString| store.token_input.set(v.clone())),
                        ),
                    )
                    .child(
                        wp::button("验证并连接")
                            .primary()
                            .small()
                            .on_press(move || store.submit_auth_token()),
                    ),
            )
        },
    )
    .into_element()
}
