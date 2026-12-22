pub mod detail;
pub mod finder;
pub mod settings;
pub mod terminal_view;

use nsh_core::prelude::*;
use nsh_wpui as wp;

pub(crate) fn compact_toggle(
    label: &'static str,
    checked: impl Fn() -> bool + 'static,
    disabled: bool,
    on_label: &'static str,
    off_label: &'static str,
    on_change: impl Fn(bool) + 'static,
) -> AnyElement {
    let checked = computed(checked);
    let show_state = !on_label.is_empty() || !off_label.is_empty();
    wp::switch()
        .small()
        .label(label)
        .checked(move || Some(checked.get()))
        .disabled(disabled)
        .on_label(on_label)
        .off_label(off_label)
        .show_state_label(show_state)
        .on_change(move |v: &bool| on_change(*v))
        .into_element()
}
