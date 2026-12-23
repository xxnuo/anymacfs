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
    state::{AppStore, volume_key},
    types::{
        HostDiskInfo, HotplugPromptEvent, MountedDiskEntry, MountedVolumeStatus, SessionPhase,
        format_bytes, format_disk_size_decimal,
    },
};

pub const TRAY_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none"><rect x="3" y="4" width="18" height="16" rx="3" stroke="currentColor" stroke-width="2"/><circle cx="12" cy="11" r="4" stroke="currentColor" stroke-width="1.8"/><circle cx="12" cy="11" r="1.2" fill="currentColor"/><line x1="7" y1="17" x2="17" y2="17" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/></svg>"#;
pub const TRAY_POPUP_TITLE: &str = "AnyMacFS 快捷面板";
pub const TRAY_POPUP_WIDTH: f32 = 380.0;
pub const TRAY_POPUP_HEIGHT: f32 = 480.0;

pub fn tray_tooltip(store: AppStore) -> String {
    if store.has_transitional_activity() {
        return "AnyMacFS - 正在处理磁盘操作".to_owned();
    }
    let mounted = store.mounted_count();
    if mounted > 0 {
        return format!("AnyMacFS - 已挂载 {mounted} 块磁盘");
    }
    if store.status.with(|s| s.auto_slept) {
        return "AnyMacFS - 已休眠 · 内存已释放".to_owned();
    }
    "AnyMacFS - 常驻待命".to_owned()
}

