use std::collections::HashSet;

use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, IconName, tokens};

use crate::{
    state::{AppStore, UnplugNotice},
    types::{
        HostDiskInfo, MountedDiskEntry, MountedVolumeStatus, SessionPhase, format_bytes,
        format_disk_size_decimal,
    },
};

pub fn storage_view(store: AppStore) -> AnyElement {
    let active_mounts = computed(move || store.active_mounts());
    let active_count = computed(move || active_mounts.with(Vec::len));

    let mounted_targets = computed(move || {
        store.status.with(|s| {
            s.mounts
                .iter()
                .filter(|m| m.phase != SessionPhase::Error)
                .map(|m| m.target.trim().to_owned())
                .collect::<HashSet<String>>()
        })
    });

    let recommended_disks = computed(move || {
        let mounted = mounted_targets.get();
        store.disks.with(|d| {
            d.disks
                .iter()
                .filter(|disk| !mounted.contains(disk.path.trim()))
                .filter(|disk| !disk.is_system_disk && (disk.has_apple_fs || disk.usb_external || disk.removable))
                .cloned()
                .collect::<Vec<HostDiskInfo>>()
        })
    });

    let protected_disks = computed(move || {
        let mounted = mounted_targets.get();
        store.disks.with(|d| {
            d.disks
                .iter()
                .filter(|disk| !mounted.contains(disk.path.trim()))
                .filter(|disk| disk.is_system_disk || !(disk.has_apple_fs || disk.usb_external || disk.removable))
                .cloned()
                .collect::<Vec<HostDiskInfo>>()
        })
    });

    view()
        .relative()
        .w_full()
        .flex_1()
        .min_h_0()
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
                        .gap(px(tokens::SPACE_6))
                        .child(auto_sleep_banner(store))
                        .child(unplug_notices_section(store))
                        .child(active_mounts_section(store, active_mounts, active_count))
                        .child(discovered_disks_section(
                            store,
                            recommended_disks,
                            protected_disks,
                            active_count,
                        ))
                        .child(local_image_card(store, active_count)),
                ),
        )
        .child(busy_process_dialog(store))
        .into_element()
}

fn auto_sleep_banner(store: AppStore) -> AnyElement {
    when(
        move || store.status.with(|s| s.auto_slept),
        move || {
            let last_target = computed(move || {
                store
                    .status
                    .with(|s| s.last_target.clone().unwrap_or_else(|| "上次目标硬盘".to_owned()))
            });
            view()
                .w_full()
                .p(px(tokens::SPACE_4))
                .bg(move || tokens::surface())
                .border_1()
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
                        .gap(px(tokens::SPACE_1))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .child(wp::wp_icon(IconName::Moon).size(16.0))
                                .child(wp::subtitle("会话已自动休眠"))
                                .child(wp::badge("待唤醒").variant(BadgeVariant::Warning)),
                        )
                        .child(wp::caption(move || {
                            format!(
                                "空闲超时后已自动回收虚拟机释放内存，随时可热恢复挂载: {}",
                                last_target.get()
                            )
                        })),
                )
                .child(
                    wp::button("立即唤醒并恢复挂载")
                        .primary()
                        .disabled(move || store.action_busy.get())
                        .on_press(move || store.wake_from_sleep()),
                )
        },
    )
    .into_element()
}

fn unplug_notices_section(store: AppStore) -> AnyElement {
    when(
        move || store.pending_unplug_notices.with(|l| !l.is_empty()),
        move || {
            view()
                .w_full()
                .flex_col()
                .gap(px(tokens::SPACE_2))
                .child(each(
                    move || store.pending_unplug_notices.get(),
                    |n: &UnplugNotice| n.id.clone(),
                    move |notice_sig, _| {
                        let notice = notice_sig.get_untracked();
                        let id = notice.id.clone();
                        view()
                            .w_full()
                            .p(px(tokens::SPACE_3))
                            .bg(move || tokens::surface())
                            .border_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::success())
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
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(tokens::SPACE_2))
                                            .child(wp::wp_icon(IconName::Check).size(15.0))
                                            .child(wp::badge("可安全拔出").variant(BadgeVariant::Success))
                                            .child(wp::body(move || notice_sig.get().display_name)),
                                    )
                                    .child(wp::caption(move || notice_sig.get().message)),
                            )
                            .child(
                                wp::button("关闭")
                                    .small()
                                    .on_press(move || store.dismiss_unplug_notice(id.clone())),
                            )
                    },
                ))
        },
    )
    .into_element()
}

