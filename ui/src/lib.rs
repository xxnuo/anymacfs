pub mod api;
pub mod backend;
pub mod i18n;
pub mod prefs;
pub mod state;
pub mod tray;
pub mod types;
pub mod views;

use nsh_core::{
    Size as WindowSize,
    element::desktop::window as app_window,
    prelude::*,
};
use nsh_wpui::{self as wp, BadgeVariant, IconName, ThemeMode, WpAccent, tokens};

pub use i18n::Lang;
pub use state::{AppStore, SelectedItem, ThemePreference};
use types::{
    HostDiskInfo, MountedDiskEntry, SessionPhase, format_bytes, format_disk_size_decimal,
    format_io_rate,
};

fn init_system_theme() {
    nsh_core::prelude::set_color_scheme(nsh_core::platform::Appearance::System);
    let initial_mode = if untracked(nsh_core::prelude::dark) {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    wp::init_with(initial_mode, WpAccent::Cobalt);
    nsh_core::prelude::set_color_scheme(nsh_core::platform::Appearance::System);
}

fn install_theme_sync(store: AppStore) {
    effect(move || {
        let pref = store.theme_pref.get();
        let target_mode = store.theme_mode.get();
        let target_appearance = match pref {
            ThemePreference::System => nsh_core::platform::Appearance::System,
            ThemePreference::Light => nsh_core::platform::Appearance::Light,
            ThemePreference::Dark => nsh_core::platform::Appearance::Dark,
        };
        if untracked(|| wp::active_theme().mode()) != target_mode {
            wp::set_mode(target_mode);
        }
        nsh_core::prelude::set_color_scheme(target_appearance);
    });
}

fn install_locale_sync(store: AppStore) {
    effect(move || {
        let lang = store.lang.get();
        let _ = wp::set_app_locale(Some(lang.bcp47()));
    });
}

#[component]
pub fn AnymacfsApp() -> impl IntoElement {
    init_system_theme();
    let store = AppStore::create();
    install_theme_sync(store);
    install_locale_sync(store);
    tray::install_desktop_tray(store);
    store.start_polling();
    if store.is_desktop_native() {
        store.spawn_root(async move {
            let mut last_seq = 0u64;
            loop {
                timer(std::time::Duration::from_millis(150)).await;
                if let Some(show_tray) = backend::poll_window_activate(&mut last_seq) {
                    if show_tray {
                        store.tray_popup_open.set(true);
                    } else {
                        store.tray_popup_open.set(false);
                        store.main_window_open.set(true);
                    }
                }
            }
        });
    }

    view()
        .size_full()
        .child(
            app_window()
                .id("main")
                .title("AnyMacFS")
                .default_size(WindowSize::new(px(1060.0), px(680.0)))
                .open(move || store.main_window_open.get())
                .on_open_change(move |e| {
                    store.main_window_open.set(e.open);
                })
                .content(move || main_shell(store)),
        )
        .child(when(
            move || store.is_desktop_native(),
            move || tray::tray_popup_window(store),
        ))
}

#[native_module("anymacfs-ui/native")]
fn native(registry: &mut Registry) {
    registry.register::<AnymacfsApp>();
}

pub fn main_shell(store: AppStore) -> AnyElement {
    view()
        .relative()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .text_color(move || tokens::foreground())
        .child(
            view()
                .relative()
                .w_full()
                .flex_shrink_0()
                .child(top_toolbar(store))
                .child(when(
                    move || store.has_transitional_activity(),
                    || {
                        view()
                            .absolute()
                            .left(px(0.0))
                            .right(px(0.0))
                            .bottom(px(0.0))
                            .pointer_events(PointerEvents::None)
                            .child(wp::performance_progress_bar().active(true))
                    },
                )),
        )
        .child(hotplug_banner(store))
        .child(status_alerts_strip(store))
        .child(
            view()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex_row()
                .child(disk_sidebar(store))
                .child(
                    view()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .h_full()
                        .flex_col()
                        .child(dynamic(move || {
                            if store.show_settings.get() {
                                views::settings::settings_view(store)
                            } else {
                                views::detail::detail_workspace(store)
                            }
                        })),
                ),
        )
        .child(
            view()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .z_index(40)
                .pointer_events(PointerEvents::BoxNone)
                .child(wp::toaster_outlet()),
        )
        .child(views::detail::image_mount_modal(store))
        .child(views::detail::host_conflict_dialog(store))
        .child(views::detail::busy_process_dialog(store))
        .child(views::detail::confirm_action_dialog(store))
        .into_element()
}

fn top_toolbar(store: AppStore) -> AnyElement {
    let mounted_count = computed(move || store.mounted_count());
    let status_variant = computed(move || {
        if store.auth_unauthorized.get() {
            BadgeVariant::Warning
        } else if store.has_transitional_activity() || store.status.with(|s| s.auto_slept) {
            BadgeVariant::Warning
        } else if mounted_count.get() > 0 {
            BadgeVariant::Success
        } else if !store.connected.get() && store.conn_error.with(Option::is_some) {
            BadgeVariant::Danger
        } else {
            BadgeVariant::Default
        }
    });

    view()
        .w_full()
        .h(px(48.0))
        .px(px(tokens::SPACE_4))
        .bg(move || tokens::chrome())
        .text_color(move || tokens::foreground())
        .border_b_1()
        .border_color(move || tokens::border())
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_3))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(
                    text("AnyMacFS")
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .number_of_lines(1)
                        .flex_shrink_0()
                        .text_color(move || tokens::foreground()),
                )
                .child(
                    view()
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            wp::badge(move || store.status_pill_text())
                                .preserve_case(true)
                                .variant(move || status_variant.get()),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .flex_shrink_0()
                .child(
                    wp::button(move || store.lang.get().pick("刷新", "Refresh"))
                        .secondary()
                        .small()
                        .disabled(move || store.refreshing.get())
                        .on_press(move || store.refresh_all()),
                )
                .child(when(
                    move || mounted_count.get() >= 2,
                    move || {
                        wp::button(move || store.lang.get().pick("全部弹出", "Eject All"))
                            .danger()
                            .small()
                            .disabled(move || store.has_any_busy_target())
                            .on_press(move || store.request_unmount_all())
                    },
                ))
                .child(
                    wp::button(move || store.lang.get().pick("设置与日志", "Settings & Logs"))
                        .small()
                        .variant(move || {
                            if store.show_settings.get() {
                                wp::ButtonVariant::Primary
                            } else {
                                wp::ButtonVariant::Secondary
                            }
                        })
                        .on_press(move || {
                            if store.show_settings.get_untracked() {
                                store.close_settings();
                            } else {
                                store.open_settings();
                            }
                        }),
                )
                .child(
                    wp::button(move || store.theme_pref.get().label(store.lang.get()))
                        .secondary()
                        .small()
                        .accessibility_label(move || {
                            Some(SharedString::from(store.lang.get().pick(
                                "切换主题模式（跟随系统、浅色、深色）",
                                "Switch theme mode (System, Light, Dark)",
                            )))
                        })
                        .on_press(move || store.toggle_theme()),
                )
                .child(
                    wp::button(move || store.lang.get().switcher_label())
                        .secondary()
                        .small()
                        .accessibility_label(move || {
                            Some(SharedString::from(store.lang.get().switcher_a11y()))
                        })
                        .on_press(move || store.toggle_lang()),
                ),
        )
        .into_element()
}

fn hotplug_banner(store: AppStore) -> AnyElement {
    when(
        move || store.active_hotplug_event().is_some(),
        move || {
            let ev_sig = computed(move || store.active_hotplug_event());
            view()
                .w_full()
                .border_b_1()
                .border_color(move || tokens::border())
                .child(
                    wp::alert()
                        .info()
                        .child(wp::alert_title(move || {
                            let lang = store.lang.get();
                            let Some(ev) = ev_sig.get() else {
                                return String::new();
                            };
                            let model = if ev.model.trim().is_empty() {
                                ev.device
                            } else {
                                ev.model
                            };
                            let fs = if ev.fs_summary.trim().is_empty() {
                                if ev.has_apple_fs {
                                    "Apple FS"
                                } else {
                                    lang.pick("外置磁盘", "External Disk")
                                }
                            } else {
                                ev.fs_summary.as_str()
                            };
                            i18n::hotplug_banner_title(
                                lang,
                                &model,
                                &format_disk_size_decimal(ev.size_bytes),
                                fs,
                            )
                        }))
                        .child(
                            wp::alert_action()
                                .child(
                                    wp::button(move || {
                                        store.lang.get().pick("立即挂载", "Mount Now")
                                    })
                                    .primary()
                                    .small()
                                    .disabled(move || {
                                        ev_sig
                                            .get()
                                            .is_some_and(|ev| store.is_target_busy(&ev.device))
                                    })
                                    .on_press(move || {
                                        if let Some(ev) = ev_sig.get_untracked() {
                                            let ro = store.preferred_ro_for_hotplug(&ev.device);
                                            store.dismiss_hotplug(ev.seq);
                                            store.mount_target(ev.device, ro);
                                        }
                                    }),
                                )
                                .child(
                                    wp::button(move || {
                                        store.lang.get().pick("只读挂载", "Mount RO")
                                    })
                                    .secondary()
                                    .small()
                                    .disabled(move || {
                                        ev_sig
                                            .get()
                                            .is_some_and(|ev| store.is_target_busy(&ev.device))
                                    })
                                    .on_press(move || {
                                        if let Some(ev) = ev_sig.get_untracked() {
                                            store.dismiss_hotplug(ev.seq);
                                            store.mount_target(ev.device, true);
                                        }
                                    }),
                                )
                                .child(
                                    wp::button(move || store.lang.get().pick("忽略", "Dismiss"))
                                        .ghost()
                                        .small()
                                        .on_press(move || {
                                            if let Some(ev) = ev_sig.get_untracked() {
                                                store.dismiss_hotplug(ev.seq);
                                            }
                                        }),
                                ),
                        ),
                )
        },
    )
    .into_element()
}

fn status_alerts_strip(store: AppStore) -> AnyElement {
    view()
        .w_full()
        .flex_col()
        .child(when(
            move || store.auth_unauthorized.get() && !(store.is_web() && store.show_settings.get()),
            move || {
                view()
                    .w_full()
                    .border_b_1()
                    .border_color(move || tokens::border())
                    .child(
                        wp::alert()
                            .warning()
                            .child(wp::alert_title(move || {
                                store.lang.get().pick(
                                    "需要 WEB_TOKEN 访问令牌认证",
                                    "WEB_TOKEN authentication required",
                                )
                            }))
                            .child(
                                wp::alert_action()
                                    .child(
                                        view().w(px(220.0)).child(
                                            wp::password_box()
                                                .small()
                                                .placeholder(move || {
                                                    Some(SharedString::from(store.lang.get().pick(
                                                        "输入 WEB_TOKEN",
                                                        "Enter WEB_TOKEN",
                                                    )))
                                                })
                                                .value(move || Some(store.token_input.get()))
                                                .on_change(move |v: &SharedString| {
                                                    store.token_input.set(v.clone())
                                                })
                                                .on_submit(move |_: &SharedString| {
                                                    store.submit_auth_token()
                                                }),
                                        ),
                                    )
                                    .child(
                                        wp::button(move || {
                                            store
                                                .lang
                                                .get()
                                                .pick("验证并连接", "Verify & Connect")
                                        })
                                        .primary()
                                        .small()
                                        .on_press(move || store.submit_auth_token()),
                                    )
                                    .child(
                                        wp::button(move || store.lang.get().pick("清除", "Clear"))
                                            .secondary()
                                            .small()
                                            .on_press(move || store.clear_auth_token()),
                                    ),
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
                    .border_b_1()
                    .border_color(move || tokens::border())
                    .child(
                        wp::alert()
                            .danger()
                            .child(wp::alert_title(move || {
                                store.lang.get().pick("后端离线", "Backend offline")
                            }))
                            .child(wp::alert_description(move || {
                                let lang = store.lang.get();
                                store
                                    .conn_error
                                    .get()
                                    .map(|s| i18n::localize_backend_text(lang, s.as_ref()))
                                    .unwrap_or_else(|| {
                                        lang.pick(
                                            "无法连接到 AnyMacFS 后端",
                                            "Unable to reach AnyMacFS backend",
                                        )
                                        .to_owned()
                                    })
                            }))
                            .child(
                                wp::alert_action().child(
                                    wp::button(move || store.lang.get().pick("重试", "Retry"))
                                        .secondary()
                                        .small()
                                        .on_press(move || store.refresh_all()),
                                ),
                            ),
                    )
            },
        ))
        .into_element()
}

fn disk_sidebar(store: AppStore) -> AnyElement {
    let mounted_devs = computed(move || store.mounted_devices());
    let mounted_imgs = computed(move || store.mounted_images());
    let ext_disks = computed(move || store.external_host_disks());
    let sys_disks = computed(move || store.system_host_disks());
    let selection = computed(move || store.effective_selection());

    view()
        .w(px(260.0))
        .h_full()
        .flex_shrink_0()
        .flex_col()
        .bg(move || tokens::surface())
        .border_r_1()
        .border_color(move || tokens::border())
        .child(
            scroll().w_full().flex_1().min_h_0().child(
                view()
                    .w_full()
                    .flex_col()
                    .p(px(tokens::SPACE_2))
                    .gap(px(tokens::SPACE_3))
                    .child(
                        view()
                            .w_full()
                            .flex_col()
                            .gap(px(2.0))
                            .child(sidebar_group_header(move || {
                                store
                                    .lang
                                    .get()
                                    .pick("外置与 Mac 磁盘", "External & Mac Disks")
                            }))
                            .child(when(
                                move || {
                                    mounted_devs.with(Vec::is_empty)
                                        && ext_disks.with(Vec::is_empty)
                                },
                                move || {
                                    view().px(px(tokens::SPACE_2)).py(px(6.0)).child(wp::caption(
                                        move || {
                                            store
                                                .lang
                                                .get()
                                                .pick("暂无外置 Mac 磁盘", "No external Mac disks")
                                        },
                                    ))
                                },
                            ))
                            .child(each(
                                mounted_devs,
                                |m: &MountedDiskEntry| format!("md:{}", m.mount_id),
                                move |sig, _| sidebar_mount_tree(store, sig, selection),
                            ))
                            .child(each(
                                ext_disks,
                                |d: &HostDiskInfo| format!("hd:{}", d.path),
                                move |sig, _| sidebar_host_disk_row(store, sig, selection),
                            )),
                    ),
            ),
        )
        .child(wp::separator().horizontal())
        .child(
            view()
                .w_full()
                .p(px(tokens::SPACE_2))
                .flex_col()
                .gap(px(2.0))
                .child(
                    view()
                        .cursor_pointer()
                        .px(px(tokens::SPACE_2))
                        .py(px(4.0))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .label(move || {
                            let lang = store.lang.get();
                            let title =
                                i18n::images_section_title(lang, mounted_imgs.with(Vec::len));
                            let expanded = store.images_expanded.get()
                                || !mounted_imgs.with(Vec::is_empty);
                            if lang.is_zh() {
                                format!(
                                    "{title}（{}）",
                                    if expanded { "已展开" } else { "已折叠" }
                                )
                            } else {
                                format!(
                                    "{title} ({})",
                                    if expanded { "expanded" } else { "collapsed" }
                                )
                            }
                        })
                        .on_press(move || store.images_expanded.update(|v| *v = !*v))
                        .child(
                            text(move || {
                                i18n::images_section_title(
                                    store.lang.get(),
                                    mounted_imgs.with(Vec::len),
                                )
                            })
                            .text_size(px(tokens::TYPE_CAPTION))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(move || tokens::subtle()),
                        )
                        .child(dynamic(move || {
                            let icon = if store.images_expanded.get()
                                || !mounted_imgs.with(Vec::is_empty)
                            {
                                IconName::ChevronUp
                            } else {
                                IconName::ChevronDown
                            };
                            wp::wp_icon(icon).size(12.0).into_element()
                        })),
                )
                .child(when(
                    move || store.images_expanded.get() || !mounted_imgs.with(Vec::is_empty),
                    move || {
                        view()
                            .w_full()
                            .flex_col()
                            .gap(px(2.0))
                            .child(each(
                                mounted_imgs,
                                |m: &MountedDiskEntry| format!("mi:{}", m.mount_id),
                                move |sig, _| sidebar_mount_tree(store, sig, selection),
                            ))
                            .child(
                                view().pt(px(2.0)).items_start().child(
                                    wp::button(move || {
                                        store
                                            .lang
                                            .get()
                                            .pick("+ 挂载镜像文件", "+ Mount Image")
                                    })
                                    .secondary()
                                    .small()
                                    .on_press(move || {
                                        if store.is_desktop_native() {
                                            store.pick_local_image();
                                        } else {
                                            store.show_image_modal.set(true);
                                        }
                                    }),
                                ),
                            )
                    },
                )),
        )
        .child(when(
            move || sys_disks.with(|l| !l.is_empty()),
            move || {
                view()
                    .w_full()
                    .flex_col()
                    .child(wp::separator().horizontal())
                    .child(
                        view()
                            .w_full()
                            .p(px(tokens::SPACE_2))
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                view()
                                    .cursor_pointer()
                                    .px(px(tokens::SPACE_2))
                                    .py(px(4.0))
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .label(move || {
                                        let lang = store.lang.get();
                                        let title = i18n::non_mac_section_title(
                                            lang,
                                            sys_disks.with(Vec::len),
                                        );
                                        let expanded = store.system_disks_expanded.get();
                                        if lang.is_zh() {
                                            format!(
                                                "{title}（{}）",
                                                if expanded { "已展开" } else { "已折叠" }
                                            )
                                        } else {
                                            format!(
                                                "{title} ({})",
                                                if expanded { "expanded" } else { "collapsed" }
                                            )
                                        }
                                    })
                                    .on_press(move || {
                                        store.system_disks_expanded.update(|v| *v = !*v)
                                    })
                                    .child(
                                        text(move || {
                                            i18n::non_mac_section_title(
                                                store.lang.get(),
                                                sys_disks.with(Vec::len),
                                            )
                                        })
                                        .text_size(px(tokens::TYPE_CAPTION))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(move || tokens::subtle()),
                                    )
                                    .child(dynamic(move || {
                                        let icon = if store.system_disks_expanded.get() {
                                            IconName::ChevronUp
                                        } else {
                                            IconName::ChevronDown
                                        };
                                        wp::wp_icon(icon).size(12.0).into_element()
                                    })),
                            )
                            .child(when(
                                move || store.system_disks_expanded.get(),
                                move || {
                                    view()
                                        .w_full()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(each(
                                            sys_disks,
                                            |d: &HostDiskInfo| format!("sd:{}", d.path),
                                            move |sig, _| sidebar_host_disk_row(store, sig, selection),
                                        ))
                                },
                            )),
                    )
            },
        ))
        .child(wp::separator().horizontal())
        .child(sidebar_resource_panel(store))
        .into_element()
}

fn sidebar_resource_panel(store: AppStore) -> AnyElement {
    let connected = computed(move || store.connected.get());
    let res = computed(move || store.resources.get());
    let cpu_pct = computed(move || {
        if !connected.get() {
            0.0_f32
        } else {
            (res.get().cpu_pct_x10 as f32 / 10.0).clamp(0.0, 100.0)
        }
    });
    let mem_pct = computed(move || {
        if !connected.get() {
            return 0.0_f32;
        }
        let r = res.get();
        if r.memory_total_bytes == 0 {
            0.0_f32
        } else {
            ((r.memory_rss_bytes as f64 / r.memory_total_bytes as f64) * 100.0)
                .clamp(0.0, 100.0) as f32
        }
    });
    let io_active = computed(move || {
        if !connected.get() {
            return false;
        }
        let r = res.get();
        r.io_read_bytes_per_sec > 0 || r.io_write_bytes_per_sec > 0
    });

    view()
        .w_full()
        .flex_shrink_0()
        .px(px(tokens::SPACE_3))
        .py(px(tokens::SPACE_2))
        .flex_col()
        .gap(px(6.0))
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(move || store.lang.get().pick("资源占用", "Resources"))
                        .text_size(px(tokens::TYPE_CAPTION))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || tokens::subtle()),
                )
                .child(
                    text(move || {
                        let lang = store.lang.get();
                        if !connected.get() {
                            lang.pick("离线", "Offline")
                        } else if res.get().vm_running {
                            lang.pick("macOS 驱动运行中", "macOS Driver Active")
                        } else {
                            let has_native = store.status.with(|s| {
                                types::is_native_engine(s.engine.as_deref())
                                    || s.mounts.iter().any(|m| {
                                        m.phase == SessionPhase::Mounted
                                            && types::is_native_engine(m.engine.as_deref())
                                    })
                            });
                            if has_native {
                                lang.pick("开源 Rust 只读驱动", "Rust RO Driver")
                            } else {
                                lang.pick("待机", "Standby")
                            }
                        }
                    })
                    .text_size(px(11.0))
                    .text_color(move || {
                        if !connected.get() {
                            tokens::dim()
                        } else if res.get().vm_running {
                            tokens::success()
                        } else {
                            let has_native = store.status.with(|s| {
                                types::is_native_engine(s.engine.as_deref())
                                    || s.mounts.iter().any(|m| {
                                        m.phase == SessionPhase::Mounted
                                            && types::is_native_engine(m.engine.as_deref())
                                    })
                            });
                            if has_native {
                                tokens::accent()
                            } else {
                                tokens::subtle()
                            }
                        }
                    }),
                ),
        )
        .child(
            view()
                .w_full()
                .flex_col()
                .gap(px(2.0))
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(wp::caption("CPU"))
                        .child(
                            text(move || {
                                if !connected.get() {
                                    "--".to_owned()
                                } else {
                                    format!("{:.1}%", res.get().cpu_pct_x10 as f64 / 10.0)
                                }
                            })
                            .text_size(px(tokens::TYPE_CAPTION))
                            .font_family(tokens::font_mono())
                            .tabular_nums()
                            .text_color(move || {
                                if connected.get() {
                                    tokens::foreground()
                                } else {
                                    tokens::dim()
                                }
                            }),
                        ),
                )
                .child(wp::progress(0.0).value(move || cpu_pct.get())),
        )
        .child(
            view()
                .w_full()
                .flex_col()
                .gap(px(2.0))
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(wp::caption(move || store.lang.get().pick("内存", "RAM")))
                        .child(
                            text(move || {
                                if !connected.get() {
                                    return "--".to_owned();
                                }
                                let rss = res.get().memory_rss_bytes;
                                if rss == 0 {
                                    "--".to_owned()
                                } else {
                                    format_bytes(rss)
                                }
                            })
                            .text_size(px(tokens::TYPE_CAPTION))
                            .font_family(tokens::font_mono())
                            .tabular_nums()
                            .text_color(move || {
                                if connected.get() {
                                    tokens::foreground()
                                } else {
                                    tokens::dim()
                                }
                            }),
                        ),
                )
                .child(wp::progress(0.0).value(move || mem_pct.get())),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(wp::caption("IO"))
                .child(
                    text(move || {
                        if !connected.get() {
                            return "--".to_owned();
                        }
                        let r = res.get();
                        format!(
                            "R {} · W {}",
                            format_io_rate(r.io_read_bytes_per_sec),
                            format_io_rate(r.io_write_bytes_per_sec)
                        )
                    })
                    .text_size(px(11.0))
                    .font_family(tokens::font_mono())
                    .tabular_nums()
                    .number_of_lines(1)
                    .text_color(move || {
                        if !connected.get() {
                            tokens::dim()
                        } else if io_active.get() {
                            tokens::foreground()
                        } else {
                            tokens::subtle()
                        }
                    }),
                ),
        )
        .into_element()
}

