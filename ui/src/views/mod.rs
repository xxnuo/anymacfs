pub mod detail;
pub mod settings;

use nsh_core::prelude::*;
use nsh_wpui as wp;

pub(crate) fn compact_toggle(
    label: impl IntoReactive<SharedString>,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    on_label: impl IntoReactive<SharedString>,
    off_label: impl IntoReactive<SharedString>,
    on_change: impl Fn(bool) + 'static,
) -> AnyElement {
    let label: Prop<SharedString> = label.into_reactive().into();
    let on_label: Prop<SharedString> = on_label.into_reactive().into();
    let off_label: Prop<SharedString> = off_label.into_reactive().into();
    let checked = computed(checked);
    let show_state =
        !on_label.get_untracked().is_empty() || !off_label.get_untracked().is_empty();
    wp::switch()
        .small()
        .label(move || label.get())
        .checked(move || Some(checked.get()))
        .disabled(disabled)
        .on_label(move || on_label.get())
        .off_label(move || off_label.get())
        .show_state_label(show_state)
        .on_change(move |v: &bool| on_change(*v))
        .into_element()
}

pub(crate) fn mount_mode_selector(
    store: crate::state::AppStore,
    read_only: impl Fn() -> bool + 'static,
    locked_ro: impl Fn() -> bool + 'static,
    on_change: impl Fn(bool) + 'static,
) -> AnyElement {
    let ro = computed(read_only);
    let locked = computed(locked_ro);
    let effective_ro = computed(move || locked.get() || ro.get());
    wp::radio_group()
        .horizontal()
        .accessibility_label(move || {
            Some(SharedString::from(
                store.lang.get().pick("挂载模式", "Mount mode"),
            ))
        })
        .value(move || {
            Some(SharedString::from(if effective_ro.get() {
                "ro"
            } else {
                "rw"
            }))
        })
        .on_change(move |raw: &SharedString| {
            let next_ro = raw.as_ref() != "rw";
            if locked.get_untracked() && !next_ro {
                return;
            }
            if next_ro != effective_ro.get_untracked() {
                on_change(next_ro);
            }
        })
        .child(
            wp::radio()
                .value("ro")
                .label(move || crate::types::mount_mode_label(true, store.lang.get())),
        )
        .child(
            wp::radio()
                .value("rw")
                .disabled(move || locked.get())
                .label(move || crate::types::mount_mode_label(false, store.lang.get())),
        )
        .into_element()
}
