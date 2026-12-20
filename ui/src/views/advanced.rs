use std::time::Duration;

use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, ButtonVariant, IconName, ThemeMode, WpAccent, tokens};

use crate::{
    state::AppStore,
    types::{ApfsSnapshotInfo, MountRequest, UsageGuideResponse, WebSessionSnapshot},
};

pub const MACOS_VERSIONS: [(&str, &str); 4] = [
    ("", "默认"),
    ("sequoia", "Sequoia"),
    ("sonoma", "Sonoma"),
    ("ventura", "Ventura"),
];
pub const DISK_BUSES: [(&str, &str); 5] = [
    ("auto", "auto"),
    ("virtio-blk", "virtio-blk"),
    ("nvme", "nvme"),
    ("sata", "sata"),
    ("usb", "usb"),
];
pub const IDLE_PRESETS: [(&str, u64); 5] = [
    ("不自动休眠(0)", 0),
    ("5 分钟(300)", 300),
    ("15 分钟(900)", 900),
    ("30 分钟(1800)", 1800),
    ("60 分钟(3600)", 3600),
];
pub const DOC_LINKS: [(&str, &str); 4] = [
    ("llms.txt", "/llms.txt"),
    ("OpenAPI 描述", "/openapi.json"),
    ("API 文档", "/api/v1/docs"),
    ("LLM 使用指南", "/api/v1/llm-guide"),
];

// ---------------------------------------------------------------- pure helpers

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolTarget {
    pub dev: String,
    pub label: String,
    pub read_only: bool,
    pub active_snapshot: Option<String>,
}

/// Volumes of every mount, as snapshot targets (deduplicated by device id).
pub fn volume_targets(snap: &WebSessionSnapshot) -> Vec<VolTarget> {
    let mut out: Vec<VolTarget> = Vec::new();
    for m in &snap.mounts {
        for v in &m.volumes {
            let dev = v.dev.trim();
            if dev.is_empty() || out.iter().any(|t| t.dev == dev) {
                continue;
            }
            let name = if v.name.trim().is_empty() { "未命名卷" } else { v.name.trim() };
            out.push(VolTarget {
                dev: dev.to_owned(),
                label: format!("{name} ({dev})"),
                read_only: m.read_only || v.read_only,
                active_snapshot: m.active_snapshot.clone(),
            });
        }
    }
    if out.is_empty() && !snap.volumes.is_empty() {
        for v in &snap.volumes {
            let dev = v.dev.trim();
            if dev.is_empty() || out.iter().any(|t| t.dev == dev) {
                continue;
            }
            let name = if v.name.trim().is_empty() { "未命名卷" } else { v.name.trim() };
            out.push(VolTarget {
                dev: dev.to_owned(),
                label: format!("{name} ({dev})"),
                read_only: snap.read_only || v.read_only,
                active_snapshot: snap.active_snapshot.clone(),
            });
        }
    }
    out
}

pub fn validate_snapshot_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("请填写快照名称".to_owned());
    }
    if name.chars().count() > 255 {
        return Err("快照名称过长 (最多 255 个字符)".to_owned());
    }
    if name.contains('/') || name.chars().any(char::is_control) {
        return Err("快照名称不能包含 / 或控制字符".to_owned());
    }
    Ok(name.to_owned())
}

pub fn parse_idle_secs(raw: &str) -> Result<u64, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("请填写秒数".to_owned());
    }
    let v = t.parse::<u64>().map_err(|_| "秒数必须是非负整数".to_owned())?;
    if v > 86_400 * 7 {
        return Err("秒数过大 (最多 604800)".to_owned());
    }
    Ok(v)
}

pub fn idle_label(secs: u64) -> String {
    match secs {
        0 => "不自动休眠".to_owned(),
        s if s % 60 == 0 => format!("{} 分钟 ({s} 秒)", s / 60),
        s => format!("{s} 秒"),
    }
}

