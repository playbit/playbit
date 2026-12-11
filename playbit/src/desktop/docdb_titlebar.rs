//! Shared window chrome for the DocDB viewer and schema editor.

use gpui::{SharedString, TitlebarOptions, point, px};

pub(super) fn options(title: SharedString) -> TitlebarOptions {
    TitlebarOptions {
        title: Some(title),
        appears_transparent: cfg!(target_os = "macos"),
        traffic_light_position: cfg!(target_os = "macos").then(|| point(px(15.), px(15.))),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn integrate(
    row: gpui::Div,
    window: &gpui::Window,
    max_title_fraction: f32,
) -> gpui::Div {
    use crate::ui::desktop::zoom;
    use gpui::{FontWeight, WindowControlArea, div, prelude::*, relative};

    row.h(zoom::length(44.))
        .min_h(px(44.))
        .py_0()
        .when(!window.is_fullscreen(), |row| row.pl(px(84.)))
        .window_control_area(WindowControlArea::DragBehindControls)
        .child(
            div()
                .min_w_0()
                .max_w(relative(max_title_fraction))
                .truncate()
                .text_size(zoom::length(14.))
                .text_color(super::theme::section_title_color(window.is_window_active()))
                .font_weight(FontWeight::SEMIBOLD)
                .child(window.window_title()),
        )
}
