use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, IconName, tokens};

use crate::state::AppStore;

pub fn advanced_view(_store: AppStore) -> AnyElement {
    view()
        .w_full()
        .flex_1()
        .p(px(tokens::SPACE_6))
        .gap(px(tokens::SPACE_4))
        .bg(move || tokens::background())
        .child(
            view()
                .w_full()
                .p(px(tokens::SPACE_4))
                .gap(px(tokens::SPACE_2))
                .bg(move || tokens::surface())
                .border_l(px(tokens::ACCENT_BAR))
                .border_color(move || tokens::accent())
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::wp_icon(IconName::Settings).size(18.0))
                        .child(wp::title("快照与高级"))
                        .child(wp::badge("占位模块").variant(BadgeVariant::Info)),
                )
                .child(wp::caption("Wave 2 高级设置与 APFS 快照模块将完整替换此视图。")),
        )
        .into_element()
}

pub fn api_logs_view(_store: AppStore) -> AnyElement {
    view()
        .w_full()
        .flex_1()
        .p(px(tokens::SPACE_6))
        .gap(px(tokens::SPACE_4))
        .bg(move || tokens::background())
        .child(
            view()
                .w_full()
                .p(px(tokens::SPACE_4))
                .gap(px(tokens::SPACE_2))
                .bg(move || tokens::surface())
                .border_l(px(tokens::ACCENT_BAR))
                .border_color(move || tokens::accent())
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(tokens::SPACE_2))
                        .child(wp::wp_icon(IconName::Code).size(18.0))
                        .child(wp::title("API 与日志"))
                        .child(wp::badge("占位模块").variant(BadgeVariant::Info)),
                )
                .child(wp::caption("Wave 2 API 与实时日志模块将完整替换此视图。")),
        )
        .into_element()
}