pub fn filter_logs(lines: &[String], keyword: &str) -> Vec<String> {
    let k = keyword.trim().to_lowercase();
    if k.is_empty() {
        return lines.to_vec();
    }
    lines
        .iter()
        .filter(|l| l.to_lowercase().contains(&k))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountForm {
    pub target: String,
    pub mount_point: String,
    pub read_only: bool,
    pub ignore_permissions: bool,
    pub puid: String,
    pub pgid: String,
    pub volume: String,
    pub snapshot: String,
    pub passphrase: String,
    pub key_file: String,
    pub fast_boot: bool,
    pub macos_version: String,
    pub disk_bus: String,
}

fn opt(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn parse_id(label: &str, s: &str) -> Result<Option<u32>, String> {
    match opt(s) {
        None => Ok(None),
        Some(v) => v
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("{label} 必须是非负整数")),
    }
}

pub fn build_mount_request(f: &MountForm) -> Result<MountRequest, String> {
    let target = f.target.trim();
    if target.is_empty() {
        return Err("请填写磁盘设备路径或镜像文件路径".to_owned());
    }
    if let Some(mp) = opt(&f.mount_point)
        && !mp.starts_with('/')
    {
        return Err("挂载点必须是绝对路径".to_owned());
    }
    if let Some(s) = opt(&f.snapshot) {
        validate_snapshot_name(&s)?;
    }
    let ver = f.macos_version.trim();
    if !MACOS_VERSIONS.iter().any(|(k, _)| *k == ver) {
        return Err("不支持的 macOS 版本".to_owned());
    }
    let bus = f.disk_bus.trim();
    if !bus.is_empty() && !DISK_BUSES.iter().any(|(k, _)| *k == bus) {
        return Err("不支持的磁盘总线".to_owned());
    }
    Ok(MountRequest {
        target: target.to_owned(),
        mount_point: opt(&f.mount_point),
        read_only: Some(f.read_only),
        ignore_permissions: f.ignore_permissions.then_some(true),
        puid: parse_id("PUID", &f.puid)?,
        pgid: parse_id("PGID", &f.pgid)?,
        volume: opt(&f.volume),
        snapshot: opt(&f.snapshot),
        passphrase: opt(&f.passphrase),
        key_file: opt(&f.key_file),
        fast_boot: f.fast_boot.then_some(true),
        macos_version: opt(ver),
        disk_bus: (!bus.is_empty() && bus != "auto").then(|| bus.to_owned()),
    })
}

fn is_basic_request(r: &MountRequest) -> bool {
    r.mount_point.is_none()
        && r.ignore_permissions.is_none()
        && r.puid.is_none()
        && r.pgid.is_none()
        && r.volume.is_none()
        && r.snapshot.is_none()
        && r.passphrase.is_none()
        && r.key_file.is_none()
        && r.fast_boot.is_none()
        && r.macos_version.is_none()
        && r.disk_bus.is_none()
}

// ---------------------------------------------------------------- ui helpers

fn card(icon: IconName, title: &'static str, caption: &'static str) -> View {
    view()
        .w_full()
        .flex_col()
        .p(px(tokens::SPACE_4))
        .gap(px(tokens::SPACE_3))
        .bg(move || tokens::surface())
        .border_1()
        .border_color(move || tokens::border())
        .border_l(px(tokens::ACCENT_BAR))
        .border_l_color(move || tokens::accent())
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::wp_icon(icon).size(18.0))
                        .child(wp::title(title)),
                )
                .child(wp::caption(caption)),
        )
}

fn page(children: Vec<AnyElement>) -> AnyElement {
    let mut col = view()
        .w_full()
        .flex_col()
        .p(px(tokens::SPACE_6))
        .gap(px(tokens::SPACE_4));
    for c in children {
        col = col.child(c);
    }
    scroll()
        .w_full()
        .flex_1()
        .min_h_0()
        .bg(move || tokens::background())
        .child(col)
        .into_element()
}

fn choice_row(
    options: &'static [(&'static str, &'static str)],
    sig: Signal<SharedString>,
) -> AnyElement {
    let mut row = view().flex_row().flex_wrap().gap(px(tokens::SPACE_2));
    for (key, label) in options {
        let key: &'static str = key;
        row = row.child(
            wp::button(*label)
                .small()
                .variant(move || {
                    if sig.with(|v| v.as_ref() == key) {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    }
                })
                .on_press(move || sig.set(SharedString::from(key))),
        );
    }
    row.into_element()
}

fn text_field(
    label: &'static str,
    placeholder: &'static str,
    sig: Signal<SharedString>,
) -> AnyElement {
    view()
        .flex_1()
        .min_w(px(240.0))
        .child(
            wp::field().label(label).child(
                wp::input()
                    .placeholder(placeholder)
                    .value(move || Some(sig.get()))
                    .on_change(move |v: &SharedString| sig.set(v.clone())),
            ),
        )
        .into_element()
}