fn sidebar_group_header(label: impl IntoReactive<SharedString>) -> AnyElement {
    let label: Prop<SharedString> = label.into_reactive().into();
    view()
        .px(px(tokens::SPACE_2))
        .py(px(4.0))
        .child(
            text(move || label.get())
                .text_size(px(tokens::TYPE_CAPTION))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || tokens::subtle()),
        )
        .into_element()
}

fn sidebar_mount_tree(
    store: AppStore,
    sig: ReadSignal<MountedDiskEntry>,
    selection: Memo<Option<SelectedItem>>,
) -> AnyElement {
    let init = sig.get_untracked();
    let mid = init.mount_id.clone();
    let mid_sel = mid.clone();
    let mid_vols = mid.clone();
    let mid_eject = mid.clone();
    let name_eject = init.display_name.clone();
    let is_selected = computed(move || {
        !store.show_settings.get()
            && selection.get() == Some(SelectedItem::Mount(mid_sel.clone()))
    });
    let phase = computed(move || sig.get().phase);
    let volumes = computed(move || {
        let e = sig.get();
        if e.phase == SessionPhase::Mounted {
            e.volumes
        } else {
            Vec::new()
        }
    });
    let subtitle = computed(move || {
        let lang = store.lang.get();
        let e = sig.get();
        let total: u64 = e.volumes.iter().map(|v| v.capacity_bytes).sum();
        let mut base = if e.phase == SessionPhase::Mounted && !e.volumes.is_empty() {
            if total > 0 {
                format!(
                    "{} · {}",
                    format_disk_size_decimal(total),
                    i18n::partition_count(lang, e.volumes.len())
                )
            } else {
                i18n::partition_count(lang, e.volumes.len())
            }
        } else {
            let fs = views::detail::mount_fs_summary(&e);
            if total > 0 {
                format!("{} · {fs}", format_disk_size_decimal(total))
            } else {
                fs
            }
        };
        if let Some(eng) = types::engine_badge_label(e.engine.as_deref(), lang) {
            base.push_str(" · ");
            base.push_str(eng);
        }
        base
    });

    view()
        .w_full()
        .flex_col()
        .gap(px(1.0))
        .child(
            view()
                .w_full()
                .px(px(tokens::SPACE_2))
                .py(px(6.0))
                .cursor_pointer()
                .bg(move || {
                    if is_selected.get() {
                        tokens::selected_fill()
                    } else {
                        AdaptiveColor::TRANSPARENT
                    }
                })
                .border_l(px(tokens::ACCENT_BAR))
                .border_l_color(move || {
                    if is_selected.get() {
                        tokens::accent()
                    } else {
                        AdaptiveColor::TRANSPARENT
                    }
                })
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .label(move || {
                    let lang = store.lang.get();
                    let e = sig.get();
                    let status = e.phase.label(lang);
                    let mode = if e.phase == SessionPhase::Mounted {
                        if e.active_snapshot.is_some() {
                            lang.pick(" · 快照 · 只读", " · Snapshot · RO")
                        } else if e.read_only {
                            lang.pick(" · 只读", " · RO")
                        } else {
                            lang.pick(" · 读写", " · RW")
                        }
                    } else {
                        ""
                    };
                    format!("{} ({status}{mode})", e.display_name)
                })
                .on_press(move || store.select_mount(mid.clone()))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .child(view().w(px(7.0)).h(px(7.0)).flex_shrink_0().bg(move || {
                            match phase.get() {
                                SessionPhase::Mounted => tokens::success(),
                                SessionPhase::Locked
                                | SessionPhase::Booting
                                | SessionPhase::Unmounting => tokens::warning(),
                                SessionPhase::Error => tokens::danger(),
                                _ => tokens::dim(),
                            }
                        }))
                        .child(
                            view()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .child(
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(
                                            text(move || sig.get().display_name)
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .number_of_lines(1)
                                                .min_w_0()
                                                .flex_1()
                                                .text_color(move || tokens::foreground()),
                                        )
                                        .child(when(
                                            move || {
                                                phase.get() == SessionPhase::Mounted
                                                    && sig.with(|e| e.active_snapshot.is_some())
                                            },
                                            move || {
                                                wp::badge(move || {
                                                    store.lang.get().pick("快照", "Snap")
                                                })
                                                .small()
                                                .preserve_case(true)
                                                .variant(BadgeVariant::Info)
                                            },
                                        ))
                                        .child(when(
                                            move || phase.get() == SessionPhase::Mounted,
                                            move || {
                                                wp::badge(move || {
                                                    let lang = store.lang.get();
                                                    if sig.with(|e| {
                                                        e.read_only || e.active_snapshot.is_some()
                                                    }) {
                                                        lang.pick("只读", "RO")
                                                    } else {
                                                        lang.pick("读写", "RW")
                                                    }
                                                })
                                                .small()
                                                .preserve_case(true)
                                                .variant(move || {
                                                    if sig.with(|e| {
                                                        e.read_only || e.active_snapshot.is_some()
                                                    }) {
                                                        BadgeVariant::Warning
                                                    } else {
                                                        BadgeVariant::Success
                                                    }
                                                })
                                            },
                                        )),
                                )
                                .child(
                                    text(move || subtitle.get())
                                        .text_size(px(11.0))
                                        .number_of_lines(1)
                                        .text_color(move || tokens::subtle()),
                                ),
                        ),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .child(when(
                            move || phase.get() == SessionPhase::Mounted,
                            {
                                let mid_eject = mid_eject.clone();
                                let name_eject = name_eject.clone();
                                move || {
                                    let mid_e = mid_eject.clone();
                                    let mid_e_busy = mid_eject.clone();
                                    let name_e = name_eject.clone();
                                    let name_e_a11y = name_e.clone();
                                    wp::button(move || store.lang.get().pick("弹出", "Eject"))
                                        .ghost()
                                        .small()
                                        .accessibility_label(move || {
                                            Some(SharedString::from(if store.lang.get().is_zh() {
                                                format!("安全弹出 {name_e_a11y}")
                                            } else {
                                                format!("Safely eject {name_e_a11y}")
                                            }))
                                        })
                                        .disabled(move || store.is_target_busy(&mid_e_busy))
                                        .on_press(move || {
                                            store.request_unmount_disk(mid_e.clone(), name_e.clone())
                                        })
                                }
                            },
                        ))
                        .child(when(
                            move || {
                                matches!(phase.get(), SessionPhase::Booting | SessionPhase::Locked)
                            },
                            {
                                let mid_c = mid_eject.clone();
                                let name_c = name_eject.clone();
                                move || {
                                    let mid_c = mid_c.clone();
                                    let mid_c_busy = mid_c.clone();
                                    let name_c = name_c.clone();
                                    let name_c_a11y = name_c.clone();
                                    wp::button(move || store.lang.get().pick("取消", "Cancel"))
                                        .ghost()
                                        .small()
                                        .accessibility_label(move || {
                                            Some(SharedString::from(if store.lang.get().is_zh() {
                                                format!("取消连接 {name_c_a11y}")
                                            } else {
                                                format!("Cancel connection {name_c_a11y}")
                                            }))
                                        })
                                        .disabled(move || store.is_target_busy(&mid_c_busy))
                                        .on_press(move || {
                                            store.request_cancel_mount(mid_c.clone(), name_c.clone())
                                        })
                                }
                            },
                        )),
                ),
        )
        .child(when(
            move || !volumes.with(Vec::is_empty),
            move || {
                let mid_parent = mid_vols.clone();
                view()
                    .w_full()
                    .pl(px(18.0))
                    .flex_col()
                    .gap(px(1.0))
                    .child(each(
                        volumes,
                        |v: &types::MountedVolumeStatus| state::volume_key(v),
                        move |vol_sig, _| {
                            let vinit = vol_sig.get_untracked();
                            let vkey = state::volume_key(&vinit);
                            let mid_sel_v = mid_parent.clone();
                            let mid_cmp = mid_parent.clone();
                            let mid_tm = mid_parent.clone();
                            let vkey_sel = vkey.clone();
                            let vkey_cmp = vkey.clone();
                            let is_vol_selected = computed(move || {
                                !store.show_settings.get()
                                    && selection.get()
                                        == Some(SelectedItem::Volume {
                                            mount_id: mid_cmp.clone(),
                                            vol_key: vkey_cmp.clone(),
                                        })
                            });
                            let is_tm_vol = computed(move || {
                                let v = vol_sig.get();
                                if types::is_backup_volume_role(&v.role) {
                                    return true;
                                }
                                let key = state::tm_timeline_key(&mid_tm, v.dev.trim());
                                store
                                    .tm_timelines
                                    .with(|m| m.get(&key).is_some_and(|t| t.is_time_machine_volume))
                            });
                            let is_vol_ro = computed(move || {
                                vol_sig.with(|v| v.read_only)
                                    || sig.with(|e| e.read_only || e.active_snapshot.is_some())
                            });
                            view()
                                .w_full()
                                .pl(px(8.0))
                                .pr(px(tokens::SPACE_2))
                                .py(px(5.0))
                                .cursor_pointer()
                                .border_l_1()
                                .border_l_color(move || {
                                    if is_vol_selected.get() {
                                        tokens::accent()
                                    } else {
                                        tokens::border()
                                    }
                                })
                                .bg(move || {
                                    if is_vol_selected.get() {
                                        tokens::selected_fill()
                                    } else {
                                        AdaptiveColor::TRANSPARENT
                                    }
                                })
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(tokens::SPACE_1))
                                .label(move || {
                                    let lang = store.lang.get();
                                    let v = vol_sig.get();
                                    let name = if v.name.trim().is_empty() {
                                        v.dev.clone()
                                    } else {
                                        v.name.clone()
                                    };
                                    let fs = views::detail::format_volume_fs_badge(&v.fs_type);
                                    let mut tags = vec![fs];
                                    if is_tm_vol.get() {
                                        tags.push(
                                            lang.pick("时间机器", "Time Machine").to_owned(),
                                        );
                                    }
                                    if is_vol_ro.get() {
                                        tags.push(lang.pick("只读", "RO").to_owned());
                                    } else {
                                        tags.push(lang.pick("读写", "RW").to_owned());
                                    }
                                    if v.encrypted {
                                        tags.push(lang.pick("已加密", "Encrypted").to_owned());
                                    }
                                    format!("{name} ({})", tags.join(" · "))
                                })
                                .on_press(move || {
                                    store.select_volume(mid_sel_v.clone(), vkey_sel.clone())
                                })
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .min_w_0()
                                        .flex_1()
                                        .overflow_hidden()
                                        .child(dynamic(move || {
                                            wp::wp_icon(if vol_sig.get().encrypted {
                                                IconName::Lock
                                            } else {
                                                IconName::Disk
                                            })
                                            .size(12.0)
                                            .into_element()
                                        }))
                                        .child(
                                            text(move || {
                                                let v = vol_sig.get();
                                                if v.name.trim().is_empty() {
                                                    v.dev
                                                } else {
                                                    v.name
                                                }
                                            })
                                            .text_size(px(12.0))
                                            .number_of_lines(1)
                                            .text_color(move || tokens::foreground()),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .flex_shrink_0()
                                        .child(when(
                                            move || is_tm_vol.get(),
                                            move || {
                                                wp::badge(move || {
                                                    store.lang.get().pick("时间机器", "TM")
                                                })
                                                .small()
                                                .preserve_case(true)
                                                .variant(BadgeVariant::Info)
                                            },
                                        ))
                                        .child(when(
                                            move || is_vol_ro.get(),
                                            move || {
                                                wp::badge(move || {
                                                    store.lang.get().pick("只读", "RO")
                                                })
                                                .small()
                                                .preserve_case(true)
                                                .variant(BadgeVariant::Warning)
                                            },
                                        ))
                                        .child(
                                            text(move || {
                                                views::detail::format_volume_fs_badge(
                                                    &vol_sig.get().fs_type,
                                                )
                                            })
                                            .text_size(px(10.0))
                                            .text_color(move || tokens::subtle())
                                            .flex_shrink_0(),
                                        ),
                                )
                        },
                    ))
            },
        ))
        .into_element()
}

