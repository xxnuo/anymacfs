use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, ButtonVariant, tokens};

use crate::{
    backend::BackendMode,
    i18n::Lang,
    state::{AppStore, ThemePreference},
};

pub const IDLE_PRESETS: [u64; 5] = [60, 300, 900, 1800, 0];

#[cfg(target_os = "windows")]
const SERVICE_START_CMD: &str = "sc start AnyMacFS";
#[cfg(not(target_os = "windows"))]
const SERVICE_START_CMD: &str = "sudo systemctl start anymacfs-daemon";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevelFilter {
    All,
    WarnError,
}

pub fn is_warn_or_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    let has_level_token = upper.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| {
        matches!(tok, "WARN" | "WARNING" | "ERROR" | "ERR" | "FATAL" | "PANIC")
    });
    if has_level_token {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("error=")
        || lower.contains("failed")
        || trimmed.contains("警告")
        || trimmed.contains("错误")
        || trimmed.contains("失败")
        || trimmed.contains("异常")
        || trimmed.contains("拒绝")
}

pub fn filter_logs(lines: &[String], keyword: &str) -> Vec<String> {
    filter_logs_with_level(lines, keyword, LogLevelFilter::All)
}

pub fn filter_logs_with_level(
    lines: &[String],
    keyword: &str,
    level: LogLevelFilter,
) -> Vec<String> {
    let k = keyword.trim().to_lowercase();
    lines
        .iter()
        .filter(|l| match level {
            LogLevelFilter::All => true,
            LogLevelFilter::WarnError => is_warn_or_error_line(l),
        })
        .filter(|l| k.is_empty() || l.to_lowercase().contains(&k))
        .cloned()
        .collect()
}

pub fn idle_preset_label(secs: u64, lang: Lang) -> &'static str {
    match (lang, secs) {
        (Lang::Zh, 60) => "1 分钟",
        (Lang::Zh, 300) => "5 分钟 (默认)",
        (Lang::Zh, 900) => "15 分钟",
        (Lang::Zh, 1800) => "30 分钟",
        (Lang::Zh, 0) => "不自动释放",
        (Lang::En, 60) => "1 min",
        (Lang::En, 300) => "5 min (Default)",
        (Lang::En, 900) => "15 min",
        (Lang::En, 1800) => "30 min",
        (Lang::En, 0) => "Never",
        _ => "Custom",
    }
}

pub fn idle_label_lang(secs: u64, lang: Lang) -> String {
    if lang.is_zh() {
        match secs {
            0 => "不自动释放".to_owned(),
            s if s % 60 == 0 => format!("{} 分钟", s / 60),
            s => format!("{s} 秒"),
        }
    } else {
        match secs {
            0 => "Never".to_owned(),
            s if s % 60 == 0 => format!("{} min", s / 60),
            s => format!("{s} sec"),
        }
    }
}

pub fn idle_label(secs: u64) -> String {
    idle_label_lang(secs, Lang::Zh)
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
                            text(move || store.lang.get().pick("设置与日志", "Settings & Logs"))
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(wp::caption(move || {
                            store.lang.get().pick(
                                "后台服务、外观与语言、挂载与内存策略及运行日志",
                                "Background service, appearance & language, mount & memory policy, and runtime logs",
                            )
                        })),
                )
                .child(
                    wp::button(move || store.lang.get().pick("返回", "Back"))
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
                        .child(service_connection_section(store))
                        .child(appearance_language_section(store))
                        .child(idle_memory_section(store))
                        .child(engine_section(store))
                        .child(hotplug_section(store))
                        .child(logs_section(store))
                        .child(web_auth_section(store)),
                ),
        )
        .into_element()
}

fn section_card(
    title_text: impl IntoReactive<SharedString>,
    caption_text: impl IntoReactive<SharedString>,
    content: impl IntoElement,
) -> AnyElement {
    let title_text: Prop<SharedString> = title_text.into_reactive().into();
    let caption_text: Prop<SharedString> = caption_text.into_reactive().into();
    wp::card()
        .bordered(true)
        .w_full()
        .child(
            wp::card_header()
                .child(wp::card_title(move || title_text.get()))
                .child(wp::card_description(move || caption_text.get())),
        )
        .child(wp::card_content().child(content))
        .into_element()
}

