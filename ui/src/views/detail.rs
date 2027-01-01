use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, ButtonVariant, IconName, tokens};

use crate::{
    i18n,
    state::{
        AppStore, SelectedItem, can_toggle_mounted_volume_ro,
        is_host_partition_format_forced_ro, is_host_partition_non_mountable, is_image_target,
        is_readonly_image_extension, tm_timeline_key, volume_key,
    },
    types::{
        ApfsSnapshotInfo, DiskHealthInfo, HostDiskInfo, HostPartitionInfo, MountedDiskEntry,
        MountedVolumeStatus, SessionPhase, TimeMachineBackupEntry, engine_badge_label,
        format_bytes, format_disk_size_decimal, is_backup_volume_role, is_native_engine,
        is_tm_snapshot_name, mount_mode_description,
    },
};

fn volume_access_toggle(
    store: AppStore,
    a11y_label: impl IntoReactive<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: impl Fn() -> bool + 'static,
    on_change: impl Fn(bool) + 'static,
) -> AnyElement {
    let a11y_label: Prop<SharedString> = a11y_label.into_reactive().into();
    let checked = computed(checked);
    let disabled = computed(disabled);
    wp::switch()
        .small()
        .accessibility_label(move || Some(a11y_label.get()))
        .checked(move || Some(checked.get()))
        .disabled(move || disabled.get())
        .on_label(move || store.lang.get().pick("读写", "RW"))
        .off_label(move || store.lang.get().pick("只读", "Read-Only"))
        .show_state_label(true)
        .on_change(move |v: &bool| {
            if !disabled.get_untracked() {
                on_change(*v);
            }
        })
        .into_element()
}

fn volume_access_a11y_label(lang: i18n::Lang, name: &str) -> SharedString {
    SharedString::from(if lang.is_zh() {
        format!("{name} 读写状态")
    } else {
        format!("{name} access mode")
    })
}

fn mounted_volume_ro_lock_reason(
    entry: &MountedDiskEntry,
    vol: &MountedVolumeStatus,
    lang: i18n::Lang,
) -> Option<&'static str> {
    if can_toggle_mounted_volume_ro(entry, vol) {
        return None;
    }
    if is_native_engine(entry.engine.as_deref()) {
        Some(lang.pick("Rust 驱动", "Rust RO"))
    } else if entry.active_snapshot.is_some() {
        Some(lang.pick("快照模式", "Snapshot"))
    } else if vol.locked {
        Some(lang.pick("已加密", "Locked"))
    } else if is_host_partition_format_forced_ro(&vol.fs_type) {
        Some(lang.pick("格式仅只读", "Format RO"))
    } else if entry.read_only {
        Some(lang.pick("整盘只读", "Disk RO"))
    } else {
        Some(lang.pick("固定只读", "Locked RO"))
    }
}

fn host_partition_ro_lock_reason(
    disk: Option<&HostDiskInfo>,
    part: &HostPartitionInfo,
    selected_ro: bool,
    has_unsupported: bool,
    lang: i18n::Lang,
) -> Option<&'static str> {
    if has_unsupported {
        Some(lang.pick("暂不支持", "Unsupported"))
    } else if is_host_partition_format_forced_ro(&part.fs_type) {
        Some(lang.pick("格式仅只读", "Format RO"))
    } else if disk.is_some_and(|x| x.read_only) {
        Some(lang.pick("硬件只读", "HW RO"))
    } else if disk.is_some_and(|x| x.format_read_only) {
        Some(lang.pick("格式仅只读", "Format RO"))
    } else if selected_ro {
        Some(lang.pick("整盘只读", "Disk RO"))
    } else {
        None
    }
}