fn active_mounts_section(
    store: AppStore,
    active_mounts: Memo<Vec<MountedDiskEntry>>,
    active_count: Memo<usize>,
) -> AnyElement {
    view()
        .w_full()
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
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::subheader("活动挂载"))
                        .child(wp::badge(move || format!("{} 块", active_count.get())).variant(
                            BadgeVariant::Accent,
                        )),
                )
                .child(when(
                    move || active_count.get() >= 2,
                    move || {
                        wp::button("全部安全弹出")
                            .danger()
                            .small()
                            .disabled(move || store.action_busy.get())
                            .on_press(move || store.unmount_all(false))
                    },
                )),
        )
        .child(dynamic(move || {
            if active_count.get() == 0 {
                empty_mounts_card(store).into_element()
            } else {
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_3))
                    .child(each(
                        active_mounts,
                        |m: &MountedDiskEntry| m.mount_id.clone(),
                        move |entry_sig, _| mount_card(store, entry_sig),
                    ))
                    .into_element()
            }
        }))
        .into_element()
}

fn empty_mounts_card(store: AppStore) -> AnyElement {
    view()
        .w_full()
        .p(px(tokens::SPACE_6))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::dim())
        .flex_col()
        .gap(px(tokens::SPACE_2))
        .child(wp::title("当前没有活动挂载"))
        .child(wp::caption(
            "从下方已发现的 macOS / 外置硬盘中选择一块挂载，或直接填写本地 .img / .dmg / .qcow2 镜像路径。",
        ))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(tokens::SPACE_2))
                .pt(px(tokens::SPACE_2))
                .child(
                    wp::button("刷新磁盘列表")
                        .small()
                        .on_press(move || store.refresh_all()),
                ),
        )
        .into_element()
}

fn mount_card(store: AppStore, entry_sig: ReadSignal<MountedDiskEntry>) -> AnyElement {
    let phase = computed(move || entry_sig.get().phase);
    let passphrase = signal(SharedString::default());
    let initial = entry_sig.get_untracked();
    let mount_id_for_state = initial.mount_id.clone();

    view()
        .w_full()
        .child(dynamic(move || match phase.get() {
            SessionPhase::Booting => mount_card_booting(store, entry_sig, false),
            SessionPhase::Unmounting => mount_card_booting(store, entry_sig, true),
            SessionPhase::Locked => {
                mount_card_locked(store, entry_sig, passphrase, mount_id_for_state.clone())
            }
            SessionPhase::Mounted => mount_card_mounted(store, entry_sig),
            SessionPhase::Error => mount_card_error(store, entry_sig),
            SessionPhase::Idle | SessionPhase::Unknown => mount_card_booting(store, entry_sig, false),
        }))
        .into_element()
}

