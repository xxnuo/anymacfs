use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, ButtonVariant, IconName, tokens};

use crate::{
    state::{AppStore, DetailTab, SelectedItem, is_image_target},
    types::{
        ApfsSnapshotInfo, HostDiskInfo, HostPartitionInfo, MountedDiskEntry, MountedVolumeStatus,
        SessionPhase, format_bytes, format_disk_size_decimal,
    },
    views::{finder, terminal_view},
};

pub fn detail_workspace(store: AppStore) -> AnyElement {
    let selection = computed(move || store.effective_selection());

    view()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .child(dynamic(move || match selection.get() {
            None => empty_state(store),
            Some(SelectedItem::Mount(mount_id)) => mount_detail(store, mount_id),
            Some(SelectedItem::HostDisk(path)) => host_disk_detail(store, path),
        }))
        .into_element()
}

fn empty_state(store: AppStore) -> AnyElement {
    let auto_slept = computed(move || store.status.with(|s| s.auto_slept));

    view()
        .size_full()
        .flex_col()
        .items_center()
        .justify_center()
        .p(px(tokens::SPACE_6))
        .child(
            view()
                .w_full()
                .max_w(px(460.0))
                .p(px(tokens::SPACE_6))
                .bg(move || tokens::surface())
                .border_1()
                .border_color(move || tokens::border())
                .flex_col()
                .items_center()
                .gap(px(tokens::SPACE_4))
                .child(wp::wp_icon(IconName::Disk).size(32.0))
                .child(
                    text("插入 Mac 移动硬盘，或选择磁盘镜像文件")
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || tokens::foreground()),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap(px(tokens::SPACE_2))
                        .child(
                            wp::button("选择镜像文件")
                                .primary()
                                .on_press(move || store.pick_local_image()),
                        )
                        .child(
                            wp::button("刷新磁盘列表")
                                .disabled(move || store.refreshing.get())
                                .on_press(move || store.refresh_all()),
                        )
                        .child(when(
                            move || auto_slept.get(),
                            move || {
                                wp::button("唤醒并恢复挂载")
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.wake_from_sleep())
                            },
                        )),
                )
                .child(
                    text("默认开启闲置 5 分钟自动释放虚拟机内存")
                        .text_size(px(tokens::TYPE_CAPTION))
                        .text_color(move || tokens::subtle()),
                ),
        )
        .into_element()
}

fn mount_detail(store: AppStore, mount_id: String) -> AnyElement {
    let mid_lookup = mount_id.clone();
    let entry_memo = computed(move || {
        store
            .active_mounts()
            .into_iter()
            .find(|m| m.mount_id == mid_lookup)
    });
    let passphrase = signal(SharedString::default());
    let mid_hero = mount_id.clone();
    let mid_tabs = mount_id.clone();

    view()
        .size_full()
        .flex_col()
        .child(dynamic(move || match entry_memo.get() {
            None => empty_state(store),
            Some(entry) => view()
                .size_full()
                .flex_col()
                .child(mount_hero_header(store, entry_memo, passphrase, mid_hero.clone(), entry.clone()))
                .child(detail_segmented_tabs(store, true))
                .child(
                    view()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex_col()
                        .child(dynamic({
                            let mid_tabs = mid_tabs.clone();
                            move || match store.detail_tab.get() {
                                DetailTab::Overview => {
                                    mount_overview_tab(store, entry_memo, passphrase, mid_tabs.clone())
                                }
                                DetailTab::Files => finder::finder_view(store),
                                DetailTab::Terminal => terminal_view::terminal_view(store),
                            }
                        })),
                )
                .into_element(),
        }))
        .into_element()
}

fn host_disk_detail(store: AppStore, disk_path: String) -> AnyElement {
    let p_lookup = disk_path.clone();
    let disk_memo = computed(move || {
        store
            .disks
            .with(|d| d.disks.iter().find(|x| x.path == p_lookup).cloned())
    });

    view()
        .size_full()
        .flex_col()
        .child(dynamic(move || match disk_memo.get() {
            None => empty_state(store),
            Some(disk) => view()
                .size_full()
                .flex_col()
                .child(host_disk_hero_header(store, disk_memo, disk))
                .child(detail_segmented_tabs(store, false))
                .child(
                    view()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex_col()
                        .child(dynamic(move || match store.detail_tab.get() {
                            DetailTab::Overview => host_disk_overview_tab(store, disk_memo),
                            DetailTab::Files => view()
                                .size_full()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .p(px(tokens::SPACE_6))
                                .gap(px(tokens::SPACE_3))
                                .child(wp::body("此磁盘尚未挂载"))
                                .child(wp::caption("请先点击右上角“挂载硬盘”，挂载完成后即可浏览文件。"))
                                .into_element(),
                            DetailTab::Terminal => terminal_view::terminal_view(store),
                        })),
                )
                .into_element(),
        }))
        .into_element()
}