fn switch_field(label: &'static str, sig: Signal<bool>) -> AnyElement {
    wp::toggle_switch(label)
        .checked(move || Some(sig.get()))
        .show_state_label(true)
        .on_change(move |v: &bool| sig.set(*v))
        .into_element()
}

// ---------------------------------------------------------------- advanced view

pub fn advanced_view(store: AppStore) -> AnyElement {
    page(vec![
        snapshot_section(store),
        mount_form_section(store),
        idle_section(store),
        theme_section(store),
    ])
}

fn snapshot_section(store: AppStore) -> AnyElement {
    let vols = computed(move || store.status.with(volume_targets));
    let selected = signal(String::new());
    let snaps = signal(Vec::<ApfsSnapshotInfo>::new());
    let loaded = signal(false);
    let busy = signal(false);
    let new_name = signal(SharedString::default());

    let current = move || -> Option<VolTarget> {
        let list = vols.get();
        let sel = selected.get();
        list.iter()
            .find(|v| v.dev == sel)
            .cloned()
            .or_else(|| list.into_iter().next())
    };

    let refresh = move || {
        let Some(t) = current() else {
            store.show_toast("没有可用的已挂载卷", true);
            return;
        };
        busy.set(true);
        spawn(async move {
            match store.api.get_snapshots(Some(&t.dev)).await {
                Ok(resp) => {
                    snaps.set(resp.snapshots);
                    loaded.set(true);
                }
                Err(err) => store.show_toast(err.to_string(), true),
            }
            busy.set(false);
        });
    };

    card(
        IconName::Camera,
        "APFS 本地快照管理",
        "选择已挂载卷，查看、创建本地快照，或以快照只读挂载。",
    )
    .child(when(
        move || vols.with(Vec::is_empty),
        || wp::caption("当前没有已挂载的卷，请先在 [我的硬盘] 挂载 APFS 磁盘。"),
    ))
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(tokens::SPACE_2))
            .child(each(
                move || vols.get(),
                |v: &VolTarget| v.dev.clone(),
                move |sig, _| {
                    let dev = sig.get_untracked().dev;
                    let dev_cmp = dev.clone();
                    wp::button(move || sig.get().label)
                        .small()
                        .variant(move || {
                            let is_sel = current().is_some_and(|c| c.dev == dev_cmp);
                            if is_sel {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Secondary
                            }
                        })
                        .on_press(move || {
                            selected.set(dev.clone());
                            snaps.set(Vec::new());
                            loaded.set(false);
                        })
                },
            )),
    )
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(tokens::SPACE_3))
            .child(
                wp::button("刷新快照")
                    .primary()
                    .disabled(move || busy.get() || vols.with(Vec::is_empty))
                    .on_press(refresh),
            )
            .child(
                view().flex_1().min_w(px(240.0)).child(
                    wp::field().label("新快照名称").child(
                        wp::input()
                            .placeholder("例如 before-upgrade")
                            .value(move || Some(new_name.get()))
                            .on_change(move |v: &SharedString| new_name.set(v.clone())),
                    ),
                ),
            )
            .child(
                wp::button("创建新快照")
                    .disabled(move || {
                        busy.get()
                            || current().is_none_or(|c| c.read_only)
                            || validate_snapshot_name(&new_name.get()).is_err()
                    })
                    .on_press(move || {
                        let Some(t) = current() else { return };
                        let name = match validate_snapshot_name(&new_name.get_untracked()) {
                            Ok(n) => n,
                            Err(e) => {
                                store.show_toast(e, true);
                                return;
                            }
                        };
                        busy.set(true);
                        spawn(async move {
                            match store.api.post_snapshots_create(Some(&t.dev), &name).await {
                                Ok(resp) => {
                                    store.show_toast(
                                        format!("已创建快照 {}", resp.snapshot_name),
                                        false,
                                    );
                                    new_name.set(SharedString::default());
                                    if let Ok(list) = store.api.get_snapshots(Some(&t.dev)).await {
                                        snaps.set(list.snapshots);
                                        loaded.set(true);
                                    }
                                }
                                Err(err) => store.show_toast(err.to_string(), true),
                            }
                            busy.set(false);
                        });
                    }),
            ),
    )
    .child(when(
        move || current().and_then(|c| c.active_snapshot).is_some(),
        move || {
            view()
                .w_full()
                .p(px(tokens::SPACE_3))
                .bg(move || tokens::inset())
                .border_1()
                .border_color(move || tokens::border())
                .border_l(px(tokens::ACCENT_BAR))
                .border_l_color(move || tokens::warning())
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(wp::body(move || {
                    format!(
                        "当前处于快照只读挂载: {}",
                        current()
                            .and_then(|c| c.active_snapshot)
                            .unwrap_or_default()
                    )
                }))
                .child(
                    wp::button("切回实时可读写卷")
                        .primary()
                        .small()
                        .disabled(move || busy.get())
                        .on_press(move || {
                            let Some(t) = current() else { return };
                            busy.set(true);
                            spawn(async move {
                                match store.api.post_snapshots_mount(Some(&t.dev), None).await {
                                    Ok(resp) => {
                                        let msg = if resp.message.trim().is_empty() {
                                            "正在切回实时可读写卷".to_owned()
                                        } else {
                                            resp.message
                                        };
                                        store.show_toast(msg, false);
                                        store.refresh_all();
                                    }
                                    Err(err) => store.show_toast(err.to_string(), true),
                                }
                                busy.set(false);
                            });
                        }),
                )
        },
    ))
    .child(when(
        move || current().is_some_and(|c| c.read_only),
        || wp::caption("当前卷为只读挂载，无法创建新快照。"),
    ))
    .child(when(
        move || loaded.get() && snaps.with(Vec::is_empty),
        || wp::caption("该卷没有本地快照。"),
    ))
    .child(each(
        move || snaps.get(),
        |s: &ApfsSnapshotInfo| format!("{}:{}", s.uuid, s.name),
        move |sig, _| {
            let info = sig.get_untracked();
            let name = info.name.clone();
            view()
                .w_full()
                .p(px(tokens::SPACE_3))
                .bg(move || tokens::background())
                .border_1()
                .border_color(move || tokens::border())
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(wp::body(info.name.clone()))
                        .child(wp::caption(format!(
                            "XID: {}  UUID: {}",
                            info.xid.map_or("-".to_owned(), |x| x.to_string()),
                            info.uuid
                        ))),
                )
                .child(
                    wp::button("以此快照只读挂载")
                        .small()
                        .disabled(move || busy.get())
                        .on_press(move || {
                            let Some(t) = current() else { return };
                            let name = name.clone();
                            busy.set(true);
                            spawn(async move {
                                match store
                                    .api
                                    .post_snapshots_mount(Some(&t.dev), Some(&name))
                                    .await
                                {
                                    Ok(resp) => {
                                        let msg = if resp.message.trim().is_empty() {
                                            format!("已以快照 {name} 只读挂载")
                                        } else {
                                            resp.message
                                        };
                                        store.show_toast(msg, false);
                                        store.refresh_all();
                                    }
                                    Err(err) => store.show_toast(err.to_string(), true),
                                }
                                busy.set(false);
                            });
                        }),
                )
        },
    ))
    .into_element()
}

