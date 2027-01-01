use nsh_core::{
    Size as WindowSize,
    desktop::{QuitMode, WindowKind},
    element::{
        ImageSrc,
        desktop::{MenuItem, set_quit_mode, set_tray, tray, window as app_window},
        show_notification,
    },
    notifications::Notification,
    prelude::*,
};
use nsh_wpui::{self as wp, BadgeVariant, IconName, tokens};

use crate::{
    i18n::{self, Lang},
    state::{AppStore, volume_key},
    types::{
        HostDiskInfo, HotplugPromptEvent, MountedDiskEntry, MountedVolumeStatus, SessionPhase,
        format_bytes, format_disk_size_decimal,
    },
};

pub const TRAY_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none"><rect x="3" y="4" width="18" height="16" rx="3" stroke="currentColor" stroke-width="2"/><circle cx="12" cy="11" r="4" stroke="currentColor" stroke-width="1.8"/><circle cx="12" cy="11" r="1.2" fill="currentColor"/><line x1="7" y1="17" x2="17" y2="17" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/></svg>"#;
pub const TRAY_POPUP_TITLE_ZH: &str = "AnyMacFS 快捷面板";
pub const TRAY_POPUP_TITLE_EN: &str = "AnyMacFS Quick Panel";
pub const TRAY_POPUP_TITLE: &str = TRAY_POPUP_TITLE_ZH;
pub const TRAY_POPUP_WIDTH: f32 = 380.0;
pub const TRAY_POPUP_HEIGHT: f32 = 480.0;

pub fn is_tray_popup_title(title: &str) -> bool {
    matches!(title, TRAY_POPUP_TITLE_ZH | TRAY_POPUP_TITLE_EN)
}

pub fn tray_tooltip(store: AppStore) -> String {
    let lang = store.lang.get();
    if store.has_transitional_activity() {
        return lang
            .pick("AnyMacFS - 正在处理磁盘操作", "AnyMacFS - Working on drives")
            .to_owned();
    }
    let mounted = store.mounted_count();
    if mounted > 0 {
        return i18n::tray_tooltip_mounted(lang, mounted);
    }
    if store.status.with(|s| s.auto_slept) {
        return lang
            .pick(
                "AnyMacFS - 已休眠 · 内存已释放",
                "AnyMacFS - Sleeping · RAM freed",
            )
            .to_owned();
    }
    lang.pick("AnyMacFS - 常驻待命", "AnyMacFS - Standby")
        .to_owned()
}

pub fn install_desktop_tray(store: AppStore) {
    if !store.is_desktop_native() {
        return;
    }
    set_quit_mode(QuitMode::Explicit);
    #[cfg(not(target_arch = "wasm32"))]
    {
        nsh_core::element::desktop::on_reopen(move || {
            store.tray_popup_open.set(false);
            store.main_window_open.set(true);
        });
        nsh_core::element::desktop::on_quit_request(move || {
            store.request_safe_quit();
        });
        nsh_core::element::desktop::on_app_quit(|| async {
            crate::backend::run_quit_hook();
        });
    }
    effect(move || {
        let lang = store.lang.get();
        let tooltip = tray_tooltip(store);
        let mounted = store.mounted_count();
        let vm_running = store.resources.with(|r| r.vm_running);
        let busy = store.has_transitional_activity();
        let can_sleep = !busy && (mounted > 0 || vm_running);
        let icon = ImageSrc::svg_markup(TRAY_ICON_SVG);

        set_tray(
            tray()
                .icon(icon)
                .tooltip(tooltip)
                .on_click(move |_| {
                    crate::backend::notify_tray_interaction();
                    store.tray_popup_open.update(|v| *v = !*v);
                })
                .menu([
                    MenuItem::new(lang.pick("打开快捷操作小窗", "Open Quick Panel")).on_select(
                        move || {
                            crate::backend::notify_tray_interaction();
                            store.tray_popup_open.set(true);
                        },
                    ),
                    MenuItem::new(lang.pick("打开主界面", "Open Main Window")).on_select(
                        move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                        },
                    ),
                    MenuItem::separator(),
                    MenuItem::new(lang.pick("立即释放内存", "Free Memory Now"))
                        .disabled(!can_sleep)
                        .on_select(move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                            store.request_sleep_now();
                        }),
                    MenuItem::new(lang.pick("全部安全弹出", "Eject All Drives"))
                        .disabled(mounted == 0 || busy)
                        .on_select(move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                            store.request_unmount_all();
                        }),
                    MenuItem::separator(),
                    MenuItem::new(lang.pick("退出 AnyMacFS", "Quit AnyMacFS")).on_select(move || {
                        store.request_safe_quit();
                    }),
                ]),
        );
    });
}