fn mount_card_booting(
    store: AppStore,
    entry_sig: ReadSignal<MountedDiskEntry>,
    unmounting: bool,
) -> AnyElement {
    let init = entry_sig.get_untracked();
    let mount_id = init.mount_id.clone();
    let display_name = init.display_name.clone();
    let pct = computed(move || {
        entry_sig
            .get()
            .stage_pct
            .unwrap_or(if unmounting { 35 } else { 15 })
            .min(100) as f32
    });
    let detail = computed(move || {
        entry_sig.get().stage_detail.unwrap_or_else(|| {
            if unmounting {
                "正在将缓存数据安全刷入硬盘并卸载...".to_owned()
            } else {
                "正在准备虚拟机与挂载文件系统...".to_owned()
            }
        })
    });

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || {
            if unmounting {
                tokens::warning()
            } else {
                tokens::accent()
            }
        })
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
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::spinner().active(true))
                        .child(wp::title(move || entry_sig.get().display_name))
                        .child(
                            wp::badge(if unmounting { "正在弹出" } else { "正在挂载" })
                                .variant(if unmounting {
                                    BadgeVariant::Warning
                                } else {
                                    BadgeVariant::Accent
                                }),
                        ),
                )
                .child(
                    text(move || format!("{:.0}%", pct.get()))
                        .text_size(px(tokens::TYPE_SUBTITLE))
                        .font_family(tokens::font_mono())
                        .tabular_nums()
                        .text_color(move || tokens::foreground()),
                ),
        )
        .child(wp::caption(move || {
            format!("目标设备: {}", entry_sig.get().target)
        }))
        .child(wp::progress(0.0).value(move || pct.get()))
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(wp::body(move || detail.get()))
                .child(when(
                    move || !unmounting,
                    move || {
                        let id = mount_id.clone();
                        let name = display_name.clone();
                        wp::button("取消")
                            .small()
                            .disabled(move || store.action_busy.get())
                            .on_press(move || store.unmount_disk(id.clone(), name.clone(), false))
                    },
                )),
        )
        .into_element()
}

fn mount_card_locked(
    store: AppStore,
    entry_sig: ReadSignal<MountedDiskEntry>,
    passphrase: Signal<SharedString>,
    mount_id_key: String,
) -> AnyElement {
    let init = entry_sig.get_untracked();
    let mount_id_unlock = init.mount_id.clone();
    let mount_id_cancel = init.mount_id.clone();
    let display_name_cancel = init.display_name.clone();
    let locked_dev_fallback = init
        .locked_devices
        .first()
        .cloned()
        .unwrap_or_default();
    let key_err = mount_id_key.clone();
    let key_busy = mount_id_key;

    let is_unlocking = computed(move || store.unlock_busy.with(|s| s.contains(&key_busy)));
    let err_msg = computed(move || store.unlock_errors.with(|m| m.get(&key_err).cloned()));

    let submit_unlock = move || {
        let dev = entry_sig.with_untracked(|e| {
            e.locked_devices
                .first()
                .cloned()
                .unwrap_or_else(|| locked_dev_fallback.clone())
        });
        let pwd = passphrase.get_untracked().to_string();
        store.unlock_disk(Some(mount_id_unlock.clone()), dev, pwd);
    };

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::warning())
        .flex_col()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(wp::wp_icon(IconName::Lock).size(18.0))
                .child(wp::title(move || entry_sig.get().display_name))
                .child(wp::badge("FileVault 加密").variant(BadgeVariant::Warning))
                .child(wp::badge(move || {
                    if entry_sig.get().read_only {
                        "只读 RO"
                    } else {
                        "可读写 RW"
                    }
                })),
        )
        .child(wp::caption(move || {
            let e = entry_sig.get();
            let devs = if e.locked_devices.is_empty() {
                "等待检测加密卷".to_owned()
            } else {
                e.locked_devices.join(", ")
            };
            format!("目标: {}  ·  待解锁卷: {devs}（仅影响本盘，其他已挂载盘保持正常）", e.target)
        }))
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(tokens::SPACE_3))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(240.0))
                        .child(
                            wp::field().label("FileVault 解锁密码").child(
                                wp::password_box()
                                    .placeholder("输入密码以解锁并挂载此加密卷")
                                    .value(move || Some(passphrase.get()))
                                    .on_change(move |v: &SharedString| passphrase.set(v.clone())),
                            ),
                        ),
                )
                .child(
                    wp::button("解锁并挂载")
                        .primary()
                        .disabled(move || is_unlocking.get())
                        .on_press(submit_unlock),
                )
                .child(
                    wp::button("取消并弹出")
                        .disabled(move || store.action_busy.get() || is_unlocking.get())
                        .on_press(move || {
                            store.unmount_disk(
                                mount_id_cancel.clone(),
                                display_name_cancel.clone(),
                                false,
                            )
                        }),
                ),
        )
        .child(when(
            move || err_msg.with(Option::is_some),
            move || {
                view()
                    .w_full()
                    .p(px(tokens::SPACE_2))
                    .border_l(px(tokens::ACCENT_BAR))
                    .border_l_color(move || tokens::danger())
                    .bg(move || tokens::inset())
                    .child(
                        text(move || err_msg.get().unwrap_or_default())
                            .text_size(px(tokens::TYPE_CAPTION))
                            .text_color(move || tokens::danger()),
                    )
            },
        ))
        .into_element()
}