fn mount_form_section(store: AppStore) -> AnyElement {
    let target = signal(SharedString::default());
    let mount_point = signal(SharedString::default());
    let puid = signal(SharedString::default());
    let pgid = signal(SharedString::default());
    let volume = signal(SharedString::default());
    let snapshot = signal(SharedString::default());
    let passphrase = signal(SharedString::default());
    let key_file = signal(SharedString::default());
    let macos_version = signal(SharedString::default());
    let disk_bus = signal(SharedString::from("auto"));
    let read_only = signal(false);
    let ignore_permissions = signal(false);
    let fast_boot = signal(false);

    let form = move || MountForm {
        target: target.get_untracked().to_string(),
        mount_point: mount_point.get_untracked().to_string(),
        read_only: read_only.get_untracked(),
        ignore_permissions: ignore_permissions.get_untracked(),
        puid: puid.get_untracked().to_string(),
        pgid: pgid.get_untracked().to_string(),
        volume: volume.get_untracked().to_string(),
        snapshot: snapshot.get_untracked().to_string(),
        passphrase: passphrase.get_untracked().to_string(),
        key_file: key_file.get_untracked().to_string(),
        fast_boot: fast_boot.get_untracked(),
        macos_version: macos_version.get_untracked().to_string(),
        disk_bus: disk_bus.get_untracked().to_string(),
    };

    card(
        IconName::Settings,
        "自定义高级挂载",
        "完整挂载参数；留空的字段使用后端默认值。",
    )
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(tokens::SPACE_3))
            .child(text_field("target (设备或镜像路径)", "/dev/disk4 或 /path/to/macos.img", target))
            .child(text_field("mount_point (挂载点)", "/mnt/anymacfs", mount_point))
            .child(text_field("volume (卷名或编号)", "例如 Macintosh HD - Data", volume))
            .child(text_field("snapshot (快照名)", "以指定快照挂载", snapshot))
            .child(text_field("puid", "1000", puid))
            .child(text_field("pgid", "1000", pgid))
            .child(text_field("key_file (密钥文件)", "/path/to/recovery.key", key_file))
            .child(
                view().flex_1().min_w(px(240.0)).child(
                    wp::field().label("passphrase (密码)").child(
                        wp::password_box()
                            .placeholder("加密卷密码，可留空")
                            .value(move || Some(passphrase.get()))
                            .on_change(move |v: &SharedString| passphrase.set(v.clone())),
                    ),
                ),
            ),
    )
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(tokens::SPACE_6))
            .child(switch_field("read_only 只读", read_only))
            .child(switch_field("ignore_permissions 忽略权限", ignore_permissions))
            .child(switch_field("fast_boot 快速启动", fast_boot)),
    )
    .child(
        view()
            .flex_col()
            .gap(px(tokens::SPACE_2))
            .child(wp::caption("macos_version"))
            .child(choice_row(&MACOS_VERSIONS, macos_version))
            .child(wp::caption("disk_bus"))
            .child(choice_row(&DISK_BUSES, disk_bus)),
    )
    .child(
        wp::button("提交挂载")
            .primary()
            .disabled(move || store.action_busy.get())
            .on_press(move || {
                let req = match build_mount_request(&form()) {
                    Ok(r) => r,
                    Err(e) => {
                        store.show_toast(e, true);
                        return;
                    }
                };
                if is_basic_request(&req) {
                    store.mount_target(req.target.clone(), req.read_only.unwrap_or(false));
                    return;
                }
                store.set_ro_preferred(req.target.clone(), req.read_only.unwrap_or(false));
                store.action_busy.set(true);
                spawn(async move {
                    match store.api.post_mount(&req).await {
                        Ok(resp) => {
                            let msg = if resp.message.trim().is_empty() {
                                format!("已发起挂载: {}", req.target)
                            } else {
                                resp.message
                            };
                            store.show_toast(msg, false);
                            store.refresh_all();
                        }
                        Err(err) => store.show_toast(err.to_string(), true),
                    }
                    store.action_busy.set(false);
                });
            }),
    )
    .into_element()
}