pub fn notify_desktop(id: &str, title: &str, body: &str) {
    let note = Notification::new(id.to_owned(), title.to_owned(), body.to_owned());
    let _ = show_notification(note);
}

pub fn notify_hotplug(
    ev: &HotplugPromptEvent,
    lang: Lang,
    main_open: bool,
    tray_popup_open: Signal<bool>,
) {
    let model = if ev.model.trim().is_empty() {
        ev.device.as_str()
    } else {
        ev.model.as_str()
    };
    let size = format_disk_size_decimal(ev.size_bytes);
    let fs = if ev.fs_summary.trim().is_empty() {
        if ev.has_apple_fs {
            "Apple FS"
        } else {
            lang.pick("外置磁盘", "External Disk")
        }
    } else {
        ev.fs_summary.as_str()
    };
    notify_desktop(
        &format!("anymacfs-hotplug-{}", ev.seq),
        lang.pick("检测到新插入磁盘", "New Drive Detected"),
        &format!("{model} ({size} · {fs})"),
    );
    if !main_open {
        tray_popup_open.set(true);
    }
}

pub fn tray_popup_window(store: AppStore) -> AnyElement {
    app_window()
        .id("tray-popup")
        .kind(WindowKind::Popup)
        .title(move || {
            store
                .lang
                .get()
                .pick(TRAY_POPUP_TITLE_ZH, TRAY_POPUP_TITLE_EN)
        })
        .default_size(WindowSize::new(px(TRAY_POPUP_WIDTH), px(TRAY_POPUP_HEIGHT)))
        .open(move || store.tray_popup_open.get())
        .on_open_change(move |e| {
            store.tray_popup_open.set(e.open);
        })
        .content(move || tray_popup_content(store))
        .into_element()
}

pub fn tray_popup_content(store: AppStore) -> AnyElement {
    let active_mounts = computed(move || store.active_mounts());
    let ext_disks = computed(move || store.external_host_disks());
    let mounted_count = computed(move || store.mounted_count());
    let auto_slept = computed(move || store.status.with(|s| s.auto_slept));

    view()
        .relative()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .border_1()
        .border_color(move || tokens::border())
        .text_color(move || tokens::foreground())
        .child(tray_header(store))
        .child(tray_hotplug_card(store))
        .child(
            scroll()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    view()
                        .w_full()
                        .flex_col()
                        .p(px(tokens::SPACE_3))
                        .gap(px(tokens::SPACE_2))
                        .child(when(
                            move || active_mounts.with(Vec::is_empty) && ext_disks.with(Vec::is_empty),
                            move || {
                                wp::empty_state(move || {
                                    store
                                        .lang
                                        .get()
                                        .pick("未检测到外置磁盘", "No external drives detected")
                                })
                                .icon(IconName::Disk)
                                .description(move || {
                                    Some(SharedString::from(store.lang.get().pick(
                                        "插入 Mac 移动硬盘或挂载磁盘镜像。",
                                        "Connect a Mac drive or mount a disk image.",
                                    )))
                                })
                            },
                        ))
                        .child(each(
                            active_mounts,
                            |m: &MountedDiskEntry| format!("m:{}", m.mount_id),
                            move |entry_sig, _| tray_mount_row(store, entry_sig),
                        ))
                        .child(each(
                            ext_disks,
                            |d: &HostDiskInfo| format!("d:{}", d.path),
                            move |disk_sig, _| tray_host_disk_row(store, disk_sig),
                        )),
                ),
        )
        .child(tray_footer(store, mounted_count, auto_slept))
        .child(when(
            move || store.tray_notice.with(Option::is_some),
            move || {
                view()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .z_index(40)
                    .child(
                        wp::error_bar(move || {
                            store
                                .tray_notice
                                .get()
                                .map(|n| n.message)
                                .unwrap_or_default()
                        })
                        .open(move || Some(store.tray_notice.with(Option::is_some)))
                        .tone(move || {
                            store
                                .tray_notice
                                .get()
                                .map(|n| n.tone)
                                .unwrap_or(wp::ErrorBarTone::Info)
                        })
                        .close_label(move || store.lang.get().pick("关闭", "Close"))
                        .on_close(move || store.dismiss_tray_notice()),
                    )
            },
        ))
        .into_element()
}