fn sidebar_host_disk_row(
    store: AppStore,
    sig: ReadSignal<HostDiskInfo>,
    selection: Memo<Option<SelectedItem>>,
) -> AnyElement {
    let init = sig.get_untracked();
    let path = init.path.clone();
    let path_sel = path.clone();
    let is_selected = computed(move || {
        !store.show_settings.get()
            && selection.get() == Some(SelectedItem::HostDisk(path_sel.clone()))
    });
    let has_unsupported = computed(move || {
        sig.with(|d| {
            d.unsupported_reason
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        })
    });
    let has_access_denied = computed(move || sig.with(|d| d.access_denied));

    view()
        .w_full()
        .px(px(tokens::SPACE_2))
        .py(px(8.0))
        .cursor_pointer()
        .bg(move || {
            if is_selected.get() {
                tokens::selected_fill()
            } else {
                AdaptiveColor::TRANSPARENT
            }
        })
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || {
            if is_selected.get() {
                tokens::accent()
            } else {
                AdaptiveColor::TRANSPARENT
            }
        })
        .flex_row()
        .items_center()
        .gap(px(tokens::SPACE_2))
        .label(move || {
            let lang = store.lang.get();
            let d = sig.get();
            let title = if d.model.trim().is_empty() {
                d.path.clone()
            } else {
                d.model.clone()
            };
            let size = format_disk_size_decimal(d.size_bytes);
            if let Some(reason) = d
                .unsupported_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let loc = i18n::localize_backend_text(lang, reason);
                format!("{title} ({size} · {loc})")
            } else if d.access_denied {
                let hint = lang.pick("需后台服务权限", "Background service required");
                format!("{title} ({size} · {hint})")
            } else {
                let fs = views::detail::host_disk_fs_summary_lang(&d, lang);
                format!("{title} ({size} · {fs})")
            }
        })
        .on_press(move || store.select_host_disk(path.clone()))
        .child(view().w(px(8.0)).h(px(8.0)).flex_shrink_0().bg(move || {
            if has_unsupported.get() {
                tokens::danger()
            } else if has_access_denied.get() {
                tokens::warning()
            } else if sig.with(|d| d.has_apple_fs) {
                tokens::accent_light()
            } else {
                tokens::dim()
            }
        }))
        .child(
            view()
                .flex_col()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(
                    text(move || {
                        let d = sig.get();
                        if d.model.trim().is_empty() {
                            d.path
                        } else {
                            d.model
                        }
                    })
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .number_of_lines(1)
                    .text_color(move || tokens::foreground()),
                )
                .child(
                    text(move || {
                        let d = sig.get();
                        format!(
                            "{} · {}",
                            format_disk_size_decimal(d.size_bytes),
                            views::detail::host_disk_fs_summary_lang(&d, store.lang.get())
                        )
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .number_of_lines(1)
                    .text_color(move || tokens::subtle()),
                )
                .child(when(
                    move || has_unsupported.get() || has_access_denied.get(),
                    move || {
                        text(move || {
                            let lang = store.lang.get();
                            let d = sig.get();
                            if let Some(reason) = d
                                .unsupported_reason
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                i18n::localize_backend_text(lang, reason)
                            } else {
                                lang.pick("需后台服务权限", "Background service required")
                                    .to_owned()
                            }
                        })
                        .text_size(px(10.0))
                        .number_of_lines(1)
                        .text_color(move || {
                            if has_unsupported.get() {
                                tokens::danger()
                            } else {
                                tokens::warning()
                            }
                        })
                    },
                )),
        )
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::{BackendReply, NativeBackend, clear_native_backend, register_native_backend},
        types::{HotplugPromptEvent, MountedVolumeStatus, WebSessionSnapshot},
    };
    use nsh_core::{Size as Viewport, platform::Os};
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    static TEST_UI_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    thread_local! {
        static TEST_UI_LOCK_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    struct NativeBackendGuard {
        _lock: Option<std::sync::MutexGuard<'static, ()>>,
    }

    impl NativeBackendGuard {
        fn acquire() -> Self {
            let lock = if TEST_UI_LOCK_HELD.with(|c| c.get()) {
                None
            } else {
                let g = TEST_UI_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                TEST_UI_LOCK_HELD.with(|c| c.set(true));
                Some(g)
            };
            Self { _lock: lock }
        }
    }

    impl Drop for NativeBackendGuard {
        fn drop(&mut self) {
            clear_native_backend();
            wp::dismiss_all_toasts();
            if self._lock.is_some() {
                TEST_UI_LOCK_HELD.with(|c| c.set(false));
            }
        }
    }

    struct LockedHeadless {
        app: Headless,
        _guard: Option<NativeBackendGuard>,
    }

    impl std::ops::Deref for LockedHeadless {
        type Target = Headless;
        fn deref(&self) -> &Self::Target {
            &self.app
        }
    }

    impl std::ops::DerefMut for LockedHeadless {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.app
        }
    }

    fn start_headless_with_locale<C: Component>(
        viewport: Viewport<nsh_core::Points>,
        locale_tag: &str,
    ) -> LockedHeadless
    where
        C::Props: Default,
    {
        let guard = if TEST_UI_LOCK_HELD.with(|c| c.get()) {
            None
        } else {
            let g = NativeBackendGuard::acquire();
            clear_native_backend();
            wp::dismiss_all_toasts();
            Some(g)
        };
        let mut config = EngineConfig {
            viewport,
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<C>())
        };
        config.environment.os = Os::Linux;
        let loc = nsh_core::platform::Locale::parse(locale_tag).unwrap();
        config.environment.locale = loc;
        config.environment.locale_settings.languages = nsh_core::platform::Languages::one(loc);
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        LockedHeadless { app, _guard: guard }
    }

    fn start_headless<C: Component>(viewport: Viewport<nsh_core::Points>) -> LockedHeadless
    where
        C::Props: Default,
    {
        start_headless_with_locale::<C>(viewport, "zh-CN")
    }

    fn start_app() -> LockedHeadless {
        let guard = NativeBackendGuard::acquire();
        clear_native_backend();
        wp::dismiss_all_toasts();
        let inner = start_headless::<AnymacfsApp>(Viewport::new(px(1060.0), px(680.0)));
        LockedHeadless {
            app: inner.app,
            _guard: Some(guard),
        }
    }

    #[test]
    fn master_detail_shell_has_no_legacy_appbar_or_accent_bloat() {
        let mut app = start_app();
        app.wait_for("text:AnyMacFS").unwrap();
        app.wait_for("text:外置与 Mac 磁盘").unwrap();
        app.wait_for("text:磁盘镜像").unwrap();
        app.wait_for("text:插入 Mac 移动硬盘，或选择磁盘镜像文件").unwrap();
        app.wait_for("text:默认开启闲置 5 分钟自动释放虚拟机内存").unwrap();
        app.wait_for("text:主题: 跟随系统").unwrap();
        app.wait_for_gone("text:挂载镜像", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone("text:+ 挂载镜像文件", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone(
            "text:ANYMACFS · MACOS 原生文件系统引擎",
            std::time::Duration::from_millis(50),
        )
        .unwrap();
        app.wait_for_gone("text:高级模式", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone("text:切换主题强调色", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone("text:个性化", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone("text:刷新磁盘", std::time::Duration::from_millis(50))
            .unwrap();

        app.press("text:主题: 跟随系统").unwrap();
        app.wait_for("text:主题: 浅色").unwrap();
        app.press("text:主题: 浅色").unwrap();
        app.wait_for("text:主题: 深色").unwrap();
        app.press("text:主题: 深色").unwrap();
        app.wait_for("text:主题: 跟随系统").unwrap();
    }

    #[test]
    fn settings_view_shows_idle_presets_hotplug_and_logs() {
        let mut app = start_app();
        app.press("text:设置与日志").unwrap();
        app.wait_for("text:常驻与内存释放").unwrap();
        app.wait_for("text:无活动超时时间").unwrap();
        app.wait_for("text:1 分钟").unwrap();
        app.wait_for("text:5 分钟 (默认)").unwrap();
        app.wait_for("text:15 分钟").unwrap();
        app.wait_for("text:30 分钟").unwrap();
        app.wait_for("text:不自动释放").unwrap();
        app.wait_for("text:立即释放内存").unwrap();
        app.wait_for("text:热插拔提示").unwrap();
        app.wait_for("text:运行日志").unwrap();
        app.wait_for_gone("text:命令行与 API 说明", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone("text:强调色", std::time::Duration::from_millis(50))
            .unwrap();
        app.press("text:返回").unwrap();
        app.wait_for("text:插入 Mac 移动硬盘，或选择磁盘镜像文件").unwrap();
    }

    #[component]
    fn MountedAndHotplugHarness() -> impl IntoElement {
        wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
        let store = AppStore::create();
        store.connected.set(true);
        store.status.set(WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            recent_hotplug_event: Some(HotplugPromptEvent {
                seq: 1,
                device: "/dev/sdb".to_owned(),
                model: "Samsung T7".to_owned(),
                size_bytes: 1_000_000_000_000,
                has_apple_fs: true,
                fs_summary: "APFS".to_owned(),
                detected_at_ms: 1_700_000_000_000,
            }),
            mounts: vec![MountedDiskEntry {
                mount_id: "m1".to_owned(),
                display_name: "TimeMachine".to_owned(),
                target: "/dev/sda".to_owned(),
                mount_point: "/mnt/anymacfs/m1".to_owned(),
                finder_root: "/TimeMachine".to_owned(),
                phase: SessionPhase::Mounted,
                volumes: vec![MountedVolumeStatus {
                    vol_id: 1,
                    name: "Macintosh HD".to_owned(),
                    dev: "disk4s1".to_owned(),
                    fs_type: "apfs".to_owned(),
                    capacity_bytes: 500_000_000_000,
                    free_bytes: 200_000_000_000,
                    finder_path: Some("/TimeMachine/Macintosh HD".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        store.disks.set(types::DiskListResult {
            disks: vec![HostDiskInfo {
                path: "/dev/nvme0n1".to_owned(),
                model: "System NVMe".to_owned(),
                size_bytes: 512_000_000_000,
                is_system_disk: true,
                ..Default::default()
            }],
            guest_disks: None,
        });
        main_shell(store)
    }

    #[test]
    fn mounted_disk_hotplug_banner_tabs_and_collapsed_system_disk() {
        let mut app = start_headless::<MountedAndHotplugHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:已挂载 1 盘").unwrap();
        app.wait_for("text:检测到新插入移动硬盘: Samsung T7 (1.00 TB · APFS)")
            .unwrap();
        app.wait_for("text:立即挂载").unwrap();
        app.wait_for("text:只读挂载").unwrap();
        app.wait_for("text:Macintosh HD").unwrap();
        app.wait_for_gone("text:系统文件夹", std::time::Duration::from_millis(50))
            .unwrap();
        app.press("text:Macintosh HD >> nth=0").unwrap();
        app.wait_for("text:APFS 快照").unwrap();
        app.wait_for("text:其他非 Mac 磁盘 (1)").unwrap();
        app.wait_for_gone("text:System NVMe", std::time::Duration::from_millis(50))
            .unwrap();

        app.press("text:忽略").unwrap();
        app.wait_for_gone("text:Samsung T7", std::time::Duration::from_millis(100))
            .unwrap();

        app.press("text:其他非 Mac 磁盘 (1)").unwrap();
        app.wait_for("text:System NVMe").unwrap();
        app.press("text:其他非 Mac 磁盘 (1)").unwrap();
        app.wait_for_gone("text:System NVMe", std::time::Duration::from_millis(100))
            .unwrap();
        app.wait_for_gone("text:浏览文件", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone("text:终端", std::time::Duration::from_millis(50))
            .unwrap();
    }

    #[test]
    fn non_apple_usb_gadget_is_hidden_from_mac_disk_list() {
        #[component]
        fn GadgetHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdb".to_owned(),
                    model: "Linux File-Stor Gadget".to_owned(),
                    size_bytes: 16 * 1024 * 1024,
                    removable: true,
                    usb_external: true,
                    read_only: true,
                    mounted_on_host: true,
                    has_apple_fs: false,
                    access_denied: true,
                    partitions: vec![types::HostPartitionInfo {
                        index: 1,
                        name: "L4T-README".to_owned(),
                        fs_type: "FAT16".to_owned(),
                        size_bytes: 16 * 1024 * 1024,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut app = start_headless::<GadgetHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:暂无外置 Mac 磁盘").unwrap();
        app.wait_for("text:其他非 Mac 磁盘 (1)").unwrap();
        app.wait_for_gone(
            "text:Linux File-Stor Gadget",
            std::time::Duration::from_millis(80),
        )
        .unwrap();

        app.press("text:其他非 Mac 磁盘 (1)").unwrap();
        app.wait_for("text:Linux File-Stor Gadget").unwrap();
    }

    #[component]
    fn TrayPopupHarness() -> impl IntoElement {
        wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
        let store = AppStore::create();
        store.connected.set(true);
        store.status.set(WebSessionSnapshot {
            auto_slept: true,
            idle_timeout_secs: 300,
            last_target: Some("/dev/sdb".to_owned()),
            recent_hotplug_event: Some(HotplugPromptEvent {
                seq: 2,
                device: "/dev/sdc".to_owned(),
                model: "SanDisk Extreme".to_owned(),
                size_bytes: 2_000_000_000_000,
                has_apple_fs: true,
                fs_summary: "HFS+".to_owned(),
                detected_at_ms: 1_700_000_000_000,
            }),
            ..Default::default()
        });
        tray::tray_popup_content(store)
    }

    #[test]
    fn tray_popup_renders_sleeping_and_hotplug_controls() {
        let mut app = start_headless::<TrayPopupHarness>(Viewport::new(px(360.0), px(460.0)));
        app.wait_for("text:已休眠 · 内存已释放").unwrap();
        app.wait_for("text:新插入: SanDisk Extreme (2.00 TB)").unwrap();
        app.wait_for("text:主界面").unwrap();
        app.wait_for("text:唤醒").unwrap();
        app.wait_for("text:+ 镜像").unwrap();
        app.wait_for("text:退出").unwrap();
    }

    struct MockBackend {
        called_sleep: Arc<AtomicBool>,
    }

    impl NativeBackend for MockBackend {
        fn request(
            &self,
            method: &str,
            path_and_query: &str,
            _body: Vec<u8>,
        ) -> Result<BackendReply, String> {
            if method == "POST" && path_and_query == "/api/v1/idle/sleep" {
                self.called_sleep.store(true, Ordering::SeqCst);
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"message":"slept"}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query == "/api/v1/status" {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"idle","auto_slept":true,"idle_timeout_secs":300}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query == "/api/v1/disks" {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"disks":[]}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query.starts_with("/api/v1/logs") {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"lines":["INFO ready"]}"#.to_vec(),
                });
            }
            Err(format!("unexpected request: {method} {path_and_query}"))
        }
    }

    #[component]
    fn DirectBackendSleepHarness() -> impl IntoElement {
        wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
        let store = AppStore::create();
        store.connected.set(true);
        store.status.set(WebSessionSnapshot {
            phase: SessionPhase::Mounted,
            idle_timeout_secs: 300,
            mounts: vec![MountedDiskEntry {
                mount_id: "m1".to_owned(),
                display_name: "TimeMachine".to_owned(),
                target: "/dev/sdb".to_owned(),
                mount_point: "/mnt/anymacfs/m1".to_owned(),
                finder_root: "/TimeMachine".to_owned(),
                phase: SessionPhase::Mounted,
                ..Default::default()
            }],
            ..Default::default()
        });
        store.show_settings.set(true);
        main_shell(store)
    }

    #[test]
    fn direct_native_backend_handles_sleep_without_fetch() {
        wp::dismiss_all_toasts();
        let _guard = NativeBackendGuard::acquire();
        let called = Arc::new(AtomicBool::new(false));
        register_native_backend(Arc::new(MockBackend {
            called_sleep: Arc::clone(&called),
        }));
        let mut app = start_headless::<DirectBackendSleepHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:立即释放内存").unwrap();
        app.press("text:立即释放内存").unwrap();
        app.wait_for("text:确认休眠并释放内存？").unwrap();
        app.press("text:确认释放内存").unwrap();
        app.wait_for("text:slept").unwrap();
        assert!(called.load(Ordering::SeqCst), "expected POST /api/v1/idle/sleep via NativeBackend");
    }

    struct StatefulUiBackend {
        force_unmount_called: Arc<AtomicBool>,
        sleep_busy: bool,
    }

    impl NativeBackend for StatefulUiBackend {
        fn request(
            &self,
            method: &str,
            path_and_query: &str,
            body: Vec<u8>,
        ) -> Result<BackendReply, String> {
            if method == "GET" && path_and_query == "/api/v1/status" {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"mounted","idle_timeout_secs":300,"mounts":[{"mount_id":"m1","display_name":"MacDisk","target":"/dev/sdb","mount_point":"/mnt/m1","finder_root":"/MacDisk","phase":"mounted","volumes":[{"vol_id":1,"name":"Data","dev":"disk4s1","fs_type":"apfs","capacity_bytes":1000,"free_bytes":500,"finder_path":"/MacDisk/Data"}]}]}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query == "/api/v1/disks" {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"disks":[]}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query.starts_with("/api/v1/snapshots") {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"dev_id":"disk4s1","snapshots":[]}"#.to_vec(),
                });
            }
            if method == "POST" && path_and_query == "/api/v1/idle/sleep" {
                if self.sleep_busy {
                    return Ok(BackendReply {
                        status: 409,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":false,"error":"mount_busy","message":"busy by test","busy_processes":[{"pid":4242,"comm":"cat","kind":"fd","user":"xxnuo"}]}"#.to_vec(),
                    });
                }
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"message":"slept"}"#.to_vec(),
                });
            }
            if method == "POST" && path_and_query == "/api/v1/unmount" {
                let json: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or_default();
                if json.get("force").and_then(|v| v.as_bool()) == Some(true) {
                    self.force_unmount_called.store(true, Ordering::SeqCst);
                }
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"message":"ejected"}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query.starts_with("/api/v1/logs") {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"lines":["INFO ready"]}"#.to_vec(),
                });
            }
            Err(format!("unexpected: {method} {path_and_query}"))
        }
    }

    #[test]
    fn polling_updates_preserve_snapshots_panel() {
        let status_hit = Arc::new(AtomicBool::new(false));
        let status_hit_clone = Arc::clone(&status_hit);
        struct PollingMockBackend {
            status_body: Arc<std::sync::Mutex<Vec<u8>>>,
            status_hit: Arc<AtomicBool>,
        }
        impl NativeBackend for PollingMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "GET" && path_and_query == "/api/v1/status" {
                    self.status_hit.store(true, Ordering::SeqCst);
                    let body = self.status_body.lock().unwrap().clone();
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body,
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/disks" {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"disks":[]}"#.to_vec(),
                    });
                }
                if method == "GET" && path_and_query.starts_with("/api/v1/snapshots") {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"dev_id":"disk4s1","snapshots":[]}"#.to_vec(),
                    });
                }
                Err(format!("unexpected: {method} {path_and_query}"))
            }
        }

        let make_status_json = |ops: u64, free: u64| -> Vec<u8> {
            serde_json::to_vec(&serde_json::json!({
                "phase": "mounted",
                "idle_timeout_secs": 300,
                "mounts": [
                    {
                        "mount_id": "m1",
                        "display_name": "MacDisk",
                        "target": "/dev/sdb",
                        "mount_point": "/mnt/m1",
                        "finder_root": "/MacDisk",
                        "phase": "mounted",
                        "stats": { "ops_total": ops, "read_bytes": ops * 1024, "write_bytes": 0 },
                        "volumes": [{
                            "vol_id": 1,
                            "name": "Data",
                            "dev": "disk4s1",
                            "fs_type": "apfs",
                            "capacity_bytes": 1000,
                            "free_bytes": free,
                            "finder_path": "/MacDisk/Data"
                        }]
                    },
                    {
                        "mount_id": "m2",
                        "display_name": "MacDisk2",
                        "target": "/dev/sdc",
                        "mount_point": "/mnt/m2",
                        "finder_root": "/MacDisk2",
                        "phase": "mounted"
                    }
                ]
            }))
            .unwrap()
        };

        let _guard = NativeBackendGuard::acquire();
        let status_body = Arc::new(std::sync::Mutex::new(make_status_json(0, 500)));
        register_native_backend(Arc::new(PollingMockBackend {
            status_body: Arc::clone(&status_body),
            status_hit: status_hit_clone,
        }));

        #[component]
        fn StabilityHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                idle_timeout_secs: 300,
                mounts: vec![
                    MountedDiskEntry {
                        mount_id: "m1".to_owned(),
                        display_name: "MacDisk".to_owned(),
                        target: "/dev/sdb".to_owned(),
                        mount_point: "/mnt/m1".to_owned(),
                        finder_root: "/MacDisk".to_owned(),
                        phase: SessionPhase::Mounted,
                        volumes: vec![MountedVolumeStatus {
                            vol_id: 1,
                            name: "Data".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            capacity_bytes: 1000,
                            free_bytes: 500,
                            finder_path: Some("/MacDisk/Data".to_owned()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    MountedDiskEntry {
                        mount_id: "m2".to_owned(),
                        display_name: "MacDisk2".to_owned(),
                        target: "/dev/sdc".to_owned(),
                        mount_point: "/mnt/m2".to_owned(),
                        finder_root: "/MacDisk2".to_owned(),
                        phase: SessionPhase::Mounted,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            });
            store.start_polling();
            main_shell(store)
        }

        let mut app = start_headless::<StabilityHarness>(Viewport::new(px(1060.0), px(680.0)));

        // Select Data volume from sidebar tree, expand APFS snapshots and trigger refreshes; panel must stay expanded.
        app.press("text:Data >> nth=0").unwrap();
        app.wait_for("text:APFS 快照").unwrap();
        app.press("text:APFS 快照").unwrap();
        app.wait_for("text:收起 APFS 快照").unwrap();
        for i in 1..=3u64 {
            *status_body.lock().unwrap() = make_status_json(i * 10, 500 - i);
            app.press("text:刷新 >> nth=0").unwrap();
            app.wait_for(&format!("text:已用 {} B / 1000 B", 500 + i))
                .unwrap();
            app.wait_for(&format!("text:可用 {} B", 500 - i)).unwrap();
        }
        app.wait_for("text:收起 APFS 快照").unwrap();
    }

    #[test]
    fn sleep_busy_dialog_and_access_denied_banner_work() {
        wp::dismiss_all_toasts();
        let _guard = NativeBackendGuard::acquire();
        let force_unmount = Arc::new(AtomicBool::new(false));
        register_native_backend(Arc::new(StatefulUiBackend {
            force_unmount_called: Arc::clone(&force_unmount),
            sleep_busy: true,
        }));

        #[component]
        fn BusyAndPrivHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                idle_timeout_secs: 300,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "MacDisk".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/m1".to_owned(),
                    finder_root: "/MacDisk".to_owned(),
                    phase: SessionPhase::Mounted,
                    ..Default::default()
                }],
                ..Default::default()
            });
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdc".to_owned(),
                    model: "USB SSD".to_owned(),
                    size_bytes: 500_000_000_000,
                    usb_external: true,
                    has_apple_fs: true,
                    access_denied: true,
                    partitions: vec![types::HostPartitionInfo {
                        index: 1,
                        name: "EFI".to_owned(),
                        fs_type: "EFI".to_owned(),
                        ..Default::default()
                    }, types::HostPartitionInfo {
                        index: 2,
                        name: "MacData".to_owned(),
                        fs_type: "APFS".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut app =
            start_headless::<BusyAndPrivHarness>(Viewport::new(px(1060.0), px(680.0)));
        // Host disk summary prioritizes APFS ahead of EFI.
        app.wait_for("text:500.0 GB · APFS / EFI").unwrap();
        app.press("text:USB SSD").unwrap();
        app.wait_for("text:复制服务启动命令").unwrap();

        // Trigger sleep -> confirm -> returns 409 mount_busy -> busy modal -> force unmount -> confirm.
        app.press("text:设置与日志").unwrap();
        app.wait_for("text:立即释放内存").unwrap();
        app.press("text:立即释放内存").unwrap();
        app.wait_for("text:确认休眠并释放内存？").unwrap();
        app.press("text:确认释放内存").unwrap();
        app.wait_for("text:硬盘正被程序占用").unwrap();
        app.wait_for("text:4242").unwrap();
        app.press("text:强制弹出").unwrap();
        app.wait_for("text:确认强制弹出？").unwrap();
        app.press("text:仍然强制弹出").unwrap();
        app.wait_for("text:ejected").unwrap();
        assert!(force_unmount.load(Ordering::SeqCst));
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

    #[test]
    fn backend_startup_minimized_and_quit_hook_work() {
        backend::set_startup_minimized(true);
        assert!(backend::startup_minimized());
        backend::set_startup_minimized(false);
        assert!(!backend::startup_minimized());

        let ran = Arc::new(AtomicBool::new(false));
        let ran_bg = Arc::clone(&ran);
        backend::set_quit_hook(move || ran_bg.store(true, Ordering::SeqCst));
        backend::run_quit_hook();
        assert!(ran.load(Ordering::SeqCst));
    }

    #[test]
    fn helpers_for_images_and_settings() {
        for path in [
            "/home/user/mac.dmg",
            "/data/disk.img",
            "/data/disk.qcow2",
            "/data/disk.raw",
            "/data/disk.bin",
            "/data/disk.dd",
            "/data/disk.vmdk",
            "/data/disk.vhdx",
            "/data/disk.vhd",
            "/data/disc.iso",
            "/data/disc.cdr",
            "/dev/fake.dmg",
            "/dev/fake.img",
            "/dev/fake.qcow2",
            "/dev/fake.raw",
            "/dev/fake.bin",
            "/dev/fake.dd",
            "/dev/fake.vmdk",
            "/dev/fake.vhdx",
            "/dev/fake.vhd",
            "/dev/fake.iso",
            "/dev/fake.cdr",
            "/dev/FAKE.VHDX",
        ] {
            assert!(state::is_image_target(path), "expected image target: {path}");
        }
        assert!(!state::is_image_target("/dev/sdb"));
        assert!(!state::is_image_target("/dev/nvme0n1"));
        assert!(!state::is_image_target("/dev/disk.vdi"));
        assert!(!state::is_image_target(r"\\.\PhysicalDrive0"));
        assert!(!state::is_image_target(r"\\?\PhysicalDrive1"));
        assert!(!state::is_image_target(r"\\.\Harddisk2"));
        assert!(!state::is_image_target(r"\\?\HarddiskVolume1"));
        assert!(state::is_image_target(r"C:\Users\demo\macos-disk.dmg"));
        assert!(!state::is_image_target(""));

        assert!(state::is_readonly_image_extension("/data/app.dmg"));
        assert!(state::is_readonly_image_extension("/data/DISC.ISO"));
        assert!(state::is_readonly_image_extension("/data/master.cdr"));
        assert!(!state::is_readonly_image_extension("/data/disk.qcow2"));
        assert!(!state::is_readonly_image_extension("/data/disk.vmdk"));
        assert!(!state::is_readonly_image_extension("/data/disk.vhdx"));
        assert!(!state::is_readonly_image_extension("/data/disk.vhd"));

        assert_eq!(views::detail::format_volume_fs_badge("apfs"), "APFS");
        assert_eq!(views::detail::format_volume_fs_badge("hfs"), "HFS+");
        assert_eq!(views::detail::format_volume_fs_badge("hfsplus"), "HFS+");
        assert_eq!(views::detail::format_volume_fs_badge("exfat"), "exFAT");
        assert_eq!(views::detail::format_volume_fs_badge("msdos"), "FAT32");
        assert_eq!(views::detail::format_volume_fs_badge("fat32"), "FAT32");
        assert_eq!(views::detail::format_volume_fs_badge("fat16"), "FAT16");
        assert_eq!(views::detail::format_volume_fs_badge("ntfs"), "NTFS");
        assert_eq!(views::detail::format_volume_fs_badge("cd9660"), "ISO9660");
        assert_eq!(views::detail::format_volume_fs_badge("udf"), "UDF");

        assert_eq!(views::settings::idle_label(0), "不自动释放");
        assert_eq!(views::settings::idle_label(300), "5 分钟");
        assert_eq!(views::settings::idle_label(90), "90 秒");
        let lines = vec!["INFO ok".to_owned(), "WARN busy".to_owned()];
        assert_eq!(views::settings::filter_logs(&lines, "BUSY").len(), 1);
        assert_eq!(views::settings::filter_logs(&lines, "  ").len(), 2);
    }

    #[test]
    fn format_badges_readonly_lock_and_unsupported_reason_render() {
        struct NoMountBackend {
            mount_called: Arc<AtomicBool>,
        }
        impl NativeBackend for NoMountBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/mount" {
                    self.mount_called.store(true, Ordering::SeqCst);
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"disks":[]}"#.to_vec(),
                })
            }
        }

        let _guard = NativeBackendGuard::acquire();
        let mount_called = Arc::new(AtomicBool::new(false));
        register_native_backend(Arc::new(NoMountBackend {
            mount_called: Arc::clone(&mount_called),
        }));

        #[component]
        fn FormatsHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                state: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m-disc".to_owned(),
                    display_name: "OpticalDiscs".to_owned(),
                    target: "/images/disc.iso".to_owned(),
                    mount_point: "/mnt/m-disc".to_owned(),
                    finder_root: "/OpticalDiscs".to_owned(),
                    phase: SessionPhase::Mounted,
                    read_only: true,
                    volumes: vec![
                        MountedVolumeStatus {
                            vol_id: 1,
                            name: "IsoVol".to_owned(),
                            dev: "disk4".to_owned(),
                            fs_type: "cd9660".to_owned(),
                            read_only: true,
                            capacity_bytes: 700_000_000,
                            free_bytes: 0,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 2,
                            name: "UdfVol".to_owned(),
                            dev: "disk5".to_owned(),
                            fs_type: "udf".to_owned(),
                            read_only: true,
                            capacity_bytes: 4_700_000_000,
                            free_bytes: 0,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            });
            store.disks.set(types::DiskListResult {
                disks: vec![
                    HostDiskInfo {
                        path: "/images/stream.vmdk".to_owned(),
                        kind: "vmdk".to_owned(),
                        model: "Stream VMDK".to_owned(),
                        size_bytes: 2_000_000_000,
                        has_apple_fs: true,
                        format_label: Some("VMDK".to_owned()),
                        format_detail: Some("streamOptimized".to_owned()),
                        format_read_only: true,
                        ..Default::default()
                    },
                    HostDiskInfo {
                        path: "/images/data.vhdx".to_owned(),
                        kind: "vhdx".to_owned(),
                        model: "Data VHDX".to_owned(),
                        size_bytes: 4_000_000_000,
                        has_apple_fs: true,
                        format_label: Some("VHDX".to_owned()),
                        format_detail: Some("Hyper-V".to_owned()),
                        format_read_only: false,
                        ..Default::default()
                    },
                    HostDiskInfo {
                        path: "/images/legacy.vdi".to_owned(),
                        kind: "vdi".to_owned(),
                        model: "Legacy VDI".to_owned(),
                        size_bytes: 1_000_000_000,
                        has_apple_fs: true,
                        format_label: Some("VDI".to_owned()),
                        format_read_only: true,
                        unsupported_reason: Some("静态 QEMU 未编译 vdi 驱动".to_owned()),
                        ..Default::default()
                    },
                ],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut app = start_headless::<FormatsHarness>(Viewport::new(px(1060.0), px(680.0)));

        // Mounted optical volume badges.
        app.wait_for("text:ISO9660").unwrap();
        app.wait_for("text:UDF").unwrap();

        // StreamOptimized VMDK: format badge + readonly lock notice.
        app.press("text:Stream VMDK").unwrap();
        app.wait_for("text:VMDK").unwrap();
        app.wait_for("text:格式只读").unwrap();
        app.wait_for("text:该格式仅支持只读挂载（streamOptimized），已锁定为只读模式。")
            .unwrap();

        // VHDX: format badge, no readonly lock notice.
        app.press("text:Data VHDX").unwrap();
        app.wait_for("text:VHDX").unwrap();
        app.wait_for_gone("text:格式只读", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for_gone(
            "text:该格式仅支持只读挂载",
            std::time::Duration::from_millis(50),
        )
        .unwrap();

        // Unsupported VDI: danger badge + alert bar + mount button disabled.
        app.press("text:Legacy VDI").unwrap();
        app.wait_for("text:VDI").unwrap();
        app.wait_for("text:暂不支持").unwrap();
        app.wait_for("text:暂不支持挂载此格式").unwrap();
        app.wait_for("text:静态 QEMU 未编译 vdi 驱动").unwrap();
        let _ = app.press("text:挂载硬盘");
        let _ = app.settle();
        assert!(
            !mount_called.load(Ordering::SeqCst),
            "unsupported format must block mount requests"
        );

        // Image mount modal copy covers new formats and caveats (section is auto-expanded for mounted image).
        app.on_open_dialog(vec![std::path::PathBuf::from("/images/disc.iso")])
            .unwrap();
        app.wait_for("text:磁盘镜像 (1)").unwrap();
        app.wait_for("text:+ 挂载镜像文件").unwrap();
        app.press("text:+ 挂载镜像文件").unwrap();
        app.wait_for("text:挂载磁盘镜像").unwrap();
        let texts = app.screen().texts();
        assert!(
            texts.iter().any(|t| t.contains(".vmdk")
                && t.contains(".vhdx")
                && t.contains(".vhd")
                && t.contains(".iso")
                && t.contains(".cdr")
                && t.contains("VDI")),
            "image modal copy missing new formats, got {texts:?}"
        );
    }

    #[test]
    fn host_mount_conflict_dialog_prompts_and_retries_with_auto_unmount() {
        struct ConflictMockBackend {
            mount_flags: Arc<std::sync::Mutex<Vec<bool>>>,
        }
        impl NativeBackend for ConflictMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/mount" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let flag = j
                        .get("auto_unmount_host_conflicts")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let call_idx = {
                        let mut v = self.mount_flags.lock().unwrap();
                        v.push(flag);
                        v.len()
                    };
                    if call_idx == 1 {
                        return Ok(BackendReply {
                            status: 409,
                            content_type: "application/json".to_owned(),
                            body: serde_json::to_vec(&serde_json::json!({
                                "ok": false,
                                "error": "host_mount_conflict",
                                "message": "检测到关联分区已挂载，需确认后安全卸载",
                                "can_auto_unmount": true,
                                "blocked_reason": null,
                                "host_conflicts": [{
                                    "source": "/dev/sdb2",
                                    "mount_point": "/run/media/xxnuo/UNIXNU_XFER",
                                    "fstype": "exfat",
                                    "read_only": false
                                }]
                            }))
                            .unwrap(),
                        });
                    }
                    if call_idx == 2 {
                        return Ok(BackendReply {
                            status: 409,
                            content_type: "application/json".to_owned(),
                            body: serde_json::to_vec(&serde_json::json!({
                                "ok": false,
                                "error": "mount_busy",
                                "message": "冲突分区正被 thunar 占用",
                                "busy_processes": [{
                                    "pid": 8888,
                                    "comm": "thunar",
                                    "kind": "cwd"
                                }]
                            }))
                            .unwrap(),
                        });
                    }
                    return Ok(BackendReply {
                        status: 202,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&serde_json::json!({
                            "ok": true,
                            "mount_id": "m-ok",
                            "state": "booting",
                            "message": "ok"
                        }))
                        .unwrap(),
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/status" {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"phase":"idle","state":"idle","mounts":[]}"#.to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"disks":[]}"#.to_vec(),
                })
            }
        }

        let _guard = NativeBackendGuard::acquire();
        let flags = Arc::new(std::sync::Mutex::new(Vec::new()));
        register_native_backend(Arc::new(ConflictMockBackend {
            mount_flags: Arc::clone(&flags),
        }));

        #[component]
        fn ConflictHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdb".to_owned(),
                    model: "Dual SSD".to_owned(),
                    size_bytes: 500_000_000_000,
                    usb_external: true,
                    has_apple_fs: true,
                    mounted_on_host: true,
                    ..Default::default()
                }],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut app = start_headless::<ConflictHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.press("text:挂载硬盘").unwrap();
        app.wait_for("text:发现宿主机已挂载分区").unwrap();
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("/run/media/xxnuo/UNIXNU_XFER")),
            "expected conflict mountpoint on screen, got {:?}",
            app.screen().texts()
        );
        app.wait_for("text:确认卸载并挂载").unwrap();
        app.press("text:确认卸载并挂载").unwrap();
        app.wait_for("text:冲突分区正被程序占用").unwrap();
        app.wait_for("text:重试卸载并挂载").unwrap();
        assert!(
            !app.screen().texts().iter().any(|t| t.contains("强制弹出")),
            "mount conflict busy dialog must not show 强制弹出, screen={:?}",
            app.screen().texts()
        );
        app.press("text:重试卸载并挂载").unwrap();
        app.wait_for("text:ok").unwrap();
        assert_eq!(*flags.lock().unwrap(), vec![false, true, true]);
    }

    #[test]
    fn locked_mount_supports_cancel_and_skip_to_unencrypted_volumes() {
        struct LockedMockBackend {
            unlock_bodies: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
            unmount_called: Arc<AtomicBool>,
            phase: Arc<std::sync::Mutex<&'static str>>,
        }
        impl NativeBackend for LockedMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/unlock" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    self.unlock_bodies.lock().unwrap().push(j);
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&serde_json::json!({
                            "ok": true,
                            "unlocked": true,
                            "skipped": true,
                            "device": "",
                            "message": "已跳过加密卷，正在挂载未加密卷"
                        }))
                        .unwrap(),
                    });
                }
                if method == "POST" && path_and_query == "/api/v1/unmount" {
                    self.unmount_called.store(true, Ordering::SeqCst);
                    *self.phase.lock().unwrap() = "idle";
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&serde_json::json!({
                            "ok": true,
                            "state": "idle",
                            "message": "已取消挂载",
                            "warnings": []
                        }))
                        .unwrap(),
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/status" {
                    let p = *self.phase.lock().unwrap();
                    let body = if p == "idle" {
                        serde_json::json!({
                            "phase": "idle",
                            "state": "idle",
                            "mounts": []
                        })
                    } else {
                        serde_json::json!({
                            "phase": "locked",
                            "state": "locked",
                            "mounts": [{
                                "mount_id": "m-lock",
                                "display_name": "MixedSSD",
                                "target": "/dev/sdb",
                                "phase": "locked",
                                "locked_devices": ["disk5s1"],
                                "volumes": [
                                    {
                                        "name": "VaultVol",
                                        "dev": "disk5s1",
                                        "fs_type": "apfs",
                                        "encrypted": true,
                                        "locked": true
                                    },
                                    {
                                        "name": "PlainVol",
                                        "dev": "disk4s1",
                                        "fs_type": "apfs",
                                        "encrypted": false,
                                        "locked": false
                                    }
                                ]
                            }]
                        })
                    };
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&body).unwrap(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"disks":[]}"#.to_vec(),
                })
            }
        }

        let _guard = NativeBackendGuard::acquire();
        let unlock_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let unmount_called = Arc::new(AtomicBool::new(false));
        let phase = Arc::new(std::sync::Mutex::new("locked"));
        register_native_backend(Arc::new(LockedMockBackend {
            unlock_bodies: Arc::clone(&unlock_bodies),
            unmount_called: Arc::clone(&unmount_called),
            phase: Arc::clone(&phase),
        }));

        #[component]
        fn LockedHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Locked,
                state: SessionPhase::Locked,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m-lock".to_owned(),
                    display_name: "MixedSSD".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    phase: SessionPhase::Locked,
                    locked_devices: vec!["disk5s1".to_owned()],
                    volumes: vec![
                        MountedVolumeStatus {
                            name: "VaultVol".to_owned(),
                            dev: "disk5s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            encrypted: true,
                            locked: true,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            name: "PlainVol".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            encrypted: false,
                            locked: false,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            });
            main_shell(store)
        }

        wp::dismiss_all_toasts();
        let mut app = start_headless::<LockedHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:硬盘已加密，请输入密码").unwrap();
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("FileVault")),
            "locked screen must use plain wording without FileVault jargon, got {:?}",
            app.screen().texts()
        );
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("PlainVol")),
            "expected PlainVol listed on screen, got {:?}",
            app.screen().texts()
        );
        app.wait_for("text:跳过加密分区").unwrap();
        app.wait_for("text:取消连接").unwrap();

        app.press("text:跳过加密分区").unwrap();
        app.wait_for("text:已跳过加密卷，正在挂载未加密卷").unwrap();
        {
            let calls = unlock_bodies.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].get("skip_locked").and_then(|v| v.as_bool()), Some(true));
            assert_eq!(calls[0].get("mount_id").and_then(|v| v.as_str()), Some("m-lock"));
        }

        app.press("text:取消连接").unwrap();
        app.wait_for("text:确认取消连接？").unwrap();
        app.press("text:确认取消").unwrap();
        app.wait_for("text:已取消挂载").unwrap();
        assert!(unmount_called.load(Ordering::SeqCst));
    }

    #[test]
    fn multi_volume_cards_show_subpaths_fs_badges_and_long_sidebar_name() {
        #[component]
        fn MultiVolHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                state: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "NVME USB 3.2 Very Long External Disk Name For Truncation Check"
                        .to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/MacSSD".to_owned(),
                    finder_root: "/MacSSD".to_owned(),
                    phase: SessionPhase::Mounted,
                    volumes: vec![
                        MountedVolumeStatus {
                            vol_id: 1,
                            name: "APFS_PLAIN".to_owned(),
                            dev: "disk5s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            mount_point: Some("/mnt/MacSSD/APFS_PLAIN".to_owned()),
                            mount_subpath: "/APFS_PLAIN".to_owned(),
                            finder_path: Some("/MacSSD/APFS_PLAIN".to_owned()),
                            capacity_bytes: 100_000,
                            free_bytes: 50_000,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 2,
                            name: "UNIXNU_XFER".to_owned(),
                            dev: "disk4s2".to_owned(),
                            fs_type: "exfat".to_owned(),
                            mount_point: Some("/mnt/MacSSD/UNIXNU_XFER".to_owned()),
                            mount_subpath: "/UNIXNU_XFER".to_owned(),
                            finder_path: Some("/MacSSD/UNIXNU_XFER".to_owned()),
                            capacity_bytes: 100_000,
                            free_bytes: 80_000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            });
            main_shell(store)
        }

        let mut app = start_headless::<MultiVolHarness>(Viewport::new(px(1060.0), px(680.0)));
        // Disk overview shows segmented storage summary, compact volume list, NO 系统文件夹 button, NO VIRTIO-BLK.
        app.wait_for("text:存储空间").unwrap();
        app.wait_for("text:APFS_PLAIN").unwrap();
        app.wait_for("text:UNIXNU_XFER").unwrap();
        app.wait_for_gone("text:系统文件夹", std::time::Duration::from_millis(50))
            .unwrap();
        let overview_texts = app.screen().texts();
        assert!(
            overview_texts.iter().any(|t| t.eq_ignore_ascii_case("exFAT")),
            "missing exFAT badge, got {overview_texts:?}"
        );
        assert!(
            overview_texts.iter().any(|t| *t == "弹出"),
            "missing eject button on long-named sidebar row, got {overview_texts:?}"
        );
        assert!(
            overview_texts.iter().any(|t| t.contains("2 个分区")),
            "missing partition count summary, got {overview_texts:?}"
        );
        assert!(
            !overview_texts.iter().any(|t| t.contains("VIRTIO")),
            "overview subtitle must hide VIRTIO bus jargon, got {overview_texts:?}"
        );

        // Clicking indented sidebar volume opens single-volume detail with exact path and 打开文件夹.
        app.press("text:APFS_PLAIN >> nth=0").unwrap();
        app.wait_for("text:打开文件夹").unwrap();
        app.wait_for("text:APFS 快照").unwrap();
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| *t == "/mnt/MacSSD/APFS_PLAIN"),
            "missing APFS subpath, got {:?}",
            app.screen().texts()
        );

        app.press("text:UNIXNU_XFER >> nth=0").unwrap();
        app.wait_for_gone("text:APFS 快照", std::time::Duration::from_millis(50))
            .unwrap();
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| *t == "/mnt/MacSSD/UNIXNU_XFER"),
            "missing exFAT subpath, got {:?}",
            app.screen().texts()
        );
    }

    #[test]
    fn idle_status_polling_skips_disks_until_topology_or_mount_changes() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct DiskPollMockBackend {
            status_hits: Arc<AtomicU64>,
            disk_hits: Arc<AtomicU64>,
            topo_seq: Arc<AtomicU64>,
            phase_str: Arc<std::sync::Mutex<String>>,
        }

        impl NativeBackend for DiskPollMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "GET" && path_and_query == "/api/v1/status" {
                    self.status_hits.fetch_add(1, Ordering::SeqCst);
                    let seq = self.topo_seq.load(Ordering::SeqCst);
                    let ph = self.phase_str.lock().unwrap().clone();
                    let body = serde_json::json!({
                        "state": ph,
                        "phase": ph,
                        "disk_topology_seq": seq,
                        "mounts": if ph == "mounted" {
                            serde_json::json!([{
                                "mount_id": "m-1",
                                "target": "/dev/sdb",
                                "mount_point": "/mnt/mac",
                                "phase": "mounted",
                                "volumes": []
                            }])
                        } else {
                            serde_json::json!([])
                        },
                        "volumes": [],
                        "stats": { "read_bytes": 0, "write_bytes": 0, "ops_total": 0 }
                    });
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&body).unwrap(),
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/disks" {
                    self.disk_hits.fetch_add(1, Ordering::SeqCst);
                    let body = serde_json::json!({ "disks": [], "guest_disks": null });
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&body).unwrap(),
                    });
                }
                Ok(BackendReply {
                    status: 404,
                    content_type: "application/json".to_owned(),
                    body: br#"{"error":"not_found"}"#.to_vec(),
                })
            }
        }

        let status_hits = Arc::new(AtomicU64::new(0));
        let disk_hits = Arc::new(AtomicU64::new(0));
        let topo_seq = Arc::new(AtomicU64::new(0));
        let phase_str = Arc::new(std::sync::Mutex::new("idle".to_owned()));

        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(DiskPollMockBackend {
            status_hits: Arc::clone(&status_hits),
            disk_hits: Arc::clone(&disk_hits),
            topo_seq: Arc::clone(&topo_seq),
            phase_str: Arc::clone(&phase_str),
        }));

        #[component]
        fn DiskPollHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.start_polling();
            main_shell(store)
        }

        let mut app = start_headless::<DiskPollHarness>(Viewport::new(px(1060.0), px(680.0)));
        let init_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (status_hits.load(Ordering::SeqCst) < 1 || disk_hits.load(Ordering::SeqCst) < 1)
            && std::time::Instant::now() < init_deadline
        {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert_eq!(disk_hits.load(Ordering::SeqCst), 1);

        // Advance manual clock through two idle poll ticks (2.5s each): disks must NOT be re-fetched.
        for expected in 2..=3u64 {
            app.fast_forward(std::time::Duration::from_millis(2600))
                .unwrap();
            let tick_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while status_hits.load(Ordering::SeqCst) < expected
                && std::time::Instant::now() < tick_deadline
            {
                let _ = app.settle();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        let got_status = status_hits.load(Ordering::SeqCst);
        let got_disks = disk_hits.load(Ordering::SeqCst);
        assert!(
            got_status >= 3,
            "expected >=3 status hits after 2 manual-clock ticks, got status={got_status}, disks={got_disks}"
        );
        assert_eq!(
            got_disks, 1,
            "idle polling must not re-fetch /api/v1/disks when topology is unchanged"
        );

        // Advance disk_topology_seq: next poll must fetch disks exactly once.
        topo_seq.store(1, Ordering::SeqCst);
        let prev_status = status_hits.load(Ordering::SeqCst);
        app.fast_forward(std::time::Duration::from_millis(2600))
            .unwrap();
        let topo_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (status_hits.load(Ordering::SeqCst) <= prev_status
            || disk_hits.load(Ordering::SeqCst) < 2)
            && std::time::Instant::now() < topo_deadline
        {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(disk_hits.load(Ordering::SeqCst), 2);
        // Let start_polling() finish unwinding fetch_disks_only() and re-arm the next timer
        // before advancing the manual clock.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let _ = app.settle();

        // Change mount phase: next poll must fetch disks once more.
        *phase_str.lock().unwrap() = "mounted".to_owned();
        let prev_status = status_hits.load(Ordering::SeqCst);
        app.fast_forward(std::time::Duration::from_millis(2600))
            .unwrap();
        let mount_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while (status_hits.load(Ordering::SeqCst) <= prev_status
            || disk_hits.load(Ordering::SeqCst) < 3)
            && std::time::Instant::now() < mount_deadline
        {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(disk_hits.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn sidebar_resource_panel_renders_cpu_memory_io_and_vm_state() {
        assert_eq!(format_io_rate(0), "0 B/s");
        assert_eq!(format_io_rate(512), "512 B/s");
        assert_eq!(format_io_rate(4300), "4.2 KiB/s");
        assert_eq!(format_io_rate(512 * 1024), "512 KiB/s");
        assert_eq!(format_io_rate(12_997_632), "12.4 MiB/s");
        assert_eq!(format_io_rate(294 * 1024 * 1024), "294 MiB/s");
        assert_eq!(format_io_rate(6_227_702_579), "5.8 GiB/s");

        let _guard = NativeBackendGuard::acquire();
        let vm_running = Arc::new(AtomicBool::new(true));
        struct ResourceMockBackend {
            vm_running: Arc<AtomicBool>,
        }
        impl NativeBackend for ResourceMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "GET" && path_and_query == "/api/v1/status" {
                    let body = if self.vm_running.load(Ordering::SeqCst) {
                        br#"{"phase":"mounted","idle_timeout_secs":300,"resources":{"cpu_pct_x10":125,"memory_rss_bytes":1207959552,"memory_total_bytes":17179869184,"io_read_bytes_per_sec":308281344,"io_write_bytes_per_sec":0,"process_count":3,"vm_running":true}}"#.to_vec()
                    } else {
                        br#"{"phase":"idle","idle_timeout_secs":300,"resources":{"cpu_pct_x10":2,"memory_rss_bytes":50331648,"memory_total_bytes":17179869184,"io_read_bytes_per_sec":0,"io_write_bytes_per_sec":0,"process_count":2,"vm_running":false}}"#.to_vec()
                    };
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body,
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/disks" {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"disks":[]}"#.to_vec(),
                    });
                }
                Err(format!("unexpected: {method} {path_and_query}"))
            }
        }
        register_native_backend(Arc::new(ResourceMockBackend {
            vm_running: Arc::clone(&vm_running),
        }));

        #[component]
        fn ResourceHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.start_polling();
            main_shell(store)
        }

        let mut app = start_headless::<ResourceHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:资源占用").unwrap();
        app.wait_for("text:macOS 驱动运行中").unwrap();
        app.wait_for("text:12.5%").unwrap();
        app.wait_for("text:1.12 GiB").unwrap();
        app.wait_for("text:R 294 MiB/s · W 0 B/s").unwrap();

        vm_running.store(false, Ordering::SeqCst);
        app.press("text:刷新 >> nth=0").unwrap();
        app.wait_for("text:待机").unwrap();
        app.wait_for("text:0.2%").unwrap();
        app.wait_for("text:48.0 MiB").unwrap();
        app.wait_for("text:R 0 B/s · W 0 B/s").unwrap();
    }

    #[test]
    fn sidebar_images_section_is_collapsible_and_auto_expands_with_mounted_image() {
        let mut app = start_app();
        app.wait_for_gone("text:挂载镜像", std::time::Duration::from_millis(50))
            .unwrap();
        app.wait_for("text:磁盘镜像").unwrap();
        app.wait_for_gone("text:+ 挂载镜像文件", std::time::Duration::from_millis(50))
            .unwrap();

        app.press("text:磁盘镜像").unwrap();
        app.wait_for("text:+ 挂载镜像文件").unwrap();
        app.press("text:磁盘镜像").unwrap();
        app.wait_for_gone("text:+ 挂载镜像文件", std::time::Duration::from_millis(100))
            .unwrap();

        // Web environment opens image mount modal directly without native file picker.
        let mut web_config = EngineConfig {
            viewport: Viewport::new(px(1060.0), px(680.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<AnymacfsApp>())
        };
        web_config.environment.os = Os::Web;
        let zh = nsh_core::platform::Locale::parse("zh-CN").unwrap();
        web_config.environment.locale = zh;
        web_config.environment.locale_settings.languages = nsh_core::platform::Languages::one(zh);
        let mut web_app = Headless::start(web_config).unwrap();
        web_app.first_render().unwrap();
        web_app.press("text:磁盘镜像").unwrap();
        web_app.wait_for("text:+ 挂载镜像文件").unwrap();
        web_app.press("text:+ 挂载镜像文件").unwrap();
        web_app.wait_for("text:挂载磁盘镜像").unwrap();

        // Mounted image auto-expands the sidebar images section even when images_expanded is false.
        #[component]
        fn MountedImageHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_theme_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                state: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "img-1".to_owned(),
                    display_name: "Installer".to_owned(),
                    target: "/data/installer.dmg".to_owned(),
                    mount_point: "/mnt/anymacfs/img-1".to_owned(),
                    finder_root: "/Installer".to_owned(),
                    phase: SessionPhase::Mounted,
                    read_only: true,
                    ..Default::default()
                }],
                ..Default::default()
            });
            main_shell(store)
        }

        let mut img_app =
            start_headless::<MountedImageHarness>(Viewport::new(px(1060.0), px(680.0)));
        img_app.wait_for("text:磁盘镜像 (1)").unwrap();
        img_app.wait_for("text:Installer").unwrap();
        img_app.wait_for("text:+ 挂载镜像文件").unwrap();
        img_app
            .wait_for_gone("text:挂载镜像", std::time::Duration::from_millis(50))
            .unwrap();
    }

    #[test]
    fn theme_preference_cycles_system_light_dark_and_syncs_mode() {
        static SNAPSHOT: std::sync::Mutex<Option<(ThemePreference, ThemeMode, ThemeMode)>> =
            std::sync::Mutex::new(None);
        *SNAPSHOT.lock().unwrap() = None;

        #[component]
        fn ThemeHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_theme_sync(store);
            effect(move || {
                let pref = store.theme_pref.get();
                let wp_mode = wp::active_theme().mode();
                let store_mode = store.theme_mode.get();
                *SNAPSHOT.lock().unwrap() = Some((pref, wp_mode, store_mode));
            });
            main_shell(store)
        }

        let mut config = EngineConfig {
            viewport: Viewport::new(px(1060.0), px(680.0)),
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<ThemeHarness>())
        };
        config.environment.os = Os::Linux;
        let zh = nsh_core::platform::Locale::parse("zh-CN").unwrap();
        config.environment.locale = zh;
        config.environment.locale_settings.languages = nsh_core::platform::Languages::one(zh);
        config.environment.color_scheme = nsh_core::platform::ColorScheme::Light;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();

        let snap = || SNAPSHOT.lock().unwrap().unwrap();

        app.wait_for("text:主题: 跟随系统").unwrap();
        assert_eq!(snap(), (ThemePreference::System, ThemeMode::Light, ThemeMode::Light));

        // Follow OS switches while in System mode.
        app.set_environment("os dark", |e| {
            e.color_scheme = nsh_core::platform::ColorScheme::Dark;
        })
        .unwrap();
        assert_eq!(snap(), (ThemePreference::System, ThemeMode::Dark, ThemeMode::Dark));
        app.set_environment("os light", |e| {
            e.color_scheme = nsh_core::platform::ColorScheme::Light;
        })
        .unwrap();
        assert_eq!(snap(), (ThemePreference::System, ThemeMode::Light, ThemeMode::Light));

        // Force Light: ignores OS dark switch.
        app.press("text:主题: 跟随系统").unwrap();
        app.wait_for("text:主题: 浅色").unwrap();
        assert_eq!(snap(), (ThemePreference::Light, ThemeMode::Light, ThemeMode::Light));
        app.set_environment("os dark while light", |e| {
            e.color_scheme = nsh_core::platform::ColorScheme::Dark;
        })
        .unwrap();
        assert_eq!(snap(), (ThemePreference::Light, ThemeMode::Light, ThemeMode::Light));

        // Force Dark: ignores OS light switch.
        app.press("text:主题: 浅色").unwrap();
        app.wait_for("text:主题: 深色").unwrap();
        assert_eq!(snap(), (ThemePreference::Dark, ThemeMode::Dark, ThemeMode::Dark));
        app.set_environment("os light while dark", |e| {
            e.color_scheme = nsh_core::platform::ColorScheme::Light;
        })
        .unwrap();
        assert_eq!(snap(), (ThemePreference::Dark, ThemeMode::Dark, ThemeMode::Dark));

        // Back to System: snaps to current OS light appearance.
        app.press("text:主题: 深色").unwrap();
        app.wait_for("text:主题: 跟随系统").unwrap();
        let _ = app.settle();
        assert_eq!(snap(), (ThemePreference::System, ThemeMode::Light, ThemeMode::Light));
    }

    #[test]
    fn tray_popup_shows_volumes_and_inline_eject_confirmation() {
        wp::dismiss_all_toasts();
        let unmount_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        struct TrayEjectMock {
            unmount_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl NativeBackend for TrayEjectMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/unmount" {
                    self.unmount_calls.fetch_add(1, Ordering::SeqCst);
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: r#"{"ok":true,"message":"已弹出"}"#.as_bytes().to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"idle","mounts":[],"disks":[]}"#.to_vec(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(TrayEjectMock {
            unmount_calls: Arc::clone(&unmount_calls),
        }));

        #[component]
        fn TrayTreeHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "MySSD".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/MySSD".to_owned(),
                    phase: SessionPhase::Mounted,
                    volumes: vec![
                        MountedVolumeStatus {
                            vol_id: 1,
                            name: "APFS_PLAIN".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            capacity_bytes: 100_000_000_000,
                            free_bytes: 80_000_000_000,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 2,
                            name: "EXFAT_DATA".to_owned(),
                            dev: "disk4s2".to_owned(),
                            fs_type: "exfat".to_owned(),
                            capacity_bytes: 200_000_000_000,
                            free_bytes: 150_000_000_000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            });
            tray::tray_popup_content(store)
        }

        let mut app = start_headless::<TrayTreeHarness>(Viewport::new(px(380.0), px(480.0)));
        app.wait_for("text:MySSD").unwrap();
        app.wait_for("text:APFS_PLAIN").unwrap();
        app.wait_for("text:EXFAT_DATA").unwrap();
        app.wait_for("text:打开").unwrap();

        // First click on 弹出 reveals inline confirmation without calling API.
        app.press("text:弹出").unwrap();
        app.wait_for("text:确认").unwrap();
        assert_eq!(unmount_calls.load(Ordering::SeqCst), 0);

        app.press("text:取消").unwrap();
        app.wait_for_gone("text:确认", std::time::Duration::from_millis(50))
            .unwrap();
        assert_eq!(unmount_calls.load(Ordering::SeqCst), 0);

        app.press("text:弹出").unwrap();
        app.press("text:确认").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while unmount_calls.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(unmount_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn protected_disk_mount_requires_confirmation_and_toast_hides_api_jargon() {
        wp::dismiss_all_toasts();
        let mount_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        struct MountJargonMock {
            mount_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl NativeBackend for MountJargonMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/mount" {
                    self.mount_calls.fetch_add(1, Ordering::SeqCst);
                    return Ok(BackendReply {
                        status: 202,
                        content_type: "application/json".to_owned(),
                        body: r#"{"ok":true,"mount_id":"m-9","message":"已开始挂载流程，请通过 GET /api/v1/status 轮询状态"}"#.as_bytes().to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"idle","mounts":[],"disks":[]}"#.to_vec(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(MountJargonMock {
            mount_calls: Arc::clone(&mount_calls),
        }));

        #[component]
        fn ProtectedDiskHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            store.set_system_disk_unlocked("/dev/nvme0n1".to_owned(), true);
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/nvme0n1".to_owned(),
                    model: "System NVMe".to_owned(),
                    size_bytes: 1_000_000_000_000,
                    is_system_disk: true,
                    mounted_on_host: true,
                    ..Default::default()
                }],
                guest_disks: None,
            });
            store.selected_item.set(Some(SelectedItem::HostDisk("/dev/nvme0n1".to_owned())));
            main_shell(store)
        }

        let mut app = start_headless::<ProtectedDiskHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:System NVMe").unwrap();
        app.press("text:挂载硬盘").unwrap();
        app.wait_for("text:确认挂载系统硬盘？").unwrap();
        assert_eq!(mount_calls.load(Ordering::SeqCst), 0);

        app.press("text:确认挂载").unwrap();
        app.wait_for("text:正在连接硬盘，请稍候...").unwrap();
        assert_eq!(mount_calls.load(Ordering::SeqCst), 1);
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("/api/") || t.contains("轮询")),
            "toast must not expose API jargon, got {:?}",
            app.screen().texts()
        );
    }

    #[test]
    fn eject_emits_single_success_toast_without_duplicate_strip() {
        wp::dismiss_all_toasts();
        struct EjectMock {
            phase: Arc<std::sync::Mutex<&'static str>>,
        }
        impl NativeBackend for EjectMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/unmount" {
                    *self.phase.lock().unwrap() = "idle";
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true,"message":""}"#.to_vec(),
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/status" {
                    let p = *self.phase.lock().unwrap();
                    let body = serde_json::json!({
                        "phase": p,
                        "state": p,
                        "mounts": []
                    });
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&body).unwrap(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"disks":[]}"#.to_vec(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(EjectMock {
            phase: Arc::new(std::sync::Mutex::new("mounted")),
        }));

        #[component]
        fn EjectHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "MacSSD".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/MacSSD".to_owned(),
                    phase: SessionPhase::Mounted,
                    ..Default::default()
                }],
                ..Default::default()
            });
            main_shell(store)
        }

        let mut app = start_headless::<EjectHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:MacSSD").unwrap();
        app.press("text:安全弹出").unwrap();
        app.wait_for("text:确认安全弹出硬盘？").unwrap();
        app.press("text:确认弹出").unwrap();
        app.wait_for("text:MacSSD 已安全弹出，可安全拔出硬盘").unwrap();
        let _ = app.settle();
        let matches = app
            .screen()
            .texts()
            .into_iter()
            .filter(|t| t.contains("可安全拔出"))
            .count();
        assert_eq!(
            matches, 1,
            "safe eject notice must render once (toast only, no duplicate strip), got {:?}",
            app.screen().texts()
        );
    }

    #[test]
    fn tray_popup_shows_error_bar_feedback_and_dismisses() {
        wp::dismiss_all_toasts();
        struct TrayFeedbackMock;
        impl NativeBackend for TrayFeedbackMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                _body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/unmount" {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: r#"{"ok":true,"message":"MySSD 已安全弹出"}"#
                            .as_bytes()
                            .to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"idle","mounts":[],"disks":[]}"#.to_vec(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(TrayFeedbackMock));

        #[component]
        fn TrayNoticeHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "MySSD".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/MySSD".to_owned(),
                    phase: SessionPhase::Mounted,
                    ..Default::default()
                }],
                ..Default::default()
            });
            tray::tray_popup_content(store)
        }

        let mut app = start_headless::<TrayNoticeHarness>(Viewport::new(px(380.0), px(480.0)));
        app.wait_for("text:MySSD").unwrap();
        app.press("text:弹出").unwrap();
        app.press("text:确认").unwrap();
        app.wait_for("text:MySSD 已安全弹出").unwrap();
        app.press("text:关闭").unwrap();
        app.wait_for_gone("text:MySSD 已安全弹出", std::time::Duration::from_millis(100))
            .unwrap();
    }

    #[test]
    fn settings_toggle_group_updates_idle_timeout_and_ignores_deselect() {
        wp::dismiss_all_toasts();
        let idle_calls = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        struct IdleMock {
            idle_calls: Arc<std::sync::Mutex<Vec<u64>>>,
        }
        impl NativeBackend for IdleMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/settings/idle" {
                    let j: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_default();
                    let secs = j
                        .get("idle_timeout_secs")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    self.idle_calls.lock().unwrap().push(secs);
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&serde_json::json!({
                            "ok": true,
                            "idle_timeout_secs": secs
                        }))
                        .unwrap(),
                    });
                }
                if method == "GET" && path_and_query.starts_with("/api/v1/logs") {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"lines":[]}"#.to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"idle","idle_timeout_secs":300,"mounts":[],"disks":[]}"#
                        .to_vec(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(IdleMock {
            idle_calls: Arc::clone(&idle_calls),
        }));

        let mut app =
            start_headless::<AnymacfsApp>(Viewport::new(px(1060.0), px(680.0)));
        app.press("text:设置与日志").unwrap();
        app.wait_for("role:radio[15 分钟]").unwrap();
        app.press("role:radio[15 分钟]").unwrap();
        app.wait_for("text:自动释放设置已更新: 15 分钟").unwrap();
        assert_eq!(*idle_calls.lock().unwrap(), vec![900]);

        // Re-selecting the active item must not trigger a duplicate update.
        app.press("role:radio[15 分钟]").unwrap();
        let _ = app.settle();
        assert_eq!(*idle_calls.lock().unwrap(), vec![900]);
    }

    #[test]
    fn offline_alert_and_volume_table_selection_work() {
        #[component]
        fn OfflineHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(false);
            store
                .conn_error
                .set(Some(SharedString::from("connection refused")));
            main_shell(store)
        }

        let mut offline_app =
            start_headless::<OfflineHarness>(Viewport::new(px(1060.0), px(680.0)));
        offline_app.wait_for("text:后端离线").unwrap();
        offline_app.wait_for("text:connection refused").unwrap();
        offline_app.wait_for("text:重试").unwrap();

        #[component]
        fn TableSelectHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "TableSSD".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/TableSSD".to_owned(),
                    phase: SessionPhase::Mounted,
                    volumes: vec![
                        MountedVolumeStatus {
                            vol_id: 1,
                            name: "VOL_ONE".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            mount_point: Some("/mnt/TableSSD/VOL_ONE".to_owned()),
                            capacity_bytes: 100_000,
                            free_bytes: 40_000,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 2,
                            name: "VOL_TWO".to_owned(),
                            dev: "disk4s2".to_owned(),
                            fs_type: "exfat".to_owned(),
                            mount_point: Some("/mnt/TableSSD/VOL_TWO".to_owned()),
                            capacity_bytes: 200_000,
                            free_bytes: 100_000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            });
            main_shell(store)
        }

        let mut app = start_headless::<TableSelectHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:存储空间").unwrap();
        // Press row inside the volume wp::table (nth=1 skips sidebar entry).
        app.press("text:VOL_TWO >> nth=1").unwrap();
        app.wait_for("text:复制路径").unwrap();
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| *t == "/mnt/TableSSD/VOL_TWO"),
            "clicking wp::table row must open volume detail, got {:?}",
            app.screen().texts()
        );
    }

    #[test]
    fn language_switcher_toggles_zh_and_en_across_views_and_settings() {
        wp::dismiss_all_toasts();
        let mut app = start_app();
        app.wait_for("text:语言: 中文").unwrap();
        app.wait_for("text:外置与 Mac 磁盘").unwrap();
        app.wait_for("text:插入 Mac 移动硬盘，或选择磁盘镜像文件").unwrap();

        // Switch to English via top-right toolbar button.
        app.press("text:语言: 中文").unwrap();
        app.wait_for("text:Lang: EN").unwrap();
        app.wait_for("text:External & Mac Disks").unwrap();
        app.wait_for("text:Disk Images").unwrap();
        app.wait_for("text:Connect a Mac drive or choose a disk image").unwrap();
        app.wait_for("text:Resources").unwrap();
        app.wait_for("text:RAM").unwrap();
        app.wait_for("text:Theme: System").unwrap();
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| t.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))),
            "expected no Chinese text after switching to English, got {:?}",
            app.screen().texts()
        );

        // Settings view reflects English including idle timeout radio presets.
        app.press("text:Settings & Logs").unwrap();
        app.wait_for("text:Idle Memory Release").unwrap();
        app.wait_for("text:Idle timeout").unwrap();
        app.wait_for("text:5 min (Default)").unwrap();
        app.wait_for("text:15 min").unwrap();
        app.wait_for("text:Never").unwrap();
        app.wait_for("text:Hotplug & Notifications").unwrap();
        app.wait_for("text:Runtime Logs").unwrap();

        // Switch back to Chinese (dismiss any offline error toasts overlaid on the header first).
        while app
            .screen()
            .matches("role:button[Dismiss notification]")
            .unwrap_or(false)
        {
            app.press("role:button[Dismiss notification] >> nth=0")
                .unwrap();
            let _ = app.wait_for_gone(
                "role:button[Dismiss notification]",
                std::time::Duration::from_millis(500),
            );
        }
        app.press("text:Lang: EN").unwrap();
        app.wait_for("text:语言: 中文").unwrap();
        app.wait_for("text:常驻与内存释放").unwrap();
        app.wait_for("text:5 分钟 (默认)").unwrap();
        app.wait_for("text:不自动释放").unwrap();
        app.wait_for("text:运行日志").unwrap();
    }

    #[test]
    fn english_system_locale_renders_detail_and_tray_in_english() {
        wp::dismiss_all_toasts();
        #[component]
        fn EnMountedHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_theme_sync(store);
            install_locale_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                idle_timeout_secs: 300,
                recent_hotplug_event: Some(HotplugPromptEvent {
                    seq: 1,
                    device: "/dev/sdb".to_owned(),
                    model: "Samsung T7".to_owned(),
                    size_bytes: 1_000_000_000_000,
                    has_apple_fs: true,
                    fs_summary: "APFS".to_owned(),
                    detected_at_ms: 1_700_000_000_000,
                }),
                mounts: vec![MountedDiskEntry {
                    mount_id: "m1".to_owned(),
                    display_name: "TimeMachine".to_owned(),
                    target: "/dev/sda".to_owned(),
                    mount_point: "/mnt/anymacfs/m1".to_owned(),
                    finder_root: "/TimeMachine".to_owned(),
                    phase: SessionPhase::Mounted,
                    volumes: vec![
                        MountedVolumeStatus {
                            vol_id: 1,
                            name: "Macintosh HD".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            capacity_bytes: 500_000_000_000,
                            free_bytes: 200_000_000_000,
                            ..Default::default()
                        },
                        MountedVolumeStatus {
                            vol_id: 2,
                            name: "Backup".to_owned(),
                            dev: "disk4s2".to_owned(),
                            fs_type: "exfat".to_owned(),
                            capacity_bytes: 500_000_000_000,
                            free_bytes: 300_000_000_000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            });
            main_shell(store)
        }

        let mut app = start_headless_with_locale::<EnMountedHarness>(
            Viewport::new(px(1060.0), px(680.0)),
            "en-US",
        );
        app.wait_for("text:Lang: EN").unwrap();
        app.wait_for("text:1 mounted").unwrap();
        app.wait_for("text:New drive detected: Samsung T7 (1.00 TB · APFS)")
            .unwrap();
        app.wait_for("text:Storage").unwrap();
        app.wait_for("text:VOLUME").unwrap();
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| t.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))),
            "expected no Chinese text in en-US detail view, got {:?}",
            app.screen().texts()
        );

        app.press("text:Macintosh HD >> nth=0").unwrap();
        app.wait_for("text:APFS Snapshots").unwrap();

        #[component]
        fn EnTrayHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_locale_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                auto_slept: true,
                recent_hotplug_event: Some(HotplugPromptEvent {
                    seq: 2,
                    device: "/dev/sdc".to_owned(),
                    model: "SanDisk".to_owned(),
                    size_bytes: 2_000_000_000_000,
                    has_apple_fs: true,
                    fs_summary: "HFS+".to_owned(),
                    detected_at_ms: 1_700_000_000_000,
                }),
                ..Default::default()
            });
            tray::tray_popup_content(store)
        }

        let mut tray_app = start_headless_with_locale::<EnTrayHarness>(
            Viewport::new(px(380.0), px(480.0)),
            "en-US",
        );
        tray_app.wait_for("text:Sleeping · RAM freed").unwrap();
        tray_app.wait_for("text:Plugged in: SanDisk (2.00 TB)").unwrap();
        tray_app.wait_for("text:No external drives detected").unwrap();
        assert!(
            !tray_app
                .screen()
                .texts()
                .iter()
                .any(|t| t.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))),
            "expected no Chinese text in en-US tray popup, got {:?}",
            tray_app.screen().texts()
        );

        #[component]
        fn EnHostDiskHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_theme_sync(store);
            install_locale_sync(store);
            store.connected.set(true);
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdb".to_owned(),
                    model: "MacExt".to_owned(),
                    size_bytes: 1_000_000_000_000,
                    usb_external: true,
                    has_apple_fs: true,
                    partitions: vec![
                        types::HostPartitionInfo {
                            index: 1,
                            name: "Data".to_owned(),
                            fs_type: "APFS".to_owned(),
                            size_bytes: 600_000_000_000,
                            encrypted: true,
                            start_lba: 40,
                            ..Default::default()
                        },
                        types::HostPartitionInfo {
                            index: 2,
                            name: String::new(),
                            fs_type: "exfat".to_owned(),
                            size_bytes: 400_000_000_000,
                            start_lba: 1000,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut host_app = start_headless_with_locale::<EnHostDiskHarness>(
            Viewport::new(px(1060.0), px(680.0)),
            "en-US",
        );
        host_app.wait_for("text:Mount Drive").unwrap();
        host_app.wait_for("text:PARTITION").unwrap();
        host_app.wait_for("text:Partition 2").unwrap();
        host_app.wait_for("text:Encrypted").unwrap();
        assert!(
            !host_app
                .screen()
                .texts()
                .iter()
                .any(|t| t.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))),
            "expected no Chinese text in en-US host disk view, got {:?}",
            host_app.screen().texts()
        );
    }

    #[test]
    fn engine_mode_serde_compat_and_helpers() {
        use types::{EngineMode, MountRequest, MountedDiskEntry, WebSessionSnapshot, engine_badge_label};

        // Backward compat when backend omits engine fields.
        let legacy_snap: WebSessionSnapshot =
            serde_json::from_str(r#"{"phase":"idle"}"#).unwrap();
        assert_eq!(legacy_snap.default_engine, None);
        assert_eq!(legacy_snap.engine, None);

        let legacy_entry: MountedDiskEntry =
            serde_json::from_str(r#"{"mount_id":"m1","phase":"mounted"}"#).unwrap();
        assert_eq!(legacy_entry.engine, None);
        assert_eq!(engine_badge_label(legacy_entry.engine.as_deref(), Lang::Zh), None);
        assert_eq!(engine_badge_label(legacy_entry.engine.as_deref(), Lang::En), None);

        // Native / VM / Mixed parsing and labels.
        assert_eq!(EngineMode::from_api_str(None), EngineMode::Auto);
        assert_eq!(EngineMode::from_api_str(Some("auto")), EngineMode::Auto);
        assert_eq!(EngineMode::from_api_str(Some("native")), EngineMode::Native);
        assert_eq!(EngineMode::from_api_str(Some("vm")), EngineMode::Vm);
        assert_eq!(EngineMode::from_api_str(Some("unknown")), EngineMode::Auto);

        assert_eq!(
            engine_badge_label(Some("native"), Lang::Zh),
            Some("开源 Rust 只读驱动")
        );
        assert_eq!(
            engine_badge_label(Some("native"), Lang::En),
            Some("Rust RO Driver")
        );
        assert_eq!(
            engine_badge_label(Some("vm"), Lang::Zh),
            Some("原版 macOS 驱动")
        );
        assert_eq!(
            engine_badge_label(Some("vm"), Lang::En),
            Some("macOS Driver")
        );
        assert_eq!(
            engine_badge_label(Some("mixed"), Lang::Zh),
            Some("混合驱动")
        );
        assert_eq!(
            engine_badge_label(Some("mixed"), Lang::En),
            Some("Mixed Drivers")
        );

        // MountRequest omits engine when None, serializes string when Some.
        let req_none = MountRequest {
            target: "/tmp/a.img".to_owned(),
            ..MountRequest::default()
        };
        let v_none = serde_json::to_value(&req_none).unwrap();
        assert!(v_none.get("engine").is_none());

        let req_native = MountRequest {
            target: "/data/a.img".to_owned(),
            read_only: Some(true),
            engine: Some("native".to_owned()),
            ..MountRequest::default()
        };
        let v_native = serde_json::to_value(&req_native).unwrap();
        assert_eq!(v_native.get("engine").and_then(|v| v.as_str()), Some("native"));
        assert_eq!(v_native.get("read_only").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn engine_selector_forces_ro_and_sends_engine_field() {
        wp::dismiss_all_toasts();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        struct EngineMountMock {
            captured: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        }
        impl NativeBackend for EngineMountMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/mount" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    self.captured.lock().unwrap().push(j);
                    return Ok(BackendReply {
                        status: 202,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true,"mount_id":"m-ro","state":"mounted","message":"mounted"}"#
                            .to_vec(),
                    });
                }
                if method == "GET" && path_and_query.starts_with("/api/v1/logs") {
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"lines":[]}"#.to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"phase":"idle","default_engine":"auto","mounts":[],"disks":[{"path":"/dev/sdc","model":"MacBackup","size_bytes":500000000000,"usb_external":true,"has_apple_fs":true}]}"#
                        .to_vec(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(EngineMountMock {
            captured: Arc::clone(&captured),
        }));

        #[component]
        fn EngineSelectHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_locale_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Idle,
                default_engine: Some("auto".to_owned()),
                ..Default::default()
            });
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdc".to_owned(),
                    model: "MacBackup".to_owned(),
                    size_bytes: 500_000_000_000,
                    usb_external: true,
                    has_apple_fs: true,
                    ..Default::default()
                }],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut app = start_headless::<EngineSelectHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:MacBackup").unwrap();
        // Default mode is Read-Only -> mounts with read_only=true, engine="auto".
        app.wait_for("role:radio[只读模式]").unwrap();
        app.wait_for("role:radio[读写模式]").unwrap();
        app.wait_for("text:只读模式（开源 Rust 只读驱动：内存占用低，打开迅速，仅查看和拷贝文件）。")
            .unwrap();
        app.press("text:挂载硬盘").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while captured.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        {
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].get("engine").and_then(|v| v.as_str()), Some("auto"));
            assert_eq!(reqs[0].get("read_only").and_then(|v| v.as_bool()), Some(true));
        }

        // Dismiss the mount-started toast overlaid on the header.
        app.wait_for("text:mounted").unwrap();
        app.press("role:button[Dismiss notification]").unwrap();
        app.wait_for_gone("text:mounted", std::time::Duration::from_millis(500))
            .unwrap();

        // Switch to Read-Write mode -> mounts with read_only=false, engine="vm".
        app.press("role:radio[读写模式]").unwrap();
        app.wait_for("text:读写模式（原版 macOS 完整驱动：安全但内存占用稍高，支持完整文件读写）。")
            .unwrap();
        app.press("text:挂载硬盘").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while captured.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        {
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[1].get("engine").and_then(|v| v.as_str()), Some("vm"));
            assert_eq!(reqs[1].get("read_only").and_then(|v| v.as_bool()), Some(false));
        }

        app.wait_for("text:mounted").unwrap();
        app.press("role:button[Dismiss notification]").unwrap();
        app.wait_for_gone("text:mounted", std::time::Duration::from_millis(500))
            .unwrap();

        // Settings view shows Default Mount Mode card with the two clear modes.
        app.press("text:设置与日志").unwrap();
        app.wait_for("text:默认挂载模式").unwrap();
        app.wait_for("text:只读模式（开源 Rust 只读驱动：内存占用低）")
            .unwrap();
        app.wait_for("text:读写模式（原版 macOS 完整驱动：安全但内存占用稍高）")
            .unwrap();
        app.press("role:radio[读写模式（原版 macOS 完整驱动：安全但内存占用稍高）]")
            .unwrap();
        app.wait_for("text:读写模式（原版 macOS 完整驱动：安全但内存占用稍高，支持完整文件读写）。")
            .unwrap();
    }

    #[test]
    fn engine_badges_render_for_native_vm_and_omit_when_none() {
        #[component]
        fn EngineBadgeHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_locale_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                engine: Some("native".to_owned()),
                mounts: vec![
                    MountedDiskEntry {
                        mount_id: "m-nat".to_owned(),
                        display_name: "NativeDisk".to_owned(),
                        target: "/images/plain.img".to_owned(),
                        mount_point: "/mnt/native".to_owned(),
                        phase: SessionPhase::Mounted,
                        read_only: true,
                        engine: Some("native".to_owned()),
                        active_snapshot: Some("r3_snap_1".to_owned()),
                        volumes: vec![MountedVolumeStatus {
                            vol_id: 1,
                            name: "TestPlain".to_owned(),
                            dev: "disk4s1".to_owned(),
                            fs_type: "apfs".to_owned(),
                            read_only: true,
                            capacity_bytes: 1_000_000_000,
                            free_bytes: 500_000_000,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    MountedDiskEntry {
                        mount_id: "m-vm".to_owned(),
                        display_name: "VmDisk".to_owned(),
                        target: "/dev/sdd".to_owned(),
                        mount_point: "/mnt/vm".to_owned(),
                        phase: SessionPhase::Mounted,
                        read_only: false,
                        engine: Some("vm".to_owned()),
                        ..Default::default()
                    },
                    MountedDiskEntry {
                        mount_id: "m-legacy".to_owned(),
                        display_name: "LegacyDisk".to_owned(),
                        target: "/dev/sde".to_owned(),
                        mount_point: "/mnt/legacy".to_owned(),
                        phase: SessionPhase::Mounted,
                        read_only: false,
                        engine: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            });
            main_shell(store)
        }

        let mut app = start_headless::<EngineBadgeHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:NativeDisk").unwrap();
        app.wait_for("text:开源 Rust 只读驱动 >> nth=0").unwrap();
        app.wait_for("text:切回实时只读卷").unwrap();
        app.wait_for("text:安全弹出").unwrap();
        app.wait_for("text:驱动方式").unwrap();

        // Volume detail exposes engine badge and read-only APFS snapshots panel under native Rust RO driver.
        app.press("text:TestPlain >> nth=0").unwrap();
        app.wait_for("text:开源 Rust 只读驱动 >> nth=0").unwrap();
        app.wait_for("text:APFS 快照").unwrap();

        // VM mount shows 原版 macOS 驱动 badge.
        app.press("text:VmDisk").unwrap();
        app.wait_for("text:原版 macOS 驱动 >> nth=0").unwrap();

        // Legacy mount with engine=None omits 驱动方式 cell in info grid.
        app.press("text:LegacyDisk").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !app.screen().texts().iter().any(|t| *t == "/mnt/legacy")
            && std::time::Instant::now() < deadline
        {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(
            app.screen().texts().iter().any(|t| *t == "/mnt/legacy"),
            "expected /mnt/legacy on screen, got {:?}",
            app.screen().texts()
        );
        app.wait_for_gone("text:驱动方式", std::time::Duration::from_millis(80))
            .unwrap();

        // Switching to English renders Rust RO Driver badge.
        app.press("text:NativeDisk").unwrap();
        app.press("text:语言: 中文").unwrap();
        app.wait_for("text:Rust RO Driver >> nth=0").unwrap();
        app.wait_for("text:Return to live volume (RO)").unwrap();

        // Tray popup shows engine badges when present.
        #[component]
        fn EnNativeTrayHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_locale_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                engine: Some("native".to_owned()),
                mounts: vec![MountedDiskEntry {
                    mount_id: "m-nat".to_owned(),
                    display_name: "NativeDisk".to_owned(),
                    target: "/images/plain.img".to_owned(),
                    mount_point: "/mnt/native".to_owned(),
                    phase: SessionPhase::Mounted,
                    read_only: true,
                    engine: Some("native".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            });
            tray::tray_popup_content(store)
        }

        let mut tray_app = start_headless_with_locale::<EnNativeTrayHarness>(
            Viewport::new(px(380.0), px(480.0)),
            "en-US",
        );
        tray_app.wait_for("text:NativeDisk").unwrap();
        tray_app.wait_for("text:Rust RO Driver").unwrap();
    }

    #[test]
    fn toast_auto_dismisses_recovers_after_hovered_close_and_keeps_errors_persistent() {
        wp::dismiss_all_toasts();
        #[component]
        fn ToastBehaviorHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.main_window_open.set(true);
            view()
                .size_full()
                .flex_col()
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .flex_shrink_0()
                        .gap(px(8.0))
                        .child(wp::button("TriggerDelayedSuccess").on_press(move || {
                            store.show_success("第一条提示");
                            store.spawn_root(async move {
                                timer(std::time::Duration::from_millis(6500)).await;
                                store.show_success("第二条提示");
                            });
                        }))
                        .child(wp::button("TriggerErrorToast").on_press(move || {
                            store.show_error("严重错误提示");
                        })),
                )
                .child(view().flex_1().min_h_0().w_full().child(main_shell(store)))
        }

        let mut app = start_headless::<ToastBehaviorHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.press("text:TriggerDelayedSuccess").unwrap();
        app.wait_for("text:第一条提示").unwrap();

        // Hovering pauses auto-dismiss past the default 4.5s lifetime.
        app.hover("text:第一条提示").unwrap();
        assert!(
            app.wait_for_gone("text:第一条提示", std::time::Duration::from_secs(6))
                .is_err(),
            "hovered toast should stay paused while hovered"
        );

        // Dismissing while hovered without moving the pointer must not freeze later toasts.
        app.press("role:button[Dismiss notification]").unwrap();
        app.wait_for_gone("text:第一条提示", std::time::Duration::from_millis(500))
            .unwrap();
        app.wait_for("text:第二条提示").unwrap();
        app.wait_for_gone("text:第二条提示", std::time::Duration::from_secs(6))
            .unwrap();

        // Error toasts stay persistent until manually dismissed.
        app.press("text:TriggerErrorToast").unwrap();
        app.wait_for("text:严重错误提示").unwrap();
        assert!(
            app.wait_for_gone("text:严重错误提示", std::time::Duration::from_secs(6))
                .is_err(),
            "error toast must persist until manually dismissed"
        );
        app.press("role:button[Dismiss notification]").unwrap();
        app.wait_for_gone("text:严重错误提示", std::time::Duration::from_millis(500))
            .unwrap();
        wp::dismiss_all_toasts();
    }

    #[test]
    fn tray_hidden_notice_does_not_queue_stale_main_window_toast() {
        wp::dismiss_all_toasts();
        #[component]
        fn HiddenMainWindowHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.main_window_open.set(false);
            view()
                .size_full()
                .flex_col()
                .child(wp::button("NotifyHidden").on_press(move || {
                    store.show_success("后台操作完成");
                }))
                .child(wp::button("ReopenMain").on_press(move || {
                    store.main_window_open.set(true);
                }))
                .child(text(move || {
                    format!(
                        "tray={}",
                        store
                            .tray_notice
                            .get()
                            .map(|n| n.message.to_string())
                            .unwrap_or_default()
                    )
                }))
                .child(when(
                    move || store.main_window_open.get(),
                    move || main_shell(store),
                ))
        }

        let mut app =
            start_headless::<HiddenMainWindowHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.press("text:NotifyHidden").unwrap();
        app.wait_for("text:tray=后台操作完成").unwrap();

        app.press("text:ReopenMain").unwrap();
        app.wait_for("text:外置与 Mac 磁盘").unwrap();
        app.wait_for_gone("text:后台操作完成", std::time::Duration::from_millis(100))
            .unwrap();
        wp::dismiss_all_toasts();
    }

    #[test]
    fn toast_floats_over_header_without_shifting_layout() {
        wp::dismiss_all_toasts();
        #[component]
        fn FloatingToastHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            store.main_window_open.set(true);
            view()
                .size_full()
                .flex_col()
                .child(view().flex_1().min_h_0().w_full().child(main_shell(store)))
                .child(
                    view()
                        .w_full()
                        .flex_shrink_0()
                        .child(wp::button("EmitFloatingToast").on_press(move || {
                            store.show_success("悬浮标题区提示");
                        })),
                )
        }

        let mut app = start_headless::<FloatingToastHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:外置与 Mac 磁盘").unwrap();
        let _ = app.settle();

        let header_before = app
            .screen()
            .layout("text:AnyMacFS")
            .unwrap()
            .expect("header title layout");
        let sidebar_before = app
            .screen()
            .layout("text:外置与 Mac 磁盘")
            .unwrap()
            .expect("sidebar label layout before toast");

        // Trigger toast and verify it overlays the header area without pushing content down.
        app.press("text:EmitFloatingToast").unwrap();
        app.wait_for("text:悬浮标题区提示").unwrap();
        let _ = app.settle();

        let toast_bar_layout = app
            .screen()
            .layout("role:alert")
            .unwrap()
            .or_else(|| app.screen().layout("text:悬浮标题区提示").unwrap())
            .expect("toast layout");
        let sidebar_during = app
            .screen()
            .layout("text:外置与 Mac 磁盘")
            .unwrap()
            .expect("sidebar label layout during toast");

        assert!(
            toast_bar_layout.bounds.origin.y.0 >= 0.0 && toast_bar_layout.bounds.origin.y.0 < 48.0,
            "toast should float inside the 48px header band, got {:?}",
            toast_bar_layout.bounds
        );
        assert!(
            toast_bar_layout.bounds.origin.x.0.abs() < 1.0
                && (toast_bar_layout.bounds.size.width.0 - 1060.0).abs() < 1.0,
            "Windows Phone toast banner should span edge-to-edge across the 1060px header, got {:?}",
            toast_bar_layout.bounds
        );
        assert!(
            (sidebar_during.bounds.origin.y.0 - sidebar_before.bounds.origin.y.0).abs() < 0.5,
            "toast must not push main layout down: before={:?}, during={:?}, header={:?}",
            sidebar_before.bounds,
            sidebar_during.bounds,
            header_before.bounds
        );

        // Dismiss toast and verify layout stays stable and header controls become clickable again.
        app.press("role:button[Dismiss notification]").unwrap();
        app.wait_for_gone("text:悬浮标题区提示", std::time::Duration::from_millis(500))
            .unwrap();
        let _ = app.settle();

        let sidebar_after = app
            .screen()
            .layout("text:外置与 Mac 磁盘")
            .unwrap()
            .expect("sidebar label layout after toast");
        assert!(
            (sidebar_after.bounds.origin.y.0 - sidebar_before.bounds.origin.y.0).abs() < 0.5,
            "dismissing toast must not shift layout: before={:?}, after={:?}",
            sidebar_before.bounds,
            sidebar_after.bounds
        );

        app.press("text:主题: 跟随系统").unwrap();
        app.wait_for("text:主题: 浅色").unwrap();
        wp::dismiss_all_toasts();
    }

    #[test]
    fn tray_notice_floats_over_header_without_shifting_layout() {
        wp::dismiss_all_toasts();
        #[component]
        fn FloatingTrayNoticeHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            store.connected.set(true);
            view()
                .size_full()
                .flex_col()
                .child(
                    view()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(tray::tray_popup_content(store)),
                )
                .child(
                    view()
                        .w_full()
                        .flex_shrink_0()
                        .child(wp::button("EmitTrayNotice").on_press(move || {
                            store.show_success("托盘悬浮提示");
                        })),
                )
        }

        let mut app =
            start_headless::<FloatingTrayNoticeHarness>(Viewport::new(px(360.0), px(520.0)));
        app.wait_for("text:未检测到外置磁盘").unwrap();
        let _ = app.settle();

        let body_before = app
            .screen()
            .layout("text:未检测到外置磁盘")
            .unwrap()
            .expect("tray body layout before notice");

        app.press("text:EmitTrayNotice").unwrap();
        app.wait_for("text:托盘悬浮提示").unwrap();
        let _ = app.settle();

        let notice_layout = app
            .screen()
            .layout("text:托盘悬浮提示")
            .unwrap()
            .expect("tray notice layout");
        let body_during = app
            .screen()
            .layout("text:未检测到外置磁盘")
            .unwrap()
            .expect("tray body layout during notice");

        assert!(
            notice_layout.bounds.origin.y.0 >= 0.0 && notice_layout.bounds.origin.y.0 < 54.0,
            "tray notice should float over the 54px tray header, got {:?}",
            notice_layout.bounds
        );
        assert!(
            (body_during.bounds.origin.y.0 - body_before.bounds.origin.y.0).abs() < 0.5,
            "tray notice must not push tray list down: before={:?}, during={:?}",
            body_before.bounds,
            body_during.bounds
        );

        app.press("text:关闭").unwrap();
        app.wait_for_gone("text:托盘悬浮提示", std::time::Duration::from_millis(500))
            .unwrap();
        let _ = app.settle();

        let body_after = app
            .screen()
            .layout("text:未检测到外置磁盘")
            .unwrap()
            .expect("tray body layout after notice");
        assert!(
            (body_after.bounds.origin.y.0 - body_before.bounds.origin.y.0).abs() < 0.5,
            "dismissing tray notice must not shift layout: before={:?}, after={:?}",
            body_before.bounds,
            body_after.bounds
        );
        wp::dismiss_all_toasts();
    }

    #[test]
    fn volume_access_mount_request_and_dynamic_toggle_api_flow() {
        wp::dismiss_all_toasts();
        let captured_mounts = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let captured_access = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        struct AccessMock {
            mounts: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
            access: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        }
        impl NativeBackend for AccessMock {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/mount" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    self.mounts.lock().unwrap().push(j);
                    return Ok(BackendReply {
                        status: 202,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true,"mount_id":"m-rw","state":"mounted","message":"mounted"}"#
                            .to_vec(),
                    });
                }
                if method == "POST" && path_and_query == "/api/v1/volumes/access" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let ro = j.get("read_only").and_then(|v| v.as_bool()).unwrap_or(false);
                    self.access.lock().unwrap().push(j);
                    let resp = serde_json::json!({
                        "ok": true,
                        "mount_id": "m-rw",
                        "vol_id": 2,
                        "device": "disk4s2",
                        "name": "SharedExfat",
                        "read_only": ro,
                        "can_toggle_read_only": true,
                        "message": if ro { "已将 SharedExfat 设为只读" } else { "已将 SharedExfat 设为可读写" }
                    });
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&resp).unwrap(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: serde_json::to_vec(&serde_json::json!({
                        "phase": "mounted",
                        "mounts": [{
                            "mount_id": "m-rw",
                            "display_name": "MultiDisk",
                            "target": "/dev/sdb",
                            "mount_point": "/mnt/multi",
                            "phase": "mounted",
                            "read_only": false,
                            "engine": "vm",
                            "volumes": [{
                                "vol_id": 2,
                                "mount_id": "m-rw",
                                "name": "SharedExfat",
                                "dev": "disk4s2",
                                "fs_type": "exfat",
                                "read_only": true,
                                "can_toggle_read_only": true
                            }]
                        }]
                    }))
                    .unwrap(),
                })
            }
        }
        let _guard = NativeBackendGuard::acquire();
        register_native_backend(Arc::new(AccessMock {
            mounts: Arc::clone(&captured_mounts),
            access: Arc::clone(&captured_access),
        }));

        #[component]
        fn AccessFlowHarness() -> impl IntoElement {
            init_system_theme();
            let store = AppStore::create();
            install_locale_sync(store);
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                mounts: vec![MountedDiskEntry {
                    mount_id: "m-rw".to_owned(),
                    display_name: "MultiDisk".to_owned(),
                    target: "/dev/sdb".to_owned(),
                    mount_point: "/mnt/multi".to_owned(),
                    phase: SessionPhase::Mounted,
                    read_only: false,
                    engine: Some("vm".to_owned()),
                    volumes: vec![MountedVolumeStatus {
                        vol_id: 2,
                        mount_id: Some("m-rw".to_owned()),
                        name: "SharedExfat".to_owned(),
                        dev: "disk4s2".to_owned(),
                        fs_type: "exfat".to_owned(),
                        read_only: false,
                        can_toggle_read_only: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            });
            store.set_partition_ro_pref("/dev/sdb".to_owned(), 3, true);
            store.set_partition_ro_pref("/dev/sdb".to_owned(), 2, true);
            // RO mount omits read_only_partitions; RW mount includes sorted indices.
            store.mount_target("/dev/sdb".to_owned(), true);
            view()
                .child(wp::button("TriggerRwMount").on_press(move || {
                    store.mount_target("/dev/sdb".to_owned(), false);
                }))
                .child(wp::button("TriggerVolRo").on_press(move || {
                    store.set_mounted_volume_read_only(
                        "m-rw".to_owned(),
                        MountedVolumeStatus {
                            vol_id: 2,
                            mount_id: Some("m-rw".to_owned()),
                            name: "SharedExfat".to_owned(),
                            dev: "disk4s2".to_owned(),
                            fs_type: "exfat".to_owned(),
                            can_toggle_read_only: true,
                            ..Default::default()
                        },
                        true,
                    );
                }))
                .child(text(move || {
                    let ro = store
                        .status
                        .with(|s| s.mounts.first().and_then(|m| m.volumes.first()).map(|v| v.read_only));
                    format!("vol_ro={ro:?}")
                }))
        }

        let mut app = start_headless::<AccessFlowHarness>(Viewport::new(px(640.0), px(480.0)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while captured_mounts.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        app.press("text:TriggerRwMount").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while captured_mounts.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        {
            let mounts = captured_mounts.lock().unwrap();
            assert_eq!(mounts.len(), 2);
            assert!(mounts[0].get("read_only_partitions").is_none());
            assert_eq!(
                mounts[1].get("read_only_partitions"),
                Some(&serde_json::json!([2, 3]))
            );
        }

        app.press("text:TriggerVolRo").unwrap();
        app.wait_for("text:vol_ro=Some(true)").unwrap();
        let access = captured_access.lock().unwrap();
        assert_eq!(access.len(), 1);
        assert_eq!(access[0]["mount_id"], "m-rw");
        assert_eq!(access[0]["vol_id"], 2);
        assert_eq!(access[0]["device"], "disk4s2");
        assert_eq!(access[0]["read_only"], true);
        wp::dismiss_all_toasts();
    }
}
