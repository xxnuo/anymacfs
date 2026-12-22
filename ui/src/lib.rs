pub mod api;
pub mod backend;
pub mod state;
pub mod tray;
pub mod types;
pub mod views;

use nsh_core::{
    Size as WindowSize,
    desktop::{TitleBarControls, TitleBarOptions, TitleBarStyle, WindowAttributes},
    element::desktop::window as app_window,
    prelude::*,
};
use nsh_wpui::{self as wp, BadgeVariant, IconName, ThemeMode, WpAccent, tokens};

pub use state::{AppStore, DetailTab, SelectedItem};
use types::{HostDiskInfo, MountedDiskEntry, SessionPhase, format_disk_size_decimal};

#[component]
pub fn AnymacfsApp() -> impl IntoElement {
    wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
    let store = AppStore::create();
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
                .attributes({
                    let mut bar = TitleBarOptions::default();
                    bar.style = TitleBarStyle::Hidden;
                    bar.height = Some(px(48.0));
                    bar.controls = TitleBarControls::System;
                    let mut attrs = WindowAttributes::default();
                    attrs.title_bar = Some(bar);
                    attrs
                })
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
    effect({
        let pending = store.pending_terminal_closes;
        let api = store.api;
        move || {
            let sids = pending.get();
            if sids.is_empty() {
                return;
            }
            let _ = pending.try_set(Vec::new());
            for sid in sids {
                spawn(async move {
                    let _ = api.terminal_close(&sid).await;
                });
            }
        }
    });

    view()
        .relative()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .text_color(move || tokens::foreground())
        .child(top_toolbar(store))
        .child(when(
            move || store.has_transitional_activity(),
            || wp::performance_progress_bar().active(true),
        ))
        .child(hotplug_banner(store))
        .child(status_alerts_strip(store))
        .child(unplug_notices_strip(store))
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
        .child(views::detail::image_mount_modal(store))
        .child(views::detail::host_conflict_dialog(store))
        .child(views::detail::busy_process_dialog(store))
        .child(toast_banner(store))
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

    wp::title_bar()
        .h(px(48.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_3))
                .min_w_0()
                .child(
                    text("AnyMacFS")
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .number_of_lines(1)
                        .text_color(move || tokens::foreground()),
                )
                .child(
                    wp::badge(move || store.status_pill_text())
                        .preserve_case(true)
                        .variant(move || status_variant.get()),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .flex_shrink_0()
                .child(
                    wp::button("挂载镜像")
                        .secondary()
                        .small()
                        .on_press(move || store.show_image_modal.set(true)),
                )
                .child(
                    wp::button("刷新")
                        .secondary()
                        .small()
                        .disabled(move || store.refreshing.get())
                        .on_press(move || store.refresh_all()),
                )
                .child(when(
                    move || mounted_count.get() >= 2,
                    move || {
                        wp::button("全部弹出")
                            .danger()
                            .small()
                            .disabled(move || store.action_busy.get())
                            .on_press(move || store.unmount_all(false))
                    },
                ))
                .child(
                    wp::button("设置与日志")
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
                    wp::button(move || match store.theme_mode.get() {
                        ThemeMode::Dark => "浅色",
                        _ => "深色",
                    })
                    .secondary()
                    .small()
                    .accessibility_label("切换深色或浅色主题")
                    .on_press(move || store.toggle_theme()),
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
                .px(px(tokens::SPACE_4))
                .py(px(tokens::SPACE_2))
                .bg(move || tokens::surface())
                .border_b_1()
                .border_color(move || tokens::border())
                .border_l(px(tokens::ACCENT_BAR))
                .border_l_color(move || tokens::accent())
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    text(move || {
                        let Some(ev) = ev_sig.get() else {
                            return String::new();
                        };
                        let model = if ev.model.trim().is_empty() {
                            ev.device
                        } else {
                            ev.model
                        };
                        let fs = if ev.fs_summary.trim().is_empty() {
                            if ev.has_apple_fs { "Apple FS" } else { "外置磁盘" }
                        } else {
                            ev.fs_summary.as_str()
                        };
                        format!(
                            "检测到新插入移动硬盘: {model} ({} · {fs})",
                            format_disk_size_decimal(ev.size_bytes)
                        )
                    })
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || tokens::foreground()),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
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
                            wp::button("只读挂载")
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
            move || store.auth_unauthorized.get(),
            move || {
                view()
                    .w_full()
                    .px(px(tokens::SPACE_4))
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
                        text("需要 WEB_TOKEN 访问令牌认证")
                            .text_size(px(13.0))
                            .text_color(move || tokens::warning()),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .child(
                                view().w(px(220.0)).child(
                                    wp::password_box()
                                        .small()
                                        .placeholder("输入 WEB_TOKEN")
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
                                    .secondary()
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
                    .px(px(tokens::SPACE_4))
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
                    .gap(px(tokens::SPACE_2))
                    .child(
                        text(move || {
                            let err = store
                                .conn_error
                                .get()
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "无法连接到 AnyMacFS 后端".to_owned());
                            format!("后端离线: {err}")
                        })
                        .text_size(px(tokens::TYPE_CAPTION))
                        .text_color(move || tokens::danger()),
                    )
                    .child(
                        wp::button("重试")
                            .secondary()
                            .small()
                            .on_press(move || store.refresh_all()),
                    )
            },
        ))
        .into_element()
}