fn tray_header(store: AppStore) -> AnyElement {
    let dot_color = move || {
        if store.mounted_count() > 0 {
            tokens::success()
        } else if store.status.with(|s| s.auto_slept) || store.has_transitional_activity() {
            tokens::warning()
        } else {
            tokens::dim()
        }
    };

    view()
        .w_full()
        .h(px(54.0))
        .px(px(tokens::SPACE_3))
        .py(px(6.0))
        .bg(move || tokens::chrome())
        .border_b_1()
        .border_color(move || tokens::border())
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_2))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .min_w_0()
                .child(view().w(px(8.0)).h(px(8.0)).bg(dot_color))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            text("AnyMacFS")
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(move || tokens::foreground()),
                        )
                        .child(
                            text(move || store.status_pill_text())
                                .text_size(px(11.0))
                                .text_color(move || tokens::subtle()),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_1))
                .child(
                    wp::button(move || store.lang.get().pick("主界面", "Main"))
                        .secondary()
                        .small()
                        .on_press(move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                        }),
                )
                .child(
                    wp::icon_button(IconName::Close, move || {
                        store.lang.get().pick("关闭快捷小窗", "Close quick panel")
                    })
                    .ghost()
                    .small()
                    .on_press(move || store.tray_popup_open.set(false)),
                ),
        )
        .into_element()
}