fn idle_section(store: AppStore) -> AnyElement {
    let current = signal(None::<u64>);
    let custom = signal(SharedString::default());
    let saving = signal(false);

    spawn(async move {
        if let Ok(resp) = store.api.get_idle_settings().await
            && current.try_get().is_some()
        {
            current.set(Some(resp.idle_timeout_secs));
            custom.set(SharedString::from(resp.idle_timeout_secs.to_string()));
        }
    });

    let save = move |secs: u64| {
        saving.set(true);
        spawn(async move {
            match store.api.post_idle_settings(secs).await {
                Ok(resp) => {
                    current.set(Some(resp.idle_timeout_secs));
                    custom.set(SharedString::from(resp.idle_timeout_secs.to_string()));
                    store.show_toast(
                        format!("空闲休眠已设置为: {}", idle_label(resp.idle_timeout_secs)),
                        false,
                    );
                }
                Err(err) => store.show_toast(err.to_string(), true),
            }
            saving.set(false);
        });
    };

    let mut presets = view().flex_row().flex_wrap().gap(px(tokens::SPACE_2));
    for (label, secs) in IDLE_PRESETS {
        presets = presets.child(
            wp::button(label)
                .small()
                .variant(move || {
                    if current.get() == Some(secs) {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    }
                })
                .disabled(move || saving.get())
                .on_press(move || save(secs)),
        );
    }

    card(
        IconName::Moon,
        "内存与空闲自动休眠",
        "空闲超过设定时间后回收虚拟机以释放内存，随时可热唤醒。",
    )
    .child(
        view()
            .flex_row()
            .items_center()
            .gap(px(tokens::SPACE_2))
            .child(wp::caption("当前设置"))
            .child(wp::badge(move || match current.get() {
                Some(s) => idle_label(s),
                None => "读取中".to_owned(),
            })
            .variant(BadgeVariant::Info)),
    )
    .child(presets)
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(tokens::SPACE_3))
            .child(
                view().min_w(px(240.0)).child(
                    wp::field().label("自定义秒数").child(
                        wp::input()
                            .placeholder("例如 600")
                            .value(move || Some(custom.get()))
                            .on_change(move |v: &SharedString| custom.set(v.clone())),
                    ),
                ),
            )
            .child(
                wp::button("保存自定义")
                    .disabled(move || saving.get())
                    .on_press(move || match parse_idle_secs(&custom.get_untracked()) {
                        Ok(s) => save(s),
                        Err(e) => store.show_toast(e, true),
                    }),
            )
            .child(
                wp::button("立即唤醒虚拟机")
                    .primary()
                    .disabled(move || store.action_busy.get())
                    .on_press(move || store.wake_from_sleep()),
            ),
    )
    .into_element()
}