fn service_connection_section(store: AppStore) -> AnyElement {
    let has_access_denied = computed(move || {
        store
            .disks
            .with(|d| d.disks.iter().any(|disk| disk.access_denied))
    });
    let is_limited = computed(move || {
        let mode = store.backend_mode.get();
        let uid = store.status.with(|s| s.effective_uid);
        mode == BackendMode::InProcess && (uid != 0 || has_access_denied.get())
    });

    section_card(
        move || {
            store
                .lang
                .get()
                .pick("后台服务与连接状态", "Background Service & Connection")
        },
        move || {
            store.lang.get().pick(
                "查看当前与特权后台守护服务或远程 API 的连接模式与权限状态。",
                "Inspect the active connection mode and privilege level for the background service or remote API.",
            )
        },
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
                            .child(wp::caption(move || {
                                store.lang.get().pick("连接模式", "Connection Mode")
                            }))
                            .child(
                                wp::badge(move || {
                                    let lang = store.lang.get();
                                    match store.backend_mode.get() {
                                        BackendMode::Daemon => lang.pick(
                                            "特权后台守护服务",
                                            "Privileged Background Service",
                                        ),
                                        BackendMode::InProcess => {
                                            lang.pick("本地兼容引擎", "Local Compatibility Engine")
                                        }
                                        BackendMode::Http => {
                                            lang.pick("远程 Web API", "Remote Web API")
                                        }
                                    }
                                })
                                .preserve_case(true)
                                .variant(move || match store.backend_mode.get() {
                                    BackendMode::Daemon => BadgeVariant::Success,
                                    BackendMode::InProcess => BadgeVariant::Warning,
                                    BackendMode::Http => {
                                        if store.connected.get() {
                                            BadgeVariant::Info
                                        } else {
                                            BadgeVariant::Danger
                                        }
                                    }
                                }),
                            )
                            .child(
                                wp::badge(move || {
                                    let lang = store.lang.get();
                                    match store.backend_mode.get() {
                                        BackendMode::Daemon => lang.pick("已连接 · 特权就绪", "Connected · Privileged"),
                                        BackendMode::InProcess => {
                                            if is_limited.get() {
                                                lang.pick("权限受限", "Limited Privileges")
                                            } else {
                                                lang.pick("本地特权模式", "Local Privileged")
                                            }
                                        }
                                        BackendMode::Http => {
                                            if store.auth_unauthorized.get() {
                                                lang.pick("待令牌认证", "Auth Required")
                                            } else if store.connected.get() {
                                                lang.pick("API 已连接", "API Connected")
                                            } else {
                                                lang.pick("API 离线", "API Offline")
                                            }
                                        }
                                    }
                                })
                                .preserve_case(true)
                                .variant(move || match store.backend_mode.get() {
                                    BackendMode::Daemon => BadgeVariant::Success,
                                    BackendMode::InProcess => {
                                        if is_limited.get() {
                                            BadgeVariant::Warning
                                        } else {
                                            BadgeVariant::Success
                                        }
                                    }
                                    BackendMode::Http => {
                                        if store.auth_unauthorized.get() {
                                            BadgeVariant::Warning
                                        } else if store.connected.get() {
                                            BadgeVariant::Success
                                        } else {
                                            BadgeVariant::Danger
                                        }
                                    }
                                }),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .child(when(
                                move || {
                                    store.backend_mode.get() != BackendMode::Http
                                        && store.is_direct_backend()
                                },
                                move || {
                                    wp::button(move || {
                                        let lang = store.lang.get();
                                        if store.reconnecting_daemon.get() {
                                            lang.pick("正在重连...", "Reconnecting...")
                                        } else {
                                            lang.pick("重连后台服务", "Reconnect Service")
                                        }
                                    })
                                    .variant(move || {
                                        if store.backend_mode.get() == BackendMode::InProcess
                                            || has_access_denied.get()
                                        {
                                            ButtonVariant::Primary
                                        } else {
                                            ButtonVariant::Secondary
                                        }
                                    })
                                    .small()
                                    .disabled(move || store.reconnecting_daemon.get())
                                    .on_press(move || store.reconnect_daemon())
                                },
                            ))
                            .child(when(
                                move || {
                                    store.backend_mode.get() == BackendMode::InProcess
                                        && store.is_direct_backend()
                                },
                                move || {
                                    wp::button(move || {
                                        store
                                            .lang
                                            .get()
                                            .pick("复制服务启动命令", "Copy Service Command")
                                    })
                                    .secondary()
                                    .small()
                                    .on_press(move || {
                                        let label = store
                                            .lang
                                            .get_untracked()
                                            .pick("服务启动命令", "service command");
                                        store.copy_text(SERVICE_START_CMD, label)
                                    })
                                },
                            ))
                            .child(
                                wp::button(move || {
                                    store.lang.get().pick("刷新状态", "Refresh Status")
                                })
                                .secondary()
                                .small()
                                .disabled(move || store.refreshing.get())
                                .on_press(move || store.refresh_all()),
                            ),
                    ),
            )
            .child(wp::caption(move || {
                let lang = store.lang.get();
                match store.backend_mode.get() {
                    BackendMode::Daemon => lang
                        .pick(
                            "已连接系统特权后台守护服务，支持物理外置磁盘与镜像文件全功能挂载。",
                            "Connected to the privileged background service with full physical drive and disk image support.",
                        )
                        .to_owned(),
                    BackendMode::InProcess => {
                        if is_limited.get() {
                            lang.pick(
                                "当前以本地兼容引擎运行，无特权访问物理块设备；启动后台守护服务后点击“重连后台服务”即可无重启切换。",
                                "Running in local compatibility mode without raw block-device privileges. Start the background service and click Reconnect Service to switch without restarting.",
                            )
                            .to_owned()
                        } else {
                            lang.pick(
                                "当前以本地内嵌引擎运行，可随时重连后台守护服务。",
                                "Running with the embedded local engine. You can reconnect to the background service anytime.",
                            )
                            .to_owned()
                        }
                    }
                    BackendMode::Http => {
                        let base = store.api.api_base.get();
                        if lang.is_zh() {
                            format!("远程 API 地址: {base}")
                        } else {
                            format!("Remote API endpoint: {base}")
                        }
                    }
                }
            })),
    )
}