fn snapshot_return_is_ro(store: AppStore, entry: &MountedDiskEntry) -> bool {
    if is_native_engine(entry.engine.as_deref()) || is_readonly_image_extension(&entry.target) {
        return true;
    }
    match store.sticky_ro_map.with(|m| m.get(&entry.target).copied()) {
        Some(pref) => pref,
        None => entry.read_only,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkspaceViewKey {
    Empty,
    Mount(String),
    Volume { mount_id: String, vol_key: String },
    HostDisk(String),
}

pub fn detail_workspace(store: AppStore) -> AnyElement {
    let selection_key = computed(move || match store.effective_selection() {
        None => WorkspaceViewKey::Empty,
        Some(SelectedItem::Mount(mount_id)) => WorkspaceViewKey::Mount(mount_id),
        Some(SelectedItem::Volume { mount_id, vol_key }) => {
            WorkspaceViewKey::Volume { mount_id, vol_key }
        }
        Some(SelectedItem::HostDisk(path)) => WorkspaceViewKey::HostDisk(path),
    });

    view()
        .size_full()
        .flex_col()
        .bg(move || tokens::background())
        .child(dynamic(move || match selection_key.get() {
            WorkspaceViewKey::Empty => empty_state(store),
            WorkspaceViewKey::Mount(mount_id) => mount_detail(store, mount_id),
            WorkspaceViewKey::Volume { mount_id, vol_key } => {
                volume_detail(store, mount_id, vol_key)
            }
            WorkspaceViewKey::HostDisk(path) => host_disk_detail(store, path),
        }))
        .into_element()
}

fn is_windows_path(path: &str) -> bool {
    let t = path.trim();
    let b = t.as_bytes();
    t.contains('\\') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectedHostOs {
    Windows,
    Linux,
    Generic,
}

fn detect_host_os_for_ui(disk_path: Option<&str>, mount_point: &str) -> DetectedHostOs {
    let path_is_win = disk_path.is_some_and(|p| {
        let lower = p.trim().to_ascii_lowercase();
        lower.starts_with(r"\\.\") || lower.starts_with(r"\\?\") || is_windows_path(p)
    });
    if path_is_win || is_windows_path(mount_point) {
        return DetectedHostOs::Windows;
    }
    let path_is_linux = disk_path.is_some_and(|p| p.trim().starts_with("/dev/"));
    if path_is_linux || mount_point.trim().starts_with('/') {
        return DetectedHostOs::Linux;
    }
    if cfg!(target_os = "windows") {
        DetectedHostOs::Windows
    } else if cfg!(target_os = "linux") {
        DetectedHostOs::Linux
    } else {
        DetectedHostOs::Generic
    }
}

pub fn resolve_volume_display_path(vol: &MountedVolumeStatus, mount_point: &str) -> String {
    vol.mount_point
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            let base = mount_point.trim();
            let sub = vol.mount_subpath.trim();
            if is_windows_path(base) {
                let clean_sub = sub.trim_start_matches(['/', '\\']).replace('/', "\\");
                let trimmed_base = base.trim_end_matches(['/', '\\']);
                if clean_sub.is_empty() {
                    let b = trimmed_base.as_bytes();
                    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                        format!("{trimmed_base}\\")
                    } else {
                        base.to_owned()
                    }
                } else {
                    format!("{trimmed_base}\\{clean_sub}")
                }
            } else {
                let clean_sub = sub.trim_start_matches('/');
                if clean_sub.is_empty() {
                    mount_point.to_owned()
                } else {
                    format!("{}/{}", mount_point.trim_end_matches('/'), clean_sub)
                }
            }
        })
}

fn volume_segment_color(idx: usize) -> AdaptiveColor {
    match idx % 4 {
        0 => tokens::accent(),
        1 => tokens::success(),
        2 => tokens::warning(),
        _ => tokens::info(),
    }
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
            view().w_full().max_w(px(480.0)).child(
                wp::empty()
                    .child(
                        wp::empty_header()
                            .child(wp::empty_media().icon(IconName::Disk))
                            .child(wp::empty_title(move || {
                                store.lang.get().pick(
                                    "插入 Mac 移动硬盘，或选择磁盘镜像文件",
                                    "Connect a Mac drive or choose a disk image",
                                )
                            }))
                            .child(wp::empty_description(move || {
                                store.lang.get().pick(
                                    "默认开启闲置 5 分钟自动释放虚拟机内存",
                                    "Idle VM memory is automatically released after 5 minutes by default",
                                )
                            })),
                    )
                    .child(
                        wp::empty_content()
                            .child(
                                wp::button(move || {
                                    store.lang.get().pick("选择镜像文件", "Choose Disk Image")
                                })
                                    .primary()
                                    .on_press(move || store.pick_local_image()),
                            )
                            .child(
                                wp::button(move || {
                                    store.lang.get().pick("刷新磁盘列表", "Refresh Drives")
                                })
                                    .secondary()
                                    .disabled(move || store.refreshing.get())
                                    .on_press(move || store.refresh_all()),
                            )
                            .child(when(
                                move || auto_slept.get(),
                                move || {
                                    wp::button(move || {
                                        store
                                            .lang
                                            .get()
                                            .pick("唤醒并恢复挂载", "Wake & Restore")
                                    })
                                        .secondary()
                                        .disabled(move || store.has_any_busy_target())
                                        .on_press(move || store.wake_from_sleep())
                                },
                            )),
                    ),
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
    let mid_hero = mount_id;

    view()
        .size_full()
        .flex_col()
        .child(when(move || !has_entry.get(), move || empty_state(store)))
        .child(when(move || has_entry.get(), {
            let mid_hero = mid_hero.clone();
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
                            .child(mount_overview_tab(store, entry_memo)),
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
        let lang = store.lang.get();
        entry_memo
            .with(|opt| {
                opt.as_ref().map(|snapshot| {
                    let total_size = snapshot
                        .volumes
                        .iter()
                        .map(|v| v.capacity_bytes)
                        .sum::<u64>();
                    let mut parts = Vec::new();
                    if total_size > 0 {
                        parts.push(format_disk_size_decimal(total_size));
                    }
                    if !snapshot.volumes.is_empty() {
                        parts.push(i18n::partition_count(lang, snapshot.volumes.len()));
                    } else if is_image_target(&snapshot.target) {
                        parts.push(lang.pick("磁盘镜像", "Disk Image").to_owned());
                    }
                    if !snapshot.target.trim().is_empty() {
                        parts.push(snapshot.target.clone());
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
        store.unlock_disk_clearing(
            Some(e.mount_id),
            dev,
            passphrase.get_untracked().to_string(),
            Some(passphrase),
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
                                .child(mount_status_badge(store, entry_memo))
                                .child(when(
                                    move || {
                                        let lang = store.lang.get();
                                        entry_memo.with(|m| {
                                            m.as_ref().is_some_and(|e| {
                                                engine_badge_label(e.engine.as_deref(), lang)
                                                    .is_some()
                                            })
                                        })
                                    },
                                    move || {
                                        wp::badge(move || {
                                            let lang = store.lang.get();
                                            entry_memo
                                                .with(|m| {
                                                    m.as_ref().and_then(|e| {
                                                        engine_badge_label(e.engine.as_deref(), lang)
                                                    })
                                                })
                                                .unwrap_or_default()
                                        })
                                        .preserve_case(true)
                                        .variant(move || {
                                            if entry_memo.with(|m| {
                                                m.as_ref()
                                                    .is_some_and(|e| is_native_engine(e.engine.as_deref()))
                                            }) {
                                                BadgeVariant::Info
                                            } else {
                                                BadgeVariant::Default
                                            }
                                        })
                                    },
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
                        .gap(px(tokens::SPACE_2))
                        .child(dynamic(move || {
                            let (sleeping, phase_opt) = action_key.get();
                            let Some(phase) = phase_opt else {
                                return view().into_element();
                            };
                            if sleeping {
                                return wp::button(move || {
                                    store.lang.get().pick("唤醒并恢复挂载", "Wake & Restore")
                                })
                                    .primary()
                                    .disabled(move || store.has_any_busy_target())
                                    .on_press(move || store.wake_from_sleep())
                                    .into_element();
                            }
                            match phase {
                                SessionPhase::Mounted => wp::button(move || {
                                    store.lang.get().pick("安全弹出", "Safely Eject")
                                })
                                    .danger()
                                    .small()
                                    .disabled(move || {
                                        entry_memo.with(|m| {
                                            m.as_ref().is_some_and(|e| {
                                                store.is_target_busy(&e.mount_id)
                                            })
                                        })
                                    })
                                    .on_press(move || {
                                        if let Some(e) = entry_memo.get_untracked() {
                                            store.request_unmount_disk(e.mount_id, e.display_name);
                                        }
                                    })
                                    .into_element(),
                                SessionPhase::Booting | SessionPhase::Locked => wp::button(move || {
                                    store.lang.get().pick("取消连接", "Cancel Connection")
                                })
                                    .secondary()
                                    .small()
                                    .disabled(move || {
                                        entry_memo.with(|m| {
                                            m.as_ref().is_some_and(|e| {
                                                store.is_target_busy(&e.mount_id)
                                            })
                                        })
                                    })
                                    .on_press(move || {
                                        if let Some(e) = entry_memo.get_untracked() {
                                            store.request_cancel_mount(e.mount_id, e.display_name);
                                        }
                                    })
                                    .into_element(),
                                SessionPhase::Error => view()
                                    .flex_row()
                                    .gap(px(tokens::SPACE_2))
                                    .child(
                                        wp::button(move || {
                                            store.lang.get().pick("重试挂载", "Retry Mount")
                                        })
                                            .primary()
                                            .small()
                                            .disabled(move || {
                                                entry_memo.with(|m| {
                                                    m.as_ref().is_some_and(|e| {
                                                        store.is_target_busy(&e.target)
                                                    })
                                                })
                                            })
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
                                        wp::button(move || {
                                            store.lang.get().pick("移除", "Dismiss")
                                        })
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
                                        .placeholder(move || {
                                            Some(SharedString::from(store.lang.get().pick(
                                                "请输入你在 Mac 上设置的磁盘密码",
                                                "Enter the password set on your Mac",
                                            )))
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
                                wp::button(move || {
                                    store.lang.get().pick("解锁硬盘", "Unlock Drive")
                                })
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
                                        wp::button(move || {
                                            store.lang.get().pick("跳过加密分区", "Skip Encrypted")
                                        })
                                            .secondary()
                                            .small()
                                            .disabled(move || {
                                                let busy = entry_memo.with(|m| {
                                                    m.as_ref().is_some_and(|e| {
                                                        store.is_target_busy(&e.mount_id)
                                                    })
                                                });
                                                busy || is_unlocking.get()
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
                            text(move || {
                                unlock_err
                                    .get()
                                    .map(|s| i18n::localize_backend_text(store.lang.get(), &s))
                                    .unwrap_or_default()
                            })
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
        let lang = store.lang.get();
        disk_memo
            .with(|opt| {
                opt.as_ref().map(|snapshot| {
                    let fs_label = host_disk_fs_summary_lang(snapshot, lang);
                    let iface = if snapshot.usb_external {
                        lang.pick("USB 外置", "USB External")
                    } else if snapshot.removable {
                        lang.pick("可移动", "Removable")
                    } else if snapshot.is_system_disk {
                        lang.pick("系统内置", "Internal System")
                    } else {
                        lang.pick("内置", "Internal")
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
                        parts.push(i18n::localize_backend_text(lang, detail));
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
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("暂不支持", "Unsupported")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Danger)
                            },
                        ))
                        .child(when(
                            move || hw_ro_memo.get(),
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("硬件只读", "Hardware RO")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Warning)
                            },
                        ))
                        .child(when(
                            move || format_ro_memo.get() && !hw_ro_memo.get(),
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("格式只读", "Format RO")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Warning)
                            },
                        ))
                        .child(when(
                            move || access_denied_memo.get(),
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("需要管理员权限", "Admin Required")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Warning)
                            },
                        ))
                        .child(when(
                            move || disk_memo.with(|d| d.as_ref().is_some_and(|x| x.is_system_disk)),
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("系统盘", "System Disk")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Danger)
                            },
                        ))
                        .child(when(
                            move || {
                                disk_memo.with(|d| {
                                    d.as_ref().is_some_and(|x| {
                                        !x.is_system_disk && x.mounted_on_host && !x.has_apple_fs
                                    })
                                })
                            },
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("宿主已挂载", "Host Mounted")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Warning)
                            },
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
                            move || {
                                wp::badge(move || {
                                    store.lang.get().pick("非 Mac 格式", "Non-Mac")
                                })
                                .preserve_case(true)
                                .variant(BadgeVariant::Default)
                            },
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
                        wp::button(move || {
                            store.lang.get().pick("唤醒并恢复挂载", "Wake & Restore")
                        })
                            .primary()
                            .small()
                            .disabled(move || store.has_any_busy_target())
                            .on_press(move || store.wake_from_sleep())
                    },
                ))
                .child(crate::views::mount_mode_selector(
                    store,
                    move || {
                        let Some(d) = disk_memo.get() else {
                            return store.default_mount_read_only();
                        };
                        store.is_ro_preferred(&d.path, d.read_only || d.format_read_only)
                    },
                    move || effective_ro_memo.get() || has_unsupported_memo.get(),
                    move |ro| {
                        if let Some(d) = disk_memo.get_untracked()
                            && !d.read_only
                            && !d.format_read_only
                            && d.unsupported_reason
                                .as_deref()
                                .is_none_or(|s| s.trim().is_empty())
                        {
                            store.set_ro_preferred(d.path, ro);
                        }
                    },
                ))
                .child(
                    wp::button(move || store.lang.get().pick("挂载硬盘", "Mount Drive"))
                        .primary()
                        .small()
                        .disabled(move || {
                            let (target_busy, unlocked) = disk_memo.with(|d| match d.as_ref() {
                                Some(x) => (
                                    store.is_target_busy(&x.path),
                                    store.is_system_disk_unlocked(&x.path),
                                ),
                                None => (false, false),
                            });
                            target_busy
                                || has_unsupported_memo.get()
                                || (is_protected_memo.get() && !unlocked)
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
                                if !crate::state::is_apple_candidate_disk(&d) {
                                    let display_name = if d.model.trim().is_empty() {
                                        d.path.clone()
                                    } else {
                                        d.model.clone()
                                    };
                                    store.request_mount_protected_disk(
                                        d.path,
                                        display_name,
                                        ro,
                                        d.is_system_disk,
                                    );
                                } else {
                                    store.mount_target(d.path, ro);
                                }
                            }
                        }),
                ),
        )
        .into_element()
}

fn mount_status_badge(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
) -> AnyElement {
    wp::badge(move || {
        let lang = store.lang.get();
        match entry_memo.get().map(|e| e.phase) {
            Some(SessionPhase::Mounted) => {
                if entry_memo.with(|m| m.as_ref().is_some_and(|e| e.read_only)) {
                    lang.pick("已挂载 · 只读", "Mounted · Read-Only")
                } else {
                    lang.pick("已挂载 · 可读写", "Mounted · RW")
                }
            }
            Some(SessionPhase::Booting) => lang.pick("正在连接", "Connecting"),
            Some(SessionPhase::Locked) => lang.pick("需要输入密码", "Password Required"),
            Some(SessionPhase::Unmounting) => lang.pick("正在弹出", "Ejecting"),
            Some(SessionPhase::Error) => lang.pick("连接失败", "Failed"),
            _ => lang.pick("待命", "Standby"),
        }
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
) -> AnyElement {
    let phase_memo = computed(move || entry_memo.with(|m| m.as_ref().map(|e| e.phase)));
    let show_open = computed(move || {
        store.is_desktop_native() || store.status.with(|s| s.desktop_gui)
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
                            let lang = store.lang.get();
                            entry_memo
                                .with(|m| {
                                    m.as_ref().map(|e| {
                                        e.stage_detail
                                            .as_deref()
                                            .map(|d| i18n::localize_backend_text(lang, d))
                                            .unwrap_or_else(|| {
                                                if e.phase == SessionPhase::Unmounting {
                                                    lang.pick(
                                                        "正在同步缓存并安全弹出...",
                                                        "Syncing cache and safely ejecting...",
                                                    )
                                                    .to_owned()
                                                } else {
                                                    lang.pick(
                                                        "正在准备虚拟机并挂载文件系统...",
                                                        "Preparing VM and mounting filesystems...",
                                                    )
                                                    .to_owned()
                                                }
                                            })
                                    })
                                })
                                .unwrap_or_default()
                        });
                        wp::surface()
                            .level(wp::SurfaceLevel::Surface)
                            .bordered(true)
                            .w_full()
                            .child(
                                view()
                                    .w_full()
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
                                    .child(wp::progress(0.0).value(move || pct_memo.get())),
                            )
                            .into_element()
                    }
                    Some(SessionPhase::Error) => wp::alert()
                        .danger()
                        .child(wp::alert_title(move || {
                            store.lang.get().pick("挂载失败", "Mount Failed")
                        }))
                        .child(wp::alert_description(move || {
                            let lang = store.lang.get();
                            entry_memo
                                .with(|m| {
                                    m.as_ref()
                                        .and_then(|e| e.error.as_deref())
                                        .map(|err| i18n::localize_backend_text(lang, err))
                                })
                                .unwrap_or_else(|| {
                                    lang.pick("未知错误", "Unknown error").to_owned()
                                })
                        }))
                        .into_element(),
                    Some(SessionPhase::Locked) => wp::alert()
                        .warning()
                        .child(wp::alert_title(move || {
                            store.lang.get().pick(
                                "硬盘已加密，请输入密码",
                                "Drive Encrypted — Enter Password",
                            )
                        }))
                        .child(wp::alert_description(move || {
                            store.lang.get().pick(
                                "这块 Mac 硬盘开启了密码保护，输入你在 Mac 上设置的密码即可查看和读写里面的文件。",
                                "This Mac drive is password-protected. Enter the password set on your Mac to view and access its files.",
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
                                wp::alert_description(move || {
                                    let lang = store.lang.get();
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
                                    let sep = lang.pick("、", ", ");
                                    i18n::unencrypted_volumes_hint(lang, &names.join(sep))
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
                                    wp::alert()
                                        .warning()
                                        .child(wp::alert_title(move || {
                                            i18n::snapshot_mode_title(
                                                store.lang.get(),
                                                &active_snap_memo.get().unwrap_or_default(),
                                            )
                                        }))
                                        .child(
                                            wp::alert_action().child(
                                                wp::button(move || {
                                                    let lang = store.lang.get();
                                                    let return_ro = entry_memo.with(|m| {
                                                        m.as_ref().is_some_and(|e| {
                                                            snapshot_return_is_ro(store, e)
                                                        })
                                                    });
                                                    if return_ro {
                                                        lang.pick(
                                                            "切回实时只读卷",
                                                            "Return to live volume (RO)",
                                                        )
                                                    } else {
                                                        lang.pick(
                                                            "切回实时可读写卷",
                                                            "Return to live volume (RW)",
                                                        )
                                                    }
                                                })
                                                    .small()
                                                    .primary()
                                                    .disabled(move || {
                                                        entry_memo.with(|m| {
                                                            m.as_ref().is_some_and(|e| {
                                                                store.is_target_busy(&e.mount_id)
                                                            })
                                                        })
                                                    })
                                                    .on_press(move || {
                                                        let (mid, dev, return_ro) = entry_memo
                                                            .with_untracked(|m| match m.as_ref() {
                                                                Some(e) => (
                                                                    e.mount_id.clone(),
                                                                    e.volumes
                                                                        .first()
                                                                        .map(|v| v.dev.clone()),
                                                                    snapshot_return_is_ro(store, e),
                                                                ),
                                                                None => (String::new(), None, false),
                                                            });
                                                        if store.is_target_busy(&mid) {
                                                            return;
                                                        }
                                                        let busy_key = store.begin_target_busy(&mid);
                                                        if busy_key.is_none() {
                                                            store.action_busy.set(true);
                                                        }
                                                        store.spawn_root(async move {
                                                            match store
                                                                .api
                                                                .post_snapshots_mount(
                                                                    dev.as_deref(),
                                                                    None,
                                                                )
                                                                .await
                                                            {
                                                                Ok(resp) => {
                                                                    let lang =
                                                                        store.lang.get_untracked();
                                                                    let msg = if !resp
                                                                        .message
                                                                        .trim()
                                                                        .is_empty()
                                                                        && resp.message.trim()
                                                                            != "switched"
                                                                    {
                                                                        i18n::localize_backend_text(
                                                                            lang,
                                                                            &resp.message,
                                                                        )
                                                                    } else if return_ro {
                                                                        lang.pick(
                                                                            "正在切回实时只读卷",
                                                                            "Switching back to live read-only volume",
                                                                        )
                                                                        .to_owned()
                                                                    } else {
                                                                        lang.pick(
                                                                            "正在切回实时可读写卷",
                                                                            "Switching back to live volume",
                                                                        )
                                                                        .to_owned()
                                                                    };
                                                                    store.show_success(msg);
                                                                    store.refresh_all();
                                                                }
                                                                Err(err) => {
                                                                    store.show_error(
                                                                        err.display_localized(
                                                                            store
                                                                                .lang
                                                                                .get_untracked(),
                                                                        ),
                                                                    );
                                                                }
                                                            }
                                                            if busy_key.is_some() {
                                                                store.end_target_busy(busy_key);
                                                            } else {
                                                                store.action_busy.set(false);
                                                            }
                                                        });
                                                    }),
                                            ),
                                        )
                                },
                            ))
                            .child(when(
                                move || !volumes_memo.with(Vec::is_empty),
                                move || {
                                    let tm_candidate_vol = computed(move || {
                                        entry_memo.with(|m| {
                                            m.as_ref().and_then(|e| {
                                                e.volumes
                                                    .iter()
                                                    .find(|v| is_backup_volume_role(&v.role))
                                                    .or_else(|| e.volumes.first())
                                                    .cloned()
                                            })
                                        })
                                    });
                                    let fsck_candidate_vol = computed(move || {
                                        entry_memo.with(|m| {
                                            m.as_ref().and_then(|e| {
                                                e.volumes
                                                    .iter()
                                                    .find(|v| is_fsck_supported_volume(v))
                                                    .cloned()
                                            })
                                        })
                                    });
                                    view()
                                        .w_full()
                                        .flex_col()
                                        .gap(px(tokens::SPACE_3))
                                        .child(disk_capacity_summary_card(store, entry_memo))
                                        .child(compact_volume_list_card(store, entry_memo))
                                        .child(time_machine_timeline_panel(
                                            store,
                                            entry_memo,
                                            tm_candidate_vol,
                                        ))
                                        .child(fsck_first_aid_card(
                                            store,
                                            entry_memo,
                                            fsck_candidate_vol,
                                        ))
                                        .child(disk_info_grid_card(store, entry_memo))
                                        .child(when(
                                            move || {
                                                entry_memo.with(|m| {
                                                    m.as_ref().is_some_and(|e| {
                                                        !e.target.trim().is_empty()
                                                            && !is_image_target(&e.target)
                                                    })
                                                })
                                            },
                                            move || {
                                                let target_memo = computed(move || {
                                                    entry_memo
                                                        .with(|m| {
                                                            m.as_ref()
                                                                .map(|e| e.target.trim().to_owned())
                                                        })
                                                        .unwrap_or_default()
                                                });
                                                disk_health_card(store, target_memo)
                                            },
                                        ))
                                },
                            ))
                            .child(when(
                                move || volumes_memo.with(Vec::is_empty),
                                move || {
                                    wp::surface()
                                        .level(wp::SurfaceLevel::Surface)
                                        .bordered(true)
                                        .w_full()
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
                                                        .flex_col()
                                                        .gap(px(2.0))
                                                        .child(wp::caption(move || {
                                                            store
                                                                .lang
                                                                .get()
                                                                .pick("挂载路径", "Mount Path")
                                                        }))
                                                        .child(wp::code(move || {
                                                            entry_memo
                                                                .with(|m| {
                                                                    m.as_ref().map(|e| {
                                                                        e.mount_point.clone()
                                                                    })
                                                                })
                                                                .unwrap_or_default()
                                                        })),
                                                )
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .gap(px(tokens::SPACE_2))
                                                        .child(
                                                            wp::button(move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("复制路径", "Copy Path")
                                                            })
                                                                .secondary()
                                                                .small()
                                                                .on_press(move || {
                                                                    if let Some(e) =
                                                                        entry_memo.get_untracked()
                                                                    {
                                                                        let label = store
                                                                            .lang
                                                                            .get_untracked()
                                                                            .pick(
                                                                                "挂载路径",
                                                                                "mount path",
                                                                            );
                                                                        store.copy_text(
                                                                            e.mount_point,
                                                                            label,
                                                                        );
                                                                    }
                                                                }),
                                                        )
                                                        .child(when(
                                                            move || show_open.get(),
                                                            move || {
                                                                wp::button(move || {
                                                                    store.lang.get().pick(
                                                                        "打开文件夹",
                                                                        "Open Folder",
                                                                    )
                                                                })
                                                                    .small()
                                                                    .primary()
                                                                    .on_press(move || {
                                                                        if let Some(e) = entry_memo
                                                                            .get_untracked()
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
                                                ),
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

fn disk_capacity_summary_card(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
) -> AnyElement {
    let totals = computed(move || {
        entry_memo
            .with(|m| {
                m.as_ref().map(|e| {
                    let total: u64 = e.volumes.iter().map(|v| v.capacity_bytes).sum();
                    let free: u64 = e.volumes.iter().map(|v| v.free_bytes).sum();
                    let used = total.saturating_sub(free);
                    (total, used, free)
                })
            })
            .unwrap_or((0, 0, 0))
    });
    let volumes = computed(move || {
        entry_memo
            .with(|m| m.as_ref().map(|e| e.volumes.clone()))
            .unwrap_or_default()
    });

    wp::surface()
        .level(wp::SurfaceLevel::Surface)
        .bordered(true)
        .w_full()
        .child(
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
                            text(move || store.lang.get().pick("存储空间", "Storage"))
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                .child(
                    text(move || {
                        let lang = store.lang.get();
                        let (total, used, free) = totals.get();
                        if total > 0 {
                            i18n::storage_summary_text(
                                lang,
                                &format_bytes(used),
                                &format_bytes(total),
                                &format_bytes(free),
                            )
                        } else {
                            lang.pick("容量未知", "Capacity unknown").to_owned()
                        }
                    })
                    .text_size(px(tokens::TYPE_CAPTION))
                    .font_family(tokens::font_mono())
                    .tabular_nums()
                    .text_color(move || tokens::subtle()),
                ),
        )
        .child(dynamic(move || {
            let vols = volumes.get();
            let (total, _, _) = totals.get();
            let mut bar = view()
                .w_full()
                .h(px(14.0))
                .bg(move || tokens::inset())
                .border_1()
                .border_color(move || tokens::border())
                .flex_row()
                .overflow_hidden();
            if total > 0 {
                for (idx, v) in vols.iter().enumerate() {
                    let seg_frac = (v.capacity_bytes as f32 / total as f32).clamp(0.0, 1.0);
                    if seg_frac <= 0.0 {
                        continue;
                    }
                    let used = v.capacity_bytes.saturating_sub(v.free_bytes);
                    let used_frac = if v.capacity_bytes > 0 && used > 0 {
                        (used as f32 / v.capacity_bytes as f32).clamp(0.02, 1.0)
                    } else {
                        0.0
                    };
                    let color_idx = idx;
                    let seg = view()
                        .w(relative(seg_frac))
                        .h_full()
                        .bg(move || tokens::inset())
                        .border_r_1()
                        .border_color(move || tokens::background())
                        .flex_row()
                        .child(
                            view()
                                .w(relative(used_frac))
                                .h_full()
                                .bg(move || volume_segment_color(color_idx)),
                        );
                    bar = bar.child(seg);
                }
            }
            bar.into_element()
        }))
        .child(dynamic(move || {
            let vols = volumes.get();
            let mut legend = view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(tokens::SPACE_4));
            for (idx, v) in vols.iter().enumerate() {
                let name = if v.name.trim().is_empty() {
                    v.dev.clone()
                } else {
                    v.name.clone()
                };
                let size_label = if v.capacity_bytes > 0 {
                    format_disk_size_decimal(v.capacity_bytes)
                } else {
                    format_volume_fs_badge(&v.fs_type)
                };
                let color_idx = idx;
                legend = legend.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            view()
                                .w(px(8.0))
                                .h(px(8.0))
                                .bg(move || volume_segment_color(color_idx)),
                        )
                        .child(wp::caption(format!("{name} ({size_label})"))),
                );
            }
            legend.into_element()
        })),
        )
        .into_element()
}

fn compact_volume_list_card(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
) -> AnyElement {
    let volumes = computed(move || {
        entry_memo
            .with(|m| m.as_ref().map(|e| e.volumes.clone()))
            .unwrap_or_default()
    });
    let show_open = computed(move || {
        store.is_desktop_native() || store.status.with(|s| s.desktop_gui)
    });

    wp::table()
        .accessibility_label(move || {
            Some(SharedString::from(
                store
                    .lang
                    .get()
                    .pick("已挂载分区列表", "Mounted volumes"),
            ))
        })
        .child(
            wp::table_header().child(
                wp::table_row()
                    .child(wp::table_head().title(move || {
                        Some(SharedString::from(
                            store.lang.get().pick("分区", "Volume"),
                        ))
                    }))
                    .child(
                        wp::table_head()
                            .title(move || {
                                Some(SharedString::from(
                                    store.lang.get().pick("格式", "Format"),
                                ))
                            })
                            .width(Some(86.0)),
                    )
                    .child(
                        wp::table_head()
                            .title(move || {
                                Some(SharedString::from(
                                    store.lang.get().pick("读写状态", "Access"),
                                ))
                            })
                            .width(Some(132.0)),
                    )
                    .child(
                        wp::table_head()
                            .title(move || {
                                Some(SharedString::from(
                                    store.lang.get().pick("已用 / 容量", "Used / Total"),
                                ))
                            })
                            .width(Some(164.0))
                            .numeric(true)
                            .pr(px(tokens::SPACE_4)),
                    )
                    .child(when(
                        move || show_open.get(),
                        move || {
                            wp::table_head()
                                .title(move || {
                                    Some(SharedString::from(
                                        store.lang.get().pick("操作", "Action"),
                                    ))
                                })
                                .width(Some(80.0))
                        },
                    )),
            ),
        )
        .child(wp::table_body().child(each(
            move || {
                volumes
                    .get()
                    .into_iter()
                    .enumerate()
                    .collect::<Vec<(usize, MountedVolumeStatus)>>()
            },
            |(_, v): &(usize, MountedVolumeStatus)| volume_key(v),
            move |row_sig, _| {
                let (color_idx, v_init) = row_sig.get_untracked();
                let vkey_sel = volume_key(&v_init);
                let v_open = v_init.clone();
                let is_ro_memo = computed(move || {
                    let (_, v) = row_sig.get();
                    v.read_only
                        || entry_memo.with(|m| m.as_ref().is_some_and(|e| e.read_only))
                });
                let vol_name = if v_init.name.trim().is_empty() {
                    v_init.dev.clone()
                } else {
                    v_init.name.clone()
                };
                let vol_name_a11y = vol_name.clone();
                let fs_badge = format_volume_fs_badge(&v_init.fs_type);
                let cap_text = computed(move || {
                    let (_, v) = row_sig.get();
                    if v.capacity_bytes > 0 {
                        let used = v.capacity_bytes.saturating_sub(v.free_bytes);
                        format!("{} / {}", format_bytes(used), format_bytes(v.capacity_bytes))
                    } else {
                        "-".to_owned()
                    }
                });
                wp::table_row()
                    .accessibility_label(vol_name.clone())
                    .on_press(move || {
                        if let Some(e) = entry_memo.get_untracked() {
                            store.select_volume(e.mount_id, vkey_sel.clone());
                        }
                    })
                    .child(
                        wp::table_cell().child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .overflow_hidden()
                                .child(
                                    view()
                                        .w(px(8.0))
                                        .h(px(8.0))
                                        .flex_shrink_0()
                                        .bg(move || volume_segment_color(color_idx)),
                                )
                                .child(
                                    text(vol_name)
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .number_of_lines(1),
                                )
                                .child(when(
                                    move || row_sig.get().1.encrypted,
                                    move || {
                                        wp::badge(move || {
                                            store.lang.get().pick("已加密", "Encrypted")
                                        })
                                        .preserve_case(true)
                                        .variant(BadgeVariant::Warning)
                                    },
                                ))
                                .child(when(
                                    move || is_ro_memo.get(),
                                    move || {
                                        wp::badge(move || {
                                            store.lang.get().pick("只读", "Read-Only")
                                        })
                                        .preserve_case(true)
                                        .variant(BadgeVariant::Warning)
                                    },
                                )),
                        ),
                    )
                    .child(wp::table_cell().width(Some(86.0)).text(Some(fs_badge.into())))
                    .child(
                        wp::table_cell().width(Some(132.0)).child(
                            view()
                                .flex_col()
                                .items_start()
                                .gap(px(2.0))
                                .w_full()
                                .on_press(|| {})
                                .child(volume_access_toggle(
                                    store,
                                    {
                                        let vname = vol_name_a11y.clone();
                                        move || volume_access_a11y_label(store.lang.get(), &vname)
                                    },
                                    move || !is_ro_memo.get(),
                                    move || {
                                        let (_, v) = row_sig.get();
                                        entry_memo.with(|m| match m.as_ref() {
                                            Some(e) => {
                                                !can_toggle_mounted_volume_ro(e, &v)
                                                    || store.is_volume_access_busy(&e.mount_id, &v)
                                            }
                                            None => true,
                                        })
                                    },
                                    move |writable| {
                                        if let Some(e) = entry_memo.get_untracked() {
                                            let (_, v) = row_sig.get_untracked();
                                            if can_toggle_mounted_volume_ro(&e, &v) {
                                                store.set_mounted_volume_read_only(
                                                    e.mount_id,
                                                    v,
                                                    !writable,
                                                );
                                            }
                                        }
                                    },
                                ))
                                .child(when(
                                    move || {
                                        let (_, v) = row_sig.get();
                                        let lang = store.lang.get();
                                        entry_memo.with(|m| {
                                            m.as_ref()
                                                .and_then(|e| {
                                                    mounted_volume_ro_lock_reason(e, &v, lang)
                                                })
                                                .is_some()
                                        })
                                    },
                                    move || {
                                        text(move || {
                                            let (_, v) = row_sig.get();
                                            let lang = store.lang.get();
                                            entry_memo
                                                .with(|m| {
                                                    m.as_ref().and_then(|e| {
                                                        mounted_volume_ro_lock_reason(e, &v, lang)
                                                    })
                                                })
                                                .unwrap_or_default()
                                        })
                                        .text_size(px(10.0))
                                        .text_color(move || tokens::subtle())
                                        .number_of_lines(1)
                                    },
                                )),
                        ),
                    )
                    .child(
                        wp::table_cell()
                            .width(Some(164.0))
                            .numeric(true)
                            .pr(px(tokens::SPACE_4))
                            .text(move || Some(SharedString::from(cap_text.get()))),
                    )
                    .child(when(
                        move || show_open.get(),
                        move || {
                            let v_o = v_open.clone();
                            wp::table_cell().width(Some(80.0)).child(
                                view().flex_row().items_center().on_press(|| {}).child(
                                    wp::button(move || store.lang.get().pick("打开", "Open"))
                                        .primary()
                                        .small()
                                        .on_press(move || {
                                            if let Some(e) = entry_memo.get_untracked() {
                                                let path = resolve_volume_display_path(
                                                    &v_o,
                                                    &e.mount_point,
                                                );
                                                let mid_opt = (!e.mount_id.trim().is_empty())
                                                    .then_some(e.mount_id);
                                                store.open_host_folder(
                                                    v_o.finder_path
                                                        .clone()
                                                        .filter(|s| !s.trim().is_empty()),
                                                    mid_opt,
                                                    Some(path),
                                                );
                                            }
                                        }),
                                ),
                            )
                        },
                    ))
            },
        )))
        .into_element()
}

fn info_grid_cell(
    label: impl IntoReactive<SharedString>,
    value: impl Fn() -> String + 'static,
) -> AnyElement {
    let label: Prop<SharedString> = label.into_reactive().into();
    view()
        .flex_1()
        .min_w(px(160.0))
        .flex_col()
        .gap(px(2.0))
        .child(wp::caption(move || label.get()))
        .child(
            text(value)
                .text_size(px(tokens::TYPE_CAPTION))
                .font_family(tokens::font_mono())
                .text_color(move || tokens::foreground())
                .number_of_lines(1),
        )
        .into_element()
}

fn info_grid_row(left: AnyElement, right: Option<AnyElement>) -> AnyElement {
    view()
        .w_full()
        .flex_row()
        .flex_wrap()
        .gap(px(tokens::SPACE_3))
        .child(left)
        .child(
            right.unwrap_or_else(|| view().flex_1().min_w(px(160.0)).into_element()),
        )
        .into_element()
}

fn disk_info_grid_card(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
) -> AnyElement {
    wp::surface()
        .level(wp::SurfaceLevel::Surface)
        .bordered(true)
        .w_full()
        .child(
            view()
                .w_full()
                .flex_col()
                .gap(px(tokens::SPACE_3))
                .child(info_grid_row(
                    info_grid_cell(
                        move || store.lang.get().pick("挂载位置", "Mount Point"),
                        move || {
                            entry_memo
                                .with(|m| m.as_ref().map(|e| e.mount_point.clone()))
                                .unwrap_or_default()
                        },
                    ),
                    Some(info_grid_cell(
                        move || store.lang.get().pick("设备路径", "Device"),
                        move || {
                            entry_memo
                                .with(|m| m.as_ref().map(|e| e.target.clone()))
                                .unwrap_or_default()
                        },
                    )),
                ))
                .child(info_grid_row(
                    info_grid_cell(
                        move || store.lang.get().pick("分区数量", "Volumes"),
                        move || {
                            let lang = store.lang.get();
                            entry_memo
                                .with(|m| {
                                    m.as_ref()
                                        .map(|e| i18n::partition_count_value(lang, e.volumes.len()))
                                })
                                .unwrap_or_default()
                        },
                    ),
                    Some(info_grid_cell(
                        move || store.lang.get().pick("读写权限", "Access"),
                        move || {
                            let lang = store.lang.get();
                            entry_memo
                                .with(|m| {
                                    m.as_ref().map(|e| {
                                        if e.read_only {
                                            lang.pick("只读", "Read-Only").to_owned()
                                        } else {
                                            lang.pick("可读写", "Read-Write").to_owned()
                                        }
                                    })
                                })
                                .unwrap_or_default()
                        },
                    )),
                ))
                .child(when(
                    move || {
                        let lang = store.lang.get();
                        entry_memo.with(|m| {
                            m.as_ref().is_some_and(|e| {
                                engine_badge_label(e.engine.as_deref(), lang).is_some()
                            })
                        })
                    },
                    move || {
                        info_grid_row(
                            info_grid_cell(
                                move || store.lang.get().pick("驱动方式", "Driver"),
                                move || {
                                    let lang = store.lang.get();
                                    entry_memo
                                        .with(|m| {
                                            m.as_ref().and_then(|e| {
                                                engine_badge_label(e.engine.as_deref(), lang)
                                            })
                                        })
                                        .unwrap_or_default()
                                        .to_owned()
                                },
                            ),
                            None,
                        )
                    },
                )),
        )
        .into_element()
}

fn volume_detail(store: AppStore, mount_id: String, vol_key_arg: String) -> AnyElement {
    let mid_lookup = mount_id.clone();
    let entry_memo = computed(move || {
        store
            .active_mounts()
            .into_iter()
            .find(|m| m.mount_id == mid_lookup)
    });
    let vk_lookup = vol_key_arg.clone();
    let vol_memo = computed(move || {
        entry_memo.with(|m| {
            m.as_ref()
                .and_then(|e| e.volumes.iter().find(|v| volume_key(v) == vk_lookup).cloned())
        })
    });
    let has_vol = computed(move || vol_memo.with(Option::is_some));

    view()
        .size_full()
        .flex_col()
        .child(when(move || !has_vol.get(), move || empty_state(store)))
        .child(when(move || has_vol.get(), move || {
            let vol_sig = computed(move || vol_memo.get().unwrap_or_default());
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
                vol_sig.get().read_only
                    || entry_memo.with(|m| m.as_ref().is_some_and(|e| e.read_only))
            });
            let display_path_memo = computed(move || {
                let vol = vol_sig.get();
                let mp = entry_memo
                    .with(|m| m.as_ref().map(|e| e.mount_point.clone()))
                    .unwrap_or_default();
                resolve_volume_display_path(&vol, &mp)
            });
            let show_open = computed(move || {
                store.is_desktop_native() || store.status.with(|s| s.desktop_gui)
            });

            view()
                .size_full()
                .flex_col()
                .child(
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
                                            text(move || {
                                                let v = vol_sig.get();
                                                if v.name.trim().is_empty() {
                                                    v.dev
                                                } else {
                                                    v.name
                                                }
                                            })
                                            .text_size(px(20.0))
                                            .font_weight(FontWeight::SEMIBOLD),
                                        )
                                        .child(
                                            wp::badge(move || {
                                                format_volume_fs_badge(&vol_sig.get().fs_type)
                                            })
                                            .preserve_case(true),
                                        )
                                        .child(
                                            wp::badge(move || {
                                                let lang = store.lang.get();
                                                if is_ro_memo.get() {
                                                    lang.pick("只读", "Read-Only")
                                                } else {
                                                    lang.pick("可读写", "RW")
                                                }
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
                                            move || {
                                                wp::badge(move || {
                                                    store.lang.get().pick("已加密", "Encrypted")
                                                })
                                                .preserve_case(true)
                                                .variant(BadgeVariant::Warning)
                                            },
                                        ))
                                        .child(when(
                                            move || {
                                                let lang = store.lang.get();
                                                entry_memo.with(|m| {
                                                    m.as_ref().is_some_and(|e| {
                                                        engine_badge_label(e.engine.as_deref(), lang)
                                                            .is_some()
                                                    })
                                                })
                                            },
                                            move || {
                                                wp::badge(move || {
                                                    let lang = store.lang.get();
                                                    entry_memo
                                                        .with(|m| {
                                                            m.as_ref().and_then(|e| {
                                                                engine_badge_label(
                                                                    e.engine.as_deref(),
                                                                    lang,
                                                                )
                                                            })
                                                        })
                                                        .unwrap_or_default()
                                                })
                                                .preserve_case(true)
                                                .variant(move || {
                                                    if entry_memo.with(|m| {
                                                        m.as_ref().is_some_and(|e| {
                                                            is_native_engine(e.engine.as_deref())
                                                        })
                                                    }) {
                                                        BadgeVariant::Info
                                                    } else {
                                                        BadgeVariant::Default
                                                    }
                                                })
                                            },
                                        )),
                                )
                                .child(
                                    text(move || {
                                        let disk_name = entry_memo
                                            .with(|m| m.as_ref().map(|e| e.display_name.clone()))
                                            .unwrap_or_default();
                                        let dev = vol_sig.get().dev;
                                        if dev.trim().is_empty() {
                                            disk_name
                                        } else {
                                            format!("{disk_name} · {dev}")
                                        }
                                    })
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
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(tokens::SPACE_1))
                                        .child(volume_access_toggle(
                                            store,
                                            move || {
                                                let v = vol_sig.get();
                                                let name = if v.name.trim().is_empty() {
                                                    v.dev
                                                } else {
                                                    v.name
                                                };
                                                volume_access_a11y_label(store.lang.get(), &name)
                                            },
                                            move || !is_ro_memo.get(),
                                            move || {
                                                let v = vol_sig.get();
                                                entry_memo.with(|m| match m.as_ref() {
                                                    Some(e) => {
                                                        !can_toggle_mounted_volume_ro(e, &v)
                                                            || store.is_volume_access_busy(
                                                                &e.mount_id,
                                                                &v,
                                                            )
                                                    }
                                                    None => true,
                                                })
                                            },
                                            move |writable| {
                                                if let Some(e) = entry_memo.get_untracked() {
                                                    let v = vol_sig.get_untracked();
                                                    if can_toggle_mounted_volume_ro(&e, &v) {
                                                        store.set_mounted_volume_read_only(
                                                            e.mount_id,
                                                            v,
                                                            !writable,
                                                        );
                                                    }
                                                }
                                            },
                                        ))
                                        .child(when(
                                            move || {
                                                let v = vol_sig.get();
                                                let lang = store.lang.get();
                                                entry_memo.with(|m| {
                                                    m.as_ref()
                                                        .and_then(|e| {
                                                            mounted_volume_ro_lock_reason(
                                                                e, &v, lang,
                                                            )
                                                        })
                                                        .is_some()
                                                })
                                            },
                                            move || {
                                                wp::caption(move || {
                                                    let v = vol_sig.get();
                                                    let lang = store.lang.get();
                                                    entry_memo
                                                        .with(|m| {
                                                            m.as_ref().and_then(|e| {
                                                                mounted_volume_ro_lock_reason(
                                                                    e, &v, lang,
                                                                )
                                                            })
                                                        })
                                                        .unwrap_or_default()
                                                })
                                            },
                                        )),
                                )
                                .child(when(
                                    move || show_open.get(),
                                    move || {
                                        wp::button(move || {
                                            store.lang.get().pick("打开文件夹", "Open Folder")
                                        }).primary().small().on_press(
                                            move || {
                                                let path = display_path_memo.get_untracked();
                                                let mid_opt = entry_memo
                                                    .get_untracked()
                                                    .map(|e| e.mount_id)
                                                    .filter(|id| !id.trim().is_empty());
                                                let vol = vol_sig.get_untracked();
                                                store.open_host_folder(
                                                    vol.finder_path
                                                        .filter(|s| !s.trim().is_empty()),
                                                    mid_opt,
                                                    Some(path),
                                                );
                                            },
                                        )
                                    },
                                ))
                                .child(
                                    wp::button(move || {
                                        store.lang.get().pick("复制路径", "Copy Path")
                                    }).secondary().small().on_press(move || {
                                        let label = store
                                            .lang
                                            .get_untracked()
                                            .pick("挂载路径", "mount path");
                                        store.copy_text(display_path_memo.get_untracked(), label)
                                    }),
                                )
                                .child(
                                    wp::button(move || {
                                        store.lang.get().pick("安全弹出", "Safely Eject")
                                    })
                                        .danger()
                                        .small()
                                        .disabled(move || {
                                            entry_memo.with(|m| {
                                                m.as_ref().is_some_and(|e| {
                                                    store.is_target_busy(&e.mount_id)
                                                })
                                            })
                                        })
                                        .on_press(move || {
                                            if let Some(e) = entry_memo.get_untracked() {
                                                store.request_unmount_disk(
                                                    e.mount_id,
                                                    e.display_name,
                                                );
                                            }
                                        }),
                                ),
                        ),
                )
                .child(
                    scroll().w_full().flex_1().min_h_0().child(
                        view()
                            .w_full()
                            .flex_col()
                            .p(px(tokens::SPACE_6))
                            .gap(px(tokens::SPACE_4))
                            .child(
                                wp::surface()
                                    .level(wp::SurfaceLevel::Surface)
                                    .bordered(true)
                                    .w_full()
                                    .child(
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
                                                        text(move || {
                                                            let lang = store.lang.get();
                                                            let v = vol_sig.get();
                                                            if v.capacity_bytes > 0 {
                                                                i18n::volume_used_of_total(
                                                                    lang,
                                                                    &format_bytes(
                                                                        v.capacity_bytes
                                                                            .saturating_sub(
                                                                                v.free_bytes
                                                                            ),
                                                                    ),
                                                                    &format_bytes(v.capacity_bytes),
                                                                )
                                                            } else {
                                                                lang.pick(
                                                                    "容量未知",
                                                                    "Capacity unknown",
                                                                )
                                                                .to_owned()
                                                            }
                                                        })
                                                        .text_size(px(16.0))
                                                        .font_weight(FontWeight::SEMIBOLD),
                                                    )
                                                    .child(
                                                        text(move || {
                                                            let lang = store.lang.get();
                                                            let v = vol_sig.get();
                                                            if v.capacity_bytes > 0 {
                                                                i18n::volume_free_text(
                                                                    lang,
                                                                    &format_bytes(v.free_bytes),
                                                                )
                                                            } else {
                                                                String::new()
                                                            }
                                                        })
                                                        .text_size(px(tokens::TYPE_CAPTION))
                                                        .font_family(tokens::font_mono())
                                                        .tabular_nums()
                                                        .text_color(move || tokens::subtle()),
                                                    ),
                                            )
                                            .child(wp::progress(0.0).value(move || pct_memo.get())),
                                    ),
                            )
                            .child(
                                wp::surface()
                                    .level(wp::SurfaceLevel::Surface)
                                    .bordered(true)
                                    .w_full()
                                    .child(
                                        view()
                                            .w_full()
                                            .flex_col()
                                            .gap(px(tokens::SPACE_3))
                                            .child(
                                                view()
                                                    .w_full()
                                                    .px(px(tokens::SPACE_3))
                                                    .py(px(tokens::SPACE_2))
                                                    .bg(move || tokens::inset())
                                                    .border_1()
                                                    .border_color(move || tokens::border())
                                                    .child(wp::code(move || {
                                                        display_path_memo.get()
                                                    })),
                                            )
                                            .child(
                                                view()
                                                    .w_full()
                                                    .flex_col()
                                                    .gap(px(tokens::SPACE_3))
                                                    .child(info_grid_row(
                                                        info_grid_cell(
                                                            move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("文件系统", "Filesystem")
                                                            },
                                                            move || {
                                                                format_volume_fs_badge(
                                                                    &vol_sig.get().fs_type,
                                                                )
                                                            },
                                                        ),
                                                        Some(info_grid_cell(
                                                            move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("读写权限", "Access")
                                                            },
                                                            move || {
                                                                let lang = store.lang.get();
                                                                if is_ro_memo.get() {
                                                                    lang.pick("只读", "Read-Only")
                                                                        .to_owned()
                                                                } else {
                                                                    lang.pick("可读写", "Read-Write")
                                                                        .to_owned()
                                                                }
                                                            },
                                                        )),
                                                    ))
                                                    .child(info_grid_row(
                                                        info_grid_cell(
                                                            move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("加密保护", "Encryption")
                                                            },
                                                            move || {
                                                                let lang = store.lang.get();
                                                                if vol_sig.get().encrypted {
                                                                    lang.pick(
                                                                        "已开启密码保护",
                                                                        "Password Protected",
                                                                    )
                                                                    .to_owned()
                                                                } else {
                                                                    lang.pick(
                                                                        "未加密",
                                                                        "Unencrypted",
                                                                    )
                                                                    .to_owned()
                                                                }
                                                            },
                                                        ),
                                                        Some(info_grid_cell(
                                                            move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("所在硬盘", "Drive")
                                                            },
                                                            move || {
                                                                entry_memo
                                                                    .with(|m| {
                                                                        m.as_ref().map(|e| {
                                                                            e.display_name.clone()
                                                                        })
                                                                    })
                                                                    .unwrap_or_default()
                                                            },
                                                        )),
                                                    )),
                                            ),
                                    ),
                            )
                            .child(time_machine_timeline_panel(
                                store,
                                entry_memo,
                                computed(move || Some(vol_sig.get())),
                            ))
                            .child(fsck_first_aid_card(
                                store,
                                entry_memo,
                                computed(move || Some(vol_sig.get())),
                            ))
                            .child(apfs_snapshots_panel(store, entry_memo, vol_sig, is_ro_memo)),
                    ),
                )
        }))
        .into_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TmKindFilter {
    All,
    ApfsBackup,
    ApfsLocal,
}

fn compute_relative_open_subpath(browse_path: &str, mount_point: &str) -> Option<String> {
    let bp = browse_path.trim().replace('\\', "/");
    let mp = mount_point.trim().replace('\\', "/");
    let mp_trimmed = mp.trim_end_matches('/');
    if bp.is_empty() || mp_trimmed.is_empty() {
        return None;
    }
    let rest = if cfg!(target_os = "windows") {
        let bp_lower = bp.to_ascii_lowercase();
        let mp_lower = mp_trimmed.to_ascii_lowercase();
        if bp_lower == mp_lower {
            ""
        } else if bp_lower.starts_with(&mp_lower)
            && bp.as_bytes().get(mp_trimmed.len()) == Some(&b'/')
        {
            &bp[mp_trimmed.len() + 1..]
        } else {
            return None;
        }
    } else if bp == mp_trimmed {
        ""
    } else if let Some(stripped) = bp.strip_prefix(mp_trimmed) {
        stripped.strip_prefix('/')?
    } else {
        return None;
    };
    let clean = rest.trim_matches('/');
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_owned())
    }
}

fn group_tm_entries_by_date(
    entries: &[TimeMachineBackupEntry],
    kind_filter: TmKindFilter,
    machine_filter: Option<&str>,
    query: &str,
) -> Vec<(String, Vec<TimeMachineBackupEntry>)> {
    let q = query.trim().to_ascii_lowercase();
    let mut groups: Vec<(String, Vec<TimeMachineBackupEntry>)> = Vec::new();
    for entry in entries {
        match kind_filter {
            TmKindFilter::All => {}
            TmKindFilter::ApfsBackup if entry.kind != "apfs_backup" => continue,
            TmKindFilter::ApfsLocal if entry.kind != "apfs_local" => continue,
            _ => {}
        }
        if let Some(m_filter) = machine_filter
            && entry.machine_name.as_deref() != Some(m_filter)
        {
            continue;
        }
        if !q.is_empty() {
            let matches = entry.date_group.to_ascii_lowercase().contains(&q)
                || entry.time_label.to_ascii_lowercase().contains(&q)
                || entry.timestamp_iso.to_ascii_lowercase().contains(&q)
                || entry
                    .machine_name
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains(&q))
                || entry
                    .snapshot_name
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&q));
            if !matches {
                continue;
            }
        }
        if let Some(last) = groups.last_mut()
            && last.0 == entry.date_group
        {
            last.1.push(entry.clone());
        } else {
            groups.push((entry.date_group.clone(), vec![entry.clone()]));
        }
    }
    groups
}