pub fn install_desktop_tray(store: AppStore) {
    if !store.is_desktop_native() {
        return;
    }
    set_quit_mode(QuitMode::Explicit);
    effect(move || {
        let tooltip = tray_tooltip(store);
        let mounted = store.mounted_count();
        let busy = store.has_transitional_activity();
        let can_sleep = !busy && mounted > 0;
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
                    MenuItem::new("打开快捷操作小窗").on_select(move || {
                        crate::backend::notify_tray_interaction();
                        store.tray_popup_open.set(true);
                    }),
                    MenuItem::new("打开主界面").on_select(move || {
                        store.tray_popup_open.set(false);
                        store.main_window_open.set(true);
                    }),
                    MenuItem::separator(),
                    MenuItem::new("立即释放内存")
                        .disabled(!can_sleep)
                        .on_select(move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                            store.request_sleep_now();
                        }),
                    MenuItem::new("全部安全弹出")
                        .disabled(mounted == 0 || busy)
                        .on_select(move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                            store.request_unmount_all();
                        }),
                    MenuItem::separator(),
                    MenuItem::new("退出 AnyMacFS").on_select(move || {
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
        if ev.has_apple_fs { "Apple FS" } else { "外置磁盘" }
    } else {
        ev.fs_summary.as_str()
    };
    notify_desktop(
        &format!("anymacfs-hotplug-{}", ev.seq),
        "检测到新插入磁盘",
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
        .title(TRAY_POPUP_TITLE)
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
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .border_1()
        .border_color(move || tokens::border())
        .text_color(move || tokens::foreground())
        .child(tray_header(store))
        .child(when(
            move || store.tray_notice.with(Option::is_some),
            move || {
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
                .close_label("关闭")
                .on_close(move || store.dismiss_tray_notice())
            },
        ))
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
                            || {
                                wp::empty_state("未检测到外置磁盘")
                                    .icon(IconName::Disk)
                                    .description("插入 Mac 移动硬盘或挂载磁盘镜像。")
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
                    wp::button("主界面")
                        .secondary()
                        .small()
                        .on_press(move || {
                            store.tray_popup_open.set(false);
                            store.main_window_open.set(true);
                        }),
                )
                .child(
                    wp::icon_button(IconName::Close, "关闭快捷小窗")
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
                            if let Some(ev) = ev_sig.get() {
                                let model = if ev.model.trim().is_empty() {
                                    ev.device
                                } else {
                                    ev.model
                                };
                                format!(
                                    "新插入: {model} ({})",
                                    format_disk_size_decimal(ev.size_bytes)
                                )
                            } else {
                                String::new()
                            }
                        }))
                        .child(
                            wp::alert_action()
                                .child(
                                    wp::button("立即挂载")
                                        .primary()
                                        .small()
                                        .disabled(move || store.action_busy.get())
                                        .on_press(move || {
                                            if let Some(ev) = ev_sig.get_untracked() {
                                                store.dismiss_hotplug(ev.seq);
                                                store.mount_target(ev.device, false);
                                            }
                                        }),
                                )
                                .child(
                                    wp::button("只读")
                                        .secondary()
                                        .small()
                                        .disabled(move || store.action_busy.get())
                                        .on_press(move || {
                                            if let Some(ev) = ev_sig.get_untracked() {
                                                store.dismiss_hotplug(ev.seq);
                                                store.mount_target(ev.device, true);
                                            }
                                        }),
                                )
                                .child(
                                    wp::button("忽略")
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
                        .child(
                            wp::badge(move || match phase.get() {
                                SessionPhase::Mounted => {
                                    if entry_sig.get().read_only { "只读" } else { "可读写" }
                                }
                                SessionPhase::Locked => "已加密",
                                SessionPhase::Booting => "连接中",
                                SessionPhase::Unmounting => "弹出中",
                                SessionPhase::Error => "失败",
                                _ => "待命",
                            })
                            .variant(move || match phase.get() {
                                SessionPhase::Mounted => BadgeVariant::Success,
                                SessionPhase::Locked
                                | SessionPhase::Booting
                                | SessionPhase::Unmounting => BadgeVariant::Warning,
                                SessionPhase::Error => BadgeVariant::Danger,
                                _ => BadgeVariant::Default,
                            }),
                        ),
                )
                .child(when(
                    move || phase.get() == SessionPhase::Mounted,
                    move || {
                        dynamic(move || {
                            if confirm_eject.get() {
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(tokens::SPACE_1))
                                    .child(
                                        wp::button("确认")
                                            .small()
                                            .danger()
                                            .disabled(move || store.action_busy.get())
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
                                        wp::button("取消")
                                            .small()
                                            .ghost()
                                            .on_press(move || confirm_eject.set(false)),
                                    )
                                    .into_element()
                            } else {
                                wp::button("弹出")
                                    .small()
                                    .danger()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || confirm_eject.set(true))
                                    .into_element()
                            }
                        })
                    },
                )),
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
                                        let is_enc = vol_sig.get_untracked().encrypted;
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
                                                    .child(
                                                        wp::wp_icon(if is_enc {
                                                            IconName::Lock
                                                        } else {
                                                            IconName::Disk
                                                        })
                                                        .size(12.0),
                                                    )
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
                                                wp::button("打开")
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
                                wp::button("打开文件夹")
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
                let has_unlocked = computed(move || {
                    entry_sig.with(|e| e.volumes.iter().any(|v| !v.locked))
                });
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_1))
                    .child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_1))
                            .child(
                                view().flex_1().min_w_0().child(
                                    wp::password_box()
                                        .small()
                                        .placeholder("输入磁盘密码")
                                        .value(move || Some(passphrase.get()))
                                        .on_change(move |v: &SharedString| {
                                            passphrase.set(v.clone())
                                        }),
                                ),
                            )
                            .child(
                                wp::button("解锁")
                                    .primary()
                                    .small()
                                    .on_press(move || {
                                        let e = entry_sig.get_untracked();
                                        let dev = e
                                            .locked_devices
                                            .first()
                                            .cloned()
                                            .unwrap_or_default();
                                        store.unlock_disk(
                                            Some(e.mount_id),
                                            dev,
                                            passphrase.get_untracked().to_string(),
                                        );
                                    }),
                            )
                            .child(dynamic(move || {
                                if confirm_cancel.get() {
                                    view()
                                        .flex_row()
                                        .gap(px(tokens::SPACE_1))
                                        .child(
                                            wp::button("确认")
                                                .danger()
                                                .small()
                                                .disabled(move || store.action_busy.get())
                                                .on_press(move || {
                                                    confirm_cancel.set(false);
                                                    let e = entry_sig.get_untracked();
                                                    store.cancel_mount(e.mount_id, e.display_name);
                                                }),
                                        )
                                        .child(
                                            wp::button("返回")
                                                .ghost()
                                                .small()
                                                .on_press(move || confirm_cancel.set(false)),
                                        )
                                        .into_element()
                                } else {
                                    wp::button("取消")
                                        .secondary()
                                        .small()
                                        .disabled(move || store.action_busy.get())
                                        .on_press(move || confirm_cancel.set(true))
                                        .into_element()
                                }
                            })),
                    )
                    .child(when(
                        move || has_unlocked.get(),
                        move || {
                            view().w_full().flex_row().child(
                                wp::button("跳过加密分区")
                                    .secondary()
                                    .small()
                                    .disabled(move || store.action_busy.get())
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
            SessionPhase::Booting => view()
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
                            let e = entry_sig.get();
                            let pct = e.stage_pct.unwrap_or(20);
                            format!(
                                "{} ({pct}%)",
                                e.stage_detail.unwrap_or_else(|| "正在连接...".to_owned())
                            )
                        })),
                )
                .child(dynamic(move || {
                    if confirm_cancel.get() {
                        view()
                            .flex_row()
                            .gap(px(tokens::SPACE_1))
                            .child(
                                wp::button("确认")
                                    .danger()
                                    .small()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || {
                                        confirm_cancel.set(false);
                                        let e = entry_sig.get_untracked();
                                        store.cancel_mount(e.mount_id, e.display_name);
                                    }),
                            )
                            .child(
                                wp::button("返回")
                                    .ghost()
                                    .small()
                                    .on_press(move || confirm_cancel.set(false)),
                            )
                            .into_element()
                    } else {
                        wp::button("取消")
                            .secondary()
                            .small()
                            .disabled(move || store.action_busy.get())
                            .on_press(move || confirm_cancel.set(true))
                            .into_element()
                    }
                }))
                .into_element(),
            SessionPhase::Unmounting => view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(wp::spinner().active(true))
                .child(wp::caption(move || {
                    let e = entry_sig.get();
                    let pct = e.stage_pct.unwrap_or(20);
                    format!("{} ({pct}%)", e.stage_detail.unwrap_or_else(|| "正在处理...".to_owned()))
                }))
                .into_element(),
            SessionPhase::Error => view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(wp::caption(move || {
                    entry_sig
                        .get()
                        .error
                        .unwrap_or_else(|| "挂载失败".to_owned())
                }))
                .child(
                    wp::button("重试")
                        .secondary()
                        .small()
                        .on_press(move || {
                            let e = entry_sig.get_untracked();
                            let ro = store.is_ro_preferred(&e.target, e.read_only);
                            store.mount_target(e.target, ro);
                        }),
                )
                .into_element(),
            _ => view().into_element(),
        }))
        .into_element()
}

