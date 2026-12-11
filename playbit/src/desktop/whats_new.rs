//! The release reader and the one-time invitation to open it after an update.
use super::*;
use std::time::Duration;

mod banner;
mod content;
mod notice;

#[derive(Default)]
pub(super) struct State {
    content: Option<Entity<content::Content>>,
    pub(super) open: bool,
    pub(super) notice: Option<notice::Notice>,
    reading: Option<gpui::Task<()>>,
}

impl State {
    pub(super) fn reader(&self) -> Option<&Entity<content::Content>> {
        self.content.as_ref().filter(|_| self.open)
    }

    pub(super) fn hidden_reader_has_focus(&self, window: &Window, cx: &App) -> bool {
        use gpui::Focusable;
        !self.open
            && self
                .content
                .as_ref()
                .is_some_and(|reader| reader.read(cx).focus_handle(cx).contains_focused(window, cx))
    }
}

impl Shell {
    pub(super) fn check_whats_new(&mut self, cx: &mut Context<Self>) {
        let pending = cx.background_executor().spawn(async { notice::pending() });
        cx.spawn(async move |host, cx| match pending.await {
            Ok(Some(notice)) => {
                let _ = host.update(cx, |host, cx| {
                    host.whats_new.notice = Some(notice);
                    cx.notify();
                });
            }
            Ok(None) => {}
            Err(error) => crate::diagnostic!("Could not check for new release notes: {error}"),
        })
        .detach();
    }

    pub(super) fn show_whats_new(&mut self, cx: &mut Context<Self>) {
        if self.whats_new.open || self.modal_open(cx) || !self.prepare_browser_navigation(cx) {
            return;
        }
        self.cancel_invitation_restoration();
        self.leave_invitation();
        self.joining = false;
        self.selected = None;
        self.sidebar_session = None;
        self.opening = None;
        self.browser = None;
        self.personal = None;
        self.new_session = None;
        self.trash_open = false;
        self.applications.clear_selection();
        self.refresh_logs(cx);

        let reader = self.whats_new.content.get_or_insert_with(|| {
            let reader = cx.new(content::Content::new);
            cx.subscribe(&reader, |host, _, link, cx| host.follow_release_link(*link, cx)).detach();
            reader
        });
        if !self.offline_mode && !self.ap_status.read(cx).work_offline() {
            reader.update(cx, |reader, cx| reader.refresh(self.channel, cx));
        }
        self.whats_new.open = true;
        cx.notify();
    }

    fn follow_release_link(&mut self, link: content::ViewLink, cx: &mut Context<Self>) {
        if !self.whats_new.open {
            return;
        }
        let volumes = link == content::ViewLink::Volumes;
        self.show_sidebar_tab(volumes, cx);
        let Some(handle) = self.sessions_window else { return };
        // The pressed link leaves the focus tree along with the reader.
        cx.defer(move |cx| {
            let _ = handle.update(cx, |host, window, cx| {
                let key = if volumes { "sidebar-volumes" } else { "sidebar-sessions" };
                if !host.whats_new.open
                    && host.sidebar_volumes == volumes
                    && let Some(tab) = host.navigation_controls.get(key)
                {
                    tab.read(cx).focus(window);
                }
            });
        });
    }

    pub(super) fn leave_whats_new(&mut self, cx: &mut Context<Self>) {
        if let Some(reader) = self.whats_new.reader() {
            reader.update(cx, |reader, cx| reader.retire_page(cx));
        }
        self.whats_new.open = false;
        self.whats_new.reading = None;
    }

    fn reading_whats_new(&self, window: &Window, cx: &App) -> bool {
        self.whats_new.notice.is_some()
            && self.whats_new.open
            && window.is_window_active()
            && !self.signing_out
            && self.enrolled.is_some()
            && !self.modal_open(cx)
    }

    pub(super) fn track_whats_new_reading(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.reading_whats_new(window, cx) {
            self.whats_new.reading = None;
        } else if self.whats_new.reading.is_none() {
            let timer = cx.background_executor().timer(Duration::from_secs(5));
            self.whats_new.reading = Some(cx.spawn_in(window, async move |host, cx| {
                timer.await;
                let _ = host.update_in(cx, |host, window, cx| {
                    if host.reading_whats_new(window, cx) {
                        host.dismiss_whats_new(cx);
                    }
                });
            }));
        }
    }