fn time_machine_timeline_panel(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    vol_memo: Memo<Option<MountedVolumeStatus>>,
) -> AnyElement {
    let target_key_memo = computed(move || {
        let Some(entry) = entry_memo.get() else {
            return None;
        };
        if entry.phase != SessionPhase::Mounted || entry.mount_id.trim().is_empty() {
            return None;
        }
        let dev = vol_memo
            .with(|opt| opt.as_ref().map(|v| v.dev.trim().to_owned()))
            .filter(|s| !s.is_empty());
        Some((entry.mount_id, dev))
    });

    effect(move || {
        if let Some((mid, dev)) = target_key_memo.get() {
            store.fetch_timemachine_timeline(mid, dev, false);
        }
    });

    let cache_key_memo = computed(move || {
        target_key_memo
            .get()
            .map(|(mid, dev)| tm_timeline_key(&mid, dev.as_deref().unwrap_or("")))
            .unwrap_or_default()
    });
    let timeline_memo = computed(move || {
        let key = cache_key_memo.get();
        if key.is_empty() {
            return None;
        }
        store.tm_timelines.with(|m| m.get(&key).cloned())
    });
    let loading_memo = computed(move || {
        let key = cache_key_memo.get();
        !key.is_empty() && store.tm_loading.with(|s| s.contains(&key))
    });
    let active_snap_memo = computed(move || {
        entry_memo.with(|m| m.as_ref().and_then(|e| e.active_snapshot.clone()))
    });
    let should_show = computed(move || {
        let vol_is_backup = vol_memo.with(|opt| {
            opt.as_ref()
                .is_some_and(|v| is_backup_volume_role(&v.role))
        });
        let active_is_tm = active_snap_memo
            .with(|opt| opt.as_deref().is_some_and(is_tm_snapshot_name));
        let timeline_is_tm = timeline_memo
            .with(|opt| opt.as_ref().is_some_and(|t| t.is_time_machine_volume));
        vol_is_backup || active_is_tm || timeline_is_tm
    });
    let show_open = computed(move || {
        store.is_desktop_native() || store.status.with(|s| s.desktop_gui)
    });

    let kind_filter_state = signal((String::new(), TmKindFilter::All));
    let machine_filter_state = signal((String::new(), Option::<String>::None));
    let search_query_state = signal((String::new(), SharedString::default()));
    let snap_action_busy = signal(false);

    let kind_filter = computed(move || {
        let cur = cache_key_memo.get();
        kind_filter_state.with(|(k, v)| if *k == cur { *v } else { TmKindFilter::All })
    });
    let machine_filter = computed(move || {
        let cur = cache_key_memo.get();
        let raw = machine_filter_state.with(|(k, v)| if *k == cur { v.clone() } else { None });
        let Some(mac) = raw else {
            return None;
        };
        let valid = timeline_memo.with(|opt| {
            opt.as_ref()
                .is_some_and(|t| t.machine_names.iter().any(|m| m == &mac))
        });
        if valid { Some(mac) } else { None }
    });
    let search_query = computed(move || {
        let cur = cache_key_memo.get();
        search_query_state.with(|(k, v)| {
            if *k == cur {
                v.clone()
            } else {
                SharedString::default()
            }
        })
    });

    let effective_format_memo = computed(move || {
        if let Some(fmt) = timeline_memo.with(|opt| opt.as_ref().map(|t| t.format.clone()))
            && fmt != "none"
            && !fmt.is_empty()
        {
            return fmt;
        }
        let is_hfs = vol_memo.with(|opt| {
            opt.as_ref()
                .is_some_and(|v| v.fs_type.to_ascii_lowercase().contains("hfs"))
        });
        if is_hfs {
            "hfs_backupdb".to_owned()
        } else {
            "apfs_snapshots".to_owned()
        }
    });

    let grouped_entries_memo = computed(move || {
        let entries = timeline_memo
            .with(|opt| opt.as_ref().map(|t| t.entries.clone()))
            .unwrap_or_default();
        let kf = kind_filter.get();
        let mf = machine_filter.get();
        let q = search_query.get();
        group_tm_entries_by_date(&entries, kf, mf.as_deref(), q.as_ref())
    });

    let switch_to_snapshot = move |dev_opt: Option<String>, snap_name: Option<String>| {
        let (mid, return_ro) = entry_memo.with_untracked(|m| match m.as_ref() {
            Some(e) => (e.mount_id.clone(), snapshot_return_is_ro(store, e)),
            None => (String::new(), true),
        });
        if snap_action_busy.get_untracked() || store.is_target_busy(&mid) {
            return;
        }
        if snap_name.is_some()
            && let Some(e) = entry_memo.get_untracked()
            && e.active_snapshot.is_none()
        {
            store.set_ro_preferred(e.target, e.read_only);
        }
        snap_action_busy.set(true);
        let busy_key = store.begin_target_busy(&mid);
        if busy_key.is_none() {
            store.action_busy.set(true);
        }
        store.spawn_root(async move {
            match store
                .api
                .post_snapshots_mount(dev_opt.as_deref(), snap_name.as_deref())
                .await
            {
                Ok(resp) => {
                    let lang = store.lang.get_untracked();
                    let msg = if let Some(ref sn) = snap_name {
                        i18n::snapshot_mounted_toast(lang, sn)
                    } else if !resp.message.trim().is_empty() && resp.message.trim() != "switched" {
                        i18n::localize_backend_text(lang, &resp.message)
                    } else if return_ro {
                        lang.pick(
                            "正在切回实时只读卷",
                            "Switching back to live read-only volume",
                        )
                        .to_owned()
                    } else {
                        lang.pick("正在切回实时可读写卷", "Switching back to live volume")
                            .to_owned()
                    };
                    store.show_success(msg);
                    store.refresh_all();
                }
                Err(err) => {
                    store.show_error(err.display_localized(store.lang.get_untracked()));
                }
            }
            if busy_key.is_some() {
                store.end_target_busy(busy_key);
            } else {
                store.action_busy.set(false);
            }
            if snap_action_busy.try_get().is_some() {
                snap_action_busy.set(false);
            }
        });
    };

    when(
        move || should_show.get(),
        move || {
            wp::surface()
                .level(wp::SurfaceLevel::Surface)
                .bordered(true)
                .w_full()
                .child(
                    view()
                        .w_full()
                        .flex_col()
                        .gap(px(tokens::SPACE_3))
                        // Top summary bar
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
                                                        store.lang.get().pick(
                                                            "时间机器备份时间线",
                                                            "Time Machine Timeline",
                                                        )
                                                    })
                                                    .text_size(px(14.0))
                                                    .font_weight(FontWeight::SEMIBOLD),
                                                )
                                                .child(
                                                    wp::badge(move || {
                                                        i18n::tm_format_badge(
                                                            store.lang.get(),
                                                            &effective_format_memo.get(),
                                                        )
                                                    })
                                                    .preserve_case(true)
                                                    .variant(BadgeVariant::Info),
                                                )
                                                .child(when(
                                                    move || timeline_memo.with(Option::is_some),
                                                    move || {
                                                        wp::badge(move || {
                                                            let total = timeline_memo
                                                                .with(|opt| {
                                                                    opt.as_ref()
                                                                        .map(|t| t.total_count)
                                                                })
                                                                .unwrap_or(0);
                                                            i18n::tm_backup_count_label(
                                                                store.lang.get(),
                                                                total,
                                                            )
                                                        })
                                                        .preserve_case(true)
                                                        .variant(BadgeVariant::Default)
                                                    },
                                                )),
                                        )
                                        .child(when(
                                            move || {
                                                timeline_memo.with(|opt| {
                                                    opt.as_ref().is_some_and(|t| {
                                                        t.earliest_iso.is_some()
                                                            || t.latest_iso.is_some()
                                                    })
                                                })
                                            },
                                            move || {
                                                text(move || {
                                                    let lang = store.lang.get();
                                                    timeline_memo
                                                        .with(|opt| {
                                                            opt.as_ref().map(|t| {
                                                                i18n::tm_time_span_summary(
                                                                    lang,
                                                                    t.earliest_iso.as_deref(),
                                                                    t.latest_iso.as_deref(),
                                                                )
                                                            })
                                                        })
                                                        .unwrap_or_default()
                                                })
                                                .text_size(px(tokens::TYPE_CAPTION))
                                                .font_family(tokens::font_mono())
                                                .tabular_nums()
                                                .text_color(move || tokens::subtle())
                                            },
                                        )),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(tokens::SPACE_2))
                                        .child(when(
                                            move || active_snap_memo.with(Option::is_some),
                                            move || {
                                                wp::button(move || {
                                                    store.lang.get().pick(
                                                        "返回实时卷",
                                                        "Return to Live",
                                                    )
                                                })
                                                .primary()
                                                .small()
                                                .disabled(move || {
                                                    let target_busy = entry_memo.with(|m| {
                                                        m.as_ref().is_some_and(|e| {
                                                            store.is_target_busy(&e.mount_id)
                                                        })
                                                    });
                                                    snap_action_busy.get() || target_busy
                                                })
                                                .on_press(move || {
                                                    let dev = vol_memo
                                                        .with_untracked(|opt| {
                                                            opt.as_ref()
                                                                .map(|v| v.dev.trim().to_owned())
                                                        })
                                                        .filter(|s| !s.is_empty());
                                                    switch_to_snapshot(dev, None);
                                                })
                                            },
                                        ))
                                        .child(
                                            wp::button(move || {
                                                let lang = store.lang.get();
                                                if loading_memo.get() {
                                                    lang.pick("刷新中...", "Refreshing...")
                                                } else {
                                                    lang.pick("刷新时间线", "Refresh Timeline")
                                                }
                                            })
                                            .secondary()
                                            .small()
                                            .disabled(move || loading_memo.get())
                                            .on_press(move || {
                                                if let Some((mid, dev)) =
                                                    target_key_memo.get_untracked()
                                                {
                                                    store.fetch_timemachine_timeline(
                                                        mid, dev, true,
                                                    );
                                                }
                                            }),
                                        ),
                                ),
                        )
                        // Filter bar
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
                                        .gap(px(tokens::SPACE_1))
                                        .child(when(
                                            move || {
                                                effective_format_memo.get() == "apfs_snapshots"
                                            },
                                            move || {
                                                view()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(px(tokens::SPACE_1))
                                                    .child(
                                                        wp::button(move || {
                                                            store.lang.get().pick("全部", "All")
                                                        })
                                                        .small()
                                                        .variant(move || {
                                                            if kind_filter.get()
                                                                == TmKindFilter::All
                                                            {
                                                                ButtonVariant::Primary
                                                            } else {
                                                                ButtonVariant::Secondary
                                                            }
                                                        })
                                                        .on_press(move || {
                                                            kind_filter_state.set((
                                                                cache_key_memo.get_untracked(),
                                                                TmKindFilter::All,
                                                            ))
                                                        }),
                                                    )
                                                    .child(
                                                        wp::button(move || {
                                                            store.lang.get().pick(
                                                                "完整备份",
                                                                "Full Backups",
                                                            )
                                                        })
                                                        .small()
                                                        .variant(move || {
                                                            if kind_filter.get()
                                                                == TmKindFilter::ApfsBackup
                                                            {
                                                                ButtonVariant::Primary
                                                            } else {
                                                                ButtonVariant::Secondary
                                                            }
                                                        })
                                                        .on_press(move || {
                                                            kind_filter_state.set((
                                                                cache_key_memo.get_untracked(),
                                                                TmKindFilter::ApfsBackup,
                                                            ))
                                                        }),
                                                    )
                                                    .child(
                                                        wp::button(move || {
                                                            store.lang.get().pick(
                                                                "本地快照",
                                                                "Local Snapshots",
                                                            )
                                                        })
                                                        .small()
                                                        .variant(move || {
                                                            if kind_filter.get()
                                                                == TmKindFilter::ApfsLocal
                                                            {
                                                                ButtonVariant::Primary
                                                            } else {
                                                                ButtonVariant::Secondary
                                                            }
                                                        })
                                                        .on_press(move || {
                                                            kind_filter_state.set((
                                                                cache_key_memo.get_untracked(),
                                                                TmKindFilter::ApfsLocal,
                                                            ))
                                                        }),
                                                    )
                                            },
                                        ))
                                        .child(when(
                                            move || {
                                                effective_format_memo.get() == "hfs_backupdb"
                                                    && timeline_memo.with(|opt| {
                                                        opt.as_ref().is_some_and(|t| {
                                                            t.machine_names.len() > 1
                                                        })
                                                    })
                                            },
                                            move || {
                                                let machines_memo = computed(move || {
                                                    timeline_memo
                                                        .with(|opt| {
                                                            opt.as_ref()
                                                                .map(|t| t.machine_names.clone())
                                                        })
                                                        .unwrap_or_default()
                                                });
                                                view()
                                                    .flex_row()
                                                    .flex_wrap()
                                                    .items_center()
                                                    .gap(px(tokens::SPACE_1))
                                                    .child(
                                                        wp::button(move || {
                                                            store.lang.get().pick(
                                                                "全部设备",
                                                                "All Macs",
                                                            )
                                                        })
                                                        .small()
                                                        .variant(move || {
                                                            if machine_filter.with(Option::is_none)
                                                            {
                                                                ButtonVariant::Primary
                                                            } else {
                                                                ButtonVariant::Secondary
                                                            }
                                                        })
                                                        .on_press(move || {
                                                            machine_filter_state.set((
                                                                cache_key_memo.get_untracked(),
                                                                None,
                                                            ))
                                                        }),
                                                    )
                                                    .child(each(
                                                        move || machines_memo.get(),
                                                        |m: &String| m.clone(),
                                                        move |mac_sig, _| {
                                                            let m_press = mac_sig.get_untracked();
                                                            wp::button(move || mac_sig.get())
                                                                .small()
                                                                .variant(move || {
                                                                    if machine_filter.get()
                                                                        == Some(mac_sig.get())
                                                                    {
                                                                        ButtonVariant::Primary
                                                                    } else {
                                                                        ButtonVariant::Secondary
                                                                    }
                                                                })
                                                                .on_press(move || {
                                                                    machine_filter_state.set((
                                                                        cache_key_memo
                                                                            .get_untracked(),
                                                                        Some(m_press.clone()),
                                                                    ))
                                                                })
                                                        },
                                                    ))
                                            },
                                        ))
                                        .child(when(
                                            move || {
                                                effective_format_memo.get() == "hfs_backupdb"
                                                    && timeline_memo.with(|opt| {
                                                        opt.as_ref().is_some_and(|t| {
                                                            t.machine_names.len() == 1
                                                        })
                                                    })
                                            },
                                            move || {
                                                wp::badge(move || {
                                                    timeline_memo
                                                        .with(|opt| {
                                                            opt.as_ref()
                                                                .and_then(|t| {
                                                                    t.machine_names.first().cloned()
                                                                })
                                                        })
                                                        .unwrap_or_default()
                                                })
                                                .preserve_case(true)
                                                .variant(BadgeVariant::Default)
                                            },
                                        )),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(tokens::SPACE_1))
                                        .flex_1()
                                        .min_w(px(260.0))
                                        .child(
                                            view().flex_1().min_w(px(200.0)).child(
                                                wp::input()
                                                    .small()
                                                    .accessibility_label(move || {
                                                        Some(SharedString::from(
                                                            store.lang.get().pick(
                                                                "按日期或时间过滤时间机器备份",
                                                                "Filter Time Machine backups by date or time",
                                                            ),
                                                        ))
                                                    })
                                                    .placeholder(move || {
                                                        Some(SharedString::from(
                                                            store.lang.get().pick(
                                                                "按日期或时间过滤",
                                                                "Filter by date or time",
                                                            ),
                                                        ))
                                                    })
                                                    .value(move || Some(search_query.get()))
                                                    .on_change(move |v: &SharedString| {
                                                        search_query_state.set((
                                                            cache_key_memo.get_untracked(),
                                                            v.clone(),
                                                        ))
                                                    }),
                                            ),
                                        )
                                        .child(when(
                                            move || !search_query.with(|q| q.trim().is_empty()),
                                            move || {
                                                wp::button(move || {
                                                    store.lang.get().pick("清空", "Clear")
                                                })
                                                .secondary()
                                                .small()
                                                .on_press(move || {
                                                    search_query_state.set((
                                                        cache_key_memo.get_untracked(),
                                                        SharedString::default(),
                                                    ))
                                                })
                                            },
                                        )),
                                ),
                        )
                        // Loading state
                        .child(when(
                            move || loading_memo.get() && timeline_memo.with(Option::is_none),
                            move || {
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(tokens::SPACE_2))
                                    .child(wp::spinner().active(true).size(16.0))
                                    .child(wp::caption(move || {
                                        store.lang.get().pick(
                                            "正在扫描时间机器备份时间线...",
                                            "Scanning Time Machine timeline...",
                                        )
                                    }))
                            },
                        ))
                        // Empty states
                        .child(when(
                            move || {
                                !loading_memo.get()
                                    && timeline_memo.with(|opt| {
                                        opt.as_ref().is_some_and(|t| t.entries.is_empty())
                                    })
                            },
                            move || {
                                wp::caption(move || {
                                    store.lang.get().pick(
                                        "当前时间机器卷未发现可浏览的历史备份时间点。",
                                        "No browsable Time Machine backup points found on this volume.",
                                    )
                                })
                            },
                        ))
                        .child(when(
                            move || {
                                timeline_memo.with(|opt| {
                                    opt.as_ref().is_some_and(|t| !t.entries.is_empty())
                                }) && grouped_entries_memo.with(Vec::is_empty)
                            },
                            move || {
                                wp::caption(move || {
                                    store.lang.get().pick(
                                        "没有符合当前筛选条件的备份时间点。",
                                        "No backup points match the current filter.",
                                    )
                                })
                            },
                        ))
                        // Date-grouped timeline list
                        .child(
                            view().w_full().flex_col().gap(px(tokens::SPACE_3)).child(each(
                                move || grouped_entries_memo.get(),
                                |(date, _): &(String, Vec<TimeMachineBackupEntry>)| date.clone(),
                                move |group_sig, _| {
                                    let date_header = computed(move || group_sig.get().0);
                                    let day_items = computed(move || group_sig.get().1);
                                    view()
                                        .w_full()
                                        .flex_col()
                                        .gap(px(tokens::SPACE_2))
                                        .child(
                                            view()
                                                .w_full()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(tokens::SPACE_2))
                                                .child(
                                                    view()
                                                        .w(px(8.0))
                                                        .h(px(8.0))
                                                        .bg(move || tokens::accent()),
                                                )
                                                .child(
                                                    text(move || date_header.get())
                                                        .text_size(px(13.0))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .font_family(tokens::font_mono())
                                                        .tabular_nums()
                                                        .text_color(move || tokens::foreground()),
                                                )
                                                .child(wp::caption(move || {
                                                    i18n::tm_day_group_count(
                                                        store.lang.get(),
                                                        day_items.with(Vec::len),
                                                    )
                                                })),
                                        )
                                        .child(
                                            view()
                                                .w_full()
                                                .pl(px(tokens::SPACE_3))
                                                .border_l_1()
                                                .border_color(move || tokens::border())
                                                .flex_col()
                                                .gap(px(tokens::SPACE_2))
                                                .child(each(
                                                    move || day_items.get(),
                                                    |item: &TimeMachineBackupEntry| item.id.clone(),
                                                    move |item_sig, _| {
                                                        let is_hfs = computed(move || {
                                                            item_sig.get().kind == "hfs_backupdb"
                                                        });
                                                        let is_active = computed(move || {
                                                            let it = item_sig.get();
                                                            if let Some(ref sn) = it.snapshot_name {
                                                                active_snap_memo.with(|a| {
                                                                    a.as_deref() == Some(sn.as_str())
                                                                })
                                                            } else {
                                                                it.active
                                                            }
                                                        });
                                                        let meta_line = computed(move || {
                                                            let it = item_sig.get();
                                                            let mut parts = Vec::new();
                                                            if let Some(ref mac) = it.machine_name
                                                                && !mac.trim().is_empty()
                                                            {
                                                                parts.push(mac.clone());
                                                            }
                                                            if let Some(xid) = it.xid {
                                                                parts.push(format!("XID: {xid}"));
                                                            }
                                                            if let Some(ref sn) = it.snapshot_name {
                                                                parts.push(sn.clone());
                                                            }
                                                            parts.join(" · ")
                                                        });
                                                        wp::surface()
                                                            .level(wp::SurfaceLevel::Background)
                                                            .bordered(true)
                                                            .w_full()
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
                                                                            .flex_col()
                                                                            .gap(px(2.0))
                                                                            .min_w_0()
                                                                            .child(
                                                                                view()
                                                                                    .flex_row()
                                                                                    .flex_wrap()
                                                                                    .items_center()
                                                                                    .gap(px(
                                                                                        tokens::SPACE_2,
                                                                                    ))
                                                                                    .child(
                                                                                        text(
                                                                                            move || {
                                                                                                item_sig
                                                                                                    .get()
                                                                                                    .time_label
                                                                                            },
                                                                                        )
                                                                                        .text_size(
                                                                                            px(13.0),
                                                                                        )
                                                                                        .font_weight(
                                                                                            FontWeight::SEMIBOLD,
                                                                                        )
                                                                                        .font_family(
                                                                                            tokens::font_mono(),
                                                                                        )
                                                                                        .tabular_nums(),
                                                                                    )
                                                                                    .child(
                                                                                        wp::badge(
                                                                                            move || {
                                                                                                i18n::tm_entry_kind_badge(
                                                                                                    store.lang.get(),
                                                                                                    &item_sig.get().kind,
                                                                                                )
                                                                                            },
                                                                                        )
                                                                                        .preserve_case(
                                                                                            true,
                                                                                        )
                                                                                        .variant(
                                                                                            move || {
                                                                                                if item_sig.get().kind
                                                                                                    == "apfs_local"
                                                                                                {
                                                                                                    BadgeVariant::Default
                                                                                                } else {
                                                                                                    BadgeVariant::Info
                                                                                                }
                                                                                            },
                                                                                        ),
                                                                                    )
                                                                                    .child(when(
                                                                                        move || {
                                                                                            item_sig
                                                                                                .get()
                                                                                                .is_latest
                                                                                        },
                                                                                        move || {
                                                                                            wp::badge(
                                                                                                move || {
                                                                                                    store
                                                                                                        .lang
                                                                                                        .get()
                                                                                                        .pick(
                                                                                                            "最新",
                                                                                                            "Latest",
                                                                                                        )
                                                                                                },
                                                                                            )
                                                                                            .preserve_case(
                                                                                                true,
                                                                                            )
                                                                                            .variant(
                                                                                                BadgeVariant::Success,
                                                                                            )
                                                                                        },
                                                                                    ))
                                                                                    .child(when(
                                                                                        move || {
                                                                                            is_active
                                                                                                .get()
                                                                                        },
                                                                                        move || {
                                                                                            wp::badge(
                                                                                                move || {
                                                                                                    store
                                                                                                        .lang
                                                                                                        .get()
                                                                                                        .pick(
                                                                                                            "当前浏览",
                                                                                                            "Browsing",
                                                                                                        )
                                                                                                },
                                                                                            )
                                                                                            .preserve_case(
                                                                                                true,
                                                                                            )
                                                                                            .variant(
                                                                                                BadgeVariant::Warning,
                                                                                            )
                                                                                        },
                                                                                    )),
                                                                            )
                                                                            .child(when(
                                                                                move || {
                                                                                    !meta_line
                                                                                        .with(
                                                                                            String::is_empty,
                                                                                        )
                                                                                },
                                                                                move || {
                                                                                    text(
                                                                                        move || {
                                                                                            meta_line
                                                                                                .get()
                                                                                        },
                                                                                    )
                                                                                    .text_size(px(
                                                                                        tokens::TYPE_CAPTION,
                                                                                    ))
                                                                                    .font_family(
                                                                                        tokens::font_mono(),
                                                                                    )
                                                                                    .text_color(
                                                                                        move || {
                                                                                            tokens::subtle()
                                                                                        },
                                                                                    )
                                                                                    .number_of_lines(
                                                                                        1,
                                                                                    )
                                                                                },
                                                                            )),
                                                                    )
                                                                    .child(
                                                                        view()
                                                                            .flex_row()
                                                                            .items_center()
                                                                            .gap(px(
                                                                                tokens::SPACE_2,
                                                                            ))
                                                                            .child(when(
                                                                                move || is_hfs.get(),
                                                                                move || {
                                                                                    wp::button(
                                                                                        move || {
                                                                                            store
                                                                                                .lang
                                                                                                .get()
                                                                                                .pick(
                                                                                                    "打开此备份",
                                                                                                    "Open Backup",
                                                                                                )
                                                                                        },
                                                                                    )
                                                                                    .primary()
                                                                                    .small()
                                                                                    .disabled(
                                                                                        move || {
                                                                                            item_sig
                                                                                                .get()
                                                                                                .browse_path
                                                                                                .as_deref()
                                                                                                .is_none_or(
                                                                                                    |p| p.trim().is_empty(),
                                                                                                )
                                                                                        },
                                                                                    )
                                                                                    .on_press(
                                                                                        move || {
                                                                                            let it = item_sig.get_untracked();
                                                                                            let Some(bp) = it
                                                                                                .browse_path
                                                                                                .filter(|p| !p.trim().is_empty())
                                                                                            else {
                                                                                                return;
                                                                                            };
                                                                                            let (mid_opt, mp) = entry_memo
                                                                                                .with_untracked(|m| match m.as_ref() {
                                                                                                    Some(e) => (
                                                                                                        (!e.mount_id.trim().is_empty()).then(|| e.mount_id.clone()),
                                                                                                        e.mount_point.clone(),
                                                                                                    ),
                                                                                                    None => (None, String::new()),
                                                                                                });
                                                                                            let logical = compute_relative_open_subpath(&bp, &mp);
                                                                                            store.open_host_folder(logical, mid_opt, Some(bp));
                                                                                        },
                                                                                    )
                                                                                },
                                                                            ))
                                                                            .child(when(
                                                                                move || {
                                                                                    !is_hfs.get()
                                                                                        && is_active
                                                                                            .get()
                                                                                        && show_open
                                                                                            .get()
                                                                                },
                                                                                move || {
                                                                                    wp::button(
                                                                                        move || {
                                                                                            store
                                                                                                .lang
                                                                                                .get()
                                                                                                .pick(
                                                                                                    "打开文件夹",
                                                                                                    "Open Folder",
                                                                                                )
                                                                                        },
                                                                                    )
                                                                                    .primary()
                                                                                    .small()
                                                                                    .on_press(
                                                                                        move || {
                                                                                            let it = item_sig.get_untracked();
                                                                                            let (mid_opt, mp) = entry_memo
                                                                                                .with_untracked(|m| match m.as_ref() {
                                                                                                    Some(e) => (
                                                                                                        (!e.mount_id.trim().is_empty()).then(|| e.mount_id.clone()),
                                                                                                        e.mount_point.clone(),
                                                                                                    ),
                                                                                                    None => (None, String::new()),
                                                                                                });
                                                                                            let fallback = it
                                                                                                .browse_path
                                                                                                .filter(|p| !p.trim().is_empty())
                                                                                                .or_else(|| {
                                                                                                    vol_memo.with_untracked(|opt| {
                                                                                                        opt.as_ref().map(|v| {
                                                                                                            resolve_volume_display_path(v, &mp)
                                                                                                        })
                                                                                                    })
                                                                                                })
                                                                                                .or_else(|| (!mp.trim().is_empty()).then_some(mp.clone()));
                                                                                            let logical = vol_memo.with_untracked(|opt| {
                                                                                                opt.as_ref()
                                                                                                    .and_then(|v| v.finder_path.clone())
                                                                                                    .filter(|s| !s.trim().is_empty())
                                                                                            });
                                                                                            store.open_host_folder(logical, mid_opt, fallback);
                                                                                        },
                                                                                    )
                                                                                },
                                                                            ))
                                                                            .child(when(
                                                                                move || {
                                                                                    !is_hfs.get()
                                                                                        && !is_active
                                                                                            .get()
                                                                                },
                                                                                move || {
                                                                                    wp::button(
                                                                                        move || {
                                                                                            store
                                                                                                .lang
                                                                                                .get()
                                                                                                .pick(
                                                                                                    "浏览此时间点",
                                                                                                    "Browse",
                                                                                                )
                                                                                        },
                                                                                    )
                                                                                    .secondary()
                                                                                    .small()
                                                                                    .disabled(
                                                                                        move || {
                                                                                            let target_busy = entry_memo.with(|m| {
                                                                                                m.as_ref().is_some_and(|e| {
                                                                                                    store.is_target_busy(&e.mount_id)
                                                                                                })
                                                                                            });
                                                                                            snap_action_busy.get()
                                                                                                || target_busy
                                                                                                || item_sig
                                                                                                    .get()
                                                                                                    .snapshot_name
                                                                                                    .is_none()
                                                                                        },
                                                                                    )
                                                                                    .on_press(
                                                                                        move || {
                                                                                            let it = item_sig.get_untracked();
                                                                                            let Some(sn) = it.snapshot_name else {
                                                                                                return;
                                                                                            };
                                                                                            let dev = it.dev.or_else(|| {
                                                                                                vol_memo.with_untracked(|opt| {
                                                                                                    opt.as_ref()
                                                                                                        .map(|v| v.dev.trim().to_owned())
                                                                                                        .filter(|s| !s.is_empty())
                                                                                                })
                                                                                            });
                                                                                            switch_to_snapshot(dev, Some(sn));
                                                                                        },
                                                                                    )
                                                                                },
                                                                            )),
                                                                    ),
                                                            )
                                                    },
                                                )),
                                        )
                                },
                            )),
                        ),
                )
        },
    )
    .into_element()
}