fn tray_host_disk_row(store: AppStore, disk_sig: ReadSignal<HostDiskInfo>) -> AnyElement {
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
                            if disk_sig.with(|d| d.has_apple_fs) {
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
                                        let d = disk_sig.get();
                                        let fs = crate::views::detail::host_disk_fs_summary(&d);
                                        format!("{} · {fs}", format_disk_size_decimal(d.size_bytes))
                                    })
                                    .text_size(px(11.0))
                                    .text_color(move || tokens::subtle())
                                    .number_of_lines(1),
                                ),
                        ),
                )
                .child(
                    wp::button("挂载")
                        .primary()
                        .small()
                        .disabled(move || store.action_busy.get())
                        .on_press(move || {
                            let d = disk_sig.get_untracked();
                            let ro = store.is_ro_preferred(&d.path, d.read_only);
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
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_1))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_1))
                .child(
                    wp::button("+ 镜像")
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
                        wp::button("唤醒")
                            .small()
                            .primary()
                            .disabled(move || store.action_busy.get())
                            .on_press(move || store.wake_from_sleep())
                            .into_element()
                    } else if confirm_sleep.get() {
                        view()
                            .flex_row()
                            .gap(px(tokens::SPACE_1))
                            .child(
                                wp::button("确认释放")
                                    .primary()
                                    .small()
                                    .on_press(move || {
                                        confirm_sleep.set(false);
                                        store.sleep_now();
                                    }),
                            )
                            .child(
                                wp::button("取消")
                                    .ghost()
                                    .small()
                                    .on_press(move || confirm_sleep.set(false)),
                            )
                            .into_element()
                    } else {
                        wp::button("释放内存")
                            .secondary()
                            .small()
                            .disabled(move || {
                                store.action_busy.get()
                                    || store.has_transitional_activity()
                                    || mounted_count.get() == 0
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
                        dynamic(move || {
                            if confirm_eject_all.get() {
                                view()
                                    .flex_row()
                                    .gap(px(tokens::SPACE_1))
                                    .child(
                                        wp::button("确认全弹出")
                                            .danger()
                                            .small()
                                            .on_press(move || {
                                                confirm_eject_all.set(false);
                                                store.unmount_all(false);
                                            }),
                                    )
                                    .child(
                                        wp::button("取消")
                                            .ghost()
                                            .small()
                                            .on_press(move || confirm_eject_all.set(false)),
                                    )
                                    .into_element()
                            } else {
                                wp::button("全部弹出")
                                    .small()
                                    .danger()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || {
                                        confirm_sleep.set(false);
                                        confirm_eject_all.set(true);
                                    })
                                    .into_element()
                            }
                        })
                    },
                )),
        )
        .child(
            wp::button("退出")
                .ghost()
                .small()
                .disabled(move || store.quitting.get())
                .on_press(move || {
                    store.request_safe_quit();
                }),
        )
        .into_element()
}
