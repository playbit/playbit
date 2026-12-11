use crate::desktop::{Shell, theme};
use crate::ui::desktop::{
    appearance,
    controls::UpdateBannerButton,
    zoom::{self, length as ui},
};
use gpui::{BoxShadow, Context, div, point, prelude::*, px, rgba};
use playbit_api::ui::ThemeColor;

impl Shell {
    pub(in crate::desktop) fn whats_new_banner(
        &mut self,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let dark = appearance::management_is_dark();
        let open =
            self.host_callback("whats-new-open", "See what's new", false, Self::show_whats_new, cx);
        open.update(cx, |button, cx| {
            button.set_update_banner_button(UpdateBannerButton::Open, dark, cx)
        });
        let dismiss = self.host_callback(
            "whats-new-dismiss",
            "Dismiss what's new",
            false,
            Self::dismiss_whats_new,
            cx,
        );
        dismiss.update(cx, |button, cx| {
            button.set_update_banner_button(UpdateBannerButton::Dismiss, dark, cx)
        });

        let color = |role, light| if dark { theme::color(role) } else { rgba(light).into() };
        let highlighted = color(ThemeColor::ControlBackground, 0xffffffff);
        let scale = zoom::factor(cx);
        div()
            .id("whats-new-banner")
            .relative()
            .flex()
            .flex_none()
            .w_full()
            .h(ui(32.))
            .rounded(ui(6.))
            .bg(color(ThemeColor::MenuBackground, 0xf6f6f6ff))
            .hover(|v| v.bg(highlighted))
            .shadow(vec![
                BoxShadow {
                    color: color(ThemeColor::Shadow, 0x000000d9),
                    offset: Default::default(),
                    blur_radius: px(0.417 * scale),
                    spread_radius: px(0.),
                },
                BoxShadow {
                    color: color(ThemeColor::Shadow, 0x0000001c),
                    offset: point(px(0.), px(2. * scale)),
                    blur_radius: px(1.67 * scale),
                    spread_radius: px(0.),
                },
            ])
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(ui(6.))
                    .border_t(ui(1.))
                    .border_color(highlighted),
            )
            .child(open)
            .child(dismiss)
    }
}

#[cfg(test)]
mod tests {
    use crate::desktop::{test_support, whats_new::notice::Notice};
    use gpui::accesskit::{Action, Role};

    #[gpui::test]
    fn banner_has_separate_keyboard_actions_and_accessible_bounds(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().expect("isolated update state");
        let (host, window, _) = test_support::host(cx);
        host.update(cx, |host, cx| {
            host.offline_mode = true;
            host.whats_new.notice = Some(Notice::for_test(directory.path().to_owned()));
            cx.notify();
        });
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| {
                let bounds = |label| {
                    let (_, button) = window
                        .accessibility_nodes_for_test()
                        .find(|(_, node)| node.label() == Some(label))
                        .expect("banner action");
                    assert_eq!(button.role(), Role::Button);
                    assert!(button.supports_action(Action::Click));
                    assert!(button.supports_action(Action::Focus));
                    button.bounds().expect("button bounds")
                };
                let open = bounds("See what's new");
                let dismiss = bounds("Dismiss what's new");
                assert_eq!((open.x0, open.width(), open.height()), (8., 192., 32.));
                assert_eq!((dismiss.width(), dismiss.height()), (32., 32.));
                assert_eq!((open.x1, open.y0), (dismiss.x0, dismiss.y0));
            })
            .expect("inspect release banner");

        test_support::focus_button(window, "whats-new-open", cx);
        test_support::press(window, "enter", cx);
        host.read_with(cx, |host, _| {
            assert!(host.whats_new.open);
            assert!(host.whats_new.notice.is_some());
        });
        test_support::press(window, "tab", cx);
        test_support::press(window, "space", cx);
        host.read_with(cx, |host, _| {
            assert!(host.whats_new.open);
            assert!(host.whats_new.notice.is_none());
        });
    }
}