fn tray_hotplug_card(store: AppStore) -> AnyElement {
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
                            if let Some(ev) = ev_sig.get() {
                                let model = if ev.model.trim().is_empty() {
                                    ev.device
                                } else {
                                    ev.model
                                };
                                i18n::tray_hotplug_title(
                                    lang,
                                    &model,
                                    &format_disk_size_decimal(ev.size_bytes),
                                )
                            } else {
                                String::new()
                            }
                        }))
                        .child(
                            wp::alert_action()
                                .child(
                                    wp::button(move || {
                                        store.lang.get().pick("立即挂载", "Mount")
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
                                    wp::button(move || store.lang.get().pick("只读", "RO"))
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

fn tray_mount_row(store: AppStore, entry_sig: ReadSignal<MountedDiskEntry>) -> AnyElement {
    let phase = computed(move || entry_sig.get().phase);
    let passphrase = signal(SharedString::default());
    let confirm_eject = signal(false);
    let confirm_cancel = signal(false);
    let init = entry_sig.get_untracked();
    let mount_id_err = init.mount_id.clone();

    wp::surface()
        .level(wp::SurfaceLevel::Surface)
        .bordered(true)
        .w_full()
        .p(px(tokens::SPACE_3))
        .gap(px(tokens::SPACE_2))
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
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
                            text(move || entry_sig.get().display_name)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .number_of_lines(1),
                        )
                        .child(when(
                            move || !confirm_eject.get(),
                            move || {
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(tokens::SPACE_1))
                                    .flex_shrink_0()
                                    .child(
                                        wp::badge(move || {
                                            let lang = store.lang.get();
                                            match phase.get() {
                                                SessionPhase::Mounted => {
                                                    if entry_sig.get().read_only {
                                                        lang.pick("只读", "RO")
                                                    } else {
                                                        lang.pick("可读写", "RW")
                                                    }
                                                }
                                                SessionPhase::Locked => {
                                                    lang.pick("已加密", "Encrypted")
                                                }
                                                SessionPhase::Booting => {
                                                    lang.pick("连接中", "Connecting")
                                                }
                                                SessionPhase::Unmounting => {
                                                    lang.pick("弹出中", "Ejecting")
                                                }
                                                SessionPhase::Error => {
                                                    lang.pick("失败", "Failed")
                                                }
                                                _ => lang.pick("待命", "Standby"),
                                            }
                                        })
                                        .small()
                                        .preserve_case(true)
                                        .variant(move || match phase.get() {
                                            SessionPhase::Mounted => BadgeVariant::Success,
                                            SessionPhase::Locked
                                            | SessionPhase::Booting
                                            | SessionPhase::Unmounting => BadgeVariant::Warning,
                                            SessionPhase::Error => BadgeVariant::Danger,
                                            _ => BadgeVariant::Default,
                                        }),
                                    )
                                    .child(when(
                                        move || {
                                            let lang = store.lang.get();
                                            crate::types::engine_badge_label(
                                                entry_sig.get().engine.as_deref(),
                                                lang,
                                            )
                                            .is_some()
                                        },
                                        move || {
                                            wp::badge(move || {
                                                let lang = store.lang.get();
                                                crate::types::engine_badge_label(
                                                    entry_sig.get().engine.as_deref(),
                                                    lang,
                                                )
                                                .unwrap_or_default()
                                            })
                                            .small()
                                            .preserve_case(true)
                                            .variant(move || {
                                                if crate::types::is_native_engine(
                                                    entry_sig.get().engine.as_deref(),
                                                ) {
                                                    BadgeVariant::Info
                                                } else {
                                                    BadgeVariant::Default
                                                }
                                            })
                                        },
                                    ))
                            },
                        )),
                )
                .child(
                    view().flex_shrink_0().child(when(
                        move || phase.get() == SessionPhase::Mounted,
                        move || {
                            dynamic(move || {
                                if confirm_eject.get() {
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(tokens::SPACE_1))
                                        .child(
                                            wp::button(move || {
                                                store.lang.get().pick("确认", "Confirm")
                                            })
                                            .small()
                                            .danger()
                                            .disabled(move || {
                                                let mid = entry_sig.get().mount_id;
                                                store.is_target_busy(&mid)
                                            })
                                            .on_press(move || {
                                                confirm_eject.set(false);
                                                let e = entry_sig.get_untracked();
                                                store.unmount_disk(
                                                    e.mount_id,
                                                    e.display_name,
                                                    false,
                                                );
                                            }),
                                        )
                                        .child(
                                            wp::button(move || {
                                                store.lang.get().pick("取消", "Cancel")
                                            })
                                            .small()
                                            .ghost()
                                            .on_press(move || confirm_eject.set(false)),
                                        )
                                        .into_element()
                                } else {
                                    wp::button(move || store.lang.get().pick("弹出", "Eject"))
                                        .small()
                                        .danger()
                                        .disabled(move || {
                                            let mid = entry_sig.get().mount_id;
                                            store.is_target_busy(&mid)
                                        })
                                        .on_press(move || confirm_eject.set(true))
                                        .into_element()
                                }
                            })
                        },
                    )),
                ),
        )
        .child(dynamic(move || match phase.get() {
            SessionPhase::Mounted => {
                let vols_memo = computed(move || entry_sig.get().volumes);
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_1))
                    .child(when(
                        move || !vols_memo.with(Vec::is_empty),
                        move || {
                            view()
                                .w_full()
                                .pl(px(10.0))
                                .border_l_1()
                                .border_l_color(move || tokens::border())
                                .flex_col()
                                .gap(px(4.0))
                                .child(each(
                                    vols_memo,
                                    |v: &MountedVolumeStatus| volume_key(v),
                                    move |vol_sig, _| {
                                        view()
                                            .w_full()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(tokens::SPACE_2))
                                            .py(px(2.0))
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
                                                        view()
                                                            .flex_col()
                                                            .min_w_0()
                                                            .flex_1()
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
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .number_of_lines(1),
                                                            )
                                                            .child(
                                                                text(move || {
                                                                    let v = vol_sig.get();
                                                                    let fs = crate::views::detail::format_volume_fs_badge(&v.fs_type);
                                                                    if v.capacity_bytes > 0 {
                                                                        let used = v.capacity_bytes.saturating_sub(v.free_bytes);
                                                                        format!(
                                                                            "{fs} · {} / {}",
                                                                            format_bytes(used),
                                                                            format_bytes(v.capacity_bytes)
                                                                        )
                                                                    } else {
                                                                        fs
                                                                    }
                                                                })
                                                                .text_size(px(10.0))
                                                                .font_family(tokens::font_mono())
                                                                .tabular_nums()
                                                                .text_color(move || tokens::subtle())
                                                                .number_of_lines(1),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                wp::button(move || {
                                                    store.lang.get().pick("打开", "Open")
                                                })
                                                .small()
                                                .primary()
                                                .on_press(move || {
                                                    let e = entry_sig.get_untracked();
                                                    let v = vol_sig.get_untracked();
                                                    let path = crate::views::detail::resolve_volume_display_path(&v, &e.mount_point);
                                                    let mid_opt = (!e.mount_id.trim().is_empty()).then_some(e.mount_id);
                                                    store.tray_popup_open.set(false);
                                                    store.open_host_folder(
                                                        v.finder_path.filter(|s| !s.trim().is_empty()),
                                                        mid_opt,
                                                        Some(path),
                                                    );
                                                }),
                                            )
                                    },
                                ))
                        },
                    ))
                    .child(when(
                        move || vols_memo.with(Vec::is_empty),
                        move || {
                            view().w_full().flex_row().child(
                                wp::button(move || {
                                    store.lang.get().pick("打开文件夹", "Open Folder")
                                })
                                .small()
                                .primary()
                                .on_press(move || {
                                    let e = entry_sig.get_untracked();
                                    let mid_opt =
                                        (!e.mount_id.trim().is_empty()).then_some(e.mount_id);
                                    store.tray_popup_open.set(false);
                                    store.open_host_folder(None, mid_opt, Some(e.mount_point));
                                }),
                            )
                        },
                    ))
                    .into_element()
            }
            SessionPhase::Locked => {
                let err_key = mount_id_err.clone();
                let busy_key = mount_id_err.clone();
                let is_unlocking = computed(move || {
                    store.unlock_busy.with(|s| s.contains(&busy_key))
                });
                let has_unlocked = computed(move || {
                    entry_sig.with(|e| e.volumes.iter().any(|v| !v.locked))
                });
                let submit_unlock = move || {
                    let e = entry_sig.get_untracked();
                    let dev = e.locked_devices.first().cloned().unwrap_or_default();
                    store.unlock_disk_clearing(
                        Some(e.mount_id),
                        dev,
                        passphrase.get_untracked().to_string(),
                        Some(passphrase),
                    );
                };
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_1))
                    .child(dynamic(move || {
                        if confirm_cancel.get() {
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(tokens::SPACE_2))
                                .child(
                                    view().flex_1().min_w_0().child(wp::caption(move || {
                                        store
                                            .lang
                                            .get()
                                            .pick("确认取消连接此硬盘？", "Cancel connecting?")
                                    })),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(tokens::SPACE_1))
                                        .flex_shrink_0()
                                        .child(
                                            wp::button(move || {
                                                store.lang.get().pick("确认", "Confirm")
                                            })
                                            .danger()
                                            .small()
                                            .disabled(move || {
                                                let mid = entry_sig.get().mount_id;
                                                store.is_target_busy(&mid)
                                            })
                                            .on_press(move || {
                                                confirm_cancel.set(false);
                                                let e = entry_sig.get_untracked();
                                                store.cancel_mount(e.mount_id, e.display_name);
                                            }),
                                        )
                                        .child(
                                            wp::button(move || {
                                                store.lang.get().pick("返回", "Back")
                                            })
                                            .ghost()
                                            .small()
                                            .on_press(move || confirm_cancel.set(false)),
                                        ),
                                )
                                .into_element()
                        } else {
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens::SPACE_1))
                                .child(
                                    view().flex_1().min_w_0().child(
                                        wp::password_box()
                                            .small()
                                            .placeholder(move || {
                                                Some(SharedString::from(
                                                    store
                                                        .lang
                                                        .get()
                                                        .pick("输入磁盘密码", "Disk password"),
                                                ))
                                            })
                                            .value(move || Some(passphrase.get()))
                                            .on_change(move |v: &SharedString| {
                                                passphrase.set(v.clone())
                                            })
                                            .on_submit(move |_: &SharedString| {
                                                if !is_unlocking.get_untracked() {
                                                    submit_unlock();
                                                }
                                            }),
                                    ),
                                )
                                .child(
                                    wp::button(move || store.lang.get().pick("解锁", "Unlock"))
                                        .primary()
                                        .small()
                                        .disabled(move || is_unlocking.get())
                                        .on_press(submit_unlock),
                                )
                                .child(
                                    wp::button(move || store.lang.get().pick("取消", "Cancel"))
                                        .secondary()
                                        .small()
                                        .disabled(move || {
                                            let mid = entry_sig.get().mount_id;
                                            store.is_target_busy(&mid)
                                        })
                                        .on_press(move || confirm_cancel.set(true)),
                                )
                                .into_element()
                        }
                    }))
                    .child(when(
                        move || has_unlocked.get(),
                        move || {
                            view().w_full().flex_row().child(
                                wp::button(move || {
                                    store.lang.get().pick("跳过加密分区", "Skip encrypted")
                                })
                                .secondary()
                                .small()
                                .disabled(move || {
                                    let mid = entry_sig.get().mount_id;
                                    store.is_target_busy(&mid) || is_unlocking.get()
                                })
                                .on_press(move || {
                                    let e = entry_sig.get_untracked();
                                    store.skip_locked_volumes(e.mount_id);
                                }),
                            )
                        },
                    ))
                    .child(when(
                        move || store.unlock_errors.with(|m| m.contains_key(&err_key)),
                        {
                            let err_key = mount_id_err.clone();
                            move || {
                                let err_key_inner = err_key.clone();
                                text(move || {
                                    store
                                        .unlock_errors
                                        .with(|m| m.get(&err_key_inner).cloned().unwrap_or_default())
                                })
                                .text_size(px(11.0))
                                .text_color(move || tokens::danger())
                            }
                        },
                    ))
                    .into_element()
            }
            SessionPhase::Booting => dynamic(move || {
                if confirm_cancel.get() {
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(tokens::SPACE_2))
                        .child(
                            view().flex_1().min_w_0().child(wp::caption(move || {
                                store
                                    .lang
                                    .get()
                                    .pick("确认取消连接此硬盘？", "Cancel connecting?")
                            })),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens::SPACE_1))
                                .flex_shrink_0()
                                .child(
                                    wp::button(move || store.lang.get().pick("确认", "Confirm"))
                                        .danger()
                                        .small()
                                        .disabled(move || {
                                            let mid = entry_sig.get().mount_id;
                                            store.is_target_busy(&mid)
                                        })
                                        .on_press(move || {
                                            confirm_cancel.set(false);
                                            let e = entry_sig.get_untracked();
                                            store.cancel_mount(e.mount_id, e.display_name);
                                        }),
                                )
                                .child(
                                    wp::button(move || store.lang.get().pick("返回", "Back"))
                                        .ghost()
                                        .small()
                                        .on_press(move || confirm_cancel.set(false)),
                                ),
                        )
                        .into_element()
                } else {
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(tokens::SPACE_2))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .min_w_0()
                                .flex_1()
                                .child(wp::spinner().active(true))
                                .child(wp::caption(move || {
                                    let lang = store.lang.get();
                                    let e = entry_sig.get();
                                    let pct = e.stage_pct.unwrap_or(20);
                                    let detail = e
                                        .stage_detail
                                        .as_deref()
                                        .map(|s| i18n::localize_backend_text(lang, s))
                                        .unwrap_or_else(|| {
                                            lang.pick("正在连接...", "Connecting...").to_owned()
                                        });
                                    format!("{detail} ({pct}%)")
                                })),
                        )
                        .child(
                            wp::button(move || store.lang.get().pick("取消", "Cancel"))
                                .secondary()
                                .small()
                                .disabled(move || {
                                    let mid = entry_sig.get().mount_id;
                                    store.is_target_busy(&mid)
                                })
                                .on_press(move || confirm_cancel.set(true)),
                        )
                        .into_element()
                }
            })
            .into_element(),
            SessionPhase::Unmounting => view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(wp::spinner().active(true))
                .child(wp::caption(move || {
                    let lang = store.lang.get();
                    let e = entry_sig.get();
                    let pct = e.stage_pct.unwrap_or(20);
                    let detail = e
                        .stage_detail
                        .as_deref()
                        .map(|s| i18n::localize_backend_text(lang, s))
                        .unwrap_or_else(|| {
                            lang.pick("正在处理...", "Processing...").to_owned()
                        });
                    format!("{detail} ({pct}%)")
                }))
                .into_element(),
            SessionPhase::Error => view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(
                    view().flex_1().min_w_0().child(wp::caption(move || {
                        let lang = store.lang.get();
                        entry_sig
                            .get()
                            .error
                            .as_deref()
                            .map(|s| i18n::localize_backend_text(lang, s))
                            .unwrap_or_else(|| lang.pick("挂载失败", "Mount failed").to_owned())
                    })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_1))
                        .flex_shrink_0()
                        .child(
                            wp::button(move || store.lang.get().pick("重试", "Retry"))
                                .secondary()
                                .small()
                                .disabled(move || {
                                    let target = entry_sig.get().target;
                                    store.is_target_busy(&target)
                                })
                                .on_press(move || {
                                    let e = entry_sig.get_untracked();
                                    let ro = store.is_ro_preferred(&e.target, e.read_only);
                                    store.mount_target(e.target, ro);
                                }),
                        )
                        .child(
                            wp::button(move || store.lang.get().pick("移除", "Dismiss"))
                                .ghost()
                                .small()
                                .on_press(move || {
                                    let e = entry_sig.get_untracked();
                                    store.dismiss_error_mount(e.mount_id);
                                }),
                        ),
                )
                .into_element(),
            _ => view().into_element(),
        }))
        .into_element()
}