fn apfs_snapshots_panel(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    vol_sig: Memo<MountedVolumeStatus>,
    is_ro_memo: Memo<bool>,
) -> AnyElement {
    let is_native_memo = computed(move || {
        entry_memo.with(|m| {
            m.as_ref()
                .is_some_and(|e| is_native_engine(e.engine.as_deref()))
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
                Err(err) => store.show_error(err.display_localized(store.lang.get_untracked())),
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
            store.show_error(
                store
                    .lang
                    .get_untracked()
                    .pick("快照名称无效", "Invalid snapshot name"),
            );
            return;
        }
        snaps_busy.set(true);
        spawn(async move {
            match store.api.post_snapshots_create(Some(&dev), &name).await {
                Ok(resp) => {
                    store.show_success(i18n::snapshot_created_toast(
                        store.lang.get_untracked(),
                        &resp.snapshot_name,
                    ));
                    if new_snap_name.try_get().is_some() {
                        new_snap_name.set(SharedString::default());
                    }
                    if let Ok(list) = store.api.get_snapshots(Some(&dev)).await {
                        if snaps.try_get().is_some() {
                            snaps.set(list.snapshots);
                        }
                        if snaps_loaded.try_get().is_some() {
                            snaps_loaded.set(true);
                        }
                    }
                }
                Err(err) => {
                    store.show_error(err.display_localized(store.lang.get_untracked()));
                }
            }
            if snaps_busy.try_get().is_some() {
                snaps_busy.set(false);
            }
        });
    };

    when(
        move || has_snap_dev.get(),
        move || {
            wp::surface()
                .level(wp::SurfaceLevel::Surface)
                .bordered(true)
                .w_full()
                .child(
                    wp::collapsible()
                        .open(move || Some(snaps_open.get()))
                        .on_open_change(move |open: &bool| {
                            snaps_open.set(*open);
                            if *open && !snaps_loaded.get_untracked() {
                                load_snaps();
                            }
                        })
                        .child(wp::collapsible_trigger().label(move || {
                            let lang = store.lang.get();
                            Some(SharedString::from(if snaps_open.get() {
                                lang.pick("收起 APFS 快照", "Hide APFS Snapshots")
                            } else {
                                lang.pick("APFS 快照", "APFS Snapshots")
                            }))
                        }))
                        .child(
                            wp::collapsible_content().child(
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
                                                wp::button(move || {
                                                    store.lang.get().pick("刷新", "Refresh")
                                                })
                                                    .secondary()
                                                    .small()
                                                    .disabled(move || snaps_busy.get())
                                                    .on_press(load_snaps),
                                            )
                                            .child(
                                                view().flex_1().min_w(px(160.0)).child(
                                                    wp::input()
                                                        .small()
                                                        .disabled(move || {
                                                            snaps_busy.get()
                                                                || is_ro_memo.get()
                                                                || is_native_memo.get()
                                                        })
                                                        .placeholder(move || {
                                                            Some(SharedString::from(
                                                                if is_native_memo.get() {
                                                                    store.lang.get().pick(
                                                                        "原生只读模式不支持创建快照",
                                                                        "Native read-only mode cannot create snapshots",
                                                                    )
                                                                } else {
                                                                    store.lang.get().pick(
                                                                        "新快照名称",
                                                                        "New snapshot name",
                                                                    )
                                                                },
                                                            ))
                                                        })
                                                        .value(move || Some(new_snap_name.get()))
                                                        .on_change(move |v: &SharedString| {
                                                            new_snap_name.set(v.clone())
                                                        })
                                                        .on_submit(move |_: &SharedString| {
                                                            if !snaps_busy.get_untracked()
                                                                && !is_ro_memo.get_untracked()
                                                                && !is_native_memo.get_untracked()
                                                                && !new_snap_name.with_untracked(
                                                                    |n| n.trim().is_empty(),
                                                                )
                                                            {
                                                                submit_create_snap();
                                                            }
                                                        }),
                                                ),
                                            )
                                            .child(
                                                wp::button(move || {
                                                    store
                                                        .lang
                                                        .get()
                                                        .pick("创建快照", "Create Snapshot")
                                                })
                                                    .secondary()
                                                    .small()
                                                    .disabled(move || {
                                                        snaps_busy.get()
                                                            || is_ro_memo.get()
                                                            || is_native_memo.get()
                                                            || new_snap_name
                                                                .with(|n| n.trim().is_empty())
                                                    })
                                                    .on_press(submit_create_snap),
                                            ),
                                    )
                                    .child(when(
                                        move || snaps_loaded.get() && snaps.with(Vec::is_empty),
                                        move || {
                                            wp::caption(move || {
                                                store.lang.get().pick(
                                                    "该分区暂无本地快照。",
                                                    "No local snapshots on this volume.",
                                                )
                                            })
                                        },
                                    ))
                                    .child(each(
                                        move || snaps.get(),
                                        |s: &ApfsSnapshotInfo| format!("{}:{}", s.uuid, s.name),
                                        move |snap_sig, _| {
                                            wp::surface()
                                                .level(wp::SurfaceLevel::Background)
                                                .bordered(true)
                                                .w_full()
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
                                                                .flex_col()
                                                                .gap(px(2.0))
                                                                .child(wp::body(move || {
                                                                    snap_sig.get().name
                                                                }))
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
                                                            wp::button(move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("只读挂载", "Mount RO")
                                                            })
                                                                .secondary()
                                                                .small()
                                                                .disabled(move || {
                                                                    let target_busy =
                                                                        entry_memo.with(|m| {
                                                                            m.as_ref().is_some_and(
                                                                                |e| {
                                                                                    store.is_target_busy(
                                                                                        &e.mount_id,
                                                                                    )
                                                                                },
                                                                            )
                                                                        });
                                                                    snaps_busy.get() || target_busy
                                                                })
                                                                .on_press(move || {
                                                                    let mid = entry_memo
                                                                        .with_untracked(|m| {
                                                                            m.as_ref()
                                                                                .map(|e| {
                                                                                    e.mount_id
                                                                                        .clone()
                                                                                })
                                                                                .unwrap_or_default()
                                                                        });
                                                                    if snaps_busy.get_untracked()
                                                                        || store.is_target_busy(&mid)
                                                                    {
                                                                        return;
                                                                    }
                                                                    if let Some(e) =
                                                                        entry_memo.get_untracked()
                                                                        && e.active_snapshot
                                                                            .is_none()
                                                                    {
                                                                        store.set_ro_preferred(
                                                                            e.target,
                                                                            e.read_only,
                                                                        );
                                                                    }
                                                                    let dev = vol_sig
                                                                        .get_untracked()
                                                                        .dev;
                                                                    let name = snap_sig
                                                                        .get_untracked()
                                                                        .name;
                                                                    snaps_busy.set(true);
                                                                    let busy_key = store
                                                                        .begin_target_busy(&mid);
                                                                    if busy_key.is_none() {
                                                                        store.action_busy.set(true);
                                                                    }
                                                                    store.spawn_root(async move {
                                                                        match store
                                                                            .api
                                                                            .post_snapshots_mount(
                                                                                Some(&dev),
                                                                                Some(&name),
                                                                            )
                                                                            .await
                                                                        {
                                                                            Ok(_) => {
                                                                                store.show_success(
                                                                                    i18n::snapshot_mounted_toast(
                                                                                        store.lang.get_untracked(),
                                                                                        &name,
                                                                                    ),
                                                                                );
                                                                                store.refresh_all();
                                                                            }
                                                                            Err(err) => {
                                                                                store.show_error(
                                                                                    err.display_localized(
                                                                                        store.lang.get_untracked(),
                                                                                    ),
                                                                                );
                                                                            }
                                                                        }
                                                                        if busy_key.is_some() {
                                                                            store.end_target_busy(
                                                                                busy_key,
                                                                            );
                                                                        } else {
                                                                            store
                                                                                .action_busy
                                                                                .set(false);
                                                                        }
                                                                        if snaps_busy
                                                                            .try_get()
                                                                            .is_some()
                                                                        {
                                                                            snaps_busy.set(false);
                                                                        }
                                                                    });
                                                                }),
                                                        ),
                                                )
                                        },
                                    )),
                            ),
                        ),
                )
        },
    )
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
    let readonly_lock_memo = computed(move || {
        let lang = store.lang.get();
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
                    .filter(|s| !s.is_empty())
                    .map(|s| i18n::localize_backend_text(lang, s));
                Some(i18n::format_readonly_desc(lang, detail.as_deref()))
            } else if x.read_only {
                Some(
                    lang.pick(
                        "该设备为硬件只读，仅支持只读挂载，已锁定为只读模式。",
                        "This device is hardware read-only. Read-Only mode is locked on.",
                    )
                    .to_owned(),
                )
            } else {
                None
            }
        })
    });
    let selected_ro_memo = computed(move || {
        disk_memo.with(|d| match d.as_ref() {
            Some(x) => store.is_ro_preferred(&x.path, x.read_only || x.format_read_only),
            None => store.default_mount_read_only(),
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
                    move || unsupported_reason_memo.with(Option::is_none),
                    move || {
                        wp::alert().info().child(wp::alert_description(move || {
                            mount_mode_description(selected_ro_memo.get(), store.lang.get())
                        }))
                    },
                ))
                .child(when(
                    move || unsupported_reason_memo.with(Option::is_some),
                    move || {
                        wp::alert()
                            .danger()
                            .child(wp::alert_title(move || {
                                store
                                    .lang
                                    .get()
                                    .pick("暂不支持挂载此格式", "Unsupported Disk Format")
                            }))
                            .child(wp::alert_description(move || {
                                let lang = store.lang.get();
                                unsupported_reason_memo
                                    .get()
                                    .map(|r| i18n::localize_backend_text(lang, &r))
                                    .unwrap_or_default()
                            }))
                    },
                ))
                .child(when(
                    move || readonly_lock_memo.with(Option::is_some),
                    move || {
                        wp::alert()
                            .warning()
                            .child(wp::alert_description(move || {
                                readonly_lock_memo.get().unwrap_or_default()
                            }))
                    },
                ))
                .child(when(
                    move || access_denied_memo.get(),
                    move || {
                        #[cfg(target_os = "windows")]
                        const SERVICE_CMD: &str = "sc start AnyMacFS";
                        #[cfg(not(target_os = "windows"))]
                        const SERVICE_CMD: &str = "sudo systemctl start anymacfs-daemon";

                        let alert = wp::alert()
                            .warning()
                            .child(wp::alert_description(move || {
                                let lang = store.lang.get();
                                let p = disk_memo
                                    .with(|d| d.as_ref().map(|x| x.path.clone()))
                                    .unwrap_or_default();
                                let base = i18n::access_denied_desc(lang, &p);
                                #[cfg(target_os = "windows")]
                                let hint = lang.pick(
                                    "请使用安装包注册服务，或在管理员终端执行 `sc start AnyMacFS`。",
                                    "Install via the setup installer, or run `sc start AnyMacFS` in an elevated terminal.",
                                );
                                #[cfg(not(target_os = "windows"))]
                                let hint = lang.pick(
                                    "请安装系统发行包，或在终端执行 `sudo systemctl start anymacfs-daemon`。",
                                    "Install the system package, or run `sudo systemctl start anymacfs-daemon`.",
                                );
                                format!("{base} {hint}")
                            }));

                        let actions = wp::alert_action()
                            .child(when(
                                move || store.is_direct_backend(),
                                move || {
                                    wp::button(move || {
                                        let lang = store.lang.get();
                                        if store.reconnecting_daemon.get() {
                                            lang.pick("正在重连...", "Reconnecting...")
                                        } else {
                                            lang.pick("重连后台服务", "Reconnect Service")
                                        }
                                    })
                                    .primary()
                                    .small()
                                    .disabled(move || store.reconnecting_daemon.get())
                                    .on_press(move || store.reconnect_daemon())
                                },
                            ))
                            .child(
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
                                    store.copy_text(SERVICE_CMD, label)
                                }),
                            );

                        alert.child(actions)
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
                        wp::alert().info().child(wp::alert_description(move || {
                            let lang = store.lang.get();
                            let disk_path =
                                disk_memo.with(|d| d.as_ref().map(|x| x.path.clone()));
                            let mount_point = store.status.with(|s| s.mount_point.clone());
                            match detect_host_os_for_ui(disk_path.as_deref(), &mount_point) {
                                DetectedHostOs::Windows => lang.pick(
                                    "检测到该硬盘的其他非 Mac 分区当前已由 Windows 系统挂载；挂载前将提示您确认安全卸载这些冲突分区后再接入。",
                                    "Other non-Mac partitions on this drive are currently mounted by Windows. You will be asked to safely unmount them before connecting.",
                                ),
                                DetectedHostOs::Linux => lang.pick(
                                    "检测到该硬盘的其他非 Mac 分区当前已由 Linux 系统挂载；挂载前将提示您确认安全卸载这些冲突分区后再接入。",
                                    "Other non-Mac partitions on this drive are currently mounted by Linux. You will be asked to safely unmount them before connecting.",
                                ),
                                DetectedHostOs::Generic => lang.pick(
                                    "检测到该硬盘的其他非 Mac 分区当前已由宿主机系统挂载；挂载前将提示您确认安全卸载这些冲突分区后再接入。",
                                    "Other non-Mac partitions on this drive are currently mounted by the host system. You will be asked to safely unmount them before connecting.",
                                ),
                            }
                        }))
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
                        wp::alert()
                            .danger()
                            .child(wp::alert_description(move || {
                                let lang = store.lang.get();
                                disk_memo.with(|opt| match opt.as_ref() {
                                    Some(x) if x.is_system_disk => lang
                                        .pick(
                                            "此磁盘为系统内置磁盘，默认已锁定以防误操作。",
                                            "This is an internal system disk and is locked by default for safety.",
                                        )
                                        .to_owned(),
                                    Some(x) if x.mounted_on_host => {
                                        let mount_point =
                                            store.status.with(|s| s.mount_point.clone());
                                        match detect_host_os_for_ui(Some(&x.path), &mount_point) {
                                            DetectedHostOs::Windows => lang
                                                .pick(
                                                    "此磁盘不含 Apple (APFS/HFS+) 分区且已由 Windows 系统挂载，默认已锁定以防误操作。",
                                                    "This disk has no Apple (APFS/HFS+) partitions and is mounted by Windows. It is locked by default for safety.",
                                                )
                                                .to_owned(),
                                            DetectedHostOs::Linux => lang
                                                .pick(
                                                    "此磁盘不含 Apple (APFS/HFS+) 分区且已由 Linux 系统挂载，默认已锁定以防误操作。",
                                                    "This disk has no Apple (APFS/HFS+) partitions and is mounted by Linux. It is locked by default for safety.",
                                                )
                                                .to_owned(),
                                            DetectedHostOs::Generic => lang
                                                .pick(
                                                    "此磁盘不含 Apple (APFS/HFS+) 分区且已由宿主机系统挂载，默认已锁定以防误操作。",
                                                    "This disk has no Apple (APFS/HFS+) partitions and is mounted by the host system. It is locked by default for safety.",
                                                )
                                                .to_owned(),
                                        }
                                    }
                                    _ => lang
                                        .pick(
                                            "此磁盘未检测到 Apple (APFS/HFS+) 分区，默认已锁定以防误操作。",
                                            "No Apple (APFS/HFS+) partitions detected on this disk. It is locked by default for safety.",
                                        )
                                        .to_owned(),
                                })
                            }))
                            .child(wp::alert_action().child(crate::views::compact_toggle(
                                move || store.lang.get().pick("解除保护锁", "Unlock Protection"),
                                move || {
                                    disk_memo.with(|d| {
                                        d.as_ref()
                                            .is_some_and(|x| store.is_system_disk_unlocked(&x.path))
                                    })
                                },
                                false,
                                move || store.lang.get().pick("已解锁", "Unlocked"),
                                move || store.lang.get().pick("已锁定", "Locked"),
                                move |v| {
                                    if let Some(d) = disk_memo.get_untracked() {
                                        store.set_system_disk_unlocked(d.path, v);
                                    }
                                },
                            )))
                    },
                ))
                .child(
                    wp::table()
                        .accessibility_label(move || {
                            Some(SharedString::from(
                                store.lang.get().pick("磁盘分区表", "Disk partitions"),
                            ))
                        })
                        .child(
                            wp::table_header().child(
                                wp::table_row()
                                    .child(wp::table_head().title(move || {
                                        Some(SharedString::from(
                                            store.lang.get().pick("分区名称", "Partition"),
                                        ))
                                    }))
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store
                                                        .lang
                                                        .get()
                                                        .pick("文件系统", "Filesystem"),
                                                ))
                                            })
                                            .width(Some(100.0)),
                                    )
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store.lang.get().pick("容量", "Size"),
                                                ))
                                            })
                                            .width(Some(124.0))
                                            .numeric(true)
                                            .pr(px(tokens::SPACE_4)),
                                    )
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store.lang.get().pick("加密", "Encrypted"),
                                                ))
                                            })
                                            .width(Some(96.0)),
                                    )
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store.lang.get().pick("读写状态", "Access"),
                                                ))
                                            })
                                            .width(Some(132.0)),
                                    ),
                            ),
                        )
                        .child(
                            wp::table_body()
                                .child(when(
                                    move || partitions_memo.with(Vec::is_empty),
                                    move || {
                                        view().p(px(tokens::SPACE_4)).child(wp::caption(move || {
                                            store.lang.get().pick(
                                                "未读取到分区表信息。",
                                                "No partition table information available.",
                                            )
                                        }))
                                    },
                                ))
                                .child(each(
                                    move || partitions_memo.get(),
                                    |p: &HostPartitionInfo| {
                                        format!("{}:{}", p.index, p.start_lba)
                                    },
                                    move |part_sig, _| {
                                        wp::table_row()
                                            .child(wp::table_cell().text(move || {
                                                let lang = store.lang.get();
                                                let p = part_sig.get();
                                                Some(SharedString::from(
                                                    if p.name.trim().is_empty() {
                                                        if lang.is_zh() {
                                                            format!("分区 {}", p.index)
                                                        } else {
                                                            format!("Partition {}", p.index)
                                                        }
                                                    } else {
                                                        p.name
                                                    },
                                                ))
                                            }))
                                            .child(
                                                wp::table_cell()
                                                    .width(Some(100.0))
                                                    .text(move || {
                                                        let lang = store.lang.get();
                                                        let p = part_sig.get();
                                                        let fs = p.fs_type.trim();
                                                        Some(SharedString::from(if fs.is_empty() {
                                                            lang.pick("未知", "Unknown").to_owned()
                                                        } else if fs == "未探测" {
                                                            lang.pick("未探测", "Unprobed")
                                                                .to_owned()
                                                        } else {
                                                            format_volume_fs_badge(fs)
                                                        }))
                                                    }),
                                            )
                                            .child(
                                                wp::table_cell()
                                                    .width(Some(124.0))
                                                    .numeric(true)
                                                    .pr(px(tokens::SPACE_4))
                                                    .text(move || {
                                                        Some(SharedString::from(
                                                            format_disk_size_decimal(
                                                                part_sig.get().size_bytes,
                                                            ),
                                                        ))
                                                    }),
                                            )
                                            .child(
                                                wp::table_cell()
                                                    .width(Some(96.0))
                                                    .child(when(
                                                        move || part_sig.get().encrypted,
                                                        move || {
                                                            wp::badge(move || {
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("已加密", "Encrypted")
                                                            })
                                                            .preserve_case(true)
                                                            .variant(BadgeVariant::Warning)
                                                        },
                                                    ))
                                                    .child(when(
                                                        move || !part_sig.get().encrypted,
                                                        || wp::caption("-"),
                                                    )),
                                            )
                                            .child(
                                                wp::table_cell()
                                                    .width(Some(132.0))
                                                    .child(when(
                                                        move || {
                                                            is_host_partition_non_mountable(
                                                                &part_sig.get(),
                                                            )
                                                        },
                                                        || wp::caption("-"),
                                                    ))
                                                    .child(when(
                                                        move || {
                                                            !is_host_partition_non_mountable(
                                                                &part_sig.get(),
                                                            )
                                                        },
                                                        move || {
                                                            view()
                                                                .flex_col()
                                                                .items_start()
                                                                .gap(px(2.0))
                                                                .child(volume_access_toggle(
                                                                    store,
                                                                    move || {
                                                                        let lang = store.lang.get();
                                                                        let p = part_sig.get();
                                                                        let name = if p.name.trim().is_empty() {
                                                                            if lang.is_zh() {
                                                                                format!("分区 {}", p.index)
                                                                            } else {
                                                                                format!("Partition {}", p.index)
                                                                            }
                                                                        } else {
                                                                            p.name
                                                                        };
                                                                        volume_access_a11y_label(lang, &name)
                                                                    },
                                                                    move || {
                                                                        let p = part_sig.get();
                                                                        disk_memo.with(|d| match d.as_ref() {
                                                                            Some(disk) => {
                                                                                !store.is_partition_ro_effective(
                                                                                    disk,
                                                                                    &p,
                                                                                )
                                                                            }
                                                                            None => false,
                                                                        })
                                                                    },
                                                                    move || {
                                                                        let p = part_sig.get();
                                                                        selected_ro_memo.get()
                                                                            || has_unsupported_memo.get()
                                                                            || is_host_partition_format_forced_ro(
                                                                                &p.fs_type,
                                                                            )
                                                                            || disk_memo.with(|d| {
                                                                                d.as_ref().is_some_and(
                                                                                    |x| {
                                                                                        x.read_only
                                                                                            || x.format_read_only
                                                                                    },
                                                                                )
                                                                            })
                                                                    },
                                                                    move |writable| {
                                                                        if let Some(d) =
                                                                            disk_memo.get_untracked()
                                                                        {
                                                                            let p = part_sig
                                                                                .get_untracked();
                                                                            store.set_partition_ro_pref(
                                                                                d.path,
                                                                                p.index,
                                                                                !writable,
                                                                            );
                                                                        }
                                                                    },
                                                                ))
                                                                .child(when(
                                                                    move || {
                                                                        let p = part_sig.get();
                                                                        let lang = store.lang.get();
                                                                        let sel_ro = selected_ro_memo.get();
                                                                        let unsup = has_unsupported_memo.get();
                                                                        disk_memo.with(|d| {
                                                                            host_partition_ro_lock_reason(
                                                                                d.as_ref(),
                                                                                &p,
                                                                                sel_ro,
                                                                                unsup,
                                                                                lang,
                                                                            )
                                                                            .is_some()
                                                                        })
                                                                    },
                                                                    move || {
                                                                        text(move || {
                                                                            let p = part_sig.get();
                                                                            let lang = store.lang.get();
                                                                            let sel_ro = selected_ro_memo.get();
                                                                            let unsup = has_unsupported_memo.get();
                                                                            disk_memo
                                                                                .with(|d| {
                                                                                    host_partition_ro_lock_reason(
                                                                                        d.as_ref(),
                                                                                        &p,
                                                                                        sel_ro,
                                                                                        unsup,
                                                                                        lang,
                                                                                    )
                                                                                })
                                                                                .unwrap_or_default()
                                                                        })
                                                                        .text_size(px(10.0))
                                                                        .text_color(move || tokens::subtle())
                                                                        .number_of_lines(1)
                                                                    },
                                                                ))
                                                        },
                                                    )),
                                            )
                                    },
                                )),
                        ),
                )
                .child(when(
                    move || {
                        disk_memo.with(|d| d.as_ref().is_some_and(is_physical_host_disk))
                    },
                    move || {
                        let target_memo = computed(move || {
                            disk_memo
                                .with(|d| d.as_ref().map(|x| x.path.trim().to_owned()))
                                .unwrap_or_default()
                        });
                        disk_health_card(store, target_memo)
                    },
                )),
        )
        .into_element()
}