fn theme_section(store: AppStore) -> AnyElement {
    let mode_button = move |mode: ThemeMode, label: &'static str| {
        wp::button(label)
            .variant(move || {
                if store.theme_mode.get() == mode {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                }
            })
            .on_press(move || {
                store.theme_mode.set(mode);
                wp::set_mode(mode);
            })
    };

    let mut grid = view().flex_row().flex_wrap().gap(px(tokens::SPACE_2));
    for accent in WpAccent::ALL.iter().copied() {
        let color = accent.hsla();
        grid = grid.child(
            view()
                .w(px(96.0))
                .h(px(64.0))
                .p(px(tokens::SPACE_2))
                .bg(color)
                .border_2()
                .border_color(move || {
                    if store.accent.get() == accent {
                        tokens::foreground()
                    } else {
                        tokens::border()
                    }
                })
                .role(AccessibilityRole::Button)
                .on_press(move || {
                    store.accent.set(accent);
                    wp::set_accent(accent);
                })
                .child(wp::caption(accent.name())),
        );
    }

    card(
        IconName::Settings,
        "个性化 (主题与强调色)",
        "Windows Phone 8.1 风格: 深色 OLED (#000000) / 浅色 (#FFFFFF) 与官方 Accent 色板。",
    )
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(tokens::SPACE_2))
            .child(mode_button(ThemeMode::Dark, "深色 Dark (#000000)"))
            .child(mode_button(ThemeMode::Light, "浅色 Light (#FFFFFF)")),
    )
    .child(grid)
    .into_element()
}

// ---------------------------------------------------------------- api / logs view

pub fn api_logs_view(store: AppStore) -> AnyElement {
    page(vec![logs_section(store), docs_section(store)])
}

fn logs_section(store: AppStore) -> AnyElement {
    let lines = signal(Vec::<String>::new());
    let auto = signal(true);
    let filter = signal(SharedString::default());
    let loading = signal(false);
    let filtered = computed(move || lines.with(|l| filter_logs(l, &filter.get())));

    let refresh = move || {
        loading.set(true);
        spawn(async move {
            match store.api.get_logs(300).await {
                Ok(resp) => {
                    if lines.try_get().is_some() {
                        lines.set(resp.lines);
                    }
                }
                Err(err) => store.show_toast(err.to_string(), true),
            }
            if loading.try_get().is_some() {
                loading.set(false);
            }
        });
    };
    refresh();

    fn tick(auto: Signal<bool>, refresh: impl Fn() + Copy + 'static) {
        set_timeout(Duration::from_secs(3), move || {
            // A disposed view makes `try_get` return None, which ends the loop.
            if let Some(true) = auto.try_get() {
                refresh();
                tick(auto, refresh);
            } else if auto.try_get().is_some() {
                // Switched off: poll the flag again so turning it on resumes.
                tick(auto, refresh);
            }
        });
    }
    tick(auto, refresh);

    card(
        IconName::Code,
        "实时日志",
        "已脱敏的后端日志，最近 300 行。",
    )
    .child(
        view()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(tokens::SPACE_3))
            .child(
                view().flex_1().min_w(px(240.0)).child(
                    wp::field().label("关键字过滤").child(
                        wp::input()
                            .placeholder("输入关键字")
                            .value(move || Some(filter.get()))
                            .on_change(move |v: &SharedString| filter.set(v.clone())),
                    ),
                ),
            )
            .child(
                wp::toggle_switch("自动刷新")
                    .checked(move || Some(auto.get()))
                    .show_state_label(true)
                    .on_change(move |v: &bool| auto.set(*v)),
            )
            .child(
                wp::button("立即刷新")
                    .primary()
                    .disabled(move || loading.get())
                    .on_press(refresh),
            )
            .child(wp::button("复制日志").on_press(move || {
                store.copy_text(filtered.get_untracked().join("\n"), "日志");
            })),
    )
    .child(
        scroll()
            .w_full()
            .h(px(360.0))
            .bg(move || tokens::background())
            .border_1()
            .border_color(move || tokens::border())
            .p(px(tokens::SPACE_2))
            .child(
                view()
                    .w_full()
                    .flex_col()
                    .child(when(
                        move || filtered.with(Vec::is_empty),
                        || wp::caption("暂无日志"),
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
                        |sig, _| wp::caption(move || sig.get().1),
                    )),
            ),
    )
    .into_element()
}