fn appearance_language_section(store: AppStore) -> AnyElement {
    let theme_group = wp::radio_group()
        .horizontal()
        .accessibility_label(move || {
            Some(SharedString::from(
                store.lang.get().pick("界面主题", "Theme"),
            ))
        })
        .value(move || Some(SharedString::from(store.theme_pref.get().as_pref_str())))
        .on_change(move |val: &SharedString| {
            if let Some(pref) = ThemePreference::from_pref_str(val.as_ref()) {
                store.set_theme_pref(pref);
            }
        })
        .child(
            wp::radio()
                .value(ThemePreference::System.as_pref_str())
                .label(move || ThemePreference::System.short_label(store.lang.get())),
        )
        .child(
            wp::radio()
                .value(ThemePreference::Light.as_pref_str())
                .label(move || ThemePreference::Light.short_label(store.lang.get())),
        )
        .child(
            wp::radio()
                .value(ThemePreference::Dark.as_pref_str())
                .label(move || ThemePreference::Dark.short_label(store.lang.get())),
        );

    let lang_group = wp::radio_group()
        .horizontal()
        .accessibility_label(move || {
            Some(SharedString::from(
                store.lang.get().pick("界面语言", "Language"),
            ))
        })
        .value(move || Some(SharedString::from(store.lang.get().as_pref_str())))
        .on_change(move |val: &SharedString| {
            if let Some(next) = Lang::from_pref_str(val.as_ref()) {
                store.set_lang(next);
            }
        })
        .child(
            wp::radio()
                .value(Lang::Zh.as_pref_str())
                .label(Lang::Zh.option_label()),
        )
        .child(
            wp::radio()
                .value(Lang::En.as_pref_str())
                .label(Lang::En.option_label()),
        );

    section_card(
        move || store.lang.get().pick("外观与语言", "Appearance & Language"),
        move || {
            store.lang.get().pick(
                "自定义界面主题与显示语言，修改后立即生效并自动保存。",
                "Choose the interface theme and display language. Changes apply immediately and are saved automatically.",
            )
        },
        view()
            .w_full()
            .flex_col()
            .gap(px(tokens::SPACE_3))
            .child(
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .child(wp::caption(move || {
                        store.lang.get().pick("界面主题", "Theme")
                    }))
                    .child(theme_group),
            )
            .child(
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .child(wp::caption(move || {
                        store.lang.get().pick("界面语言", "Language")
                    }))
                    .child(lang_group),
            ),
    )
}