fn is_physical_host_disk(disk: &HostDiskInfo) -> bool {
    let k = disk.kind.trim().to_ascii_lowercase();
    if k == "block_device" || k == "block" {
        return !is_image_target(&disk.path);
    }
    if k.contains("image") {
        return false;
    }
    !disk.path.trim().is_empty() && !is_image_target(&disk.path)
}

fn is_fsck_supported_volume(vol: &MountedVolumeStatus) -> bool {
    matches!(
        vol.fs_type.trim().to_ascii_lowercase().as_str(),
        "apfs" | "hfs" | "hfs+" | "hfsplus" | "hfsx"
    )
}

fn fsck_first_aid_card(
    store: AppStore,
    entry_memo: Memo<Option<MountedDiskEntry>>,
    vol_memo: Memo<Option<MountedVolumeStatus>>,
) -> AnyElement {
    let show_card = computed(move || {
        vol_memo.with(|opt| opt.as_ref().is_some_and(is_fsck_supported_volume))
    });

    when(show_card, move || {
        let log_expanded_key = signal(Option::<String>::None);

        let key_memo = computed(move || {
            let mid = entry_memo
                .with(|e| e.as_ref().map(|x| x.mount_id.clone()))
                .unwrap_or_default();
            let dev = vol_memo
                .with(|v| v.as_ref().map(|x| x.dev.clone()))
                .unwrap_or_default();
            crate::state::fsck_volume_key(&mid, &dev)
        });

        let log_expanded = computed(move || {
            let cur = key_memo.get();
            log_expanded_key.with(|k| k.as_deref() == Some(cur.as_str()))
        });

        let busy_memo = computed(move || {
            let k = key_memo.get();
            store.fsck_busy.with(|s| s.contains(&k))
        });

        let result_memo = computed(move || {
            let k = key_memo.get();
            store.fsck_results.with(|m| m.get(&k).cloned())
        });

        let has_output_memo = computed(move || {
            result_memo.with(|opt| opt.as_ref().is_some_and(|r| !r.output.trim().is_empty()))
        });

        let is_native_memo = computed(move || {
            entry_memo.with(|e| {
                e.as_ref()
                    .is_some_and(|x| is_native_engine(x.engine.as_deref()))
            })
        });

        let has_snapshot_memo = computed(move || {
            entry_memo.with(|e| e.as_ref().is_some_and(|x| x.active_snapshot.is_some()))
        });

        let is_ro_memo = computed(move || {
            let entry_ro = entry_memo.with(|e| e.as_ref().is_some_and(|x| x.read_only));
            let vol_ro = vol_memo.with(|v| v.as_ref().is_some_and(|x| x.read_only));
            entry_ro || vol_ro
        });

        let can_verify_memo = computed(move || !is_native_memo.get() && !busy_memo.get());
        let can_repair_memo = computed(move || {
            !is_native_memo.get()
                && !has_snapshot_memo.get()
                && !is_ro_memo.get()
                && !busy_memo.get()
        });

        let hint_memo = computed(move || {
            let lang = store.lang.get();
            if is_native_memo.get() {
                Some(
                    lang.pick(
                        "当前为原生只读模式：体检与修复需 macOS 虚拟机模式（原版 macOS 驱动）。",
                        "Native read-only driver active: First Aid requires macOS VM mode.",
                    )
                    .to_owned(),
                )
            } else if has_snapshot_memo.get() {
                Some(
                    lang.pick(
                        "快照只读模式下仅支持在线体检，不支持离线修复。",
                        "Snapshot read-only mode supports online verify only; offline repair is disabled.",
                    )
                    .to_owned(),
                )
            } else if is_ro_memo.get() {
                Some(
                    lang.pick(
                        "当前卷为只读状态：可执行在线体检，离线修复需以读写模式挂载。",
                        "Volume is read-only: online verify is available; offline repair requires read-write mount.",
                    )
                    .to_owned(),
                )
            } else {
                None
            }
        });

        wp::surface()
            .level(wp::SurfaceLevel::Surface)
            .bordered(true)
            .w_full()
            .child(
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
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(tokens::SPACE_2))
                                    .child(
                                        text(move || {
                                            store
                                                .lang
                                                .get()
                                                .pick("文件系统体检与修复", "Filesystem First Aid")
                                        })
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(when(
                                        move || {
                                            vol_memo.with(|v| {
                                                v.as_ref().is_some_and(|x| !x.name.trim().is_empty())
                                            })
                                        },
                                        move || {
                                            wp::badge(move || {
                                                vol_memo
                                                    .with(|v| {
                                                        v.as_ref().map(|x| {
                                                            format!(
                                                                "{} · {}",
                                                                x.name,
                                                                format_volume_fs_badge(&x.fs_type)
                                                            )
                                                        })
                                                    })
                                                    .unwrap_or_default()
                                            })
                                            .preserve_case(true)
                                            .variant(BadgeVariant::Default)
                                        },
                                    ))
                                    .child(when(
                                        move || busy_memo.get(),
                                        move || {
                                            wp::badge(move || {
                                                store.lang.get().pick("执行中...", "Running...")
                                            })
                                            .preserve_case(true)
                                            .variant(BadgeVariant::Info)
                                        },
                                    ))
                                    .child(when(
                                        move || !busy_memo.get() && result_memo.with(Option::is_some),
                                        move || {
                                            wp::badge(move || {
                                                let lang = store.lang.get();
                                                result_memo
                                                    .with(|opt| {
                                                        opt.as_ref().map(|r| {
                                                            i18n::fsck_status_label(
                                                                lang, r.clean, r.repaired,
                                                            )
                                                        })
                                                    })
                                                    .unwrap_or_default()
                                            })
                                            .preserve_case(true)
                                            .variant(move || {
                                                result_memo
                                                    .with(|opt| {
                                                        opt.as_ref().map(|r| {
                                                            if r.repaired || r.clean {
                                                                BadgeVariant::Success
                                                            } else {
                                                                BadgeVariant::Danger
                                                            }
                                                        })
                                                    })
                                                    .unwrap_or(BadgeVariant::Default)
                                            })
                                        },
                                    )),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(tokens::SPACE_2))
                                    .child(
                                        wp::button(move || {
                                            let lang = store.lang.get();
                                            if busy_memo.get() {
                                                lang.pick("正在体检...", "Verifying...")
                                            } else {
                                                lang.pick("在线体检（只读）", "Verify Online (RO)")
                                            }
                                        })
                                        .secondary()
                                        .small()
                                        .disabled(move || !can_verify_memo.get())
                                        .on_press(move || {
                                            let Some(entry) = entry_memo.get_untracked() else {
                                                return;
                                            };
                                            let Some(vol) = vol_memo.get_untracked() else {
                                                return;
                                            };
                                            store.run_volume_fsck(
                                                entry.mount_id,
                                                vol.dev,
                                                false,
                                                false,
                                            );
                                        }),
                                    )
                                    .child(
                                        wp::button(move || {
                                            let lang = store.lang.get();
                                            if busy_memo.get() {
                                                lang.pick("正在修复...", "Repairing...")
                                            } else {
                                                lang.pick("离线修复", "Offline Repair")
                                            }
                                        })
                                        .danger()
                                        .small()
                                        .disabled(move || !can_repair_memo.get())
                                        .on_press(move || {
                                            let Some(entry) = entry_memo.get_untracked() else {
                                                return;
                                            };
                                            let Some(vol) = vol_memo.get_untracked() else {
                                                return;
                                            };
                                            let vname = if vol.name.trim().is_empty() {
                                                vol.dev.clone()
                                            } else {
                                                vol.name.clone()
                                            };
                                            store.request_fsck_repair(
                                                entry.mount_id,
                                                vol.dev,
                                                vname,
                                                entry.display_name,
                                            );
                                        }),
                                    ),
                            ),
                    )
                    .child(when(
                        move || hint_memo.with(Option::is_some),
                        move || {
                            wp::caption(move || hint_memo.get().unwrap_or_default())
                        },
                    ))
                    .child(when(
                        move || result_memo.with(Option::is_some),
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
                                        .justify_between()
                                        .gap(px(tokens::SPACE_2))
                                        .child(
                                            view()
                                                .flex_col()
                                                .gap(px(2.0))
                                                .child(
                                                    text(move || {
                                                        let lang = store.lang.get();
                                                        result_memo
                                                            .with(|opt| {
                                                                opt.as_ref().map(|r| {
                                                                    i18n::localize_backend_text(
                                                                        lang, &r.summary,
                                                                    )
                                                                })
                                                            })
                                                            .unwrap_or_default()
                                                    })
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::MEDIUM),
                                                )
                                                .child(wp::caption(move || {
                                                    let lang = store.lang.get();
                                                    result_memo
                                                        .with(|opt| {
                                                            opt.as_ref().map(|r| {
                                                                i18n::fsck_meta_summary(
                                                                    lang,
                                                                    &r.mode,
                                                                    r.duration_ms,
                                                                    r.remounted,
                                                                )
                                                            })
                                                        })
                                                        .unwrap_or_default()
                                                })),
                                        )
                                        .child(when(
                                            move || has_output_memo.get(),
                                            move || {
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(tokens::SPACE_2))
                                                    .child(
                                                        wp::button(move || {
                                                            let lang = store.lang.get();
                                                            if log_expanded.get() {
                                                                lang.pick("收起日志", "Hide Log")
                                                            } else {
                                                                lang.pick("展开日志", "Show Log")
                                                            }
                                                        })
                                                        .accessibility_label(move || {
                                                            let lang = store.lang.get();
                                                            Some(SharedString::from(
                                                                if log_expanded.get() {
                                                                    lang.pick(
                                                                        "收起日志",
                                                                        "Hide Log",
                                                                    )
                                                                } else {
                                                                    lang.pick(
                                                                        "展开日志",
                                                                        "Show Log",
                                                                    )
                                                                },
                                                            ))
                                                        })
                                                        .secondary()
                                                        .small()
                                                        .on_press(move || {
                                                            if log_expanded.get_untracked() {
                                                                log_expanded_key.set(None);
                                                            } else {
                                                                log_expanded_key.set(Some(
                                                                    key_memo.get_untracked(),
                                                                ));
                                                            }
                                                        }),
                                                    )
                                                    .child(
                                                        wp::button(move || {
                                                            store
                                                                .lang
                                                                .get()
                                                                .pick("复制日志", "Copy Log")
                                                        })
                                                        .accessibility_label(move || {
                                                            Some(SharedString::from(
                                                                store
                                                                    .lang
                                                                    .get()
                                                                    .pick("复制日志", "Copy Log"),
                                                            ))
                                                        })
                                                        .secondary()
                                                        .small()
                                                        .on_press(move || {
                                                            if let Some(res) =
                                                                result_memo.get_untracked()
                                                            {
                                                                let label = store
                                                                    .lang
                                                                    .get_untracked()
                                                                    .pick("fsck 日志", "fsck log");
                                                                store.copy_text(res.output, label);
                                                            }
                                                        }),
                                                    )
                                            },
                                        )),
                                )
                                .child(when(
                                    move || {
                                        result_memo.with(|opt| {
                                            opt.as_ref().is_some_and(|r| {
                                                r.warning
                                                    .as_deref()
                                                    .is_some_and(|w| !w.trim().is_empty())
                                            })
                                        })
                                    },
                                    move || {
                                        wp::caption(move || {
                                            let lang = store.lang.get();
                                            result_memo
                                                .with(|opt| {
                                                    opt.as_ref()
                                                        .and_then(|r| r.warning.as_deref())
                                                        .map(|w| i18n::localize_backend_text(lang, w))
                                                })
                                                .unwrap_or_default()
                                        })
                                    },
                                ))
                                .child(when(
                                    move || log_expanded.get() && has_output_memo.get(),
                                    move || {
                                        scroll()
                                            .w_full()
                                            .h(px(260.0))
                                            .scrollbar(true)
                                            .bg(move || tokens::background())
                                            .border_1()
                                            .border_color(move || tokens::border())
                                            .py(px(8.0))
                                            .px(px(tokens::SPACE_3))
                                            .child(
                                                text(move || {
                                                    result_memo
                                                        .with(|opt| {
                                                            opt.as_ref().map(|r| r.output.clone())
                                                        })
                                                        .unwrap_or_default()
                                                })
                                                .font_family(tokens::font_mono())
                                                .text_size(px(12.0))
                                                .line_height(px(18.0))
                                                .text_color(move || tokens::foreground()),
                                            )
                                    },
                                ))
                        },
                    )),
            )
    })
    .into_element()
}