fn unplug_notices_strip(store: AppStore) -> AnyElement {
    when(
        move || store.pending_unplug_notices.with(|l| !l.is_empty()),
        move || {
            view()
                .w_full()
                .flex_col()
                .child(each(
                    move || store.pending_unplug_notices.get(),
                    |n: &state::UnplugNotice| n.id.clone(),
                    move |notice_sig, _| {
                        let id = notice_sig.get_untracked().id;
                        view()
                            .w_full()
                            .px(px(tokens::SPACE_4))
                            .py(px(tokens::SPACE_2))
                            .bg(move || tokens::surface())
                            .border_b_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::success())
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(tokens::SPACE_2))
                            .child(
                                text(move || {
                                    let n = notice_sig.get();
                                    format!("{} · {}", n.display_name, n.message)
                                })
                                .text_size(px(tokens::TYPE_CAPTION))
                                .text_color(move || tokens::foreground()),
                            )
                            .child(
                                wp::button("关闭")
                                    .ghost()
                                    .small()
                                    .on_press(move || store.dismiss_unplug_notice(id.clone())),
                            )
                    },
                ))
        },
    )
    .into_element()
}

fn toast_banner(store: AppStore) -> AnyElement {
    when(
        move || store.toast.with(Option::is_some),
        move || {
            let is_err =
                computed(move || store.toast.with(|t| t.as_ref().is_some_and(|x| x.is_error)));
            view()
                .absolute()
                .bottom(px(16.0))
                .right(px(16.0))
                .max_w(px(420.0))
                .px(px(tokens::SPACE_4))
                .py(px(8.0))
                .border_1()
                .border_color(move || tokens::border())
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
                    text(move || store.toast.get().map(|t| t.message).unwrap_or_default())
                        .text_size(px(tokens::TYPE_CAPTION))
                        .text_color(move || tokens::on_accent()),
                )
                .child(
                    wp::button("关闭")
                        .secondary()
                        .small()
                        .on_press(move || store.dismiss_toast()),
                )
        },
    )
    .into_element()
}

fn disk_sidebar(store: AppStore) -> AnyElement {
    let mounted_devs = computed(move || store.mounted_devices());
    let mounted_imgs = computed(move || store.mounted_images());
    let ext_disks = computed(move || store.external_host_disks());
    let sys_disks = computed(move || store.system_host_disks());
    let selection = computed(move || store.effective_selection());

    view()
        .w(px(252.0))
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
                            .child(sidebar_group_header("外置与 Mac 磁盘"))
                            .child(when(
                                move || {
                                    mounted_devs.with(Vec::is_empty)
                                        && ext_disks.with(Vec::is_empty)
                                },
                                || {
                                    view()
                                        .px(px(tokens::SPACE_2))
                                        .py(px(6.0))
                                        .child(wp::caption("暂无外置 Mac 磁盘"))
                                },
                            ))
                            .child(each(
                                mounted_devs,
                                |m: &MountedDiskEntry| format!("md:{}", m.mount_id),
                                move |sig, _| sidebar_mount_row(store, sig, selection),
                            ))
                            .child(each(
                                ext_disks,
                                |d: &HostDiskInfo| format!("hd:{}", d.path),
                                move |sig, _| sidebar_host_disk_row(store, sig, selection),
                            )),
                    )
                    .child(
                        view()
                            .w_full()
                            .flex_col()
                            .gap(px(2.0))
                            .child(sidebar_group_header("磁盘镜像"))
                            .child(each(
                                mounted_imgs,
                                |m: &MountedDiskEntry| format!("mi:{}", m.mount_id),
                                move |sig, _| sidebar_mount_row(store, sig, selection),
                            ))
                            .child(
                                view().pt(px(2.0)).child(
                                    wp::button("+ 选择镜像文件")
                                        .secondary()
                                        .small()
                                        .on_press(move || store.pick_local_image()),
                                ),
                            ),
                    ),
            ),
        )
        .child(when(
            move || sys_disks.with(|l| !l.is_empty()),
            move || {
                view()
                    .w_full()
                    .border_t_1()
                    .border_color(move || tokens::border())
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
                            .on_press(move || {
                                store.system_disks_expanded.update(|v| *v = !*v)
                            })
                            .child(
                                text(move || {
                                    format!("其他非 Mac 磁盘 ({})", sys_disks.with(Vec::len))
                                })
                                .text_size(px(tokens::TYPE_CAPTION))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(move || tokens::subtle()),
                            )
                            .child(wp::wp_icon(IconName::ChevronDown).size(12.0)),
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
                    ))
            },
        ))
        .into_element()
}