fn mount_hero_header(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    passphrase: Signal<SharedString>,
    mount_id_key: String,
    snapshot: MountedDiskEntry,
) -> AnyElement {
    let auto_slept = computed(move || store.status.with(|s| s.auto_slept));
    let fs_summary = mount_fs_summary(&snapshot);
    let total_size = snapshot
        .volumes
        .iter()
        .map(|v| v.capacity_bytes)
        .sum::<u64>();
    let subtitle_text = {
        let mut parts = vec![fs_summary, snapshot.target.clone()];
        if total_size > 0 {
            parts.push(format_disk_size_decimal(total_size));
        }
        if let Some(ref bus) = snapshot.disk_bus
            && !bus.trim().is_empty()
        {
            parts.push(bus.to_uppercase());
        } else if is_image_target(&snapshot.target) {
            parts.push("磁盘镜像".to_owned());
        }
        parts.join(" · ")
    };

    let err_key = mount_id_key.clone();
    let busy_key = mount_id_key;
    let is_unlocking = computed(move || store.unlock_busy.with(|s| s.contains(&busy_key)));
    let unlock_err = computed(move || store.unlock_errors.with(|m| m.get(&err_key).cloned()));

    view()
        .w_full()
        .px(px(tokens::SPACE_6))
        .py(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_b_1()
        .border_color(move || tokens::border())
        .flex_col()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    view()
                        .flex_col()
                        .gap(px(4.0))
                        .min_w_0()
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .child(
                                    text(move || {
                                        entry_memo
                                            .get()
                                            .map(|e| e.display_name)
                                            .unwrap_or_default()
                                    })
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || tokens::foreground()),
                                )
                                .child(mount_status_badge(entry_memo)),
                        )
                        .child(
                            text(subtitle_text)
                                .text_size(px(tokens::TYPE_CAPTION))
                                .font_family(tokens::font_mono())
                                .text_color(move || tokens::subtle()),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(dynamic(move || {
                            let Some(e) = entry_memo.get() else {
                                return view().into_element();
                            };
                            if auto_slept.get() {
                                return wp::button("唤醒并恢复挂载")
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.wake_from_sleep())
                                    .into_element();
                            }
                            match e.phase {
                                SessionPhase::Mounted => {
                                    let root = if e.finder_root.trim().is_empty() {
                                        "/".to_owned()
                                    } else {
                                        e.finder_root.clone()
                                    };
                                    let mp = e.mount_point.clone();
                                    let mid_open = e.mount_id.clone();
                                    let mid_eject = e.mount_id.clone();
                                    let name_eject = e.display_name.clone();
                                    let show_open = store.is_desktop_native()
                                        || store.status.with(|s| s.desktop_gui);

                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(tokens::SPACE_2))
                                        .child(
                                            wp::button("浏览文件")
                                                .primary()
                                                .small()
                                                .on_press(move || {
                                                    store.navigate_finder(root.clone())
                                                }),
                                        )
                                        .child(when(
                                            move || show_open,
                                            move || {
                                                let mp = mp.clone();
                                                let mid_open = mid_open.clone();
                                                wp::button("系统文件夹")
                                                    .small()
                                                    .on_press(move || {
                                                        let mid_opt = (!mid_open.trim().is_empty())
                                                            .then(|| mid_open.clone());
                                                        store.open_host_folder(
                                                            None,
                                                            mid_opt,
                                                            Some(mp.clone()),
                                                        );
                                                    })
                                            },
                                        ))
                                        .child(
                                            wp::button("安全弹出")
                                                .danger()
                                                .small()
                                                .disabled(move || store.action_busy.get())
                                                .on_press(move || {
                                                    store.unmount_disk(
                                                        mid_eject.clone(),
                                                        name_eject.clone(),
                                                        false,
                                                    )
                                                }),
                                        )
                                        .into_element()
                                }
                                SessionPhase::Booting => {
                                    let mid = e.mount_id.clone();
                                    let name = e.display_name.clone();
                                    wp::button("取消")
                                        .small()
                                        .disabled(move || store.action_busy.get())
                                        .on_press(move || {
                                            store.unmount_disk(mid.clone(), name.clone(), false)
                                        })
                                        .into_element()
                                }
                                SessionPhase::Error => {
                                    let target = e.target.clone();
                                    let ro = store.is_ro_preferred(&target, e.read_only);
                                    let mid = e.mount_id.clone();
                                    view()
                                        .flex_row()
                                        .gap(px(tokens::SPACE_2))
                                        .child(
                                            wp::button("重试挂载")
                                                .primary()
                                                .small()
                                                .disabled(move || store.action_busy.get())
                                                .on_press(move || {
                                                    store.mount_target(target.clone(), ro)
                                                }),
                                        )
                                        .child(
                                            wp::button("移除")
                                                .small()
                                                .on_press(move || {
                                                    store.dismiss_error_mount(mid.clone())
                                                }),
                                        )
                                        .into_element()
                                }
                                _ => view().into_element(),
                            }
                        })),
                ),
        )
        .child(when(
            move || entry_memo.with(|m| m.as_ref().is_some_and(|e| e.phase == SessionPhase::Locked)),
            move || {
                view()
                    .w_full()
                    .pt(px(tokens::SPACE_1))
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .child(
                        view()
                            .w_full()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .child(
                                view().flex_1().min_w(px(220.0)).max_w(px(360.0)).child(
                                    wp::password_box()
                                        .placeholder("输入 FileVault 密码")
                                        .value(move || Some(passphrase.get()))
                                        .on_change(move |v: &SharedString| {
                                            passphrase.set(v.clone())
                                        }),
                                ),
                            )
                            .child(
                                wp::button("解锁并挂载")
                                    .primary()
                                    .small()
                                    .disabled(move || is_unlocking.get())
                                    .on_press(move || {
                                        let Some(e) = entry_memo.get_untracked() else {
                                            return;
                                        };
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
                            .child(
                                wp::button("取消")
                                    .small()
                                    .disabled(move || store.action_busy.get() || is_unlocking.get())
                                    .on_press(move || {
                                        if let Some(e) = entry_memo.get_untracked() {
                                            store.unmount_disk(e.mount_id, e.display_name, false);
                                        }
                                    }),
                            ),
                    )
                    .child(when(
                        move || unlock_err.with(Option::is_some),
                        move || {
                            text(move || unlock_err.get().unwrap_or_default())
                                .text_size(px(tokens::TYPE_CAPTION))
                                .text_color(move || tokens::danger())
                        },
                    ))
            },
        ))
        .into_element()
}

fn host_disk_hero_header(
    store: AppStore,
    disk_memo: Memo<Option<HostDiskInfo>>,
    snapshot: HostDiskInfo,
) -> AnyElement {
    let title_str = if snapshot.model.trim().is_empty() {
        snapshot.path.clone()
    } else {
        snapshot.model.clone()
    };
    let fs_label = host_disk_fs_summary(&snapshot);
    let iface = if snapshot.usb_external {
        "USB 外置"
    } else if snapshot.removable {
        "可移动"
    } else if snapshot.is_system_disk {
        "系统内置"
    } else {
        "内置"
    };
    let subtitle_text = format!(
        "{fs_label} · {} · {} · {iface}",
        snapshot.path,
        format_disk_size_decimal(snapshot.size_bytes)
    );
    let path_ro = snapshot.path.clone();
    let path_toggle = snapshot.path.clone();
    let path_mount = snapshot.path.clone();
    let path_mount_ro = snapshot.path.clone();
    let hw_ro = snapshot.read_only;
    let is_protected = snapshot.is_system_disk
        || !(snapshot.has_apple_fs || snapshot.usb_external || snapshot.removable);
    let auto_slept = computed(move || store.status.with(|s| s.auto_slept));

    view()
        .w_full()
        .px(px(tokens::SPACE_6))
        .py(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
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
                .gap(px(4.0))
                .min_w_0()
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(
                            text(title_str)
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(move || tokens::foreground()),
                        )
                        .child(when(
                            move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.has_apple_fs)),
                            || wp::badge("Apple FS").variant(BadgeVariant::Info),
                        ))
                        .child(when(
                            move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.read_only)),
                            || wp::badge("硬件只读").variant(BadgeVariant::Warning),
                        ))
                        .child(when(
                            move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.is_system_disk)),
                            || wp::badge("系统盘").variant(BadgeVariant::Danger),
                        )),
                )
                .child(
                    text(subtitle_text)
                        .text_size(px(tokens::TYPE_CAPTION))
                        .font_family(tokens::font_mono())
                        .text_color(move || tokens::subtle()),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_3))
                .child(when(
                    move || auto_slept.get(),
                    move || {
                        wp::button("唤醒并恢复挂载")
                            .primary()
                            .small()
                            .disabled(move || store.action_busy.get())
                            .on_press(move || store.wake_from_sleep())
                    },
                ))
                .child(
                    wp::toggle_switch("只读保护")
                        .checked(move || Some(store.is_ro_preferred(&path_ro, hw_ro)))
                        .disabled(hw_ro)
                        .show_state_label(true)
                        .on_label("RO")
                        .off_label("RW")
                        .on_change(move |v: &bool| {
                            if !hw_ro {
                                store.set_ro_preferred(path_toggle.clone(), *v);
                            }
                        }),
                )
                .child(
                    wp::button("挂载硬盘")
                        .primary()
                        .small()
                        .disabled(move || {
                            store.action_busy.get()
                                || (is_protected && !store.system_disks_unlocked.get())
                        })
                        .on_press(move || {
                            let ro = store.is_ro_preferred(&path_mount_ro, hw_ro);
                            store.mount_target(path_mount.clone(), ro);
                        }),
                ),
        )
        .into_element()
}