fn mount_card_mounted(store: AppStore, entry_sig: ReadSignal<MountedDiskEntry>) -> AnyElement {
    let init = entry_sig.get_untracked();
    let mount_id_eject = init.mount_id.clone();
    let mount_id_open = init.mount_id.clone();
    let display_name_eject = init.display_name.clone();

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::success())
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
                        .child(wp::wp_icon(IconName::Disk).size(18.0))
                        .child(wp::title(move || entry_sig.get().display_name))
                        .child(
                            wp::badge(move || {
                                if entry_sig.get().read_only {
                                    "只读保护 RO"
                                } else {
                                    "可读写 RW"
                                }
                            })
                            .variant(BadgeVariant::Success),
                        )
                        .child(when(
                            move || entry_sig.with(|e| e.disk_bus.is_some()),
                            move || {
                                wp::badge(move || {
                                    entry_sig.get().disk_bus.unwrap_or_default().to_uppercase()
                                })
                                .variant(BadgeVariant::Info)
                            },
                        ))
                        .child(when(
                            move || entry_sig.with(|e| e.slot_serial.is_some()),
                            move || {
                                wp::badge(move || entry_sig.get().slot_serial.unwrap_or_default())
                            },
                        ))
                        .child(when(
                            move || entry_sig.with(|e| e.active_snapshot.is_some()),
                            move || {
                                wp::badge(move || {
                                    format!(
                                        "快照: {}",
                                        entry_sig.get().active_snapshot.unwrap_or_default()
                                    )
                                })
                                .variant(BadgeVariant::Warning)
                            },
                        )),
                )
                .child(
                    text(move || {
                        let st = entry_sig.get().stats;
                        format!(
                            "读 {} · 写 {}",
                            format_bytes(st.read_bytes),
                            format_bytes(st.write_bytes)
                        )
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .font_family(tokens::font_mono())
                    .tabular_nums()
                    .text_color(move || tokens::subtle()),
                ),
        )
        .child(wp::caption(move || {
            format!("来源设备: {}", entry_sig.get().target)
        }))
        .child(when(
            move || entry_sig.with(|e| !e.volumes.is_empty()),
            move || {
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .child(each(
                        move || entry_sig.get().volumes,
                        |v: &MountedVolumeStatus| format!("{}-{}", v.vol_id, v.dev),
                        move |vol_sig, _| volume_capacity_row(vol_sig),
                    ))
            },
        ))
        .child(
            view()
                .w_full()
                .p(px(tokens::SPACE_2))
                .bg(move || tokens::inset())
                .border_1()
                .border_color(move || tokens::border())
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_2))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::caption("挂载路径"))
                        .child(
                            text(move || entry_sig.get().mount_point)
                                .text_size(px(tokens::TYPE_CAPTION))
                                .font_family(tokens::font_mono())
                                .text_color(move || tokens::foreground()),
                        ),
                )
                .child(
                    wp::button("复制路径")
                        .small()
                        .on_press(move || {
                            let mp = entry_sig.with_untracked(|e| e.mount_point.clone());
                            store.copy_text(mp, "挂载路径");
                        }),
                ),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(
                    wp::button("浏览文件")
                        .primary()
                        .small()
                        .on_press(move || {
                            let root = entry_sig.with_untracked(|e| {
                                if e.finder_root.trim().is_empty() {
                                    "/".to_owned()
                                } else {
                                    e.finder_root.clone()
                                }
                            });
                            store.navigate_finder(root);
                        }),
                )
                .child(when(
                    move || store.is_desktop_native() || store.status.with(|s| s.desktop_gui),
                    move || {
                        let mid = mount_id_open.clone();
                        wp::button("在系统文件管理器中打开")
                            .small()
                            .on_press(move || {
                                let mp = entry_sig.with_untracked(|e| e.mount_point.clone());
                                let mid_opt = (!mid.trim().is_empty()).then(|| mid.clone());
                                store.open_host_folder(None, mid_opt, Some(mp));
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
                                mount_id_eject.clone(),
                                display_name_eject.clone(),
                                false,
                            )
                        }),
                ),
        )
        .into_element()
}