fn idle_memory_section(store: AppStore) -> AnyElement {
    let active_timeout = computed(move || {
        store
            .idle_timeout_override
            .get()
            .unwrap_or_else(|| store.status.with(|s| s.idle_timeout_secs))
    });
    let has_native_only = computed(move || {
        let vm_running = store.resources.with(|r| r.vm_running);
        if vm_running {
            return false;
        }
        store.status.with(|s| {
            let mut mounted = s
                .mounts
                .iter()
                .filter(|m| m.phase == crate::types::SessionPhase::Mounted)
                .peekable();
            mounted.peek().is_some()
                && mounted.all(|m| crate::types::is_native_engine(m.engine.as_deref()))
        })
    });
    let vm_state = computed(move || {
        let lang = store.lang.get();
        let vm_running = store.resources.with(|r| r.vm_running);
        let mounted = store.mounted_count();
        if has_native_only.get() {
            lang.pick("未启动（开源 Rust 只读驱动）", "Not running (Rust RO Driver)")
        } else if vm_running || mounted > 0 {
            if mounted > 0 {
                lang.pick("运行中（有活动挂载）", "Running (active mounts)")
            } else {
                lang.pick("运行中（待机）", "Running (idle)")
            }
        } else if store.status.with(|s| s.auto_slept) {
            lang.pick("已休眠 · 内存已释放", "Sleeping · RAM freed")
        } else {
            lang.pick("待命 · 内存已释放", "Standby · RAM freed")
        }
    });

    let mut idle_group = wp::radio_group()
        .horizontal()
        .accessibility_label(move || {
            Some(SharedString::from(
                store
                    .lang
                    .get()
                    .pick("自动释放内存超时时间", "Auto-release memory timeout"),
            ))
        })
        .value(move || Some(SharedString::from(active_timeout.get().to_string())))
        .on_change(move |val: &SharedString| {
            if let Ok(secs) = val.parse::<u64>()
                && secs != active_timeout.get_untracked()
            {
                store.save_idle_timeout(secs);
            }
        });
    for secs in IDLE_PRESETS {
        idle_group = idle_group.child(
            wp::radio()
                .value(secs.to_string())
                .label(move || idle_preset_label(secs, store.lang.get())),
        );
    }

    section_card(
        move || {
            store
                .lang
                .get()
                .pick("常驻与内存释放", "Idle Memory Release")
        },
        move || {
            store.lang.get().pick(
                "无活动挂载超过设定时间后自动停止原版 macOS 驱动并释放内存，随时可一键唤醒。",
                "Automatically stops the native macOS driver and frees memory after being idle with no active mounts.",
            )
        },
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
                            .child(wp::caption(move || {
                                store
                                    .lang
                                    .get()
                                    .pick("原版 macOS 驱动状态", "macOS Driver Status")
                            }))
                            .child(
                                wp::badge(move || vm_state.get())
                                    .preserve_case(true)
                                    .variant(move || {
                                        let vm_running = store.resources.with(|r| r.vm_running);
                                        if !has_native_only.get()
                                            && (vm_running || store.mounted_count() > 0)
                                        {
                                            BadgeVariant::Success
                                        } else {
                                            BadgeVariant::Info
                                        }
                                    }),
                            )
                            .child(wp::caption(move || {
                                let lang = store.lang.get();
                                let lbl = idle_label_lang(active_timeout.get(), lang);
                                if lang.is_zh() {
                                    format!("· 超时: {lbl}")
                                } else {
                                    format!("· Timeout: {lbl}")
                                }
                            })),
                    )
                    .child(
                        wp::button(move || {
                            store.lang.get().pick("立即释放内存", "Free Memory Now")
                        })
                        .secondary()
                        .small()
                        .disabled(move || {
                            store.has_any_busy_target()
                                || store.has_transitional_activity()
                                || (store.mounted_count() == 0
                                    && !store.resources.with(|r| r.vm_running))
                        })
                        .on_press(move || store.request_sleep_now()),
                    ),
            )
            .child(
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .child(wp::caption(move || {
                        store.lang.get().pick("无活动超时时间", "Idle timeout")
                    }))
                    .child(idle_group),
            ),
    )
}