fn mount_status_badge(entry_memo: Memo<Option<MountedDiskEntry>>) -> AnyElement {
    wp::badge(move || match entry_memo.get().map(|e| e.phase) {
        Some(SessionPhase::Mounted) => {
            if entry_memo.with(|m| m.as_ref().is_some_and(|e| e.read_only)) {
                "已挂载 · RO"
            } else {
                "已挂载 · RW"
            }
        }
        Some(SessionPhase::Booting) => "正在挂载",
        Some(SessionPhase::Locked) => "等待解锁",
        Some(SessionPhase::Unmounting) => "正在弹出",
        Some(SessionPhase::Error) => "挂载失败",
        _ => "待命",
    })
    .variant(move || match entry_memo.get().map(|e| e.phase) {
        Some(SessionPhase::Mounted) => BadgeVariant::Success,
        Some(SessionPhase::Booting | SessionPhase::Locked | SessionPhase::Unmounting) => {
            BadgeVariant::Warning
        }
        Some(SessionPhase::Error) => BadgeVariant::Danger,
        _ => BadgeVariant::Default,
    })
    .into_element()
}

fn detail_segmented_tabs(store: AppStore, _is_mounted: bool) -> AnyElement {
    let tabs = [DetailTab::Overview, DetailTab::Files, DetailTab::Terminal];
    let mut strip = view()
        .role(AccessibilityRole::Tablist)
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .bg(move || tokens::inset())
        .border_1()
        .border_color(move || tokens::border());

    for tab in tabs {
        let is_active = computed(move || store.detail_tab.get() == tab);
        strip = strip.child(
            view()
                .role(AccessibilityRole::Tab)
                .focusable(true)
                .cursor_pointer()
                .px(px(14.0))
                .py(px(5.0))
                .bg(move || {
                    if is_active.get() {
                        tokens::background()
                    } else {
                        AdaptiveColor::TRANSPARENT
                    }
                })
                .accessibility_state(move || AccessibilityState {
                    selected: is_active.get(),
                    ..AccessibilityState::default()
                })
                .on_press(move || store.detail_tab.set(tab))
                .child(
                    text(tab.label_zh())
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if is_active.get() {
                                tokens::foreground()
                            } else {
                                tokens::subtle()
                            }
                        }),
                ),
        );
    }

    view()
        .w_full()
        .px(px(tokens::SPACE_6))
        .py(px(tokens::SPACE_2))
        .bg(move || tokens::background())
        .border_b_1()
        .border_color(move || tokens::border())
        .flex_row()
        .items_center()
        .child(strip)
        .into_element()
}