fn volume_capacity_row(vol_sig: ReadSignal<MountedVolumeStatus>) -> AnyElement {
    let pct = computed(move || {
        let v = vol_sig.get();
        if v.capacity_bytes == 0 {
            0.0_f32
        } else {
            let used = v.capacity_bytes.saturating_sub(v.free_bytes);
            ((used as f64 / v.capacity_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
        }
    });

    view()
        .w_full()
        .flex_col()
        .gap(px(4.0))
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
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::body(move || {
                            let v = vol_sig.get();
                            if v.name.is_empty() { v.dev } else { v.name }
                        }))
                        .child(wp::badge(move || vol_sig.get().fs_type.to_uppercase()))
                        .child(when(
                            move || vol_sig.with(|v| v.encrypted),
                            || wp::badge("加密").variant(BadgeVariant::Warning),
                        )),
                )
                .child(
                    text(move || {
                        let v = vol_sig.get();
                        let used = v.capacity_bytes.saturating_sub(v.free_bytes);
                        format!(
                            "已用 {} / {} · 可用 {}",
                            format_bytes(used),
                            format_bytes(v.capacity_bytes),
                            format_bytes(v.free_bytes)
                        )
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .font_family(tokens::font_mono())
                    .tabular_nums()
                    .text_color(move || tokens::subtle()),
                ),
        )
        .child(wp::progress(0.0).value(move || pct.get()))
        .into_element()
}

fn mount_card_error(store: AppStore, entry_sig: ReadSignal<MountedDiskEntry>) -> AnyElement {
    let init = entry_sig.get_untracked();
    let mount_id_dismiss = init.mount_id.clone();

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::danger())
        .flex_col()
        .gap(px(tokens::SPACE_2))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(wp::wp_icon(IconName::Warning).size(18.0))
                .child(wp::title(move || entry_sig.get().display_name))
                .child(wp::badge("挂载失败").variant(BadgeVariant::Danger)),
        )
        .child(wp::caption(move || {
            format!("目标: {}", entry_sig.get().target)
        }))
        .child(
            text(move || {
                entry_sig
                    .get()
                    .error
                    .unwrap_or_else(|| "未知错误".to_owned())
            })
            .text_size(px(tokens::TYPE_BODY))
            .text_color(move || tokens::danger()),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap(px(tokens::SPACE_2))
                .pt(px(tokens::SPACE_2))
                .child(
                    wp::button("重试挂载")
                        .primary()
                        .small()
                        .disabled(move || store.action_busy.get())
                        .on_press(move || {
                            let e = entry_sig.get_untracked();
                            let ro = store.is_ro_preferred(&e.target, e.read_only);
                            store.mount_target(e.target, ro);
                        }),
                )
                .child(
                    wp::button("移除记录")
                        .small()
                        .on_press(move || store.dismiss_error_mount(mount_id_dismiss.clone())),
                ),
        )
        .into_element()
}