fn disk_health_badge_variant(status: &str) -> BadgeVariant {
    match status.trim().to_ascii_lowercase().as_str() {
        "healthy" => BadgeVariant::Success,
        "warning" | "standby" | "permission_denied" => BadgeVariant::Warning,
        "critical" => BadgeVariant::Danger,
        _ => BadgeVariant::Default,
    }
}

fn disk_health_has_any_metric(h: &DiskHealthInfo) -> bool {
    h.temperature_c.is_some()
        || h.percentage_used.is_some()
        || h.available_spare.is_some()
        || h.power_on_hours.is_some()
        || h.power_cycle_count.is_some()
        || h.data_read_bytes.is_some()
        || h.data_written_bytes.is_some()
        || h.media_errors.is_some()
        || h.reallocated_sectors.is_some()
        || h.pending_sectors.is_some()
        || h.interface_type.is_some()
        || h.media_type.is_some()
        || h.serial.is_some()
        || h.firmware.is_some()
}

fn disk_health_card(store: AppStore, device_memo: Memo<String>) -> AnyElement {
    effect(move || {
        let dev = device_memo.get();
        if !dev.trim().is_empty() && !is_image_target(&dev) {
            store.fetch_disk_health(dev, false);
        }
    });

    let health_memo = computed(move || {
        let dev = device_memo.get();
        store.disk_health_map.with(|m| m.get(&dev).cloned())
    });
    let loading_memo = computed(move || {
        let dev = device_memo.get();
        store.disk_health_loading.with(|s| s.contains(&dev))
    });
    let show_metrics_memo = computed(move || {
        health_memo.with(|opt| {
            opt.as_ref().is_some_and(|h| {
                matches!(h.status.as_str(), "healthy" | "warning" | "critical")
                    || disk_health_has_any_metric(h)
            })
        })
    });

    wp::surface()
        .level(wp::SurfaceLevel::Surface)
        .bordered(true)
        .w_full()
        .child(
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
                                .flex_wrap()
                                .items_center()
                                .gap(px(tokens::SPACE_2))
                                .child(
                                    text(move || {
                                        store
                                            .lang
                                            .get()
                                            .pick("磁盘健康 / SMART", "Disk Health / SMART")
                                    })
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(when(
                                    move || health_memo.with(Option::is_some),
                                    move || {
                                        wp::badge(move || {
                                            let lang = store.lang.get();
                                            health_memo
                                                .with(|opt| {
                                                    opt.as_ref().map(|h| {
                                                        i18n::disk_health_status_label(
                                                            lang, &h.status,
                                                        )
                                                    })
                                                })
                                                .unwrap_or_default()
                                        })
                                        .preserve_case(true)
                                        .variant(move || {
                                            health_memo
                                                .with(|opt| {
                                                    opt.as_ref().map(|h| {
                                                        disk_health_badge_variant(&h.status)
                                                    })
                                                })
                                                .unwrap_or(BadgeVariant::Default)
                                        })
                                    },
                                ))
                                .child(when(
                                    move || {
                                        let lang = store.lang.get();
                                        health_memo.with(|opt| {
                                            opt.as_ref()
                                                .and_then(|h| {
                                                    i18n::disk_health_source_label(lang, &h.source)
                                                })
                                                .is_some()
                                        })
                                    },
                                    move || {
                                        wp::badge(move || {
                                            let lang = store.lang.get();
                                            health_memo
                                                .with(|opt| {
                                                    opt.as_ref().and_then(|h| {
                                                        i18n::disk_health_source_label(
                                                            lang, &h.source,
                                                        )
                                                    })
                                                })
                                                .unwrap_or_default()
                                        })
                                        .preserve_case(true)
                                        .variant(BadgeVariant::Default)
                                    },
                                )),
                        )
                        .child(
                            wp::button(move || {
                                let lang = store.lang.get();
                                if loading_memo.get() {
                                    lang.pick("检测中...", "Checking...")
                                } else {
                                    lang.pick("刷新", "Refresh")
                                }
                            })
                            .accessibility_label(move || {
                                Some(SharedString::from(
                                    store
                                        .lang
                                        .get()
                                        .pick("刷新磁盘健康状态", "Refresh disk health"),
                                ))
                            })
                            .secondary()
                            .small()
                            .disabled(move || loading_memo.get())
                            .on_press(move || {
                                let dev = device_memo.get_untracked();
                                if !dev.trim().is_empty() {
                                    store.fetch_disk_health(dev, true);
                                }
                            }),
                        ),
                )
                .child(when(
                    move || loading_memo.get() && health_memo.with(Option::is_none),
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(tokens::SPACE_2))
                            .child(wp::spinner().active(true).size(16.0))
                            .child(wp::caption(move || {
                                store.lang.get().pick(
                                    "正在读取磁盘 SMART 健康信息...",
                                    "Reading disk SMART health telemetry...",
                                )
                            }))
                    },
                ))
                .child(when(
                    move || {
                        health_memo.with(|opt| {
                            opt.as_ref().is_some_and(|h| {
                                h.message
                                    .as_deref()
                                    .is_some_and(|m| !m.trim().is_empty())
                                    || matches!(
                                        h.status.as_str(),
                                        "unsupported" | "permission_denied" | "standby"
                                    )
                            })
                        })
                    },
                    move || {
                        wp::caption(move || {
                            let lang = store.lang.get();
                            health_memo
                                .with(|opt| {
                                    opt.as_ref().map(|h| {
                                        if let Some(ref msg) = h.message {
                                            if !msg.trim().is_empty() {
                                                return i18n::localize_backend_text(lang, msg);
                                            }
                                        }
                                        match h.status.as_str() {
                                            "permission_denied" => lang
                                                .pick(
                                                    "读取 SMART 健康信息需要特权后台服务或管理员权限。",
                                                    "Background service or administrator privileges are required to read SMART health.",
                                                )
                                                .to_owned(),
                                            "standby" => lang
                                                .pick(
                                                    "磁盘当前处于休眠/待机状态，已跳过唤醒以保护磁盘。",
                                                    "Drive is in standby mode; wake skipped to protect the drive.",
                                                )
                                                .to_owned(),
                                            _ => lang
                                                .pick(
                                                    "当前设备暂不支持 SMART 健康信息查询。",
                                                    "SMART health telemetry is not supported on this device.",
                                                )
                                                .to_owned(),
                                        }
                                    })
                                })
                                .unwrap_or_default()
                        })
                    },
                ))
                .child(when(
                    move || show_metrics_memo.get(),
                    move || {
                        view()
                            .w_full()
                            .flex_col()
                            .gap(px(tokens::SPACE_3))
                            .child(info_grid_row(
                                info_grid_cell(
                                    move || store.lang.get().pick("当前温度", "Temperature"),
                                    move || {
                                        health_memo
                                            .with(|opt| {
                                                opt.as_ref()
                                                    .and_then(|h| h.temperature_c)
                                                    .map(|t| format!("{t} °C"))
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                ),
                                Some(
                                    view()
                                        .flex_1()
                                        .min_w(px(160.0))
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(wp::caption(move || {
                                            store
                                                .lang
                                                .get()
                                                .pick("剩余寿命 / 磨损", "Life Remaining / Wear")
                                        }))
                                        .child(
                                            text(move || {
                                                let lang = store.lang.get();
                                                health_memo
                                                    .with(|opt| {
                                                        opt.as_ref()
                                                            .and_then(|h| h.percentage_used)
                                                            .map(|used| {
                                                                i18n::disk_health_wear_summary(
                                                                    lang, used,
                                                                )
                                                            })
                                                    })
                                                    .unwrap_or_else(|| "-".to_owned())
                                            })
                                            .text_size(px(tokens::TYPE_CAPTION))
                                            .font_family(tokens::font_mono())
                                            .text_color(move || tokens::foreground())
                                            .number_of_lines(1),
                                        )
                                        .child(when(
                                            move || {
                                                health_memo.with(|opt| {
                                                    opt.as_ref()
                                                        .and_then(|h| h.percentage_used)
                                                        .is_some()
                                                })
                                            },
                                            move || {
                                                let remain_pct = computed(move || {
                                                    health_memo
                                                        .with(|opt| {
                                                            opt.as_ref()
                                                                .and_then(|h| h.percentage_used)
                                                                .map(|used| {
                                                                    100u8.saturating_sub(
                                                                        used.min(100),
                                                                    )
                                                                        as f32
                                                                })
                                                        })
                                                        .unwrap_or(0.0)
                                                });
                                                wp::progress(0.0).value(move || remain_pct.get())
                                            },
                                        ))
                                        .into_element(),
                                ),
                            ))
                            .child(info_grid_row(
                                info_grid_cell(
                                    move || store.lang.get().pick("通电时长", "Power-On Hours"),
                                    move || {
                                        let lang = store.lang.get();
                                        health_memo
                                            .with(|opt| {
                                                opt.as_ref()
                                                    .and_then(|h| h.power_on_hours)
                                                    .map(|hrs| {
                                                        i18n::format_power_on_hours(lang, hrs)
                                                    })
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                ),
                                Some(info_grid_cell(
                                    move || store.lang.get().pick("通电次数", "Power Cycles"),
                                    move || {
                                        let lang = store.lang.get();
                                        health_memo
                                            .with(|opt| {
                                                opt.as_ref()
                                                    .and_then(|h| h.power_cycle_count)
                                                    .map(|c| i18n::format_power_cycles(lang, c))
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                )),
                            ))
                            .child(info_grid_row(
                                info_grid_cell(
                                    move || {
                                        store
                                            .lang
                                            .get()
                                            .pick("累计读取 / 写入", "Total Read / Written")
                                    },
                                    move || {
                                        health_memo
                                            .with(|opt| {
                                                let h = opt.as_ref()?;
                                                if h.data_read_bytes.is_none()
                                                    && h.data_written_bytes.is_none()
                                                {
                                                    return None;
                                                }
                                                let r = h
                                                    .data_read_bytes
                                                    .map(format_bytes)
                                                    .unwrap_or_else(|| "-".to_owned());
                                                let w = h
                                                    .data_written_bytes
                                                    .map(format_bytes)
                                                    .unwrap_or_else(|| "-".to_owned());
                                                Some(format!("{r} / {w}"))
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                ),
                                Some(info_grid_cell(
                                    move || {
                                        store.lang.get().pick(
                                            "媒体错误 / 重映射扇区",
                                            "Media Errors / Reallocated",
                                        )
                                    },
                                    move || {
                                        let lang = store.lang.get();
                                        health_memo
                                            .with(|opt| {
                                                let h = opt.as_ref()?;
                                                let mut parts = Vec::new();
                                                if let Some(m) = h.media_errors {
                                                    parts.push(if lang.is_zh() {
                                                        format!("错误 {m}")
                                                    } else {
                                                        format!("Errors {m}")
                                                    });
                                                }
                                                if let Some(r) = h.reallocated_sectors {
                                                    parts.push(if lang.is_zh() {
                                                        format!("重映射 {r}")
                                                    } else {
                                                        format!("Realloc {r}")
                                                    });
                                                }
                                                if let Some(p) = h.pending_sectors {
                                                    parts.push(if lang.is_zh() {
                                                        format!("待重映射 {p}")
                                                    } else {
                                                        format!("Pending {p}")
                                                    });
                                                }
                                                if let Some(s) = h.available_spare {
                                                    parts.push(if lang.is_zh() {
                                                        format!("备用 {s}%")
                                                    } else {
                                                        format!("Spare {s}%")
                                                    });
                                                }
                                                if parts.is_empty() {
                                                    None
                                                } else {
                                                    Some(parts.join(" · "))
                                                }
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                )),
                            ))
                            .child(info_grid_row(
                                info_grid_cell(
                                    move || store.lang.get().pick("接口 & 介质", "Interface & Media"),
                                    move || {
                                        health_memo
                                            .with(|opt| {
                                                let h = opt.as_ref()?;
                                                let mut parts = Vec::new();
                                                if let Some(ref i) = h.interface_type {
                                                    if !i.trim().is_empty() {
                                                        parts.push(i.trim().to_owned());
                                                    }
                                                }
                                                if let Some(ref m) = h.media_type {
                                                    if !m.trim().is_empty() {
                                                        parts.push(m.trim().to_owned());
                                                    }
                                                }
                                                if parts.is_empty() {
                                                    None
                                                } else {
                                                    Some(parts.join(" "))
                                                }
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                ),
                                Some(info_grid_cell(
                                    move || store.lang.get().pick("序列号 & 固件", "Serial & Firmware"),
                                    move || {
                                        health_memo
                                            .with(|opt| {
                                                let h = opt.as_ref()?;
                                                let mut parts = Vec::new();
                                                if let Some(ref s) = h.serial {
                                                    if !s.trim().is_empty() {
                                                        parts.push(s.trim().to_owned());
                                                    }
                                                }
                                                if let Some(ref f) = h.firmware {
                                                    if !f.trim().is_empty() {
                                                        parts.push(f.trim().to_owned());
                                                    }
                                                }
                                                if parts.is_empty() {
                                                    None
                                                } else {
                                                    Some(parts.join(" · "))
                                                }
                                            })
                                            .unwrap_or_else(|| "-".to_owned())
                                    },
                                )),
                            ))
                    },
                )),
        )
        .into_element()
}

pub fn image_mount_modal(store: AppStore) -> AnyElement {
    let show_picker = store.is_desktop_native();
    let path_locked_ro = computed(move || {
        is_readonly_image_extension(store.image_path_input.get().as_ref())
    });
    let effective_image_ro = computed(move || path_locked_ro.get() || store.image_ro.get());
    wp::dialog()
        .open(move || Some(store.show_image_modal.get()))
        .on_open_change(move |open: &bool| {
            store.show_image_modal.set(*open);
        })
        .child(
            wp::dialog_content()
                .child(
                    wp::dialog_header()
                        .child(wp::dialog_title().text(move || {
                            store.lang.get().pick("挂载磁盘镜像", "Mount Disk Image")
                        }))
                        .child(wp::dialog_description().text(move || {
                            store.lang.get().pick(
                                "支持 .img / .raw / .qcow2 / .dmg / .vmdk / .vhdx / .vhd / .iso / .cdr（兼容 .bin / .dd）。DMG（zlib/bzip2/未压缩）与 ISO/CDR 自动只读挂载；加密/LZFSE/LZMA DMG 与 VDI 暂不支持。",
                                "Supports .img / .raw / .qcow2 / .dmg / .vmdk / .vhdx / .vhd / .iso / .cdr (also .bin / .dd). DMG (zlib/bzip2/raw) and ISO/CDR mount read-only; encrypted/LZFSE/LZMA DMG and VDI are not yet supported.",
                            )
                        })),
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
                                        wp::field()
                                            .label(move || {
                                                Some(SharedString::from(
                                                    store
                                                        .lang
                                                        .get()
                                                        .pick("镜像文件路径", "Image File Path"),
                                                ))
                                            })
                                            .child(
                                            wp::input()
                                                .small()
                                                .placeholder(if cfg!(target_os = "windows") {
                                                    r"C:\path\to\macos-disk.dmg"
                                                } else {
                                                    "/path/to/macos-disk.dmg"
                                                })
                                                .value(move || Some(store.image_path_input.get()))
                                                .on_change(move |v: &SharedString| {
                                                    if is_readonly_image_extension(v.as_ref()) {
                                                        store.image_ro.set(true);
                                                    }
                                                    store.image_path_input.set(v.clone());
                                                })
                                                .on_submit(move |_: &SharedString| {
                                                    let p = store
                                                        .image_path_input
                                                        .get_untracked()
                                                        .to_string();
                                                    if !store.action_busy.get_untracked()
                                                        && !p.trim().is_empty()
                                                    {
                                                        let ro =
                                                            effective_image_ro.get_untracked();
                                                        store.mount_target(p, ro);
                                                    }
                                                }),
                                        ),
                                    ),
                                )
                                .child(when(
                                    move || show_picker,
                                    move || {
                                        wp::button(move || {
                                            store.lang.get().pick("浏览...", "Browse...")
                                        })
                                            .secondary()
                                            .small()
                                            .on_press(move || store.pick_local_image())
                                    },
                                )),
                        )
                        .child(
                            wp::field()
                                .label(move || {
                                    Some(SharedString::from(
                                        store.lang.get().pick("挂载模式", "Mount Mode"),
                                    ))
                                })
                                .child(crate::views::mount_mode_selector(
                                    store,
                                    move || store.image_ro.get(),
                                    move || path_locked_ro.get(),
                                    move |ro| {
                                        if !path_locked_ro.get_untracked() {
                                            store.image_ro.set(ro);
                                        }
                                    },
                                )),
                        )
                        .child(wp::alert().info().child(wp::alert_description(move || {
                            mount_mode_description(effective_image_ro.get(), store.lang.get())
                        })))
                        .child(when(
                            move || path_locked_ro.get(),
                            move || {
                                wp::alert().warning().child(wp::alert_description(move || {
                                    store.lang.get().pick(
                                        "当前镜像格式（.dmg / .iso / .cdr）仅支持只读挂载，已自动锁定为只读模式。",
                                        "This image format (.dmg / .iso / .cdr) is read-only and locked to Read-Only mode.",
                                    )
                                }))
                            },
                        )),
                )
                .child(
                    wp::dialog_footer()
                        .child(
                            wp::button(move || {
                                store.lang.get().pick("挂载镜像", "Mount Image")
                            })
                                .variant(ButtonVariant::Primary)
                                .disabled(move || {
                                    let p = store.image_path_input.get();
                                    p.trim().is_empty() || store.is_target_busy(p.as_ref())
                                })
                                .on_press(move || {
                                    let p = store.image_path_input.get_untracked().to_string();
                                    let ro = effective_image_ro.get_untracked();
                                    store.mount_target(p, ro);
                                }),
                        )
                        .child(
                            wp::button(move || store.lang.get().pick("取消", "Cancel"))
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
                        .child(wp::dialog_title().text(move || {
                            store.lang.get().pick(
                                "发现宿主机已挂载分区",
                                "Host-Mounted Partitions Detected",
                            )
                        }))
                        .child(wp::dialog_description().text(move || {
                            let lang = store.lang.get();
                            store
                                .host_conflict_modal
                                .get()
                                .map(|m| i18n::localize_backend_text(lang, &m.message))
                                .unwrap_or_else(|| {
                                    lang.pick(
                                        "请确认是否安全卸载以下宿主机冲突分区后继续挂载。",
                                        "Confirm safely unmounting these host-mounted partitions before continuing.",
                                    )
                                    .to_owned()
                                })
                        })),
                )
                .child(
                    wp::table()
                        .accessibility_label(move || {
                            Some(SharedString::from(store.lang.get().pick(
                                "宿主机冲突分区列表",
                                "Host-mounted conflict partitions",
                            )))
                        })
                        .child(
                            wp::table_header().child(
                                wp::table_row()
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store.lang.get().pick("设备", "Device"),
                                                ))
                                            })
                                            .width(Some(100.0)),
                                    )
                                    .child(wp::table_head().title(move || {
                                        Some(SharedString::from(
                                            store.lang.get().pick("挂载点", "Mount Point"),
                                        ))
                                    }))
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store
                                                        .lang
                                                        .get()
                                                        .pick("格式 / 模式", "Format / Mode"),
                                                ))
                                            })
                                            .width(Some(108.0)),
                                    ),
                            ),
                        )
                        .child(wp::table_body().child(each(
                            move || {
                                store
                                    .host_conflict_modal
                                    .get()
                                    .map(|m| m.host_conflicts)
                                    .unwrap_or_default()
                            },
                            |c| format!("{}:{}", c.source, c.mount_point),
                            move |item_sig, _| {
                                wp::table_row()
                                    .child(
                                        wp::table_cell()
                                            .width(Some(100.0))
                                            .child(wp::code(move || item_sig.get().source)),
                                    )
                                    .child(
                                        wp::table_cell()
                                            .child(wp::code(move || item_sig.get().mount_point)),
                                    )
                                    .child(
                                        wp::table_cell().width(Some(108.0)).text(move || {
                                            let lang = store.lang.get();
                                            let c = item_sig.get();
                                            let mode = if c.read_only {
                                                lang.pick("只读", "RO")
                                            } else {
                                                lang.pick("读写", "RW")
                                            };
                                            Some(SharedString::from(format!("{} / {mode}", c.fstype)))
                                        }),
                                    )
                            },
                        ))),
                )
                .child(when(
                    move || !can_auto.get() && blocked_reason.with(Option::is_some),
                    move || {
                        text(move || {
                            let lang = store.lang.get();
                            blocked_reason
                                .get()
                                .map(|r| i18n::localize_backend_text(lang, &r))
                                .unwrap_or_default()
                        })
                            .text_size(px(tokens::TYPE_CAPTION))
                            .text_color(move || tokens::warning())
                    },
                ))
                .child(
                    wp::dialog_footer()
                        .child(when(
                            move || can_auto.get(),
                            move || {
                                wp::button(move || {
                                    store
                                        .lang
                                        .get()
                                        .pick("确认卸载并挂载", "Unmount & Mount")
                                })
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.confirm_auto_unmount_and_mount())
                            },
                        ))
                        .child(
                            wp::button(move || store.lang.get().pick("取消", "Cancel"))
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
    let is_fsck_busy = computed(move || {
        store.busy_modal.with(|m| {
            matches!(
                m.as_ref().map(|x| &x.action),
                Some(crate::state::BusyAction::FsckRepair { .. })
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
                            let lang = store.lang.get();
                            if is_mount_conflict_busy.get() {
                                lang.pick(
                                    "冲突分区正被程序占用",
                                    "Conflicting Partition Is In Use",
                                )
                            } else {
                                lang.pick("硬盘正被程序占用", "Drive Is In Use")
                            }
                        }))
                        .child(wp::dialog_description().text(move || {
                            let lang = store.lang.get();
                            store
                                .busy_modal
                                .get()
                                .map(|m| i18n::localize_backend_text(lang, &m.message))
                                .unwrap_or_else(|| {
                                    lang.pick(
                                        "请先关闭占用程序后再重试安全弹出。",
                                        "Close the applications using this drive, then retry safe eject.",
                                    )
                                    .to_owned()
                                })
                        })),
                )
                .child(
                    wp::table()
                        .accessibility_label(move || {
                            Some(SharedString::from(
                                store
                                    .lang
                                    .get()
                                    .pick("占用进程列表", "Processes using drive"),
                            ))
                        })
                        .child(
                            wp::table_header().child(
                                wp::table_row()
                                    .child(
                                        wp::table_head()
                                            .title("PID")
                                            .width(Some(84.0))
                                            .numeric(true),
                                    )
                                    .child(wp::table_head().title(move || {
                                        Some(SharedString::from(
                                            store.lang.get().pick("进程名", "Process"),
                                        ))
                                    }))
                                    .child(
                                        wp::table_head()
                                            .title(move || {
                                                Some(SharedString::from(
                                                    store.lang.get().pick("用户", "User"),
                                                ))
                                            })
                                            .width(Some(100.0)),
                                    ),
                            ),
                        )
                        .child(wp::table_body().child(each(
                            move || {
                                store
                                    .busy_modal
                                    .get()
                                    .map(|m| m.busy_processes)
                                    .unwrap_or_default()
                            },
                            |p| format!("{}-{}", p.pid, p.kind),
                            move |proc_sig, _| {
                                wp::table_row()
                                    .child(
                                        wp::table_cell()
                                            .width(Some(84.0))
                                            .numeric(true)
                                            .text(move || {
                                                Some(SharedString::from(
                                                    proc_sig.get().pid.to_string(),
                                                ))
                                            }),
                                    )
                                    .child(wp::table_cell().text(move || Some(proc_sig.get().comm.into())))
                                    .child(wp::table_cell().width(Some(100.0)).text(move || {
                                        Some(SharedString::from(
                                            proc_sig
                                                .get()
                                                .user
                                                .unwrap_or_else(|| "-".to_owned()),
                                        ))
                                    }))
                            },
                        ))),
                )
                .child(
                    wp::dialog_footer()
                        .child(when(
                            move || is_mount_conflict_busy.get(),
                            move || {
                                wp::button(move || {
                                    store
                                        .lang
                                        .get()
                                        .pick("重试卸载并挂载", "Retry Unmount & Mount")
                                })
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.retry_mount_busy())
                            },
                        ))
                        .child(when(
                            move || is_fsck_busy.get(),
                            move || {
                                wp::button(move || {
                                    store.lang.get().pick("重试离线修复", "Retry Offline Repair")
                                })
                                    .primary()
                                    .disabled(move || store.action_busy.get())
                                    .on_press(move || store.retry_mount_busy())
                            },
                        ))
                        .child(when(
                            move || !is_mount_conflict_busy.get() && !is_fsck_busy.get(),
                            move || {
                                view()
                                    .flex_row()
                                    .gap(px(tokens::SPACE_2))
                                    .child(
                                        wp::button(move || {
                                            store
                                                .lang
                                                .get()
                                                .pick("重试安全弹出", "Retry Safe Eject")
                                        })
                                            .primary()
                                            .on_press(move || store.retry_unmount_busy(false)),
                                    )
                                    .child(
                                        wp::button(move || {
                                            store.lang.get().pick("强制弹出", "Force Eject")
                                        })
                                            .danger()
                                            .on_press(move || {
                                                if let Some(m) = store.busy_modal.get_untracked() {
                                                    store.request_force_unmount(
                                                        m.mount_id,
                                                        m.target,
                                                        m.all,
                                                        m.display_name,
                                                    );
                                                }
                                            }),
                                    )
                            },
                        ))
                        .child(
                            wp::button(move || store.lang.get().pick("取消", "Cancel"))
                                .secondary()
                                .on_press(move || store.dismiss_busy_modal()),
                        ),
                ),
        )
        .into_element()
}

pub fn confirm_action_dialog(store: AppStore) -> AnyElement {
    let is_danger = computed(move || {
        store
            .confirm_modal
            .with(|m| m.as_ref().is_some_and(|x| x.danger))
    });

    wp::alert_dialog()
        .open(move || Some(store.confirm_modal.with(Option::is_some)))
        .on_open_change(move |open: &bool| {
            if !*open {
                store.dismiss_confirm_modal();
            }
        })
        .child(
            wp::alert_dialog_content()
                .child(
                    wp::alert_dialog_header()
                        .child(wp::alert_dialog_title().text(move || {
                            store
                                .confirm_modal
                                .get()
                                .map(|m| m.title)
                                .unwrap_or_default()
                        }))
                        .child(wp::alert_dialog_description().text(move || {
                            store
                                .confirm_modal
                                .get()
                                .map(|m| m.message)
                                .unwrap_or_default()
                        })),
                )
                .child(
                    wp::alert_dialog_footer()
                        .child(
                            wp::alert_dialog_action()
                                .label(move || {
                                    store
                                        .confirm_modal
                                        .get()
                                        .map(|m| m.confirm_label)
                                        .unwrap_or_else(|| {
                                            store.lang.get().pick("确认", "Confirm").to_owned()
                                        })
                                })
                                .variant(move || {
                                    Some(if is_danger.get() {
                                        ButtonVariant::Danger
                                    } else {
                                        ButtonVariant::Primary
                                    })
                                })
                                .disabled(move || store.action_busy.get())
                                .on_press(move || store.confirm_pending_action()),
                        )
                        .child(
                            wp::alert_dialog_cancel()
                                .label(move || store.lang.get().pick("取消", "Cancel"))
                                .on_press(move || store.dismiss_confirm_modal()),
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

pub fn host_disk_fs_summary_lang(d: &HostDiskInfo, lang: crate::i18n::Lang) -> String {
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
            lang.pick("未探测", "Unprobed").to_owned()
        } else {
            lang.pick("未格式化", "Unformatted").to_owned()
        }
    } else {
        apple.join(" / ")
    }
}

pub fn host_disk_fs_summary(d: &HostDiskInfo) -> String {
    host_disk_fs_summary_lang(d, crate::i18n::Lang::Zh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_volume_display_path_handles_windows_and_unix_mounts() {
        let mut vol = MountedVolumeStatus {
            mount_subpath: "/Vol".into(),
            ..Default::default()
        };
        assert_eq!(resolve_volume_display_path(&vol, "M:"), r"M:\Vol");
        assert_eq!(resolve_volume_display_path(&vol, r"M:\"), r"M:\Vol");
        assert_eq!(
            resolve_volume_display_path(&vol, r"C:\Users\alice\Disk"),
            r"C:\Users\alice\Disk\Vol"
        );
        assert_eq!(
            resolve_volume_display_path(&vol, "/mnt/apfs"),
            "/mnt/apfs/Vol"
        );
        assert_eq!(
            resolve_volume_display_path(&vol, "/mnt/apfs/"),
            "/mnt/apfs/Vol"
        );

        vol.mount_subpath = "Data/Photos".into();
        assert_eq!(
            resolve_volume_display_path(&vol, "M:"),
            r"M:\Data\Photos"
        );
        assert_eq!(
            resolve_volume_display_path(&vol, r"C:\Users\alice\Disk\"),
            r"C:\Users\alice\Disk\Data\Photos"
        );

        vol.mount_subpath = String::new();
        assert_eq!(resolve_volume_display_path(&vol, "M:"), r"M:\");
        assert_eq!(
            resolve_volume_display_path(&vol, r"C:\Users\alice\Disk"),
            r"C:\Users\alice\Disk"
        );
        assert_eq!(resolve_volume_display_path(&vol, "/mnt/apfs"), "/mnt/apfs");

        vol.mount_point = Some(r"M:\Explicit".into());
        assert_eq!(resolve_volume_display_path(&vol, "M:"), r"M:\Explicit");
    }

    #[test]
    fn detect_host_os_for_ui_distinguishes_windows_and_linux() {
        assert_eq!(
            detect_host_os_for_ui(Some(r"\\.\PhysicalDrive1"), ""),
            DetectedHostOs::Windows
        );
        assert_eq!(
            detect_host_os_for_ui(None, "M:"),
            DetectedHostOs::Windows
        );
        assert_eq!(
            detect_host_os_for_ui(None, r"C:\Users\alice\Disk"),
            DetectedHostOs::Windows
        );
        assert_eq!(
            detect_host_os_for_ui(Some("/dev/sdb"), ""),
            DetectedHostOs::Linux
        );
        assert_eq!(
            detect_host_os_for_ui(None, "/mnt/apfs"),
            DetectedHostOs::Linux
        );
    }
}