fn mount_overview_tab(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    _passphrase: Signal<SharedString>,
    _mount_id: String,
) -> AnyElement {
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
                .child(dynamic(move || {
                    let Some(e) = entry_memo.get() else {
                        return view().into_element();
                    };
                    match e.phase {
                        SessionPhase::Booting | SessionPhase::Unmounting => {
                            let pct = e
                                .stage_pct
                                .unwrap_or(if e.phase == SessionPhase::Unmounting { 40 } else { 20 })
                                .min(100) as f32;
                            let detail = e.stage_detail.unwrap_or_else(|| {
                                if e.phase == SessionPhase::Unmounting {
                                    "正在同步缓存并安全弹出...".to_owned()
                                } else {
                                    "正在准备虚拟机并挂载文件系统...".to_owned()
                                }
                            });
                            view()
                                .w_full()
                                .p(px(tokens::SPACE_4))
                                .bg(move || tokens::surface())
                                .border_1()
                                .border_color(move || tokens::border())
                                .flex_col()
                                .gap(px(tokens::SPACE_3))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(tokens::SPACE_2))
                                                .child(wp::spinner().active(true))
                                                .child(wp::body(detail)),
                                        )
                                        .child(
                                            text(format!("{pct:.0}%"))
                                                .font_family(tokens::font_mono())
                                                .tabular_nums()
                                                .text_size(px(tokens::TYPE_CAPTION)),
                                        ),
                                )
                                .child(wp::progress(0.0).value(move || pct))
                                .into_element()
                        }
                        SessionPhase::Error => view()
                            .w_full()
                            .p(px(tokens::SPACE_4))
                            .bg(move || tokens::surface())
                            .border_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::danger())
                            .flex_col()
                            .gap(px(tokens::SPACE_2))
                            .child(wp::subtitle("挂载失败"))
                            .child(
                                text(e.error.unwrap_or_else(|| "未知错误".to_owned()))
                                    .text_size(px(tokens::TYPE_BODY))
                                    .text_color(move || tokens::danger()),
                            )
                            .into_element(),
                        SessionPhase::Locked => view()
                            .w_full()
                            .p(px(tokens::SPACE_4))
                            .bg(move || tokens::surface())
                            .border_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::warning())
                            .flex_col()
                            .gap(px(tokens::SPACE_2))
                            .child(wp::subtitle("等待 FileVault 解锁"))
                            .child(wp::caption(format!(
                                "请在上方输入密码解锁加密卷: {}",
                                if e.locked_devices.is_empty() {
                                    "等待检测...".to_owned()
                                } else {
                                    e.locked_devices.join(", ")
                                }
                            )))
                            .into_element(),
                        SessionPhase::Mounted => {
                            let mp = e.mount_point.clone();
                            let active_snap = e.active_snapshot.clone();
                            let vols = e.volumes.clone();
                            let root_fallback = if e.finder_root.trim().is_empty() {
                                "/".to_owned()
                            } else {
                                e.finder_root.clone()
                            };
                            let mount_ro = e.read_only;

                            view()
                                .w_full()
                                .flex_col()
                                .gap(px(tokens::SPACE_4))
                                .child(when(
                                    move || active_snap.is_some(),
                                    {
                                        let snap_name = e.active_snapshot.clone().unwrap_or_default();
                                        let dev_for_exit = e.volumes.first().map(|v| v.dev.clone());
                                        move || {
                                            let dev = dev_for_exit.clone();
                                            view()
                                                .w_full()
                                                .p(px(tokens::SPACE_3))
                                                .bg(move || tokens::surface())
                                                .border_1()
                                                .border_color(move || tokens::border())
                                                .border_l(px(tokens::ACCENT_BAR))
                                                .border_l_color(move || tokens::warning())
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(tokens::SPACE_2))
                                                .child(wp::body(format!(
                                                    "当前处于快照只读模式: {snap_name}"
                                                )))
                                                .child(
                                                    wp::button("切回实时可读写卷")
                                                        .small()
                                                        .primary()
                                                        .on_press(move || {
                                                            let dev = dev.clone();
                                                            spawn(async move {
                                                                match store
                                                                    .api
                                                                    .post_snapshots_mount(
                                                                        dev.as_deref(),
                                                                        None,
                                                                    )
                                                                    .await
                                                                {
                                                                    Ok(_) => {
                                                                        store.show_toast(
                                                                            "正在切回实时可读写卷",
                                                                            false,
                                                                        );
                                                                        store.refresh_all();
                                                                    }
                                                                    Err(err) => {
                                                                        store.show_toast(
                                                                            err.to_string(),
                                                                            true,
                                                                        );
                                                                    }
                                                                }
                                                            });
                                                        }),
                                                )
                                        }
                                    },
                                ))
                                .child(when(
                                    move || !vols.is_empty(),
                                    {
                                        let vols = e.volumes.clone();
                                        let root_fallback = root_fallback.clone();
                                        move || {
                                            let mut list = view()
                                                .w_full()
                                                .flex_col()
                                                .gap(px(tokens::SPACE_3));
                                            for vol in &vols {
                                                list = list.child(mounted_volume_card(
                                                    store,
                                                    vol.clone(),
                                                    mp.clone(),
                                                    root_fallback.clone(),
                                                    mount_ro,
                                                ));
                                            }
                                            list
                                        }
                                    },
                                ))
                                .child(when(
                                    {
                                        let empty = e.volumes.is_empty();
                                        move || empty
                                    },
                                    {
                                        let mp2 = e.mount_point.clone();
                                        let root2 = if e.finder_root.trim().is_empty() {
                                            "/".to_owned()
                                        } else {
                                            e.finder_root.clone()
                                        };
                                        move || {
                                            let mp_copy = mp2.clone();
                                            let root_go = root2.clone();
                                            view()
                                                .w_full()
                                                .p(px(tokens::SPACE_4))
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
                                                        .flex_col()
                                                        .gap(px(2.0))
                                                        .child(wp::caption("挂载路径"))
                                                        .child(
                                                            text(mp2.clone())
                                                                .font_family(tokens::font_mono())
                                                                .text_size(px(13.0)),
                                                        ),
                                                )
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .gap(px(tokens::SPACE_2))
                                                        .child(
                                                            wp::button("复制路径")
                                                                .small()
                                                                .on_press(move || {
                                                                    store.copy_text(
                                                                        mp_copy.clone(),
                                                                        "挂载路径",
                                                                    )
                                                                }),
                                                        )
                                                        .child(
                                                            wp::button("浏览文件")
                                                                .small()
                                                                .primary()
                                                                .on_press(move || {
                                                                    store.navigate_finder(
                                                                        root_go.clone(),
                                                                    )
                                                                }),
                                                        ),
                                                )
                                        }
                                    },
                                ))
                                .into_element()
                        }
                        _ => view().into_element(),
                    }
                })),
        )
        .into_element()
}