fn doc_card(store: AppStore, label: &'static str, path: &'static str) -> AnyElement {
    let url = move || store.api.endpoint_url(path);
    view()
        .w_full()
        .p(px(tokens::SPACE_3))
        .bg(move || tokens::background())
        .border_1()
        .border_color(move || tokens::border())
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(tokens::SPACE_3))
        .child(
            view()
                .flex_col()
                .gap(px(2.0))
                .child(wp::body(label))
                .child(wp::caption(path)),
        )
        .child(
            view()
                .flex_row()
                .gap(px(tokens::SPACE_2))
                .child(wp::button("复制地址").small().on_press(move || {
                    store.copy_text(url(), "地址");
                }))
                .child(wp::button("复制 curl").small().on_press(move || {
                    store.copy_text(format!("curl -s '{}'", url()), " curl 命令");
                }))
                .child(wp::button("打开文档").small().primary().on_press(move || {
                    let u = url();
                    spawn(async move {
                        let _ = open_url(u).await;
                    });
                })),
        )
        .into_element()
}

fn docs_section(store: AppStore) -> AnyElement {
    let usage = signal(None::<UsageGuideResponse>);
    spawn(async move {
        if let Ok(u) = store.api.get_usage().await
            && usage.try_get().is_some()
        {
            usage.set(Some(u));
        }
    });

    let mut docs = view().w_full().flex_col().gap(px(tokens::SPACE_2));
    for (label, path) in DOC_LINKS {
        docs = docs.child(doc_card(store, label, path));
    }

    card(
        IconName::Code,
        "命令行与 LLM API",
        "本机 REST API 文档与推荐命令，可直接交给脚本或 LLM 使用。",
    )
    .child(docs)
    .child(wp::subheader("推荐命令"))
    .child(when(
        move || usage.with(|u| u.as_ref().is_none_or(|u| u.commands.is_empty())),
        || wp::caption("暂无推荐命令 (需要先有活动挂载)"),
    ))
    .child(each(
        move || usage.with(|u| u.as_ref().map(|u| u.commands.clone()).unwrap_or_default()),
        |c: &crate::types::UsageCommandItem| c.command.clone(),
        move |sig, _| {
            let item = sig.get_untracked();
            let cmd = item.command.clone();
            view()
                .w_full()
                .p(px(tokens::SPACE_3))
                .bg(move || tokens::background())
                .border_1()
                .border_color(move || tokens::border())
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(tokens::SPACE_3))
                .child(
                    view()
                        .flex_col()
                        .gap(px(2.0))
                        .child(wp::body(item.label_zh.clone()))
                        .child(wp::caption(item.command.clone())),
                )
                .child(
                    wp::button("复制命令")
                        .small()
                        .on_press(move || store.copy_text(cmd.clone(), "命令")),
                )
        },
    ))
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MountedDiskEntry, MountedVolumeStatus};
    use nsh_core::{Size as Viewport, platform::Os};
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    #[component]
    fn AdvHarness() -> impl IntoElement {
        wp::init();
        view()
            .size_full()
            .flex_col()
            .child(advanced_view(AppStore::create()))
    }

    #[component]
    fn LogsHarness() -> impl IntoElement {
        wp::init();
        view()
            .size_full()
            .flex_col()
            .child(api_logs_view(AppStore::create()))
    }

    macro_rules! start {
        ($c:ty) => {{
            let mut config = EngineConfig {
                viewport: Viewport::new(px(1220.0), px(820.0)),
                clock: nsh_engine::Clock::manual(std::time::SystemTime::now()),
                ..EngineConfig::new(nsh_testing::windowed_root::<$c>())
            };
            config.environment.os = Os::Linux;
            let mut app = Headless::start(config).unwrap();
            app.first_render().unwrap();
            app
        }};
    }

    #[test]
    fn advanced_view_renders_without_panic() {
        let mut app = start!(AdvHarness);
        app.wait_for("text:APFS 本地快照管理").unwrap();
        app.wait_for("text:刷新快照").unwrap();
        app.wait_for("text:自定义高级挂载").unwrap();
        app.wait_for("text:不自动休眠(0)").unwrap();
        app.wait_for("text:立即唤醒虚拟机").unwrap();
        app.wait_for("text:深色 dark (#000000)").unwrap();
        app.press("text:浅色 light (#ffffff)").unwrap();
        app.press("text:深色 dark (#000000)").unwrap();
    }

    #[test]
    fn api_logs_view_renders_without_panic() {
        let mut app = start!(LogsHarness);
        app.wait_for("text:实时日志").unwrap();
        app.wait_for("text:立即刷新").unwrap();
        app.wait_for("text:复制日志").unwrap();
        app.wait_for("text:/openapi.json").unwrap();
    }

    #[test]
    fn snapshot_name_validation() {
        assert_eq!(validate_snapshot_name("  snap1 ").unwrap(), "snap1");
        assert!(validate_snapshot_name("  ").is_err());
        assert!(validate_snapshot_name("a/b").is_err());
        assert!(validate_snapshot_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn mount_request_validation() {
        let mut f = MountForm::default();
        assert!(build_mount_request(&f).is_err());
        f.target = " /dev/disk4 ".into();
        f.disk_bus = "auto".into();
        let r = build_mount_request(&f).unwrap();
        assert_eq!(r.target, "/dev/disk4");
        assert!(is_basic_request(&r));

        f.puid = "abc".into();
        assert!(build_mount_request(&f).is_err());
        f.puid = "1000".into();
        f.pgid = "1001".into();
        f.mount_point = "relative".into();
        assert!(build_mount_request(&f).is_err());
        f.mount_point = "/mnt/x".into();
        f.macos_version = "sonoma".into();
        f.disk_bus = "nvme".into();
        f.read_only = true;
        f.passphrase = "pw".into();
        f.fast_boot = true;
        let r = build_mount_request(&f).unwrap();
        assert_eq!(r.puid, Some(1000));
        assert_eq!(r.pgid, Some(1001));
        assert_eq!(r.disk_bus.as_deref(), Some("nvme"));
        assert_eq!(r.macos_version.as_deref(), Some("sonoma"));
        assert_eq!(r.fast_boot, Some(true));
        assert!(!is_basic_request(&r));

        f.macos_version = "monterey".into();
        assert!(build_mount_request(&f).is_err());
        f.macos_version.clear();
        f.disk_bus = "ide".into();
        assert!(build_mount_request(&f).is_err());
    }

    #[test]
    fn idle_and_logs_helpers() {
        assert_eq!(parse_idle_secs("300").unwrap(), 300);
        assert!(parse_idle_secs("-1").is_err());
        assert!(parse_idle_secs("").is_err());
        assert_eq!(idle_label(0), "不自动休眠");
        assert_eq!(idle_label(900), "15 分钟 (900 秒)");
        let lines = vec!["INFO mount ok".to_owned(), "WARN disk busy".to_owned()];
        assert_eq!(filter_logs(&lines, "BUSY").len(), 1);
        assert_eq!(filter_logs(&lines, " ").len(), 2);
    }

    #[test]
    fn volume_targets_dedup_and_ro() {
        let vol = |dev: &str, name: &str| MountedVolumeStatus {
            dev: dev.into(),
            name: name.into(),
            ..MountedVolumeStatus::default()
        };
        let snap = WebSessionSnapshot {
            mounts: vec![MountedDiskEntry {
                read_only: true,
                volumes: vec![vol("disk4s1", "Data"), vol("disk4s1", "Data"), vol("", "x")],
                ..MountedDiskEntry::default()
            }],
            ..WebSessionSnapshot::default()
        };
        let t = volume_targets(&snap);
        assert_eq!(t.len(), 1);
        assert!(t[0].read_only);
        assert_eq!(t[0].label, "Data (disk4s1)");
    }
}