fn discovered_disks_section(
    store: AppStore,
    recommended: Memo<Vec<HostDiskInfo>>,
    protected: Memo<Vec<HostDiskInfo>>,
    active_count: Memo<usize>,
) -> AnyElement {
    view()
        .w_full()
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
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::subheader("已发现硬盘"))
                        .child(wp::badge(move || {
                            format!("{} 块未挂载", recommended.with(Vec::len))
                        })),
                )
                .child(
                    wp::button("刷新扫描")
                        .small()
                        .disabled(move || store.refreshing.get())
                        .on_press(move || store.refresh_all()),
                ),
        )
        .child(dynamic(move || {
            if recommended.with(Vec::is_empty) {
                view()
                    .w_full()
                    .p(px(tokens::SPACE_4))
                    .bg(move || tokens::surface())
                    .border_1()
                    .border_color(move || tokens::border())
                    .child(wp::caption(
                        "未检测到未挂载的 Mac / 外置硬盘。插入硬盘后可点击“刷新扫描”，或在下方挂载本地镜像。",
                    ))
                    .into_element()
            } else {
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_3))
                    .child(each(
                        recommended,
                        |d: &HostDiskInfo| d.path.clone(),
                        move |disk_sig, _| disk_row_card(store, disk_sig, active_count, false),
                    ))
                    .into_element()
            }
        }))
        .child(when(
            move || protected.with(|l| !l.is_empty()),
            move || {
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_3))
                    .pt(px(tokens::SPACE_2))
                    .child(
                        wp::button(move || {
                            let n = protected.with(Vec::len);
                            if store.protected_expanded.get() {
                                format!("收起受保护系统盘 / 其他内置盘 ({n})")
                            } else {
                                format!("显示受保护系统盘 / 其他内置盘 ({n})")
                            }
                        })
                        .small()
                        .on_press(move || store.protected_expanded.update(|v| *v = !*v)),
                    )
                    .child(when(
                        move || store.protected_expanded.get(),
                        move || {
                            view()
                                .w_full()
                                .flex_col()
                                .gap(px(tokens::SPACE_3))
                                .p(px(tokens::SPACE_3))
                                .bg(move || tokens::surface())
                                .border_1()
                                .border_color(move || tokens::border())
                                .border_l(px(tokens::ACCENT_BAR))
                                .border_l_color(move || tokens::danger())
                                .child(
                                    view()
                                        .flex_col()
                                        .gap(px(tokens::SPACE_2))
                                        .child(wp::caption(
                                            "以下磁盘被识别为系统盘或非 Apple 内置盘。错误写入可能损坏宿主机数据，操作前请确认目标设备。",
                                        ))
                                        .child(
                                            wp::toggle_switch("解除系统盘保护锁")
                                                .checked(move || Some(store.protected_unlocked.get()))
                                                .show_state_label(true)
                                                .on_label("已解除")
                                                .off_label("已锁定")
                                                .on_change(move |v: &bool| {
                                                    store.protected_unlocked.set(*v)
                                                }),
                                        ),
                                )
                                .child(each(
                                    protected,
                                    |d: &HostDiskInfo| d.path.clone(),
                                    move |disk_sig, _| {
                                        disk_row_card(store, disk_sig, active_count, true)
                                    },
                                ))
                        },
                    ))
            },
        ))
        .into_element()
}