fn mounted_volume_card(
    store: AppStore,
    vol: MountedVolumeStatus,
    mount_point: String,
    root_fallback: String,
    mount_ro: bool,
) -> AnyElement {
    let used = vol.capacity_bytes.saturating_sub(vol.free_bytes);
    let pct = if vol.capacity_bytes == 0 {
        0.0_f32
    } else {
        ((used as f64 / vol.capacity_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
    };
    let is_ro = mount_ro || vol.read_only;
    let vol_title = if vol.name.trim().is_empty() {
        vol.dev.clone()
    } else {
        vol.name.clone()
    };
    let display_path = vol
        .mount_point
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if vol.mount_subpath.trim().is_empty() {
                mount_point.clone()
            } else {
                format!(
                    "{}/{}",
                    mount_point.trim_end_matches('/'),
                    vol.mount_subpath.trim_start_matches('/')
                )
            }
        });
    let finder_target = vol
        .finder_path
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(root_fallback);
    let display_path_copy = display_path.clone();
    let is_apfs = vol.fs_type.to_ascii_lowercase().contains("apfs");

    let snaps_open = signal(false);
    let snaps = signal(Vec::<ApfsSnapshotInfo>::new());
    let snaps_loaded = signal(false);
    let snaps_busy = signal(false);
    let new_snap_name = signal(SharedString::default());
    let dev_snap = vol.dev.clone();

    let load_snaps = move || {
        let dev = dev_snap.clone();
        if dev.trim().is_empty() {
            return;
        }
        snaps_busy.set(true);
        spawn(async move {
            match store.api.get_snapshots(Some(&dev)).await {
                Ok(resp) => {
                    if snaps.try_get().is_some() {
                        snaps.set(resp.snapshots);
                        snaps_loaded.set(true);
                    }
                }
                Err(err) => store.show_toast(err.to_string(), true),
            }
            if snaps_busy.try_get().is_some() {
                snaps_busy.set(false);
            }
        });
    };

    let dev_create = vol.dev.clone();
    let dev_mount_snap = vol.dev.clone();
    let dev_refresh = vol.dev.clone();
    let has_snap_dev = is_apfs && !dev_refresh.trim().is_empty();

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .flex_col()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .w_full()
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
                        .child(
                            text(vol_title)
                                .text_size(px(15.0))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(wp::badge(vol.fs_type.to_uppercase()))
                        .child(
                            wp::badge(if is_ro { "RO 只读" } else { "RW 读写" }).variant(
                                if is_ro {
                                    BadgeVariant::Warning
                                } else {
                                    BadgeVariant::Success
                                },
                            ),
                        )
                        .child(when(
                            move || vol.encrypted,
                            || wp::badge("加密").variant(BadgeVariant::Warning),
                        )),
                )
                .child(
                    text(if vol.capacity_bytes > 0 {
                        format!(
                            "已用 {} / {} · 可用 {}",
                            format_bytes(used),
                            format_bytes(vol.capacity_bytes),
                            format_bytes(vol.free_bytes)
                        )
                    } else {
                        vol.dev.clone()
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .font_family(tokens::font_mono())
                    .tabular_nums()
                    .text_color(move || tokens::subtle()),
                ),
        )
        .child(wp::progress(0.0).value(move || pct))
        .child(
            view()
                .w_full()
                .px(px(tokens::SPACE_3))
                .py(px(tokens::SPACE_2))
                .bg(move || tokens::inset())
                .border_1()
                .border_color(move || tokens::border())
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(
                    text(display_path)
                        .text_size(px(tokens::TYPE_CAPTION))
                        .font_family(tokens::font_mono())
                        .text_color(move || tokens::foreground()),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(
                            wp::button("复制路径")
                                .small()
                                .on_press(move || store.copy_text(display_path_copy.clone(), "挂载路径")),
                        )
                        .child(
                            wp::button("浏览文件")
                                .small()
                                .primary()
                                .on_press(move || store.navigate_finder(finder_target.clone())),
                        ),
                ),
        )
        .child(when(
            move || has_snap_dev,
            move || {
                let dev_for_create = dev_create.clone();
                let dev_for_mount = dev_mount_snap.clone();
                let dev_for_reload = dev_refresh.clone();
                let load_snaps = load_snaps.clone();
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .border_t_1()
                    .border_color(move || tokens::border())
                    .pt(px(tokens::SPACE_2))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                wp::button(move || {
                                    if snaps_open.get() {
                                        "收起 APFS 快照"
                                    } else {
                                        "APFS 快照"
                                    }
                                })
                                .ghost()
                                .small()
                                .on_press({
                                    let load_snaps = load_snaps.clone();
                                    move || {
                                        let next = !snaps_open.get_untracked();
                                        snaps_open.set(next);
                                        if next && !snaps_loaded.get_untracked() {
                                            load_snaps();
                                        }
                                    }
                                }),
                            ),
                    )
                    .child(when(
                        move || snaps_open.get(),
                        move || {
                            let dev_c = dev_for_create.clone();
                            let dev_m = dev_for_mount.clone();
                            let dev_r = dev_for_reload.clone();
                            view()
                                .w_full()
                                .flex_col()
                                .gap(px(tokens::SPACE_2))
                                .child(
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(tokens::SPACE_2))
                                        .child(
                                            wp::button("刷新")
                                                .small()
                                                .disabled(move || snaps_busy.get())
                                                .on_press(move || {
                                                    let dev = dev_r.clone();
                                                    snaps_busy.set(true);
                                                    spawn(async move {
                                                        match store.api.get_snapshots(Some(&dev)).await {
                                                            Ok(resp) => {
                                                                if snaps.try_get().is_some() {
                                                                    snaps.set(resp.snapshots);
                                                                    snaps_loaded.set(true);
                                                                }
                                                            }
                                                            Err(err) => {
                                                                store.show_toast(err.to_string(), true)
                                                            }
                                                        }
                                                        if snaps_busy.try_get().is_some() {
                                                            snaps_busy.set(false);
                                                        }
                                                    });
                                                }),
                                        )
                                        .child(
                                            view().flex_1().min_w(px(160.0)).child(
                                                wp::input()
                                                    .placeholder("新快照名称")
                                                    .value(move || Some(new_snap_name.get()))
                                                    .on_change(move |v: &SharedString| {
                                                        new_snap_name.set(v.clone())
                                                    }),
                                            ),
                                        )
                                        .child(
                                            wp::button("创建快照")
                                                .small()
                                                .disabled(move || {
                                                    snaps_busy.get()
                                                        || is_ro
                                                        || new_snap_name
                                                            .with(|n| n.trim().is_empty())
                                                })
                                                .on_press(move || {
                                                    let dev = dev_c.clone();
                                                    let raw =
                                                        new_snap_name.get_untracked().to_string();
                                                    let name = raw.trim().to_owned();
                                                    if name.is_empty() || name.contains('/') {
                                                        store.show_toast("快照名称无效", true);
                                                        return;
                                                    }
                                                    snaps_busy.set(true);
                                                    spawn(async move {
                                                        match store
                                                            .api
                                                            .post_snapshots_create(Some(&dev), &name)
                                                            .await
                                                        {
                                                            Ok(resp) => {
                                                                store.show_toast(
                                                                    format!(
                                                                        "已创建快照 {}",
                                                                        resp.snapshot_name
                                                                    ),
                                                                    false,
                                                                );
                                                                new_snap_name
                                                                    .set(SharedString::default());
                                                                if let Ok(list) = store
                                                                    .api
                                                                    .get_snapshots(Some(&dev))
                                                                    .await
                                                                {
                                                                    snaps.set(list.snapshots);
                                                                    snaps_loaded.set(true);
                                                                }
                                                            }
                                                            Err(err) => {
                                                                store.show_toast(
                                                                    err.to_string(),
                                                                    true,
                                                                );
                                                            }
                                                        }
                                                        snaps_busy.set(false);
                                                    });
                                                }),
                                        ),
                                )
                                .child(when(
                                    move || snaps_loaded.get() && snaps.with(Vec::is_empty),
                                    || wp::caption("该卷暂无本地快照。"),
                                ))
                                .child(each(
                                    move || snaps.get(),
                                    |s: &ApfsSnapshotInfo| format!("{}:{}", s.uuid, s.name),
                                    move |snap_sig, _| {
                                        let info = snap_sig.get_untracked();
                                        let snap_name = info.name.clone();
                                        let dev = dev_m.clone();
                                        view()
                                            .w_full()
                                            .px(px(tokens::SPACE_3))
                                            .py(px(tokens::SPACE_2))
                                            .bg(move || tokens::background())
                                            .border_1()
                                            .border_color(move || tokens::border())
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(tokens::SPACE_2))
                                            .child(
                                                view()
                                                    .flex_col()
                                                    .gap(px(2.0))
                                                    .child(wp::body(info.name.clone()))
                                                    .child(wp::caption(format!(
                                                        "XID: {} · {}",
                                                        info.xid
                                                            .map_or("-".to_owned(), |x| x.to_string()),
                                                        info.uuid
                                                    ))),
                                            )
                                            .child(
                                                wp::button("只读挂载")
                                                    .small()
                                                    .disabled(move || snaps_busy.get())
                                                    .on_press(move || {
                                                        let dev = dev.clone();
                                                        let name = snap_name.clone();
                                                        snaps_busy.set(true);
                                                        spawn(async move {
                                                            match store
                                                                .api
                                                                .post_snapshots_mount(
                                                                    Some(&dev),
                                                                    Some(&name),
                                                                )
                                                                .await
                                                            {
                                                                Ok(_) => {
                                                                    store.show_toast(
                                                                        format!(
                                                                            "已以快照 {name} 只读挂载"
                                                                        ),
                                                                        false,
                                                                    );
                                                                    store.refresh_all();
                                                                }
                                                                Err(err) => {
                                                                    store.show_toast(
                                                                        err.to_string(),
                                                                        true,
                                                                    );
                                                                }
                                                            }
                                                            snaps_busy.set(false);
                                                        });
                                                    }),
                                            )
                                    },
                                ))
                        },
                    ))
            },
        ))
        .into_element()
}

