pub mod api;
pub mod backend;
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

pub use state::{AppStore, DetailTab, SelectedItem};
use types::{HostDiskInfo, MountedDiskEntry, SessionPhase, format_disk_size_decimal};

#[component]
pub fn AnymacfsApp() -> impl IntoElement {
    wp::init_with(ThemeMode::Dark, WpAccent::Cobalt);
    let store = AppStore::create();
    tray::install_desktop_tray(store);
    store.start_polling();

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
        .child(top_toolbar(store))
        .child(when(
            move || store.has_transitional_activity(),
            || wp::performance_progress_bar().active(true),
        ))
        .child(hotplug_banner(store))
        .child(status_alerts_strip(store))
        .child(unplug_notices_strip(store))
        .child(toast_banner(store))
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
        .child(views::detail::busy_process_dialog(store))
        .child(wp::toaster())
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
                        .small()
                        .on_press(move || store.show_image_modal.set(true)),
                )
                .child(
                    wp::button("刷新")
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
                .w_full()
                .px(px(tokens::SPACE_4))
                .py(px(6.0))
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
                .gap(px(tokens::SPACE_2))
                .child(
                    text(move || store.toast.get().map(|t| t.message).unwrap_or_default())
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
                                        .child(wp::caption("暂无外置磁盘"))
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
                                        .ghost()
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
                                    format!("系统内置磁盘 ({})", sys_disks.with(Vec::len))
                                })
                                .text_size(px(11.0))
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
                .text_size(px(11.0))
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
                        .min_w_0()
                        .child(
                            text(move || sig.get().display_name)
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .number_of_lines(1)
                                .text_color(move || tokens::foreground()),
                        )
                        .child(
                            text(move || subtitle.get())
                                .text_size(px(11.0))
                                .number_of_lines(1)
                                .text_color(move || tokens::subtle()),
                        ),
                ),
        )
        .child(when(
            move || phase.get() == SessionPhase::Mounted,
            move || {
                let mid_e = mid_eject.clone();
                let name_e = name_eject.clone();
                wp::button("弹出")
                    .ghost()
                    .small()
                    .accessibility_label(format!("安全弹出 {name_e}"))
                    .disabled(move || store.action_busy.get())
                    .on_press(move || store.unmount_disk(mid_e.clone(), name_e.clone(), false))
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
                    .text_size(px(11.0))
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
        app.wait_for("text:apfs 快照").unwrap();
        app.wait_for("text:系统内置磁盘 (1)").unwrap();
        app.wait_for_gone("text:System NVMe", std::time::Duration::from_millis(50))
            .unwrap();

        app.press("text:忽略").unwrap();
        app.wait_for_gone("text:Samsung T7", std::time::Duration::from_millis(100))
            .unwrap();

        app.press("text:系统内置磁盘 (1)").unwrap();
        app.wait_for("text:System NVMe").unwrap();
        app.press("text:系统内置磁盘 (1)").unwrap();
        app.wait_for_gone("text:System NVMe", std::time::Duration::from_millis(100))
            .unwrap();

        app.press("text:文件").unwrap();
        app.wait_for("text:当前路径: /").unwrap();
        app.press("text:终端").unwrap();
        app.wait_for("text:macos 恢复环境终端").unwrap();
        app.wait_for("text:宿主机终端").unwrap();
        app.press("text:卷与概览").unwrap();
        app.wait_for("text:Macintosh HD").unwrap();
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
        store.show_settings.set(true);
        main_shell(store)
    }

    #[test]
    fn direct_native_backend_handles_sleep_without_fetch() {
        let called = Arc::new(AtomicBool::new(false));
        register_native_backend(Arc::new(MockBackend {
            called_sleep: Arc::clone(&called),
        }));
        let mut app = start_headless::<DirectBackendSleepHarness>(Viewport::new(px(1060.0), px(680.0)));
        app.wait_for("text:立即释放内存").unwrap();
        app.press("text:立即释放内存").unwrap();
        app.wait_for("text:slept").unwrap();
        clear_native_backend();
        assert!(called.load(Ordering::SeqCst), "expected POST /api/v1/idle/sleep via NativeBackend");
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
}
