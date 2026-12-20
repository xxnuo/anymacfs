use nsh_core::prelude::*;
use nsh_wpui::{self as wp, BadgeVariant, IconName, tokens};

use crate::state::AppStore;

pub fn finder_view(store: AppStore) -> AnyElement {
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
                        .child(wp::wp_icon(IconName::FolderOpen).size(18.0))
                        .child(wp::title("文件管理"))
                        .child(wp::badge("占位模块").variant(BadgeVariant::Info)),
                )
                .child(wp::body(move || {
                    format!("当前路径: {}", store.finder_path.get())
                }))
                .child(wp::caption("Wave 2 文件浏览器将完整替换此视图。")),
        )
        .into_element()
}