fn host_disk_overview_tab(
    store: AppStore,
    disk_memo: Memo<Option<HostDiskInfo>>,
) -> AnyElement {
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
                .child(when(
                    move || {
                        disk_memo.with(|d| {
                            d.as_ref().is_some_and(|x| {
                                x.is_system_disk
                                    || !(x.has_apple_fs || x.usb_external || x.removable)
                            })
                        })
                    },
                    move || {
                        view()
                            .w_full()
                            .p(px(tokens::SPACE_3))
                            .bg(move || tokens::surface())
                            .border_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::danger())
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(tokens::SPACE_3))
                            .child(wp::caption(
                                "此磁盘为系统内置磁盘，默认已锁定以防误操作。",
                            ))
                            .child(
                                wp::toggle_switch("解除保护锁")
                                    .checked(move || Some(store.system_disks_unlocked.get()))
                                    .show_state_label(true)
                                    .on_change(move |v: &bool| {
                                        store.system_disks_unlocked.set(*v)
                                    }),
                            )
                    },
                ))
                .child(
                    view()
                        .w_full()
                        .bg(move || tokens::surface())
                        .border_1()
                        .border_color(move || tokens::border())
                        .flex_col()
                        .child(
                            view()
                                .w_full()
                                .px(px(tokens::SPACE_4))
                                .py(px(tokens::SPACE_2))
                                .bg(move || tokens::inset())
                                .border_b_1()
                                .border_color(move || tokens::border())
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(tokens::SPACE_3))
                                .child(view().flex_1().child(wp::caption("分区名称")))
                                .child(view().w(px(120.0)).child(wp::caption("文件系统")))
                                .child(view().w(px(100.0)).child(wp::caption("容量")))
                                .child(view().w(px(90.0)).child(wp::caption("加密"))),
                        )
                        .child(dynamic(move || {
                            let parts: Vec<HostPartitionInfo> = disk_memo
                                .get()
                                .map(|d| d.partitions)
                                .unwrap_or_default();
                            if parts.is_empty() {
                                return view()
                                    .p(px(tokens::SPACE_4))
                                    .child(wp::caption("未读取到分区表信息。"))
                                    .into_element();
                            }
                            let mut tbl = view().w_full().flex_col();
                            for p in parts {
                                let name = if p.name.trim().is_empty() {
                                    format!("分区 {}", p.index)
                                } else {
                                    p.name
                                };
                                let fs = if p.fs_type.trim().is_empty() {
                                    "未知".to_owned()
                                } else {
                                    p.fs_type.to_uppercase()
                                };
                                tbl = tbl.child(
                                    view()
                                        .w_full()
                                        .px(px(tokens::SPACE_4))
                                        .py(px(tokens::SPACE_3))
                                        .border_t_1()
                                        .border_color(move || tokens::border())
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(tokens::SPACE_3))
                                        .child(view().flex_1().child(wp::body(name)))
                                        .child(view().w(px(120.0)).child(wp::caption(fs)))
                                        .child(
                                            view().w(px(100.0)).child(
                                                text(format_disk_size_decimal(p.size_bytes))
                                                    .font_family(tokens::font_mono())
                                                    .tabular_nums()
                                                    .text_size(px(tokens::TYPE_CAPTION)),
                                            ),
                                        )
                                        .child(view().w(px(90.0)).child(if p.encrypted {
                                            wp::badge("FileVault")
                                                .variant(BadgeVariant::Warning)
                                                .into_element()
                                        } else {
                                            wp::caption("-").into_element()
                                        })),
                                );
                            }
                            tbl.into_element()
                        })),
                ),
        )
        .into_element()
}