fn tray_host_disk_row(store: AppStore, disk_sig: ReadSignal<HostDiskInfo>) -> AnyElement {
    let has_unsupported = computed(move || {
        disk_sig.with(|d| {
            d.unsupported_reason
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        })
    });

    wp::surface()
        .level(wp::SurfaceLevel::Surface)
        .bordered(true)
        .w_full()
        .p(px(tokens::SPACE_3))
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .min_w_0()
                        .flex_1()
                        .child(view().w(px(8.0)).h(px(8.0)).flex_shrink_0().bg(move || {
                            if has_unsupported.get() {
                                tokens::danger()
                            } else if disk_sig.with(|d| d.has_apple_fs) {
                                tokens::accent_light()
                            } else {
                                tokens::dim()
                            }
                        }))
                        .child(
                            view()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    text(move || {
                                        let d = disk_sig.get();
                                        if d.model.trim().is_empty() {
                                            d.path
                                        } else {
                                            d.model
                                        }
                                    })
                                    .text_size(px(13.0))
                                    .number_of_lines(1),
                                )
                                .child(
                                    text(move || {
                                        let lang = store.lang.get();
                                        let d = disk_sig.get();
                                        if let Some(reason) = d
                                            .unsupported_reason
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            i18n::localize_backend_text(lang, reason)
                                        } else {
                                            let fs = crate::views::detail::host_disk_fs_summary_lang(
                                                &d, lang,
                                            );
                                            format!(
                                                "{} · {fs}",
                                                format_disk_size_decimal(d.size_bytes)
                                            )
                                        }
                                    })
                                    .text_size(px(11.0))
                                    .text_color(move || {
                                        if has_unsupported.get() {
                                            tokens::danger()
                                        } else {
                                            tokens::subtle()
                                        }
                                    })
                                    .number_of_lines(1),
                                ),
                        ),
                )
                .child(
                    wp::button(move || store.lang.get().pick("挂载", "Mount"))
                        .primary()
                        .small()
                        .disabled(move || {
                            let path = disk_sig.get().path;
                            store.is_target_busy(&path) || has_unsupported.get()
                        })
                        .on_press(move || {
                            let d = disk_sig.get_untracked();
                            if d.unsupported_reason
                                .as_deref()
                                .is_some_and(|s| !s.trim().is_empty())
                            {
                                return;
                            }
                            let ro = store.is_ro_preferred(&d.path, d.read_only || d.format_read_only);
                            store.mount_target(d.path, ro);
                        }),
                ),
        )
        .into_element()
}