fn disk_row_card(
    store: AppStore,
    disk_sig: ReadSignal<HostDiskInfo>,
    active_count: Memo<usize>,
    is_protected: bool,
) -> AnyElement {
    let init = disk_sig.get_untracked();
    let path_for_toggle = init.path.clone();
    let path_for_mount = init.path.clone();
    let path_for_ro = init.path.clone();
    let path_for_ro_press = init.path.clone();
    let hw_ro = init.read_only;

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || {
            if is_protected {
                tokens::danger()
            } else {
                tokens::accent()
            }
        })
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
                        .gap(px(tokens::SPACE_1))
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .child(wp::wp_icon(IconName::Disk).size(16.0))
                                .child(wp::title(move || {
                                    let d = disk_sig.get();
                                    if d.model.trim().is_empty() {
                                        d.path
                                    } else {
                                        d.model
                                    }
                                }))
                                .child(when(
                                    move || disk_sig.with(|d| d.has_apple_fs),
                                    || wp::badge("Apple FS").variant(BadgeVariant::Accent),
                                ))
                                .child(when(
                                    move || disk_sig.with(|d| d.usb_external),
                                    || wp::badge("USB 外置").variant(BadgeVariant::Info),
                                ))
                                .child(when(
                                    move || disk_sig.with(|d| d.read_only),
                                    || wp::badge("硬件只读").variant(BadgeVariant::Warning),
                                ))
                                .child(when(
                                    move || disk_sig.with(|d| d.is_4kn),
                                    || wp::badge("4Kn"),
                                ))
                                .child(when(
                                    move || disk_sig.with(|d| d.is_system_disk),
                                    || wp::badge("系统盘").variant(BadgeVariant::Danger),
                                ))
                                .child(when(
                                    move || {
                                        disk_sig.with(|d| d.partitions.iter().any(|p| p.encrypted))
                                    },
                                    || wp::badge("FileVault").variant(BadgeVariant::Warning),
                                )),
                        )
                        .child(
                            text(move || {
                                let d = disk_sig.get();
                                format!(
                                    "{} · {} · 扇区 {}B/{}B",
                                    d.path,
                                    format_disk_size_decimal(d.size_bytes),
                                    d.logical_sector_size,
                                    d.physical_sector_size
                                )
                            })
                            .text_size(px(tokens::TYPE_CAPTION))
                            .font_family(tokens::font_mono())
                            .tabular_nums()
                            .text_color(move || tokens::subtle()),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(tokens::SPACE_3))
                        .child(
                            wp::toggle_switch("只读保护")
                                .checked(move || Some(store.is_ro_preferred(&path_for_ro, hw_ro)))
                                .disabled(hw_ro)
                                .show_state_label(true)
                                .on_label("RO")
                                .off_label("RW")
                                .on_change(move |v: &bool| {
                                    if !hw_ro {
                                        store.set_ro_preferred(path_for_toggle.clone(), *v);
                                    }
                                }),
                        )
                        .child(
                            wp::button(move || {
                                if active_count.get() >= 1 {
                                    "追加挂载"
                                } else {
                                    "挂载"
                                }
                            })
                            .primary()
                            .disabled(move || {
                                store.action_busy.get()
                                    || (is_protected && !store.protected_unlocked.get())
                            })
                            .on_press(move || {
                                let ro = store.is_ro_preferred(&path_for_ro_press, hw_ro);
                                store.mount_target(path_for_mount.clone(), ro);
                            }),
                        ),
                ),
        )
        .into_element()
}

fn local_image_card(store: AppStore, active_count: Memo<usize>) -> AnyElement {
    let show_picker = store.is_desktop_native();

    view()
        .w_full()
        .p(px(tokens::SPACE_4))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::accent())
        .flex_col()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(tokens::SPACE_2))
                .child(wp::wp_icon(IconName::File).size(18.0))
                .child(wp::title("挂载本地磁盘镜像"))
                .child(wp::badge(".img / .dmg / .qcow2")),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(tokens::SPACE_3))
                .child(
                    view().flex_1().min_w(px(280.0)).child(
                        wp::field().label("镜像文件绝对路径").child(
                            wp::input()
                                .placeholder("/path/to/macos-disk.img 或 .dmg / .qcow2")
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
                        wp::button("浏览本地镜像...")
                            .on_press(move || store.pick_local_image())
                    },
                )),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    wp::toggle_switch("只读保护")
                        .checked(move || Some(store.image_ro.get()))
                        .show_state_label(true)
                        .on_label("RO 只读")
                        .off_label("RW 可读写")
                        .on_change(move |v: &bool| store.image_ro.set(*v)),
                )
                .child(
                    wp::button(move || {
                        if active_count.get() >= 1 {
                            "追加挂载镜像"
                        } else {
                            "挂载镜像"
                        }
                    })
                    .primary()
                    .disabled(move || {
                        store.action_busy.get()
                            || store.image_path_input.with(|p| p.trim().is_empty())
                    })
                    .on_press(move || {
                        let p = store.image_path_input.get_untracked().to_string();
                        let ro = store.image_ro.get_untracked();
                        store.mount_target(p, ro);
                    }),
                ),
        )
        .into_element()
}

fn busy_process_dialog(store: AppStore) -> AnyElement {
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