pub fn image_mount_modal(store: AppStore) -> AnyElement {
    let show_picker = store.is_desktop_native();
    wp::dialog()
        .open(move || Some(store.show_image_modal.get()))
        .on_open_change(move |open: &bool| {
            store.show_image_modal.set(*open);
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text("挂载磁盘镜像"))
                        .child(
                            wp::dialog_description()
                                .text("支持 .dmg / .img / .qcow2 / .raw / .iso 镜像文件。"),
                        ),
                )
                .child(
                    view()
                        .w_full()
                        .flex_col()
                        .gap(px(tokens::SPACE_3))
                        .child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_end()
                                .gap(px(tokens::SPACE_2))
                                .child(
                                    view().flex_1().min_w(px(220.0)).child(
                                        wp::field().label("镜像文件路径").child(
                                            wp::input()
                                                .placeholder("/path/to/macos-disk.dmg")
                                                .value(move || Some(store.image_path_input.get()))
                                                .on_change(move |v: &SharedString| {
                                                    store.image_path_input.set(v.clone())
                                                }),
                                        ),
                                    ),
                                )
                                .child(when(
                                    move || show_picker,
                                    move || {
                                        wp::button("浏览...")
                                            .small()
                                            .on_press(move || store.pick_local_image())
                                    },
                                )),
                        )
                        .child(
                            wp::toggle_switch("只读保护")
                                .checked(move || Some(store.image_ro.get()))
                                .show_state_label(true)
                                .on_label("RO 只读")
                                .off_label("RW 可读写")
                                .on_change(move |v: &bool| store.image_ro.set(*v)),
                        ),
                )
                .child(
                    wp::dialog_footer()
                        .child(
                            wp::button("挂载镜像")
                                .variant(ButtonVariant::Primary)
                                .disabled(move || {
                                    store.action_busy.get()
                                        || store.image_path_input.with(|p| p.trim().is_empty())
                                })
                                .on_press(move || {
                                    let p = store.image_path_input.get_untracked().to_string();
                                    let ro = store.image_ro.get_untracked();
                                    store.mount_target(p, ro);
                                }),
                        )
                        .child(
                            wp::button("取消")
                                .on_press(move || store.show_image_modal.set(false)),
                        ),
                ),
        )
        .into_element()
}