fn sidebar_group_header(label: &'static str) -> AnyElement {
    view()
        .px(px(tokens::SPACE_2))
        .py(px(4.0))
        .child(
            text(label)
                .text_size(px(tokens::TYPE_CAPTION))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || tokens::subtle()),
        )
        .into_element()
}

fn sidebar_mount_row(
    store: AppStore,
    sig: ReadSignal<MountedDiskEntry>,
    selection: Memo<Option<SelectedItem>>,
) -> AnyElement {
    let init = sig.get_untracked();
    let mid = init.mount_id.clone();
    let mid_sel = mid.clone();
    let mid_eject = mid.clone();
    let name_eject = init.display_name.clone();
    let is_selected = computed(move || {
        !store.show_settings.get()
            && selection.get() == Some(SelectedItem::Mount(mid_sel.clone()))
    });
    let phase = computed(move || sig.get().phase);
    let subtitle = computed(move || {
        let e = sig.get();
        let total: u64 = e.volumes.iter().map(|v| v.capacity_bytes).sum();
        let fs = views::detail::mount_fs_summary(&e);
        if total > 0 {
            format!("{} · {fs}", format_disk_size_decimal(total))
        } else {
            fs
        }
    });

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
        .justify_between()
        .gap(px(tokens::SPACE_2))
        .on_press(move || store.select_mount(mid.clone()))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(view().w(px(8.0)).h(px(8.0)).flex_shrink_0().bg(move || {
                    match phase.get() {
                        SessionPhase::Mounted => tokens::success(),
                        SessionPhase::Locked | SessionPhase::Booting | SessionPhase::Unmounting => {
                            tokens::warning()
                        }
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
                            text(move || sig.get().display_name)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .number_of_lines(1)
                                .text_color(move || tokens::foreground()),
                        )
                        .child(
                            text(move || subtitle.get())
                                .text_size(px(tokens::TYPE_CAPTION))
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
                            let name_e = name_eject.clone();
                            wp::button("弹出")
                                .ghost()
                                .small()
                                .accessibility_label(format!("安全弹出 {name_e}"))
                                .disabled(move || store.action_busy.get())
                                .on_press(move || {
                                    store.unmount_disk(mid_e.clone(), name_e.clone(), false)
                                })
                        }
                    },
                ))
                .child(when(
                    move || matches!(phase.get(), SessionPhase::Booting | SessionPhase::Locked),
                    {
                        let mid_c = mid_eject.clone();
                        let name_c = name_eject.clone();
                        move || {
                            let mid_c = mid_c.clone();
                            let name_c = name_c.clone();
                            wp::button("取消")
                                .ghost()
                                .small()
                                .accessibility_label(format!("取消挂载 {name_c}"))
                                .disabled(move || store.action_busy.get())
                                .on_press(move || store.cancel_mount(mid_c.clone(), name_c.clone()))
                        }
                    },
                )),
        )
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
        .on_press(move || store.select_host_disk(path.clone()))
        .child(view().w(px(8.0)).h(px(8.0)).flex_shrink_0().bg(move || {
            if sig.with(|d| d.has_apple_fs) {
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
                            views::detail::host_disk_fs_summary(&d)
                        )
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .number_of_lines(1)
                    .text_color(move || tokens::subtle()),
                ),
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

    struct NativeBackendGuard;
    impl Drop for NativeBackendGuard {
        fn drop(&mut self) {
            clear_native_backend();
        }
    }

    fn start_headless<C: Component>(viewport: Viewport<nsh_core::Points>) -> Headless
    where
        C::Props: Default,
    {
        let mut config = EngineConfig {
            viewport,
            clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
            ..EngineConfig::new(nsh_testing::windowed_root::<C>())
        };
        config.environment.os = Os::Linux;
        let mut app = Headless::start(config).unwrap();
        app.first_render().unwrap();
        app
    }

    fn start_app() -> Headless {
        clear_native_backend();
        start_headless::<AnymacfsApp>(Viewport::new(px(1060.0), px(680.0)))
    }

    #[test]
    fn master_detail_shell_has_no_legacy_appbar_or_accent_bloat() {
        let mut app = start_app();
        app.wait_for("text:AnyMacFS").unwrap();
        app.wait_for("text:外置与 Mac 磁盘").unwrap();
        app.wait_for("text:磁盘镜像").unwrap();
        app.wait_for("text:插入 Mac 移动硬盘，或选择磁盘镜像文件").unwrap();
        app.wait_for("text:默认开启闲置 5 分钟自动释放虚拟机内存").unwrap();
        app.wait_for("text:浅色").unwrap();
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

        app.press("text:浅色").unwrap();
        app.wait_for("text:深色").unwrap();
        app.press("text:深色").unwrap();
        app.wait_for("text:浅色").unwrap();
    }

    #[test]
    fn settings_view_shows_idle_presets_hotplug_and_logs() {
        let mut app = start_app();
        app.press("text:设置与日志").unwrap();
        app.wait_for("text:常驻与内存释放").unwrap();
        app.wait_for("text:1 分钟").unwrap();
        app.wait_for("text:5 分钟 (默认)").unwrap();
        app.wait_for("text:15 分钟").unwrap();
        app.wait_for("text:30 分钟").unwrap();
        app.wait_for("text:不自动释放").unwrap();
        app.wait_for("text:立即释放内存").unwrap();
        app.wait_for("text:热插拔提示").unwrap();
        app.wait_for("text:运行日志").unwrap();
        app.wait_for("text:命令行与 API 说明").unwrap();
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

        app.press("text:文件").unwrap();
        app.wait_for("text:当前路径: /TimeMachine/Macintosh HD").unwrap();
        app.press("text:终端").unwrap();
        app.wait_for("text:macOS 恢复环境终端").unwrap();
        app.wait_for("text:宿主机终端").unwrap();
        app.press("text:卷与概览").unwrap();
        app.wait_for("text:Macintosh HD").unwrap();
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
        let _guard = NativeBackendGuard;
        let called = Arc::new(AtomicBool::new(false));
        register_native_backend(Arc::new(MockBackend {
            called_sleep: Arc::clone(&called),
        }));
        let mut app = start_headless::<DirectBackendSleepHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:立即释放内存").unwrap();
        app.press("text:立即释放内存").unwrap();
        app.wait_for("text:slept").unwrap();
        assert!(called.load(Ordering::SeqCst), "expected POST /api/v1/idle/sleep via NativeBackend");
    }

    struct StatefulUiBackend {
        fs_list_calls: Arc<std::sync::atomic::AtomicUsize>,
        term_close_calls: Arc<std::sync::atomic::AtomicUsize>,
        force_unmount_called: Arc<AtomicBool>,
        sleep_busy: bool,
        png_bytes: Vec<u8>,
        downloaded_image: Arc<AtomicBool>,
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
                    body: br#"{"phase":"mounted","idle_timeout_secs":300,"can_elevate":true,"mounts":[{"mount_id":"m1","display_name":"MacDisk","target":"/dev/sdb","mount_point":"/mnt/m1","finder_root":"/MacDisk","phase":"mounted","volumes":[{"vol_id":1,"name":"Data","dev":"disk4s1","fs_type":"apfs","capacity_bytes":1000,"free_bytes":500,"finder_path":"/MacDisk/Data"}]}]}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query == "/api/v1/disks" {
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"disks":[]}"#.to_vec(),
                });
            }
            if method == "GET" && path_and_query.starts_with("/api/v1/fs/list") {
                self.fs_list_calls.fetch_add(1, Ordering::SeqCst);
                let body = if path_and_query.contains("MacDisk2") {
                    br#"{"path":"/MacDisk2","read_only":false,"entries":[{"name":"second.txt","path":"/MacDisk2/second.txt","kind":"file","size_bytes":12,"modified_ms":1000,"ext":"txt"}]}"#.to_vec()
                } else {
                    br#"{"path":"/MacDisk/Data","read_only":false,"entries":[{"name":"photo.png","path":"/MacDisk/Data/photo.png","kind":"file","size_bytes":68,"modified_ms":1000,"ext":"png"}]}"#.to_vec()
                };
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body,
                });
            }
            if method == "GET" && path_and_query.starts_with("/api/v1/fs/download") {
                self.downloaded_image.store(true, Ordering::SeqCst);
                return Ok(BackendReply {
                    status: 200,
                    content_type: "image/png".to_owned(),
                    body: self.png_bytes.clone(),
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
            if method == "POST" && path_and_query == "/api/v1/terminal/open" {
                return Ok(BackendReply {
                    status: 503,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":false,"error":"service_unavailable","message":"vm not booted detail"}"#.to_vec(),
                });
            }
            if method == "POST" && path_and_query == "/api/v1/terminal/close" {
                self.term_close_calls.fetch_add(1, Ordering::SeqCst);
                return Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true}"#.to_vec(),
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
    fn polling_updates_preserve_finder_modal_snapshots_and_preview_bytes() {
        let status_hit = Arc::new(AtomicBool::new(false));
        let status_hit_clone = Arc::clone(&status_hit);
        struct PollingMockBackend {
            status_body: Arc<std::sync::Mutex<Vec<u8>>>,
            status_hit: Arc<AtomicBool>,
            fs_list_calls: Arc<std::sync::atomic::AtomicUsize>,
            png_bytes: Vec<u8>,
            downloaded_image: Arc<AtomicBool>,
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
                if method == "GET" && path_and_query.starts_with("/api/v1/fs/list") {
                    self.fs_list_calls.fetch_add(1, Ordering::SeqCst);
                    let body = if path_and_query.contains("MacDisk2") {
                        br#"{"path":"/MacDisk2","read_only":false,"entries":[{"name":"second.txt","path":"/MacDisk2/second.txt","kind":"file","size_bytes":12,"modified_ms":1000,"ext":"txt"}]}"#.to_vec()
                    } else {
                        br#"{"path":"/MacDisk/Data","read_only":false,"entries":[{"name":"photo.png","path":"/MacDisk/Data/photo.png","kind":"file","size_bytes":68,"modified_ms":1000,"ext":"png"}]}"#.to_vec()
                    };
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body,
                    });
                }
                if method == "GET" && path_and_query.starts_with("/api/v1/fs/download") {
                    self.downloaded_image.store(true, Ordering::SeqCst);
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "image/png".to_owned(),
                        body: self.png_bytes.clone(),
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
                "can_elevate": true,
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

        let _guard = NativeBackendGuard;
        let status_body = Arc::new(std::sync::Mutex::new(make_status_json(0, 500)));
        let fs_list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let downloaded_image = Arc::new(AtomicBool::new(false));
        let png_bytes = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R',
        ];
        register_native_backend(Arc::new(PollingMockBackend {
            status_body: Arc::clone(&status_body),
            status_hit: status_hit_clone,
            fs_list_calls: Arc::clone(&fs_list_calls),
            png_bytes,
            downloaded_image: Arc::clone(&downloaded_image),
        }));

        #[component]
        fn StabilityHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                idle_timeout_secs: 300,
                can_elevate: true,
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

        // Expand APFS snapshots and trigger refreshes changing stats/free_bytes; panel must stay expanded.
        app.press("text:APFS 快照").unwrap();
        app.wait_for("text:收起 APFS 快照").unwrap();
        for i in 1..=3u64 {
            *status_body.lock().unwrap() = make_status_json(i * 10, 500 - i);
            app.press("text:刷新 >> nth=0").unwrap();
            app.wait_for(&format!("text:已用 {} B / 1000 B · 可用 {} B", 500 + i, 500 - i))
                .unwrap();
        }
        app.wait_for("text:收起 APFS 快照").unwrap();

        // Open Finder -> must auto-enter /MacDisk/Data (not "/"), load photo.png once, keep modal alive across polling.
        // Also start background polling so status updates run while the dialog overlay is open!
        app.press("text:文件").unwrap();
        app.wait_for("text:当前路径: /MacDisk/Data").unwrap();
        app.wait_for("text:photo.png").unwrap();
        let calls_before = fs_list_calls.load(Ordering::SeqCst);
        app.press("text:新建文件夹").unwrap();
        app.wait_for("text:确定").unwrap();
        *status_body.lock().unwrap() = make_status_json(99, 401);
        status_hit.store(false, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while !status_hit.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = app.settle();
        app.wait_for("text:确定").unwrap();
        assert_eq!(fs_list_calls.load(Ordering::SeqCst), calls_before);
        app.press("text:取消").unwrap();

        // Open PNG preview -> must fetch image bytes via NativeBackend (zero HTTP).
        app.press("text:photo.png").unwrap();
        app.wait_for("text:导出...").unwrap();
        assert!(downloaded_image.load(Ordering::SeqCst));

        // Switch sidebar mount -> Finder automatically switches to /MacDisk2.
        app.press("text:MacDisk2 >> nth=0").unwrap();
        app.wait_for("text:当前路径: /MacDisk2").unwrap();
        app.wait_for("text:second.txt").unwrap();
    }

    #[test]
    fn sleep_busy_dialog_and_access_denied_banner_work() {
        let _guard = NativeBackendGuard;
        let force_unmount = Arc::new(AtomicBool::new(false));
        register_native_backend(Arc::new(StatefulUiBackend {
            fs_list_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            term_close_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            force_unmount_called: Arc::clone(&force_unmount),
            sleep_busy: true,
            png_bytes: Vec::new(),
            downloaded_image: Arc::new(AtomicBool::new(false)),
        }));

        #[component]
        fn BusyAndPrivHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                idle_timeout_secs: 300,
                can_elevate: true,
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
        app.wait_for("text:需要管理员权限").unwrap();
        app.wait_for("text:提权重启").unwrap();
        app.wait_for("text:复制 sudo 命令").unwrap();

        // Trigger sleep -> returns 409 mount_busy -> opens busy process modal -> force unmount.
        app.press("text:设置与日志").unwrap();
        app.wait_for("text:立即释放内存").unwrap();
        app.press("text:立即释放内存").unwrap();
        app.wait_for("text:硬盘正被程序占用").unwrap();
        app.wait_for("text:4242").unwrap();
        app.press("text:强制弹出").unwrap();
        app.wait_for("text:ejected").unwrap();
        assert!(force_unmount.load(Ordering::SeqCst));
    }

    #[test]
    fn terminal_tab_error_detail_fallback_and_cleanup_close() {
        struct TermMockBackend {
            term_close_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl NativeBackend for TermMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/terminal/open" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    if j.get("target").and_then(|v| v.as_str()) == Some("guest") {
                        return Ok(BackendReply {
                            status: 503,
                            content_type: "application/json".to_owned(),
                            body: br#"{"ok":false,"error":"service_unavailable","message":"vm not booted detail"}"#.to_vec(),
                        });
                    }
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true,"session_id":"pty-host-1"}"#.to_vec(),
                    });
                }
                if method == "GET" && path_and_query.starts_with("/api/v1/terminal/poll") {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true,"data_hex":""}"#.to_vec(),
                    });
                }
                if method == "POST" && path_and_query == "/api/v1/terminal/close" {
                    self.term_close_calls.fetch_add(1, Ordering::SeqCst);
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true}"#.to_vec(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"disks":[]}"#.to_vec(),
                })
            }
        }

        let _guard = NativeBackendGuard;
        let close_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        register_native_backend(Arc::new(TermMockBackend {
            term_close_calls: Arc::clone(&close_calls),
        }));

        #[component]
        fn TermHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.disks.set(types::DiskListResult {
                disks: vec![HostDiskInfo {
                    path: "/dev/sdb".to_owned(),
                    model: "External SSD".to_owned(),
                    size_bytes: 500_000_000_000,
                    usb_external: true,
                    has_apple_fs: true,
                    ..Default::default()
                }],
                guest_disks: None,
            });
            main_shell(store)
        }

        let mut app = start_headless::<TermHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.press("text:终端").unwrap();
        app.wait_for("text:宿主机终端").unwrap();
        app.wait_for("text:macOS 恢复环境终端").unwrap();
        // Switch to guest while no VM is booted -> shows exact error detail & fallback button.
        app.press("text:macOS 恢复环境终端").unwrap();
        app.wait_for("text:vm not booted detail").unwrap();
        app.wait_for("text:切换到宿主机终端").unwrap();
        app.press("text:切换到宿主机终端").unwrap();
        app.wait_for("text:已连接").unwrap();
        app.press("text:卷与概览").unwrap();
        app.wait_for("text:External SSD").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while close_calls.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(close_calls.load(Ordering::SeqCst) >= 1, "expected terminal/close on tab exit");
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
    fn helpers_for_images_settings_and_terminal() {
        assert!(state::is_image_target("/home/user/mac.dmg"));
        assert!(state::is_image_target("/data/disk.img"));
        assert!(state::is_image_target("/data/disk.qcow2"));
        assert!(!state::is_image_target("/dev/sdb"));
        assert!(!state::is_image_target(""));

        assert_eq!(views::settings::idle_label(0), "不自动释放");
        assert_eq!(views::settings::idle_label(300), "5 分钟");
        assert_eq!(views::settings::idle_label(90), "90 秒");
        let lines = vec!["INFO ok".to_owned(), "WARN busy".to_owned()];
        assert_eq!(views::settings::filter_logs(&lines, "BUSY").len(), 1);
        assert_eq!(views::settings::filter_logs(&lines, "  ").len(), 2);

        assert_eq!(views::terminal_view::command_bytes("mount"), b"mount\n".to_vec());
        assert_eq!(views::terminal_view::decode_poll_hex("6869"), b"hi".to_vec());
        assert!(views::terminal_view::decode_poll_hex("zz").is_empty());
        assert_eq!(views::terminal_view::TermTarget::Guest.key(), "guest");
        assert_eq!(views::terminal_view::TermTarget::Container.key(), "container");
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

        let _guard = NativeBackendGuard;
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

        let _guard = NativeBackendGuard;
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

        let mut app = start_headless::<LockedHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:等待 FileVault 解锁").unwrap();
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("PlainVol")),
            "expected PlainVol listed on screen, got {:?}",
            app.screen().texts()
        );
        app.wait_for("text:仅挂载未加密卷").unwrap();
        app.wait_for("text:取消挂载").unwrap();

        app.press("text:仅挂载未加密卷").unwrap();
        app.wait_for("text:已跳过加密卷，正在挂载未加密卷").unwrap();
        {
            let calls = unlock_bodies.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].get("skip_locked").and_then(|v| v.as_bool()), Some(true));
            assert_eq!(calls[0].get("mount_id").and_then(|v| v.as_str()), Some("m-lock"));
        }

        app.press("text:取消挂载").unwrap();
        app.wait_for("text:已取消挂载").unwrap();
        assert!(unmount_called.load(Ordering::SeqCst));
    }

    #[test]
    fn terminal_host_target_survives_status_polling_when_mounted() {
        struct TermPollingMockBackend {
            open_targets: Arc<std::sync::Mutex<Vec<String>>>,
            closed_sids: Arc<std::sync::Mutex<Vec<String>>>,
            status_hits: Arc<std::sync::atomic::AtomicUsize>,
            status_body: Arc<std::sync::Mutex<Vec<u8>>>,
        }
        impl NativeBackend for TermPollingMockBackend {
            fn request(
                &self,
                method: &str,
                path_and_query: &str,
                body: Vec<u8>,
            ) -> Result<BackendReply, String> {
                if method == "POST" && path_and_query == "/api/v1/terminal/open" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let target = j
                        .get("target")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned();
                    let mut list = self.open_targets.lock().unwrap();
                    list.push(target.clone());
                    let sid = if target == "container" {
                        "pty-host-1"
                    } else {
                        "pty-guest-1"
                    };
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: serde_json::to_vec(&serde_json::json!({
                            "ok": true,
                            "session_id": sid
                        }))
                        .unwrap(),
                    });
                }
                if method == "GET" && path_and_query.starts_with("/api/v1/terminal/poll") {
                    std::thread::sleep(std::time::Duration::from_millis(120));
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true,"data_hex":""}"#.to_vec(),
                    });
                }
                if method == "POST" && path_and_query == "/api/v1/terminal/close" {
                    let j: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    if let Some(sid) = j.get("session_id").and_then(|v| v.as_str()) {
                        self.closed_sids.lock().unwrap().push(sid.to_owned());
                    }
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: br#"{"ok":true}"#.to_vec(),
                    });
                }
                if method == "GET" && path_and_query == "/api/v1/status" {
                    self.status_hits.fetch_add(1, Ordering::SeqCst);
                    return Ok(BackendReply {
                        status: 200,
                        content_type: "application/json".to_owned(),
                        body: self.status_body.lock().unwrap().clone(),
                    });
                }
                Ok(BackendReply {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body: br#"{"ok":true,"disks":[]}"#.to_vec(),
                })
            }
        }

        let make_status = |ops: u64, free: u64| -> Vec<u8> {
            serde_json::to_vec(&serde_json::json!({
                "phase": "mounted",
                "state": "mounted",
                "runtime_mode": "native",
                "idle_timeout_secs": 300,
                "mounts": [{
                    "mount_id": "m1",
                    "display_name": "MacDisk",
                    "target": "/dev/sdb",
                    "mount_point": "/mnt/m1",
                    "finder_root": "/MacDisk",
                    "phase": "mounted",
                    "stats": { "read_bytes": ops * 1024, "write_bytes": 0, "ops_total": ops },
                    "volumes": [{
                        "vol_id": 1,
                        "name": "Data",
                        "dev": "disk4s1",
                        "fs_type": "apfs",
                        "capacity_bytes": 1000,
                        "free_bytes": free,
                        "finder_path": "/MacDisk/Data"
                    }]
                }]
            }))
            .unwrap()
        };

        let _guard = NativeBackendGuard;
        let open_targets = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closed_sids = Arc::new(std::sync::Mutex::new(Vec::new()));
        let status_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let status_body = Arc::new(std::sync::Mutex::new(make_status(1, 500)));
        register_native_backend(Arc::new(TermPollingMockBackend {
            open_targets: Arc::clone(&open_targets),
            closed_sids: Arc::clone(&closed_sids),
            status_hits: Arc::clone(&status_hits),
            status_body: Arc::clone(&status_body),
        }));

        #[component]
        fn TermPollHarness() -> impl IntoElement {
            wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
            let store = AppStore::create();
            store.connected.set(true);
            store.status.set(WebSessionSnapshot {
                phase: SessionPhase::Mounted,
                state: SessionPhase::Mounted,
                runtime_mode: "native".to_owned(),
                idle_timeout_secs: 300,
                mounts: vec![MountedDiskEntry {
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
                }],
                ..Default::default()
            });
            store.start_polling();
            main_shell(store)
        }

        let mut app = start_headless::<TermPollHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.press("text:终端").unwrap();
        app.wait_for("text:宿主机终端").unwrap();
        app.press("text:宿主机终端").unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !open_targets.lock().unwrap().iter().any(|t| t == "container")
            && std::time::Instant::now() < deadline
        {
            let _ = app.settle();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            open_targets.lock().unwrap().iter().any(|t| t == "container"),
            "expected container terminal open, got {:?}",
            *open_targets.lock().unwrap()
        );
        app.wait_for("text:已连接").unwrap();

        // Trigger multiple status updates changing stats and free_bytes across polling.
        let opens_before = open_targets.lock().unwrap().len();
        for i in 2..=4u64 {
            let prev_hits = status_hits.load(Ordering::SeqCst);
            *status_body.lock().unwrap() = make_status(i * 10, 500 - i);
            app.press("text:刷新").unwrap();
            let hit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while status_hits.load(Ordering::SeqCst) <= prev_hits
                && std::time::Instant::now() < hit_deadline
            {
                let _ = app.settle();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = app.settle();
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let _ = app.settle();

        let opens_after = open_targets.lock().unwrap().clone();
        assert_eq!(
            opens_after.len(),
            opens_before,
            "status polling must not reopen terminal, opens={opens_after:?}"
        );
        assert!(
            !closed_sids.lock().unwrap().iter().any(|s| s == "pty-host-1"),
            "status polling must not close host PTY, closed={:?}",
            *closed_sids.lock().unwrap()
        );
        app.wait_for("text:已连接").unwrap();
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
        app.wait_for("text:APFS_PLAIN").unwrap();
        app.wait_for("text:UNIXNU_XFER").unwrap();
        let texts = app.screen().texts();
        assert!(
            texts.iter().any(|t| *t == "/mnt/MacSSD/APFS_PLAIN"),
            "missing APFS subpath, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| *t == "/mnt/MacSSD/UNIXNU_XFER"),
            "missing exFAT subpath, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.eq_ignore_ascii_case("exFAT")),
            "missing exFAT badge, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("APFS") && t.contains("exFAT")),
            "missing combined APFS / exFAT summary, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| *t == "弹出"),
            "missing eject button on long-named sidebar row, got {texts:?}"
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

        let _guard = NativeBackendGuard;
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
}