fn engine_section(store: AppStore) -> AnyElement {
    let default_ro = computed(move || store.default_mount_read_only());

    section_card(
        move || store.lang.get().pick("默认挂载模式", "Default Mount Mode"),
        move || {
            store.lang.get().pick(
                "选择新接入硬盘和镜像时的默认挂载模式。",
                "Choose the default mount mode for newly connected drives and disk images.",
            )
        },
        view()
            .w_full()
            .flex_col()
            .gap(px(tokens::SPACE_3))
            .child(
                wp::radio_group()
                    .vertical()
                    .accessibility_label(move || {
                        Some(SharedString::from(
                            store.lang.get().pick("默认挂载模式", "Default mount mode"),
                        ))
                    })
                    .value(move || {
                        Some(SharedString::from(if default_ro.get() { "ro" } else { "rw" }))
                    })
                    .on_change(move |raw: &SharedString| {
                        let next_ro = raw.as_ref() != "rw";
                        if next_ro != default_ro.get_untracked() {
                            store.set_default_mount_read_only(next_ro);
                        }
                    })
                    .child(wp::radio().value("ro").label(move || {
                        crate::types::mount_mode_option_label(true, store.lang.get())
                    }))
                    .child(wp::radio().value("rw").label(move || {
                        crate::types::mount_mode_option_label(false, store.lang.get())
                    })),
            )
            .child(wp::alert().info().child(wp::alert_description(move || {
                crate::types::mount_mode_description(default_ro.get(), store.lang.get())
            }))),
    )
}

fn hotplug_section(store: AppStore) -> AnyElement {
    section_card(
        move || store.lang.get().pick("热插拔提示", "Hotplug & Notifications"),
        move || {
            store.lang.get().pick(
                "插入新硬盘时在界面顶部提示；窗口隐藏到托盘时，同时推送新硬盘、挂载完成、需要解锁、连接失败与可安全拔出系统桌面通知。",
                "Shows a top banner when a new drive is plugged in, and sends desktop notifications for hotplug, mount, unlock, failure, and safe eject while hidden in the tray.",
            )
        },
        crate::views::compact_toggle(
            move || store.lang.get().pick("启用热插拔提示", "Enable hotplug prompts"),
            move || store.hotplug_prompt_enabled.get(),
            false,
            move || store.lang.get().pick("已开启", "On"),
            move || store.lang.get().pick("已关闭", "Off"),
            move |v| store.set_hotplug_prompt_enabled(v),
        ),
    )
}