pub fn busy_process_dialog(store: AppStore) -> AnyElement {
    wp::dialog()
        .open(move || Some(store.busy_modal.with(Option::is_some)))
        .on_open_change(move |open: &bool| {
            if !*open {
                store.dismiss_busy_modal();
            }
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text("硬盘正被程序占用"))
                        .child(wp::dialog_description().text(move || {
                            store
                                .busy_modal
                                .get()
                                .map(|m| m.message)
                                .unwrap_or_else(|| "请先关闭占用程序后再重试安全弹出。".to_owned())
                        })),
                )
                .child(
                    view()
                        .w_full()
                        .flex_col()
                        .gap(px(tokens::SPACE_2))
                        .p(px(tokens::SPACE_2))
                        .bg(move || tokens::inset())
                        .border_1()
                        .border_color(move || tokens::border())
                        .child(
                            view()
                                .w_full()
                                .flex_row()
                                .justify_between()
                                .child(wp::caption("PID"))
                                .child(wp::caption("进程名"))
                                .child(wp::caption("用户")),
                        )
                        .child(each(
                            move || {
                                store
                                    .busy_modal
                                    .get()
                                    .map(|m| m.busy_processes)
                                    .unwrap_or_default()
                            },
                            |p| format!("{}-{}", p.pid, p.kind),
                            move |proc_sig, _| {
                                view()
                                    .w_full()
                                    .flex_row()
                                    .justify_between()
                                    .gap(px(tokens::SPACE_3))
                                    .border_t_1()
                                    .border_color(move || tokens::border())
                                    .pt(px(tokens::SPACE_1))
                                    .child(
                                        text(move || proc_sig.get().pid.to_string())
                                            .font_family(tokens::font_mono())
                                            .tabular_nums()
                                            .text_size(px(tokens::TYPE_CAPTION)),
                                    )
                                    .child(wp::body(move || proc_sig.get().comm))
                                    .child(wp::caption(move || {
                                        proc_sig
                                            .get()
                                            .user
                                            .unwrap_or_else(|| "-".to_owned())
                                    }))
                            },
                        )),
                )
                .child(
                    wp::dialog_footer()
                        .child(
                            wp::button("重试安全弹出")
                                .primary()
                                .on_press(move || store.retry_unmount_busy(false)),
                        )
                        .child(
                            wp::button("强制弹出")
                                .danger()
                                .on_press(move || store.retry_unmount_busy(true)),
                        )
                        .child(
                            wp::button("取消")
                                .on_press(move || store.dismiss_busy_modal()),
                        ),
                ),
        )
        .into_element()
}

pub fn mount_fs_summary(e: &MountedDiskEntry) -> String {
    let mut types = Vec::new();
    for v in &e.volumes {
        let t = v.fs_type.trim().to_uppercase();
        if !t.is_empty() && !types.contains(&t) {
            types.push(t);
        }
    }
    if types.is_empty() {
        "Apple FS".to_owned()
    } else {
        types.join(" / ")
    }
}

pub fn host_disk_fs_summary(d: &HostDiskInfo) -> String {
    let mut types = Vec::new();
    for p in &d.partitions {
        let t = p.fs_type.trim().to_uppercase();
        if !t.is_empty() && !types.contains(&t) {
            types.push(t);
        }
    }
    if types.is_empty() {
        if d.has_apple_fs {
            "Apple FS".to_owned()
        } else {
            "未格式化".to_owned()
        }
    } else {
        types.join(" / ")
    }
}
