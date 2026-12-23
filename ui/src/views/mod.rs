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

pub(crate) fn engine_mode_selector(store: crate::state::AppStore, compact: bool) -> AnyElement {
    let active = computed(move || store.effective_engine_mode());
    let mut group = wp::toggle_group()
        .small()
        .horizontal()
        .accessibility_label(move || {
            Some(SharedString::from(
                store
                    .lang
                    .get()
                    .pick("挂载引擎模式", "Mount engine mode"),
            ))
        })
        .value(move || Some(vec![SharedString::from(active.get().as_api_str())]))
        .on_change(move |vals: &Vec<SharedString>| {
            if let Some(raw) = vals.first() {
                let next = crate::types::EngineMode::from_api_str(Some(raw.as_ref()));
                if next != active.get_untracked() {
                    store.set_engine_mode(next);
                }
            }
        });
    for mode in crate::types::EngineMode::ALL {
        group = group.child(wp::toggle_group_item(mode.as_api_str(), move || {
            let lang = store.lang.get();
            if compact {
                mode.short_label(lang)
            } else {
                mode.label(lang)
            }
        }));
    }
    group.into_element()
}
