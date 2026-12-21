pub mod detail;
pub mod finder;
pub mod settings;
pub mod terminal_view;

use nsh_core::prelude::*;
use nsh_wpui::tokens;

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
    let row = view()
        .flex_row()
        .items_center()
        .gap(px(tokens::SPACE_2))
        .py(px(2.0))
        .cursor_pointer()
        .on_press(move || {
            if !disabled {
                on_change(!checked.get_untracked());
            }
        })
        .child(
            text(label)
                .text_size(px(13.0))
                .number_of_lines(1)
                .text_color(move || {
                    if disabled {
                        tokens::dim()
                    } else {
                        tokens::subtle()
                    }
                }),
        )
        .child(
            view()
                .w(px(38.0))
                .h(px(18.0))
                .p(px(2.0))
                .border_1()
                .border_color(move || {
                    if disabled {
                        tokens::border()
                    } else if checked.get() {
                        tokens::accent()
                    } else {
                        tokens::foreground()
                    }
                })
                .bg(move || {
                    if checked.get() && !disabled {
                        tokens::accent()
                    } else {
                        tokens::background()
                    }
                })
                .flex_row()
                .items_center()
                .child(dynamic(move || {
                    let on = checked.get();
                    let thumb = view().w(px(10.0)).h(px(12.0)).bg(move || {
                        if disabled {
                            tokens::dim()
                        } else if on {
                            tokens::on_accent()
                        } else {
                            tokens::foreground()
                        }
                    });
                    if on {
                        view()
                            .w_full()
                            .flex_row()
                            .justify_end()
                            .child(thumb)
                            .into_element()
                    } else {
                        view()
                            .w_full()
                            .flex_row()
                            .justify_start()
                            .child(thumb)
                            .into_element()
                    }
                })),
        );

    if show_state {
        row.child(
            text(move || if checked.get() { on_label } else { off_label })
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .font_family(tokens::font_mono())
                .number_of_lines(1)
                .text_color(move || {
                    if disabled {
                        tokens::dim()
                    } else if checked.get() {
                        tokens::accent()
                    } else {
                        tokens::foreground()
                    }
                }),
        )
        .into_element()
    } else {
        row.into_element()
    }
}