fn tray_footer(
    store: AppStore,
    mounted_count: Memo<usize>,
    auto_slept: Memo<bool>,
) -> AnyElement {
    let confirm_sleep = signal(false);
    let confirm_eject_all = signal(false);

    view()
        .w_full()
        .p(px(tokens::SPACE_2))
        .bg(move || tokens::chrome())
        .border_t_1()
        .border_color(move || tokens::border())
        .child(dynamic(move || {
            let can_sleep_now = mounted_count.get() > 0 || store.resources.with(|r| r.vm_running);
            if confirm_sleep.get() && !auto_slept.get() && can_sleep_now {
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(tokens::SPACE_2))
                    .child(
                        view().flex_1().min_w_0().child(
                            text(move || {
                                store
                                    .lang
                                    .get()
                                    .pick("确认休眠并释放内存？", "Free VM memory now?")
                            })
                            .text_size(px(12.0))
                            .text_color(move || tokens::foreground())
                            .number_of_lines(1),
                        ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_1))
                            .flex_shrink_0()
                            .child(
                                wp::button(move || {
                                    store.lang.get().pick("确认释放", "Free Now")
                                })
                                .primary()
                                .small()
                                .disabled(move || {
                                    store.has_any_busy_target()
                                        || store.has_transitional_activity()
                                })
                                .on_press(move || {
                                    confirm_sleep.set(false);
                                    store.sleep_now();
                                }),
                            )
                            .child(
                                wp::button(move || store.lang.get().pick("取消", "Cancel"))
                                    .ghost()
                                    .small()
                                    .on_press(move || confirm_sleep.set(false)),
                            ),
                    )
                    .into_element()
            } else if confirm_eject_all.get() && mounted_count.get() >= 1 {
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(tokens::SPACE_2))
                    .child(
                        view().flex_1().min_w_0().child(
                            text(move || {
                                store
                                    .lang
                                    .get()
                                    .pick("确认弹出全部硬盘？", "Eject all drives?")
                            })
                            .text_size(px(12.0))
                            .text_color(move || tokens::foreground())
                            .number_of_lines(1),
                        ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_1))
                            .flex_shrink_0()
                            .child(
                                wp::button(move || {
                                    store.lang.get().pick("确认全弹出", "Eject All")
                                })
                                .danger()
                                .small()
                                .disabled(move || store.has_any_busy_target())
                                .on_press(move || {
                                    confirm_eject_all.set(false);
                                    store.unmount_all(false);
                                }),
                            )
                            .child(
                                wp::button(move || store.lang.get().pick("取消", "Cancel"))
                                    .ghost()
                                    .small()
                                    .on_press(move || confirm_eject_all.set(false)),
                            ),
                    )
                    .into_element()
            } else {
                view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(tokens::SPACE_1))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(tokens::SPACE_1))
                            .child(
                                wp::button(move || store.lang.get().pick("+ 镜像", "+ Image"))
                                    .secondary()
                                    .small()
                                    .on_press(move || {
                                        store.tray_popup_open.set(false);
                                        store.main_window_open.set(true);
                                        store.show_image_modal.set(true);
                                    }),
                            )
                            .child(dynamic(move || {
                                if auto_slept.get() {
                                    wp::button(move || store.lang.get().pick("唤醒", "Wake"))
                                        .small()
                                        .primary()
                                        .disabled(move || store.has_any_busy_target())
                                        .on_press(move || store.wake_from_sleep())
                                        .into_element()
                                } else {
                                    wp::button(move || {
                                        store.lang.get().pick("释放内存", "Free RAM")
                                    })
                                    .secondary()
                                    .small()
                                    .disabled(move || {
                                        store.has_any_busy_target()
                                            || store.has_transitional_activity()
                                            || (mounted_count.get() == 0
                                                && !store.resources.with(|r| r.vm_running))
                                    })
                                    .on_press(move || {
                                        confirm_eject_all.set(false);
                                        confirm_sleep.set(true);
                                    })
                                    .into_element()
                                }
                            }))
                            .child(when(
                                move || mounted_count.get() >= 1,
                                move || {
                                    wp::button(move || {
                                        store.lang.get().pick("全部弹出", "Eject All")
                                    })
                                    .small()
                                    .danger()
                                    .disabled(move || store.has_any_busy_target())
                                    .on_press(move || {
                                        confirm_sleep.set(false);
                                        confirm_eject_all.set(true);
                                    })
                                },
                            )),
                    )
                    .child(
                        wp::button(move || store.lang.get().pick("退出", "Quit"))
                            .ghost()
                            .small()
                            .disabled(move || store.quitting.get())
                            .on_press(move || {
                                store.request_safe_quit();
                            }),
                    )
                    .into_element()
            }
        }))
        .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_popup_title_matches_both_zh_and_en() {
        assert!(is_tray_popup_title(TRAY_POPUP_TITLE_ZH));
        assert!(is_tray_popup_title(TRAY_POPUP_TITLE_EN));
        assert!(is_tray_popup_title(TRAY_POPUP_TITLE));
        assert!(!is_tray_popup_title("AnyMacFS"));
        assert!(!is_tray_popup_title(""));
    }
}