fn logs_section(store: AppStore) -> AnyElement {
    let lines = signal(store.cached_logs.get_untracked());
    let filter = signal(SharedString::default());
    let level_filter = signal(LogLevelFilter::All);
    let loading = signal(false);
    let filtered = computed(move || {
        let lvl = level_filter.get();
        let kw = filter.get();
        lines.with(|l| filter_logs_with_level(l, &kw, lvl))
    });

    let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let alive_cleanup = std::sync::Arc::clone(&alive);
    cleanup(move || alive_cleanup.store(false, std::sync::atomic::Ordering::Relaxed));
    let refresh = {
        let alive = std::sync::Arc::clone(&alive);
        move || {
            let alive_req = std::sync::Arc::clone(&alive);
            spawn(async move {
                let _ = loading.try_set(true);
                match store.api.get_logs(300).await {
                    Ok(resp) => {
                        let _ = store.cached_logs.try_set(resp.lines.clone());
                        let _ = lines.try_set(resp.lines);
                    }
                    Err(err) => {
                        if alive_req.load(std::sync::atomic::Ordering::Relaxed) {
                            store.show_error(err.display_localized(store.lang.get_untracked()));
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
                let _ = store.cached_logs.try_set(resp.lines.clone());
                let _ = lines.try_set(resp.lines);
            }
        }
    });

    section_card(
        move || store.lang.get().pick("运行日志", "Runtime Logs"),
        move || {
            store.lang.get().pick(
                "最近 300 行后端运行日志（已脱敏），支持按级别/关键字筛选与一键复制诊断报告。",
                "Last 300 sanitized backend log lines with level/keyword filters and one-click diagnostics copy.",
            )
        },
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
                        wp::button(move || store.lang.get().pick("全部", "All"))
                            .small()
                            .variant(move || {
                                if level_filter.get() == LogLevelFilter::All {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Secondary
                                }
                            })
                            .on_press(move || level_filter.set(LogLevelFilter::All)),
                    )
                    .child(
                        wp::button(move || {
                            store
                                .lang
                                .get()
                                .pick("仅警告与错误", "Warn & Error")
                        })
                        .small()
                        .variant(move || {
                            if level_filter.get() == LogLevelFilter::WarnError {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            }
                        })
                        .on_press(move || level_filter.set(LogLevelFilter::WarnError)),
                    )
                    .child(
                        view().flex_1().min_w(px(180.0)).child(
                            wp::input()
                                .small()
                                .placeholder(move || {
                                    Some(SharedString::from(
                                        store.lang.get().pick("关键字过滤", "Filter by keyword"),
                                    ))
                                })
                                .value(move || Some(filter.get()))
                                .on_change(move |v: &SharedString| filter.set(v.clone())),
                        ),
                    )
                    .child(when(
                        move || !filter.get().trim().is_empty(),
                        move || {
                            wp::button(move || store.lang.get().pick("清空", "Clear"))
                                .ghost()
                                .small()
                                .on_press(move || filter.set(SharedString::default()))
                        },
                    ))
                    .child(
                        wp::button(move || store.lang.get().pick("刷新日志", "Refresh Logs"))
                            .secondary()
                            .small()
                            .disabled(move || loading.get())
                            .on_press(refresh),
                    )
                    .child(
                        wp::button(move || store.lang.get().pick("复制日志", "Copy Logs"))
                            .secondary()
                            .small()
                            .on_press(move || {
                                let label = store.lang.get_untracked().pick("日志", "logs");
                                store.copy_text(filtered.get_untracked().join("\n"), label)
                            }),
                    )
                    .child(
                        wp::button(move || {
                            store
                                .lang
                                .get()
                                .pick("复制诊断报告", "Copy Diagnostics")
                        })
                        .secondary()
                        .small()
                        .on_press(move || {
                            let label = store
                                .lang
                                .get_untracked()
                                .pick("诊断报告", "diagnostics report");
                            let report = store.build_diagnostics_report();
                            store.copy_text(report, label)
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
                                move || {
                                    wp::caption(move || {
                                        store.lang.get().pick("暂无日志", "No logs")
                                    })
                                },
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
                move || store.lang.get().pick("Web 访问令牌", "Web Access Token"),
                move || {
                    store.lang.get().pick(
                        "当前浏览器会话尚未认证，请输入服务端配置的 WEB_TOKEN。",
                        "This browser session is not authenticated. Enter the server WEB_TOKEN.",
                    )
                },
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
                                .placeholder(move || {
                                    Some(SharedString::from(
                                        store
                                            .lang
                                            .get()
                                            .pick("输入 WEB_TOKEN 访问令牌", "Enter WEB_TOKEN"),
                                    ))
                                })
                                .value(move || Some(store.token_input.get()))
                                .on_change(move |v: &SharedString| store.token_input.set(v.clone()))
                                .on_submit(move |_: &SharedString| store.submit_auth_token()),
                        ),
                    )
                    .child(
                        wp::button(move || {
                            store.lang.get().pick("验证并连接", "Verify & Connect")
                        })
                        .primary()
                        .small()
                        .on_press(move || store.submit_auth_token()),
                    ),
            )
        },
    )
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_level_and_keyword_filtering_rules() {
        let lines = vec![
            "INFO AnyMacFS engine ready".to_owned(),
            "WARN Slow disk response on /dev/sdb".to_owned(),
            "ERROR Mount failed: permission denied".to_owned(),
            "挂载失败 [m-1]: 权限不足".to_owned(),
            "DEBUG heartbeat ok".to_owned(),
        ];

        assert_eq!(
            filter_logs_with_level(&lines, "", LogLevelFilter::All).len(),
            5
        );
        let warn_err = filter_logs_with_level(&lines, "", LogLevelFilter::WarnError);
        assert_eq!(warn_err.len(), 3);
        assert!(warn_err.iter().all(|l| !l.starts_with("INFO") && !l.starts_with("DEBUG")));

        let combined = filter_logs_with_level(&lines, "permission", LogLevelFilter::WarnError);
        assert_eq!(combined, vec!["ERROR Mount failed: permission denied"]);
    }
}
