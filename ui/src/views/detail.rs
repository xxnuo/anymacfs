use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, ButtonVariant, IconName, tokens};

use crate::{
    state::{AppStore, SelectedItem, is_image_target},
    types::{
        ApfsSnapshotInfo, HostDiskInfo, HostPartitionInfo, MountedDiskEntry, MountedVolumeStatus,
        SessionPhase, format_bytes, format_disk_size_decimal,
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkspaceViewKey {
    Empty,
    Mount(String),
    HostDisk(String),
}

pub fn detail_workspace(store: AppStore) -> AnyElement {
    let selection_key = computed(move || match store.effective_selection() {
        None => WorkspaceViewKey::Empty,
        Some(SelectedItem::Mount(mount_id)) => WorkspaceViewKey::Mount(mount_id),
        Some(SelectedItem::HostDisk(path)) => WorkspaceViewKey::HostDisk(path),
    });

    view()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .child(dynamic(move || match selection_key.get() {
            WorkspaceViewKey::Empty => empty_state(store),
            WorkspaceViewKey::Mount(mount_id) => mount_detail(store, mount_id),
            WorkspaceViewKey::HostDisk(path) => host_disk_detail(store, path),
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
                                .secondary()
                                .disabled(move || store.refreshing.get())
                                .on_press(move || store.refresh_all()),
                        )
                        .child(when(
                            move || auto_slept.get(),
                            move || {
                                wp::button("唤醒并恢复挂载")
                                    .secondary()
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
    let has_entry = computed(move || entry_memo.with(Option::is_some));
    let passphrase = signal(SharedString::default());
    let mid_hero = mount_id.clone();
    let mid_tabs = mount_id.clone();

    view()
        .size_full()
        .flex_col()
        .child(when(move || !has_entry.get(), move || empty_state(store)))
        .child(when(move || has_entry.get(), {
            let mid_hero = mid_hero.clone();
            let mid_tabs = mid_tabs.clone();
            move || {
                view()
                    .size_full()
                    .flex_col()
                    .child(mount_hero_header(
                        store,
                        entry_memo,
                        passphrase,
                        mid_hero.clone(),
                    ))
                    .child(
                        view()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .flex_col()
                            .child(mount_overview_tab(
                                store,
                                entry_memo,
                                passphrase,
                                mid_tabs.clone(),
                            )),
                    )
            }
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
    let has_disk = computed(move || disk_memo.with(Option::is_some));

    view()
        .size_full()
        .flex_col()
        .child(when(move || !has_disk.get(), move || empty_state(store)))
        .child(when(move || has_disk.get(), move || {
            view()
                .size_full()
                .flex_col()
                .child(host_disk_hero_header(store, disk_memo))
                .child(
                    view()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex_col()
                        .child(host_disk_overview_tab(store, disk_memo)),
                )
        }))
        .into_element()
}

fn mount_hero_header(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    passphrase: Signal<SharedString>,
    mount_id_key: String,
) -> AnyElement {
    let auto_slept = computed(move || store.status.with(|s| s.auto_slept));
    let subtitle_memo = computed(move || {
        entry_memo
            .with(|opt| {
                opt.as_ref().map(|snapshot| {
                    let fs_summary = mount_fs_summary(snapshot);
                    let total_size = snapshot
                        .volumes
                        .iter()
                        .map(|v| v.capacity_bytes)
                        .sum::<u64>();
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
                })
            })
            .unwrap_or_default()
    });
    let action_key = computed(move || {
        let sleeping = auto_slept.get();
        let phase = entry_memo.with(|m| m.as_ref().map(|e| e.phase));
        (sleeping, phase)
    });

    let err_key = mount_id_key.clone();
    let busy_key = mount_id_key.clone();
    let skip_key = mount_id_key;
    let is_unlocking = computed(move || store.unlock_busy.with(|s| s.contains(&busy_key)));
    let unlock_err = computed(move || store.unlock_errors.with(|m| m.get(&err_key).cloned()));
    let has_unlocked_vols = computed(move || {
        entry_memo.with(|m| {
            m.as_ref()
                .is_some_and(|e| e.volumes.iter().any(|v| !v.locked))
        })
    });
    let submit_unlock = move || {
        let Some(e) = entry_memo.get_untracked() else {
            return;
        };
        let dev = e.locked_devices.first().cloned().unwrap_or_default();
        store.unlock_disk(
            Some(e.mount_id),
            dev,
            passphrase.get_untracked().to_string(),
        );
    };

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
                                            .with(|m| m.as_ref().map(|e| e.display_name.clone()))
                                            .unwrap_or_default()
                                    })
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || tokens::foreground()),
                                )
                                .child(mount_status_badge(entry_memo)),
                        )
                        .child(
                            text(move || subtitle_memo.get())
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
                            let (sleeping, phase_opt) = action_key.get();
                            let Some(phase) = phase_opt else {
                                return view().into_element();
                            };
                            if sleeping {
                                return wp::button("唤醒并恢复挂载")
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.wake_from_sleep())
                                    .into_element();
                            }
                            match phase {
                                SessionPhase::Mounted => {
                                    let show_open = store.is_desktop_native()
                                        || store.status.with_untracked(|s| s.desktop_gui);

                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(tokens::SPACE_2))
                                        .child(when(
                                            move || show_open,
                                            move || {
                                                wp::button("系统文件夹")
                                                    .primary()
                                                    .small()
                                                    .on_press(move || {
                                                        if let Some(e) = entry_memo.get_untracked() {
                                                            let mid_opt = (!e.mount_id.trim().is_empty())
                                                                .then_some(e.mount_id);
                                                            store.open_host_folder(
                                                                None,
                                                                mid_opt,
                                                                Some(e.mount_point),
                                                            );
                                                        }
                                                    })
                                            },
                                        ))
                                        .child(
                                            wp::button("安全弹出")
                                                .danger()
                                                .small()
                                                .disabled(move || store.action_busy.get())
                                                .on_press(move || {
                                                    if let Some(e) = entry_memo.get_untracked() {
                                                        store.unmount_disk(
                                                            e.mount_id,
                                                            e.display_name,
                                                            false,
                                                        );
                                                    }
                                                }),
                                        )
                                        .into_element()
                                }
                                SessionPhase::Booting | SessionPhase::Locked => wp::button("取消挂载")
                                    .secondary()
                                    .small()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || {
                                        if let Some(e) = entry_memo.get_untracked() {
                                            store.cancel_mount(e.mount_id, e.display_name);
                                        }
                                    })
                                    .into_element(),
                                SessionPhase::Error => view()
                                    .flex_row()
                                    .gap(px(tokens::SPACE_2))
                                    .child(
                                        wp::button("重试挂载")
                                            .primary()
                                            .small()
                                            .disabled(move || store.action_busy.get())
                                            .on_press(move || {
                                                if let Some(e) = entry_memo.get_untracked() {
                                                    let ro = store.is_ro_preferred(
                                                        &e.target,
                                                        e.read_only,
                                                    );
                                                    store.mount_target(e.target, ro);
                                                }
                                            }),
                                    )
                                    .child(
                                        wp::button("移除")
                                            .secondary()
                                            .small()
                                            .on_press(move || {
                                                if let Some(e) = entry_memo.get_untracked() {
                                                    store.dismiss_error_mount(e.mount_id);
                                                }
                                            }),
                                    )
                                    .into_element(),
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
                                        .small()
                                        .placeholder("输入 FileVault 密码")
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
                                wp::button("解锁并挂载")
                                    .primary()
                                    .small()
                                    .disabled(move || is_unlocking.get())
                                    .on_press(submit_unlock),
                            )
                            .child(when(
                                move || has_unlocked_vols.get(),
                                {
                                    let skip_key = skip_key.clone();
                                    move || {
                                        let skip_mid = skip_key.clone();
                                        wp::button("仅挂载未加密卷")
                                            .secondary()
                                            .small()
                                            .disabled(move || {
                                                store.action_busy.get() || is_unlocking.get()
                                            })
                                            .on_press(move || {
                                                let mid = entry_memo
                                                    .get_untracked()
                                                    .map(|e| e.mount_id)
                                                    .unwrap_or_else(|| skip_mid.clone());
                                                store.skip_locked_volumes(mid);
                                            })
                                    }
                                },
                            )),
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
) -> AnyElement {
    let title_memo = computed(move || {
        disk_memo
            .with(|opt| {
                opt.as_ref().map(|d| {
                    if d.model.trim().is_empty() {
                        d.path.clone()
                    } else {
                        d.model.clone()
                    }
                })
            })
            .unwrap_or_default()
    });
    let subtitle_memo = computed(move || {
        disk_memo
            .with(|opt| {
                opt.as_ref().map(|snapshot| {
                    let fs_label = host_disk_fs_summary(snapshot);
                    let iface = if snapshot.usb_external {
                        "USB 外置"
                    } else if snapshot.removable {
                        "可移动"
                    } else if snapshot.is_system_disk {
                        "系统内置"
                    } else {
                        "内置"
                    };
                    let mut parts = vec![
                        fs_label,
                        snapshot.path.clone(),
                        format_disk_size_decimal(snapshot.size_bytes),
                        iface.to_owned(),
                    ];
                    if let Some(detail) = snapshot
                        .format_detail
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(detail.to_owned());
                    }
                    parts.join(" · ")
                })
            })
            .unwrap_or_default()
    });
    let hw_ro_memo = computed(move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.read_only)));
    let format_ro_memo =
        computed(move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.format_read_only)));
    let effective_ro_memo = computed(move || hw_ro_memo.get() || format_ro_memo.get());
    let format_label_memo = computed(move || {
        disk_memo.with(|d| {
            d.as_ref()
                .and_then(|x| x.format_label.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    });
    let unsupported_reason_memo = computed(move || {
        disk_memo.with(|d| {
            d.as_ref()
                .and_then(|x| x.unsupported_reason.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    });
    let has_unsupported_memo = computed(move || unsupported_reason_memo.with(Option::is_some));
    let is_protected_memo = computed(move || {
        disk_memo.with(|d| {
            d.as_ref()
                .is_some_and(|snapshot| !crate::state::is_apple_candidate_disk(snapshot))
        })
    });
    let access_denied_memo =
        computed(move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.access_denied)));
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
                            text(move || title_memo.get())
                                .text_size(px(20.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(move || tokens::foreground()),
                        )
                        .child(when(
                            move || format_label_memo.with(Option::is_some),
                            move || {
                                wp::badge(move || format_label_memo.get().unwrap_or_default())
                                    .preserve_case(true)
                                    .variant(move || {
                                        if has_unsupported_memo.get() {
                                            BadgeVariant::Danger
                                        } else {
                                            BadgeVariant::Default
                                        }
                                    })
                            },
                        ))
                        .child(when(
                            move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.has_apple_fs)),
                            || wp::badge("Apple FS").preserve_case(true).variant(BadgeVariant::Info),
                        ))
                        .child(when(
                            move || has_unsupported_memo.get(),
                            || wp::badge("暂不支持").variant(BadgeVariant::Danger),
                        ))
                        .child(when(
                            move || hw_ro_memo.get(),
                            || wp::badge("硬件只读").variant(BadgeVariant::Warning),
                        ))
                        .child(when(
                            move || format_ro_memo.get() && !hw_ro_memo.get(),
                            || wp::badge("格式只读").variant(BadgeVariant::Warning),
                        ))
                        .child(when(
                            move || access_denied_memo.get(),
                            || wp::badge("需要管理员权限").variant(BadgeVariant::Warning),
                        ))
                        .child(when(
                            move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.is_system_disk)),
                            || wp::badge("系统盘").variant(BadgeVariant::Danger),
                        ))
                        .child(when(
                            move || {
                                disk_memo.with(|d| {
                                    d.as_ref().is_some_and(|x| {
                                        !x.is_system_disk && x.mounted_on_host && !x.has_apple_fs
                                    })
                                })
                            },
                            || wp::badge("宿主已挂载").variant(BadgeVariant::Warning),
                        ))
                        .child(when(
                            move || {
                                !has_unsupported_memo.get()
                                    && disk_memo.with(|d| {
                                        d.as_ref().is_some_and(|x| {
                                            !x.is_system_disk && !x.has_apple_fs && !x.access_denied
                                        })
                                    })
                            },
                            || wp::badge("非 Mac 格式").variant(BadgeVariant::Default),
                        )),
                )
                .child(
                    text(move || subtitle_memo.get())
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
                .child(dynamic(move || {
                    let toggle_disabled = effective_ro_memo.get() || has_unsupported_memo.get();
                    crate::views::compact_toggle(
                        "只读保护",
                        move || {
                            let Some(d) = disk_memo.get() else {
                                return false;
                            };
                            store.is_ro_preferred(&d.path, d.read_only || d.format_read_only)
                        },
                        toggle_disabled,
                        "RO",
                        "RW",
                        move |v| {
                            if let Some(d) = disk_memo.get_untracked()
                                && !d.read_only
                                && !d.format_read_only
                                && d.unsupported_reason
                                    .as_deref()
                                    .is_none_or(|s| s.trim().is_empty())
                            {
                                store.set_ro_preferred(d.path, v);
                            }
                        },
                    )
                }))
                .child(
                    wp::button("挂载硬盘")
                        .primary()
                        .small()
                        .disabled(move || {
                            store.action_busy.get()
                                || has_unsupported_memo.get()
                                || (is_protected_memo.get() && !store.system_disks_unlocked.get())
                        })
                        .on_press(move || {
                            if let Some(d) = disk_memo.get_untracked() {
                                if d.unsupported_reason
                                    .as_deref()
                                    .is_some_and(|s| !s.trim().is_empty())
                                {
                                    return;
                                }
                                let ro =
                                    store.is_ro_preferred(&d.path, d.read_only || d.format_read_only);
                                store.mount_target(d.path, ro);
                            }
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
    .preserve_case(true)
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

fn mount_overview_tab(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    _passphrase: Signal<SharedString>,
    _mount_id: String,
) -> AnyElement {
    let phase_memo = computed(move || entry_memo.with(|m| m.as_ref().map(|e| e.phase)));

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
                .child(dynamic(move || match phase_memo.get() {
                    Some(SessionPhase::Booting | SessionPhase::Unmounting) => {
                        let pct_memo = computed(move || {
                            entry_memo
                                .with(|m| {
                                    m.as_ref().map(|e| {
                                        e.stage_pct
                                            .unwrap_or(if e.phase == SessionPhase::Unmounting {
                                                40
                                            } else {
                                                20
                                            })
                                            .min(100) as f32
                                    })
                                })
                                .unwrap_or(20.0)
                        });
                        let detail_memo = computed(move || {
                            entry_memo
                                .with(|m| {
                                    m.as_ref().map(|e| {
                                        e.stage_detail.clone().unwrap_or_else(|| {
                                            if e.phase == SessionPhase::Unmounting {
                                                "正在同步缓存并安全弹出...".to_owned()
                                            } else {
                                                "正在准备虚拟机并挂载文件系统...".to_owned()
                                            }
                                        })
                                    })
                                })
                                .unwrap_or_default()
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
                                            .child(wp::spinner().active(true).size(18.0))
                                            .child(wp::body(move || detail_memo.get())),
                                    )
                                    .child(
                                        text(move || format!("{:.0}%", pct_memo.get()))
                                            .font_family(tokens::font_mono())
                                            .tabular_nums()
                                            .text_size(px(tokens::TYPE_CAPTION)),
                                    ),
                            )
                            .child(wp::progress(0.0).value(move || pct_memo.get()))
                            .into_element()
                    }
                    Some(SessionPhase::Error) => view()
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
                            text(move || {
                                entry_memo
                                    .with(|m| m.as_ref().and_then(|e| e.error.clone()))
                                    .unwrap_or_else(|| "未知错误".to_owned())
                            })
                            .text_size(px(tokens::TYPE_BODY))
                            .text_color(move || tokens::danger()),
                        )
                        .into_element(),
                    Some(SessionPhase::Locked) => view()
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
                        .child(wp::caption(move || {
                            let devs = entry_memo
                                .with(|m| m.as_ref().map(|e| e.locked_devices.clone()))
                                .unwrap_or_default();
                            format!(
                                "请在上方输入密码解锁加密卷: {}",
                                if devs.is_empty() {
                                    "等待检测...".to_owned()
                                } else {
                                    devs.join(", ")
                                }
                            )
                        }))
                        .child(when(
                            move || {
                                entry_memo.with(|m| {
                                    m.as_ref()
                                        .is_some_and(|e| e.volumes.iter().any(|v| !v.locked))
                                })
                            },
                            move || {
                                wp::caption(move || {
                                    let names: Vec<String> = entry_memo
                                        .with(|m| {
                                            m.as_ref()
                                                .map(|e| {
                                                    e.volumes
                                                        .iter()
                                                        .filter(|v| !v.locked)
                                                        .map(|v| {
                                                            if v.name.trim().is_empty() {
                                                                v.dev.clone()
                                                            } else {
                                                                v.name.clone()
                                                            }
                                                        })
                                                        .collect()
                                                })
                                                .unwrap_or_default()
                                        });
                                    format!(
                                        "同盘检测到未加密卷: {}。输入密码可一并挂载全部卷，或点击上方“仅挂载未加密卷”跳过加密卷。",
                                        names.join(", ")
                                    )
                                })
                            },
                        ))
                        .into_element(),
                    Some(SessionPhase::Mounted) => {
                        let active_snap_memo = computed(move || {
                            entry_memo.with(|m| m.as_ref().and_then(|e| e.active_snapshot.clone()))
                        });
                        let volumes_memo = computed(move || {
                            entry_memo
                                .with(|m| m.as_ref().map(|e| e.volumes.clone()))
                                .unwrap_or_default()
                        });

                        view()
                            .w_full()
                            .flex_col()
                            .gap(px(tokens::SPACE_4))
                            .child(when(
                                move || active_snap_memo.with(Option::is_some),
                                move || {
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
                                        .child(wp::body(move || {
                                            format!(
                                                "当前处于快照只读模式: {}",
                                                active_snap_memo.get().unwrap_or_default()
                                            )
                                        }))
                                        .child(
                                            wp::button("切回实时可读写卷")
                                                .small()
                                                .primary()
                                                .on_press(move || {
                                                    let dev = entry_memo
                                                        .get_untracked()
                                                        .and_then(|e| {
                                                            e.volumes.first().map(|v| v.dev.clone())
                                                        });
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
                                },
                            ))
                            .child(when(
                                move || !volumes_memo.with(Vec::is_empty),
                                move || {
                                    view()
                                        .w_full()
                                        .flex_col()
                                        .gap(px(tokens::SPACE_3))
                                        .child(each(
                                            move || volumes_memo.get(),
                                            |v: &MountedVolumeStatus| {
                                                format!("{}:{}", v.vol_id, v.dev)
                                            },
                                            move |vol_sig, _| {
                                                mounted_volume_card(store, vol_sig, entry_memo)
                                            },
                                        ))
                                },
                            ))
                            .child(when(
                                move || volumes_memo.with(Vec::is_empty),
                                move || {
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
                                                    text(move || {
                                                        entry_memo
                                                            .with(|m| {
                                                                m.as_ref()
                                                                    .map(|e| e.mount_point.clone())
                                                            })
                                                            .unwrap_or_default()
                                                    })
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
                                                        .secondary()
                                                        .small()
                                                        .on_press(move || {
                                                            if let Some(e) =
                                                                entry_memo.get_untracked()
                                                            {
                                                                store.copy_text(
                                                                    e.mount_point,
                                                                    "挂载路径",
                                                                );
                                                            }
                                                        }),
                                                )
                                                .child(when(
                                                    move || {
                                                        store.is_desktop_native()
                                                            || store
                                                                .status
                                                                .with_untracked(|s| s.desktop_gui)
                                                    },
                                                    move || {
                                                        wp::button("系统文件夹")
                                                            .small()
                                                            .primary()
                                                            .on_press(move || {
                                                                if let Some(e) =
                                                                    entry_memo.get_untracked()
                                                                {
                                                                    let mid_opt = (!e
                                                                        .mount_id
                                                                        .trim()
                                                                        .is_empty())
                                                                        .then_some(e.mount_id);
                                                                    store.open_host_folder(
                                                                        None,
                                                                        mid_opt,
                                                                        Some(e.mount_point),
                                                                    );
                                                                }
                                                            })
                                                    },
                                                )),
                                        )
                                },
                            ))
                            .into_element()
                    }
                    _ => view().into_element(),
                })),
        )
        .into_element()
}

fn mounted_volume_card(
    store: AppStore,
    vol_sig: ReadSignal<MountedVolumeStatus>,
    entry_memo: Memo<Option<MountedDiskEntry>>,
) -> AnyElement {
    let pct_memo = computed(move || {
        let v = vol_sig.get();
        let used = v.capacity_bytes.saturating_sub(v.free_bytes);
        if v.capacity_bytes == 0 {
            0.0_f32
        } else {
            ((used as f64 / v.capacity_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
        }
    });
    let is_ro_memo = computed(move || {
        vol_sig.get().read_only || entry_memo.with(|m| m.as_ref().is_some_and(|e| e.read_only))
    });
    let display_path_memo = computed(move || {
        let vol = vol_sig.get();
        let mount_point = entry_memo
            .with(|m| m.as_ref().map(|e| e.mount_point.clone()))
            .unwrap_or_default();
        vol.mount_point
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if vol.mount_subpath.trim().is_empty() {
                    mount_point
                } else {
                    format!(
                        "{}/{}",
                        mount_point.trim_end_matches('/'),
                        vol.mount_subpath.trim_start_matches('/')
                    )
                }
            })
    });
    let has_snap_dev = computed(move || {
        let v = vol_sig.get();
        v.fs_type.to_ascii_lowercase().contains("apfs") && !v.dev.trim().is_empty()
    });

    let snaps_open = signal(false);
    let snaps = signal(Vec::<ApfsSnapshotInfo>::new());
    let snaps_loaded = signal(false);
    let snaps_busy = signal(false);
    let new_snap_name = signal(SharedString::default());

    let load_snaps = move || {
        let dev = vol_sig.get_untracked().dev;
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

    let submit_create_snap = move || {
        let dev = vol_sig.get_untracked().dev;
        let raw = new_snap_name.get_untracked().to_string();
        let name = raw.trim().to_owned();
        if name.is_empty() || name.contains('/') {
            store.show_toast("快照名称无效", true);
            return;
        }
        snaps_busy.set(true);
        spawn(async move {
            match store.api.post_snapshots_create(Some(&dev), &name).await {
                Ok(resp) => {
                    store.show_toast(format!("已创建快照 {}", resp.snapshot_name), false);
                    new_snap_name.set(SharedString::default());
                    if let Ok(list) = store.api.get_snapshots(Some(&dev)).await {
                        snaps.set(list.snapshots);
                        snaps_loaded.set(true);
                    }
                }
                Err(err) => {
                    store.show_toast(err.to_string(), true);
                }
            }
            snaps_busy.set(false);
        });
    };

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
                            text(move || {
                                let vol = vol_sig.get();
                                if vol.name.trim().is_empty() {
                                    vol.dev
                                } else {
                                    vol.name
                                }
                            })
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(wp::badge(move || format_volume_fs_badge(&vol_sig.get().fs_type)).preserve_case(true))
                        .child(
                            wp::badge(move || {
                                if is_ro_memo.get() { "RO 只读" } else { "RW 读写" }
                            })
                            .preserve_case(true)
                            .variant(move || {
                                if is_ro_memo.get() {
                                    BadgeVariant::Warning
                                } else {
                                    BadgeVariant::Success
                                }
                            }),
                        )
                        .child(when(
                            move || vol_sig.get().encrypted,
                            || wp::badge("加密").variant(BadgeVariant::Warning),
                        )),
                )
                .child(
                    text(move || {
                        let vol = vol_sig.get();
                        if vol.capacity_bytes > 0 {
                            let used = vol.capacity_bytes.saturating_sub(vol.free_bytes);
                            format!(
                                "已用 {} / {} · 可用 {}",
                                format_bytes(used),
                                format_bytes(vol.capacity_bytes),
                                format_bytes(vol.free_bytes)
                            )
                        } else {
                            vol.dev
                        }
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .font_family(tokens::font_mono())
                    .tabular_nums()
                    .text_color(move || tokens::subtle()),
                ),
        )
        .child(wp::progress(0.0).value(move || pct_memo.get()))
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
                    text(move || display_path_memo.get())
                        .text_size(px(tokens::TYPE_CAPTION))
                        .font_family(tokens::font_mono())
                        .text_color(move || tokens::foreground()),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::button("复制路径").secondary().small().on_press(move || {
                            store.copy_text(display_path_memo.get_untracked(), "挂载路径")
                        }))
                        .child(when(
                            move || {
                                store.is_desktop_native()
                                    || store.status.with_untracked(|s| s.desktop_gui)
                            },
                            move || {
                                wp::button("打开文件夹").small().primary().on_press(move || {
                                    let path = display_path_memo.get_untracked();
                                    let mid_opt = entry_memo
                                        .get_untracked()
                                        .map(|e| e.mount_id)
                                        .filter(|id| !id.trim().is_empty());
                                    let vol = vol_sig.get_untracked();
                                    store.open_host_folder(
                                        vol.finder_path.filter(|s| !s.trim().is_empty()),
                                        mid_opt,
                                        Some(path),
                                    );
                                })
                            },
                        )),
                ),
        )
        .child(when(
            move || has_snap_dev.get(),
            move || {
                view()
                    .w_full()
                    .flex_col()
                    .gap(px(tokens::SPACE_2))
                    .border_t_1()
                    .border_color(move || tokens::border())
                    .pt(px(tokens::SPACE_2))
                    .child(
                        view().flex_row().items_center().justify_between().child(
                            wp::button(move || {
                                if snaps_open.get() {
                                    "收起 APFS 快照"
                                } else {
                                    "APFS 快照"
                                }
                            })
                            .ghost()
                            .preserve_case(true)
                            .small()
                            .on_press(move || {
                                let next = !snaps_open.get_untracked();
                                snaps_open.set(next);
                                if next && !snaps_loaded.get_untracked() {
                                    load_snaps();
                                }
                            }),
                        ),
                    )
                    .child(when(
                        move || snaps_open.get(),
                        move || {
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
                                                .secondary()
                                                .small()
                                                .disabled(move || snaps_busy.get())
                                                .on_press(load_snaps),
                                        )
                                        .child(
                                            view().flex_1().min_w(px(160.0)).child(
                                                wp::input()
                                                    .small()
                                                    .placeholder("新快照名称")
                                                    .value(move || Some(new_snap_name.get()))
                                                    .on_change(move |v: &SharedString| {
                                                        new_snap_name.set(v.clone())
                                                    })
                                                    .on_submit(move |_: &SharedString| {
                                                        if !snaps_busy.get_untracked()
                                                            && !is_ro_memo.get_untracked()
                                                            && !new_snap_name
                                                                .with_untracked(|n| n.trim().is_empty())
                                                        {
                                                            submit_create_snap();
                                                        }
                                                    }),
                                            ),
                                        )
                                        .child(
                                            wp::button("创建快照")
                                                .secondary()
                                                .small()
                                                .disabled(move || {
                                                    snaps_busy.get()
                                                        || is_ro_memo.get()
                                                        || new_snap_name
                                                            .with(|n| n.trim().is_empty())
                                                })
                                                .on_press(submit_create_snap),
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
                                                    .child(wp::body(move || snap_sig.get().name))
                                                    .child(wp::caption(move || {
                                                        let info = snap_sig.get();
                                                        format!(
                                                            "XID: {} · {}",
                                                            info.xid.map_or(
                                                                "-".to_owned(),
                                                                |x| x.to_string()
                                                            ),
                                                            info.uuid
                                                        )
                                                    })),
                                            )
                                            .child(
                                                wp::button("只读挂载")
                                                    .secondary()
                                                    .small()
                                                    .disabled(move || snaps_busy.get())
                                                    .on_press(move || {
                                                        let dev = vol_sig.get_untracked().dev;
                                                        let name = snap_sig.get_untracked().name;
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
    let partitions_memo = computed(move || {
        disk_memo
            .with(|opt| opt.as_ref().map(|d| d.partitions.clone()))
            .unwrap_or_default()
    });
    let access_denied_memo =
        computed(move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.access_denied)));
    let can_elevate_memo =
        computed(move || store.is_desktop_native() && store.status.with(|s| s.can_elevate));
    let unsupported_reason_memo = computed(move || {
        disk_memo.with(|d| {
            d.as_ref()
                .and_then(|x| x.unsupported_reason.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    });
    let readonly_lock_memo = computed(move || {
        disk_memo.with(|d| {
            let Some(x) = d.as_ref() else {
                return None;
            };
            if x.unsupported_reason
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                return None;
            }
            if x.format_read_only {
                let detail = x
                    .format_detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(detail) = detail {
                    Some(format!(
                        "该格式仅支持只读挂载（{detail}），已锁定为只读保护模式。"
                    ))
                } else {
                    Some("该格式仅支持只读挂载，已锁定为只读保护模式。".to_owned())
                }
            } else if x.read_only {
                Some("该设备为硬件只读，仅支持只读挂载，已锁定为只读保护模式。".to_owned())
            } else {
                None
            }
        })
    });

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
                    move || unsupported_reason_memo.with(Option::is_some),
                    move || {
                        view()
                            .w_full()
                            .p(px(tokens::SPACE_3))
                            .bg(move || tokens::surface())
                            .border_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::danger())
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                text("暂不支持挂载此格式")
                                    .text_size(px(tokens::TYPE_BODY))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(move || tokens::danger()),
                            )
                            .child(wp::caption(move || {
                                unsupported_reason_memo.get().unwrap_or_default()
                            }))
                    },
                ))
                .child(when(
                    move || readonly_lock_memo.with(Option::is_some),
                    move || {
                        view()
                            .w_full()
                            .p(px(tokens::SPACE_3))
                            .bg(move || tokens::surface())
                            .border_1()
                            .border_color(move || tokens::border())
                            .border_l(px(tokens::ACCENT_BAR))
                            .border_l_color(move || tokens::warning())
                            .child(wp::caption(move || {
                                readonly_lock_memo.get().unwrap_or_default()
                            }))
                    },
                ))
                .child(when(
                    move || access_denied_memo.get(),
                    move || {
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
                            .gap(px(tokens::SPACE_3))
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(220.0))
                                    .child(wp::caption(move || {
                                        let p = disk_memo
                                            .with(|d| d.as_ref().map(|x| x.path.clone()))
                                            .unwrap_or_default();
                                        format!(
                                            "当前以普通用户运行，无权直接读写物理块设备 {p}（已通过系统设备信息识别分区）。挂载物理移动硬盘需要管理员权限。"
                                        )
                                    })),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(tokens::SPACE_2))
                                    .child(when(
                                        move || can_elevate_memo.get(),
                                        move || {
                                            wp::button("提权重启")
                                                .primary()
                                                .small()
                                                .disabled(move || store.elevating.get())
                                                .on_press(move || store.request_elevate_restart())
                                        },
                                    ))
                                    .child(
                                        wp::button("复制 sudo 命令")
                                            .secondary()
                                            .small()
                                            .on_press(move || {
                                                store.copy_text("sudo anymacfs", "启动命令")
                                            }),
                                    ),
                            )
                    },
                ))
                .child(when(
                    move || {
                        disk_memo.with(|d| {
                            d.as_ref().is_some_and(|x| {
                                x.has_apple_fs
                                    && x.mounted_on_host
                                    && !x.is_system_disk
                                    && !x.access_denied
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
                            .border_l_color(move || tokens::accent())
                            .child(wp::caption(
                                "检测到该硬盘的其他非 Mac 分区当前已由 Linux 系统挂载；挂载前将提示您确认安全卸载这些冲突分区后再接入。",
                            ))
                    },
                ))
                .child(when(
                    move || {
                        disk_memo.with(|d| {
                            d.as_ref().is_some_and(|x| {
                                !crate::state::is_apple_candidate_disk(x)
                                    && x.unsupported_reason
                                        .as_deref()
                                        .is_none_or(|s| s.trim().is_empty())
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
                            .child(wp::caption(move || {
                                disk_memo.with(|opt| match opt.as_ref() {
                                    Some(x) if x.is_system_disk => {
                                        "此磁盘为系统内置磁盘，默认已锁定以防误操作。".to_owned()
                                    }
                                    Some(x) if x.mounted_on_host => {
                                        "此磁盘不含 Apple (APFS/HFS+) 分区且已由 Linux 系统挂载，默认已锁定以防误操作。".to_owned()
                                    }
                                    _ => "此磁盘未检测到 Apple (APFS/HFS+) 分区，默认已锁定以防误操作。".to_owned(),
                                })
                            }))
                            .child(crate::views::compact_toggle(
                                "解除保护锁",
                                move || store.system_disks_unlocked.get(),
                                false,
                                "已解锁",
                                "已锁定",
                                move |v| store.system_disks_unlocked.set(v),
                            ))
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
                                .child(view().flex_1().min_w(px(120.0)).child(wp::caption("分区名称")))
                                .child(view().w(px(100.0)).flex_shrink_0().child(wp::caption("文件系统")))
                                .child(view().w(px(100.0)).flex_shrink_0().child(wp::caption("容量")))
                                .child(view().w(px(80.0)).flex_shrink_0().child(wp::caption("加密"))),
                        )
                        .child(when(
                            move || partitions_memo.with(Vec::is_empty),
                            || {
                                view()
                                    .p(px(tokens::SPACE_4))
                                    .child(wp::caption("未读取到分区表信息。"))
                            },
                        ))
                        .child(each(
                            move || partitions_memo.get(),
                            |p: &HostPartitionInfo| format!("{}:{}", p.index, p.start_lba),
                            move |part_sig, _| {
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
                                    .child(
                                        view().flex_1().min_w(px(120.0)).child(
                                            text(move || {
                                                let p = part_sig.get();
                                                if p.name.trim().is_empty() {
                                                    format!("分区 {}", p.index)
                                                } else {
                                                    p.name
                                                }
                                            })
                                            .text_size(px(tokens::TYPE_BODY))
                                            .text_color(move || tokens::foreground())
                                            .number_of_lines(1),
                                        ),
                                    )
                                    .child(view().w(px(100.0)).flex_shrink_0().child(wp::caption(move || {
                                        let p = part_sig.get();
                                        if p.fs_type.trim().is_empty() {
                                            "未知".to_owned()
                                        } else {
                                            format_volume_fs_badge(&p.fs_type)
                                        }
                                    })))
                                    .child(
                                        view().w(px(100.0)).flex_shrink_0().child(
                                            text(move || {
                                                format_disk_size_decimal(part_sig.get().size_bytes)
                                            })
                                            .font_family(tokens::font_mono())
                                            .tabular_nums()
                                            .text_size(px(tokens::TYPE_CAPTION)),
                                        ),
                                    )
                                    .child(
                                        view()
                                            .w(px(80.0))
                                            .flex_shrink_0()
                                            .flex_row()
                                            .items_center()
                                            .child(when(
                                                move || part_sig.get().encrypted,
                                                || wp::badge("FileVault").preserve_case(true).variant(BadgeVariant::Warning),
                                            ))
                                            .child(when(
                                                move || !part_sig.get().encrypted,
                                                || wp::caption("-"),
                                            )),
                                    )
                            },
                        )),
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
                                .text("支持 .img / .raw / .qcow2 / .dmg / .vmdk / .vhdx / .vhd / .iso / .cdr（兼容 .bin / .dd）。DMG（zlib/bzip2/未压缩）与 ISO/CDR 自动只读挂载；加密/LZFSE/LZMA DMG 与 VDI 暂不支持。"),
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
                                                .small()
                                                .placeholder("/path/to/macos-disk.dmg")
                                                .value(move || Some(store.image_path_input.get()))
                                                .on_change(move |v: &SharedString| {
                                                    store.image_path_input.set(v.clone())
                                                })
                                                .on_submit(move |_: &SharedString| {
                                                    let p = store
                                                        .image_path_input
                                                        .get_untracked()
                                                        .to_string();
                                                    if !store.action_busy.get_untracked()
                                                        && !p.trim().is_empty()
                                                    {
                                                        let ro = store.image_ro.get_untracked();
                                                        store.mount_target(p, ro);
                                                    }
                                                }),
                                        ),
                                    ),
                                )
                                .child(when(
                                    move || show_picker,
                                    move || {
                                        wp::button("浏览...")
                                            .secondary()
                                            .small()
                                            .on_press(move || store.pick_local_image())
                                    },
                                )),
                        )
                        .child(crate::views::compact_toggle(
                            "只读保护",
                            move || store.image_ro.get(),
                            false,
                            "RO 只读",
                            "RW 可读写",
                            move |v| store.image_ro.set(v),
                        )),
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
                                .secondary()
                                .on_press(move || store.show_image_modal.set(false)),
                        ),
                ),
        )
        .into_element()
}

pub fn host_conflict_dialog(store: AppStore) -> AnyElement {
    let can_auto = computed(move || {
        store
            .host_conflict_modal
            .with(|m| m.as_ref().is_some_and(|x| x.can_auto_unmount))
    });
    let blocked_reason = computed(move || {
        store
            .host_conflict_modal
            .with(|m| m.as_ref().and_then(|x| x.blocked_reason.clone()))
    });

    wp::dialog()
        .open(move || Some(store.host_conflict_modal.with(Option::is_some)))
        .on_open_change(move |open: &bool| {
            if !*open {
                store.dismiss_host_conflict_modal();
            }
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text("发现宿主机已挂载分区"))
                        .child(wp::dialog_description().text(move || {
                            store
                                .host_conflict_modal
                                .get()
                                .map(|m| m.message)
                                .unwrap_or_else(|| {
                                    "请确认是否安全卸载以下宿主机冲突分区后继续挂载。".to_owned()
                                })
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
                                .gap(px(tokens::SPACE_3))
                                .child(wp::caption("设备"))
                                .child(wp::caption("挂载点"))
                                .child(wp::caption("格式 / 模式")),
                        )
                        .child(each(
                            move || {
                                store
                                    .host_conflict_modal
                                    .get()
                                    .map(|m| m.host_conflicts)
                                    .unwrap_or_default()
                            },
                            |c| format!("{}:{}", c.source, c.mount_point),
                            move |item_sig, _| {
                                view()
                                    .w_full()
                                    .flex_row()
                                    .justify_between()
                                    .gap(px(tokens::SPACE_3))
                                    .border_t_1()
                                    .border_color(move || tokens::border())
                                    .pt(px(tokens::SPACE_1))
                                    .child(
                                        text(move || item_sig.get().source)
                                            .font_family(tokens::font_mono())
                                            .text_size(px(tokens::TYPE_CAPTION)),
                                    )
                                    .child(
                                        text(move || item_sig.get().mount_point)
                                            .font_family(tokens::font_mono())
                                            .text_size(px(tokens::TYPE_CAPTION)),
                                    )
                                    .child(wp::caption(move || {
                                        let c = item_sig.get();
                                        let mode = if c.read_only { "只读" } else { "读写" };
                                        format!("{} / {mode}", c.fstype)
                                    }))
                            },
                        )),
                )
                .child(when(
                    move || !can_auto.get() && blocked_reason.with(Option::is_some),
                    move || {
                        text(move || blocked_reason.get().unwrap_or_default())
                            .text_size(px(tokens::TYPE_CAPTION))
                            .text_color(move || tokens::warning())
                    },
                ))
                .child(
                    wp::dialog_footer()
                        .child(when(
                            move || can_auto.get(),
                            move || {
                                wp::button("确认卸载并挂载")
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.confirm_auto_unmount_and_mount())
                            },
                        ))
                        .child(
                            wp::button("取消")
                                .secondary()
                                .on_press(move || store.dismiss_host_conflict_modal()),
                        ),
                ),
        )
        .into_element()
}

pub fn busy_process_dialog(store: AppStore) -> AnyElement {
    let is_mount_conflict_busy = computed(move || {
        store.busy_modal.with(|m| {
            matches!(
                m.as_ref().map(|x| &x.action),
                Some(crate::state::BusyAction::MountAutoUnmount { .. })
            )
        })
    });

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
                        .child(wp::dialog_title().text(move || {
                            if is_mount_conflict_busy.get() {
                                "冲突分区正被程序占用"
                            } else {
                                "硬盘正被程序占用"
                            }
                        }))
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
                        .child(when(
                            move || is_mount_conflict_busy.get(),
                            move || {
                                wp::button("重试卸载并挂载")
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.retry_mount_busy())
                            },
                        ))
                        .child(when(
                            move || !is_mount_conflict_busy.get(),
                            move || {
                                view()
                                    .flex_row()
                                    .gap(px(tokens::SPACE_2))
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
                            },
                        ))
                        .child(
                            wp::button("取消")
                                .secondary()
                                .on_press(move || store.dismiss_busy_modal()),
                        ),
                ),
        )
        .into_element()
}

pub fn format_volume_fs_badge(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "apfs" => "APFS".to_owned(),
        "hfs" | "hfs+" | "hfsplus" | "hfsx" => "HFS+".to_owned(),
        "exfat" => "exFAT".to_owned(),
        "msdos" | "vfat" | "fat32" => "FAT32".to_owned(),
        "fat16" => "FAT16".to_owned(),
        "fat12" => "FAT12".to_owned(),
        "ntfs" => "NTFS".to_owned(),
        "cd9660" | "iso9660" | "apple_iso" => "ISO9660".to_owned(),
        "udf" => "UDF".to_owned(),
        _ => trimmed.to_uppercase(),
    }
}

pub fn mount_fs_summary(e: &MountedDiskEntry) -> String {
    let mut types = Vec::new();
    for v in &e.volumes {
        let t = format_volume_fs_badge(&v.fs_type);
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
    let mut apple = Vec::new();
    let mut other = Vec::new();
    for p in &d.partitions {
        let raw = p.fs_type.trim();
        if raw.is_empty() || raw == "未探测" {
            continue;
        }
        let upper = raw.to_ascii_uppercase();
        if matches!(upper.as_str(), "APFS" | "HFS" | "HFS+" | "HFSPLUS" | "HFSX" | "CORESTORAGE") {
            let norm = format_volume_fs_badge(raw);
            if !apple.contains(&norm) {
                apple.push(norm);
            }
        } else {
            let norm = format_volume_fs_badge(raw);
            if !other.contains(&norm) {
                other.push(norm);
            }
        }
    }
    apple.extend(other);
    if apple.is_empty() {
        if let Some(label) = d
            .format_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            label.to_owned()
        } else if d.has_apple_fs {
            "Apple FS".to_owned()
        } else if d.partitions.iter().any(|p| p.fs_type.trim() == "未探测") {
            "未探测".to_owned()
        } else {
            "未格式化".to_owned()
        }
    } else {
        apple.join(" / ")
    }
}