    pub(super) fn dismiss_whats_new(&mut self, cx: &mut Context<Self>) {
        let Some(notice) = self.whats_new.notice.take() else { return };
        self.whats_new.reading = None;
        cx.notify();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = notice.dismiss() {
                    crate::diagnostic!("Could not save release notes dismissal: {error}");
                }
            })
            .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn leaving_a_focused_reader_preserves_keyboard_navigation(cx: &mut gpui::TestAppContext) {
        use gpui::Focusable;
        let (host, window, _requests) = test_support::host(cx);
        host.update(cx, |host, cx| {
            host.offline_mode = true;
            host.show_whats_new(cx);
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        visual.simulate_click(gpui::point(px(760.), px(80.)), Default::default());
        let tab_position = visual.update(|window, cx| {
            let reader = host.read(cx).whats_new.reader().expect("open reader");
            assert!(reader.read(cx).focus_handle(cx).is_focused(window));
            let tab = window
                .accessibility_nodes_for_test()
                .find(|(_, node)| {
                    node.label() == Some("Volumes")
                        && node.supports_action(gpui::accesskit::Action::Click)
                })
                .and_then(|(_, node)| node.bounds())
                .expect("Volumes tab");
            gpui::point(px(((tab.x0 + tab.x1) / 2.) as f32), px(((tab.y0 + tab.y1) / 2.) as f32))
        });
        visual.simulate_click(tab_position, Default::default());
        visual.run_until_parked();
        let focused = visual.update(|window, cx| {
            assert!(host.read(cx).sidebar_volumes && !host.read(cx).whats_new.open);
            assert!(host.read(cx).focus.contains_focused(window, cx));
            window.focused(cx)
        });
        visual.simulate_keystrokes("tab");
        assert_ne!(focused, visual.update(|window, cx| window.focused(cx)));
    }

    #[gpui::test]
    fn only_uninterrupted_reading_in_the_active_window_clears_the_notice(
        cx: &mut gpui::TestAppContext,
    ) {
        let (host, window, _requests) = test_support::host(cx);
        let directory = tempfile::tempdir().expect("isolated notice state");
        let state = directory.path().join("state");
        host.update(cx, |host, cx| {
            host.offline_mode = true;
            host.whats_new.notice = Some(notice::Notice::for_test(state.clone()));
            host.show_whats_new(cx);
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, _| window.activate_window());
        visual.run_until_parked();
        visual.executor().advance_clock(Duration::from_secs(4));
        visual.deactivate_window();
        visual.executor().advance_clock(Duration::from_secs(8));
        assert!(host.read_with(&visual, |host, _| host.whats_new.notice.is_some()));

        visual.update(|window, _| window.activate_window());
        visual.run_until_parked();
        visual.executor().advance_clock(Duration::from_secs(4));
        host.update(&mut visual, |host, cx| host.show_sidebar_tab(false, cx));
        visual.executor().advance_clock(Duration::from_secs(2));
        assert!(host.read_with(&visual, |host, _| host.whats_new.notice.is_some()));

        host.update(&mut visual, |host, cx| host.show_whats_new(cx));
        visual.run_until_parked();
        visual.executor().advance_clock(Duration::from_secs(5));
        visual.run_until_parked();
        host.read_with(&visual, |host, _| {
            assert!(host.whats_new.open);
            assert!(host.whats_new.notice.is_none());
        });
        assert_eq!(
            std::fs::read(state.join("whats-new.json")).expect("saved acknowledgement"),
            b"1"
        );
    }

    #[gpui::test]
    fn account_menu_opens_notes_and_links_select_the_requested_sidebar_tab(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::accesskit::{Action, ActionRequest, Role, TreeId};
        let (host, window, _requests) = test_support::host(cx);
        host.update(cx, |host, _| host.offline_mode = true);
        let activate = host.update(cx, |host, cx| {
            let control = host.account_button(cx);
            let (items, _, activate) = control.read(cx).popup_for_test();
            let id =
                items
                    .iter()
                    .find_map(|item| match item {
                        crate::runtime::MenuEntry::Action {
                            id, label, disabled: false, ..
                        } if label == "What's New" => Some(*id),
                        _ => None,
                    })
                    .expect("What's New account menu command");
            (activate, id)
        });
        for (label, volumes) in [("volumes", true), ("Apps", false)] {
            cx.update(|cx| activate.0(activate.1, cx));
            cx.run_until_parked();
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            let target_node = visual.update(|window, _| {
                window
                    .accessibility_nodes_for_test()
                    .find(|(_, node)| node.role() == Role::Link && node.label() == Some(label))
                    .expect("inline sidebar link")
                    .0
            });
            visual.simulate_accessibility_action(ActionRequest {
                action: Action::Focus,
                target_node,
                target_tree: TreeId::ROOT,
                data: None,
            });
            visual.simulate_keystrokes("enter");
            visual.run_until_parked();
            visual.update(|window, cx| {
                let host = host.read(cx);
                assert_eq!(host.sidebar_volumes, volumes);
                assert!(!host.whats_new.open);
                let key = if volumes { "sidebar-volumes" } else { "sidebar-sessions" };
                assert!(host.navigation_controls[key].read(cx).focused(window));
            });
            let focused = visual.update(|window, cx| window.focused(cx));
            visual.simulate_keystrokes("tab");
            assert_ne!(focused, visual.update(|window, cx| window.focused(cx)));
        }
    }
}
